//! MCP Streamable HTTP headers mirrored from the request and its tool schema.

use std::collections::HashSet;

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolHeader {
    name: HeaderName,
    path: Vec<String>,
    kind: ParameterType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParameterType {
    String,
    Integer,
    Boolean,
}

pub(crate) fn tool_headers(schema: &Value) -> Result<Vec<ToolHeader>, &'static str> {
    let mut headers = Vec::new();
    collect(
        schema,
        Some(&mut Vec::new()),
        &mut HashSet::new(),
        &mut headers,
    )?;
    Ok(headers)
}

fn collect(
    schema: &Value,
    mut path: Option<&mut Vec<String>>,
    seen: &mut HashSet<HeaderName>,
    headers: &mut Vec<ToolHeader>,
) -> Result<(), &'static str> {
    if let Some(annotation) = schema.get("x-mcp-header") {
        let path = path
            .as_deref()
            .filter(|path| !path.is_empty())
            .ok_or("the annotation must be reachable through properties")?;
        let suffix = annotation
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or("the header name must be a non-empty string")?;
        let name = HeaderName::from_bytes(format!("mcp-param-{suffix}").as_bytes())
            .map_err(|_| "the header name must be an HTTP field-name token")?;
        let kind = match schema["type"].as_str() {
            Some("string") => ParameterType::String,
            Some("integer") => ParameterType::Integer,
            Some("boolean") => ParameterType::Boolean,
            _ => return Err("the header parameter must have type string, integer or boolean"),
        };
        if !seen.insert(name.clone()) {
            return Err("header names must be case-insensitively unique");
        }
        headers.push(ToolHeader {
            name,
            path: path.clone(),
            kind,
        });
    }

    if let Some(properties) = schema["properties"].as_object() {
        for (key, child) in properties {
            match path.as_deref_mut() {
                Some(path) => {
                    path.push(key.clone());
                    collect(child, Some(path), seen, headers)?;
                    path.pop();
                }
                None => collect(child, None, seen, headers)?,
            }
        }
    }

    // These keywords introduce schemas but do not select a fixed argument property.
    for key in [
        "patternProperties",
        "dependentSchemas",
        "dependencies",
        "$defs",
        "definitions",
    ] {
        if let Some(branches) = schema[key].as_object() {
            for child in branches.values() {
                collect(child, None, seen, headers)?;
            }
        }
    }
    for key in [
        "items",
        "prefixItems",
        "contains",
        "additionalItems",
        "additionalProperties",
        "unevaluatedItems",
        "unevaluatedProperties",
        "propertyNames",
        "oneOf",
        "allOf",
        "anyOf",
        "not",
        "if",
        "then",
        "else",
    ] {
        let child = &schema[key];
        if let Some(branches) = child.as_array() {
            for branch in branches {
                collect(branch, None, seen, headers)?;
            }
        } else if child.is_object() {
            collect(child, None, seen, headers)?;
        }
    }
    Ok(())
}

pub(crate) fn mirror_arguments(
    bindings: &[ToolHeader],
    arguments: &Value,
) -> Result<HeaderMap, &'static str> {
    let mut headers = HeaderMap::new();
    for binding in bindings {
        let value = binding
            .path
            .iter()
            .try_fold(arguments, |parent, key| parent.get(key));
        let Some(value) = value.filter(|value| !value.is_null()) else {
            continue;
        };
        let mut header = match binding.kind {
            ParameterType::String => mirrored_header(
                value
                    .as_str()
                    .ok_or("a mirrored tool argument must be a string")?,
            )?,
            ParameterType::Integer => {
                // Every integer in this interval is represented exactly by JavaScript.
                const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
                let integer = value
                    .as_f64()
                    .filter(|value| value.abs() <= MAX_SAFE_INTEGER && value.fract() == 0.0)
                    .ok_or("a mirrored tool argument must be a safe integer")?;
                mirrored_header(&(integer as i64).to_string())?
            }
            ParameterType::Boolean => match value.as_bool() {
                Some(true) => HeaderValue::from_static("true"),
                Some(false) => HeaderValue::from_static("false"),
                None => return Err("a mirrored tool argument must be a boolean"),
            },
        };
        header.set_sensitive(true);
        headers
            .try_insert(binding.name.clone(), header)
            .map_err(|_| "too many mirrored tool arguments")?;
    }
    Ok(headers)
}

pub(crate) fn without_annotations(schema: &Value, bindings: &[ToolHeader]) -> Value {
    let mut schema = schema.clone();
    for binding in bindings {
        let property = binding.path.iter().try_fold(&mut schema, |node, key| {
            node.get_mut("properties")?.get_mut(key)
        });
        if let Some(property) = property.and_then(Value::as_object_mut) {
            property.remove("x-mcp-header");
        }
    }
    schema
}

pub(crate) fn mirrored_header(value: &str) -> Result<HeaderValue, &'static str> {
    let plain = value.trim_matches([' ', '\t']) == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="))
        && value
            .bytes()
            .all(|byte| matches!(byte, b'\t' | b' '..=b'~'));
    if plain && let Ok(header) = HeaderValue::from_str(value) {
        return Ok(header);
    }
    let encoded = format!("=?base64?{}?=", STANDARD.encode(value));
    HeaderValue::from_str(&encoded).map_err(|_| "cannot encode an MCP header")
}
