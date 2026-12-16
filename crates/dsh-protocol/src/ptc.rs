//! The private Node PTC worker protocol over the inherited control stream.
//!
//! The worker is an untrusted peer after it starts evaluating a program.
//! The caller owns framing, timeouts, admission, and process lifetime.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

/// The wire revision required before sending any program.
pub const NODE_PROTOCOL_VERSION: u32 = 2;

/// A newline-framed birpc request or response. The surrounding transport
/// enforces the byte limit before decoding this envelope.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "t", deny_unknown_fields)]
pub enum NodeFrame {
    #[serde(rename = "q")]
    Request {
        #[serde(rename = "m")]
        method: String,
        #[serde(rename = "a")]
        args: Vec<Value>,
        #[serde(rename = "i", default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    #[serde(rename = "s")]
    Response {
        #[serde(rename = "i")]
        id: String,
        #[serde(rename = "r", default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(rename = "e", default, skip_serializing_if = "Option::is_none")]
        error: Option<RpcError>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RpcError {
    pub message: String,
}

/// Evaluation syntax understood by the Node worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProgramFormat {
    #[default]
    FunctionBody,
    Script,
    Repl,
}

/// Declarative namespace installed for one evaluation. Only the listed names
/// may invoke host bindings.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Namespace {
    pub global: String,
    pub names: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_class: Option<BindingErrorClass>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindingErrorClass {
    pub name: String,
    pub member_name_property: String,
}

/// Arguments following the workspace directory in the worker's "run" call.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Program<'a> {
    /// JavaScript after any necessary host-side TypeScript lowering.
    pub code: &'a str,
    pub program_format: ProgramFormat,
    pub retains_state: bool,
    pub namespaces: &'a [Namespace],
    pub max_output_bytes: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramResult {
    pub value: Option<JsonWire>,
    pub error: Option<ProgramError>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramError {
    pub kind: ProgramErrorKind,
    pub message: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProgramErrorKind {
    Exception,
    InvalidOutput,
    OutputLimit,
}

/// Preorder tokens keep the worker wire shallow regardless of the nesting
/// of the application value.
#[derive(Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct JsonWire(Vec<Token>);

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum Token {
    Null,
    Boolean(bool),
    Number(Number),
    String(String),
    Container(Container),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Container {
    Array { length: usize },
    Object { keys: Vec<String> },
}

/// Invalid or lossy JSON at the Rust/JavaScript process boundary.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid lossless JSON from PTC")]
pub struct JsonWireError;

// Rust tool calls and session rows use the normal serde_json nesting bound.
const MAX_VALUE_DEPTH: usize = 128;

impl JsonWire {
    /// Encode a value that survives the JavaScript number representation.
    pub fn from_value(value: &Value) -> Result<Self, JsonWireError> {
        let mut tokens = Vec::new();
        let mut pending = vec![(value, 0)];
        while let Some((value, depth)) = pending.pop() {
            if depth >= MAX_VALUE_DEPTH {
                return Err(JsonWireError);
            }
            tokens.push(match value {
                Value::Null => Token::Null,
                Value::Bool(value) => Token::Boolean(*value),
                Value::Number(value) if exact_number(value) => Token::Number(value.clone()),
                Value::Number(_) => return Err(JsonWireError),
                Value::String(value) => Token::String(value.clone()),
                Value::Array(values) => {
                    pending.extend(values.iter().rev().map(|value| (value, depth + 1)));
                    Token::Container(Container::Array {
                        length: values.len(),
                    })
                }
                Value::Object(entries) => {
                    pending.extend(entries.values().rev().map(|value| (value, depth + 1)));
                    Token::Container(Container::Object {
                        keys: entries.keys().cloned().collect(),
                    })
                }
            });
        }
        Ok(Self(tokens))
    }

    /// Reject incomplete, duplicate, over-deep, or trailing tokens.
    pub fn into_value(self) -> Result<Value, JsonWireError> {
        let mut tokens = self.0.into_iter();
        let value = read_value(&mut tokens, 0)?;
        if tokens.len() != 0 {
            return Err(JsonWireError);
        }
        Ok(value)
    }
}

fn read_value(
    tokens: &mut std::vec::IntoIter<Token>,
    depth: usize,
) -> Result<Value, JsonWireError> {
    if depth >= MAX_VALUE_DEPTH {
        return Err(JsonWireError);
    }
    Ok(match tokens.next().ok_or(JsonWireError)? {
        Token::Null => Value::Null,
        Token::Boolean(value) => Value::Bool(value),
        Token::Number(value) if exact_number(&value) => Value::Number(value),
        Token::Number(_) => return Err(JsonWireError),
        Token::String(value) => Value::String(value),
        Token::Container(Container::Array { length }) => {
            if length > tokens.len() {
                return Err(JsonWireError);
            }
            Value::Array(
                (0..length)
                    .map(|_| read_value(tokens, depth + 1))
                    .collect::<Result<_, _>>()?,
            )
        }
        Token::Container(Container::Object { keys }) => {
            if keys.len() > tokens.len() {
                return Err(JsonWireError);
            }
            let mut entries = Map::new();
            for key in keys {
                let value = read_value(tokens, depth + 1)?;
                if entries.insert(key, value).is_some() {
                    return Err(JsonWireError);
                }
            }
            Value::Object(entries)
        }
    })
}

fn exact_number(value: &Number) -> bool {
    if let Some(number) = value.as_i64() {
        return (number as f64) as i128 == i128::from(number);
    }
    if let Some(number) = value.as_u64() {
        return (number as f64) as i128 == i128::from(number);
    }
    value
        .as_f64()
        .is_some_and(|number| number.is_finite() && !(number == 0.0 && number.is_sign_negative()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn ptc_value_round_trips_without_flattening_application_keys() {
        let value = json!({"tasks":[{"id":"local","done":false},null],"__proto__":{"items":[]}});
        let wire = JsonWire::from_value(&value).unwrap();
        let serialized = serde_json::to_string(&wire).unwrap();
        assert_eq!(
            serde_json::from_str::<JsonWire>(&serialized)
                .unwrap()
                .into_value()
                .unwrap(),
            value
        );
    }

    #[test]
    fn ptc_value_rejects_malformed_or_lossy_wire() {
        for wire in [
            "[]",
            "[null, true]",
            "[{\"kind\":\"array\",\"length\":1000000000}, null]",
            "[{\"kind\":\"object\",\"keys\":[\"id\",\"id\"]}, 1, 2]",
            "[{\"kind\":\"object\",\"keys\":[\"id\"]}]",
            "[9007199254740993]",
            "[-0.0]",
        ] {
            let frame = serde_json::from_str::<JsonWire>(wire).unwrap();
            assert_eq!(frame.into_value(), Err(JsonWireError), "{wire}");
        }
        assert!(
            serde_json::from_str::<JsonWire>("[{\"kind\":\"array\",\"length\":0,\"x\":1}]")
                .is_err()
        );
    }
}
