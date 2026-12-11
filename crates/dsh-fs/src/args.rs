//! Model-argument validation: the open-object parameter schema and the value
//! constraints the schema cannot express, producing the TS `ToolArgsError`
//! violations verbatim where the golden corpus pins them.
//!
//! Port of the relevant slice of `packages/core/tools/src/schema.ts` and
//! `json-schema.ts`: the parameter root is an implicit OPEN object
//! (`additionalProperties` unset), so undeclared fields pass validation and
//! the tool body ignores them — this is what lets escalation fields ride on
//! `write`/`edit` calls under a backend that does not advertise them.

use dsh_tools::ToolFailure;
use serde_json::{Map, Value};

use crate::error::args_error;

/// Scalar JSON types the tool parameters declare.
#[derive(Debug, Clone, Copy)]
pub enum ParamKind {
    /// `type: "string"`.
    Str,
    /// `type: "number"`.
    Num,
    /// `type: "boolean"`.
    Bool,
}

impl ParamKind {
    fn schema_type(self) -> &'static str {
        match self {
            Self::Str => "string",
            Self::Num => "number",
            Self::Bool => "boolean",
        }
    }

    fn check(self, value: &Value) -> bool {
        match self {
            Self::Str => value.is_string(),
            Self::Num => value.is_number(),
            Self::Bool => value.is_boolean(),
        }
    }
}

/// One declared parameter (a TS `ParameterSchemaSpec` entry).
#[derive(Debug, Clone)]
pub struct ParamSpec {
    /// Property name.
    pub name: &'static str,
    /// Scalar type.
    pub kind: ParamKind,
    /// Whether the property is required.
    pub required: bool,
    /// Model-facing description (pinned verbatim from the TS tools).
    pub description: String,
}

/// Compile the parameter spec into the model-facing JSON Schema (the TS
/// `parameterSchemaSpecToJsonSchema` output: an object root with `properties`
/// and `required`, no `additionalProperties`).
pub fn parameters_schema(specs: &[ParamSpec]) -> Map<String, Value> {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for spec in specs {
        let mut property = Map::new();
        property.insert(
            "type".to_string(),
            Value::String(spec.kind.schema_type().to_string()),
        );
        property.insert(
            "description".to_string(),
            Value::String(spec.description.clone()),
        );
        properties.insert(spec.name.to_string(), Value::Object(property));
        if spec.required {
            required.push(Value::String(spec.name.to_string()));
        }
    }
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".to_string(), Value::Array(required));
    }
    schema
}

/// Validate raw model arguments against the spec (TS `validateArgs`): root
/// must be an object, required properties must be present, and present
/// declared properties must have the declared scalar type. Undeclared fields
/// pass (open root).
pub fn validate_args(specs: &[ParamSpec], args: &Value) -> Result<(), ToolFailure> {
    let Value::Object(object) = args else {
        return Err(args_error(vec![
            "\"arguments\" must be an object".to_string(),
        ]));
    };
    let mut violations = Vec::new();
    for spec in specs {
        if spec.required && !object.contains_key(spec.name) {
            violations.push(format!("missing required property \"{}\"", spec.name));
        }
    }
    for spec in specs {
        if let Some(value) = object.get(spec.name)
            && !spec.kind.check(value)
        {
            violations.push(format!(
                "\"{}\" must be a {}",
                spec.name,
                spec.kind.schema_type()
            ));
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(args_error(violations))
    }
}

/// A declared string property.
pub fn get_string(args: &Value, name: &str) -> String {
    args.get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// An optional declared string property; `None` when absent.
pub fn get_optional_string(args: &Value, name: &str) -> Option<String> {
    args.get(name)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

/// An optional declared boolean property; `None` when absent.
pub fn get_optional_bool(args: &Value, name: &str) -> Option<bool> {
    args.get(name).and_then(Value::as_bool)
}

/// TS `parsePositiveInteger`: a finite JSON integer ≥ 1.
pub fn positive_integer(value: &Value, name: &str) -> Result<u64, ToolFailure> {
    let Some(number) = value.as_f64() else {
        return Err(args_error(vec![format!(
            "{name} must be a positive integer"
        )]));
    };
    if number.fract() != 0.0 || number < 1.0 {
        return Err(args_error(vec![format!(
            "{name} must be a positive integer"
        )]));
    }
    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::cast_sign_loss)]
    let integer = number as u64;
    Ok(integer)
}

/// `file_path` must be a non-blank string (the shared manual check of the TS
/// file tools).
pub fn non_blank_file_path(args: &Value) -> Result<String, ToolFailure> {
    let file_path = get_string(args, "file_path");
    if file_path.trim().is_empty() {
        return Err(args_error(vec![
            "file_path must be a non-empty string".to_string(),
        ]));
    }
    Ok(file_path)
}
