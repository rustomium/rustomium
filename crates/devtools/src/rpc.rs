//! CDP's JSON-RPC-like framing: commands `{id, method, params?,
//! sessionId?}`, replies `{id, result}` / `{id, error: {code, message}}`
//! and events `{method, params, sessionId?}`, with Chrome's error codes
//! and messages.

use serde_json::{Map, Value, json};

/// The message is not JSON.
pub const PARSE_ERROR: i64 = -32700;
/// The message is not a valid command.
pub const INVALID_REQUEST: i64 = -32600;
/// No such method.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// Bad parameters.
pub const INVALID_PARAMS: i64 = -32602;
/// Any other failure.
pub const SERVER_ERROR: i64 = -32000;
/// The `sessionId` is unknown.
pub const SESSION_NOT_FOUND: i64 = -32001;

/// A command from a client.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    /// The client's id, echoed in the reply.
    pub id: i64,
    /// `Domain.method`.
    pub method: String,
    /// The parameters (an object; `{}` when absent).
    pub params: Value,
    /// The flat session the command is for.
    pub session: Option<String>,
}

impl Command {
    /// The domain (`Runtime` of `Runtime.evaluate`).
    pub fn domain(&self) -> &str {
        self.method.split('.').next().unwrap_or("")
    }

    /// A string parameter.
    pub fn str_param(&self, name: &str) -> Option<&str> {
        self.params.get(name).and_then(Value::as_str)
    }

    /// A boolean parameter (`false` when absent).
    pub fn bool_param(&self, name: &str) -> bool {
        self.params
            .get(name)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

/// An error reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    /// The code.
    pub code: i64,
    /// The message.
    pub message: String,
}

impl RpcError {
    /// `'X' wasn't found` (unknown method).
    pub fn method_not_found(method: &str) -> RpcError {
        RpcError {
            code: METHOD_NOT_FOUND,
            message: format!("'{method}' wasn't found"),
        }
    }

    /// Bad parameters.
    pub fn invalid_params(detail: &str) -> RpcError {
        RpcError {
            code: INVALID_PARAMS,
            message: format!("Invalid parameters: {detail}"),
        }
    }

    /// A server error with this message.
    pub fn server(message: impl Into<String>) -> RpcError {
        RpcError {
            code: SERVER_ERROR,
            message: message.into(),
        }
    }
}

/// Why a message could not be parsed as a command: the error to send
/// back (with the id, if one could be read).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadMessage {
    /// The id, if the message had one.
    pub id: Option<i64>,
    /// The error.
    pub error: RpcError,
}

/// Parses a command.
pub fn parse_command(text: &str) -> Result<Command, BadMessage> {
    let value: Value = serde_json::from_str(text).map_err(|e| BadMessage {
        id: None,
        error: RpcError {
            code: PARSE_ERROR,
            message: format!("JSON: {e}"),
        },
    })?;
    let Value::Object(mut obj) = value else {
        return Err(BadMessage {
            id: None,
            error: RpcError {
                code: INVALID_REQUEST,
                message: "Message must be an object".into(),
            },
        });
    };
    let Some(id) = obj.get("id").and_then(Value::as_i64) else {
        return Err(BadMessage {
            id: None,
            error: RpcError {
                code: INVALID_REQUEST,
                message: "Message must have integer 'id' property".into(),
            },
        });
    };
    let bad = |message: &str| BadMessage {
        id: Some(id),
        error: RpcError {
            code: INVALID_REQUEST,
            message: message.into(),
        },
    };
    let Some(Value::String(method)) = obj.remove("method") else {
        return Err(bad("Message must have string 'method' property"));
    };
    let session = match obj.remove("sessionId") {
        None => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => return Err(bad("Message must have string 'sessionId' property")),
    };
    let params = match obj.remove("params") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(p @ Value::Object(_)) => p,
        Some(_) => {
            return Err(BadMessage {
                id: Some(id),
                error: RpcError {
                    code: INVALID_PARAMS,
                    message: "Invalid parameters".into(),
                },
            });
        }
    };
    Ok(Command {
        id,
        method,
        params,
        session,
    })
}

fn with_session(mut v: Value, session: Option<&str>) -> String {
    if let (Some(s), Value::Object(o)) = (session, &mut v) {
        o.insert("sessionId".into(), Value::String(s.to_owned()));
    }
    v.to_string()
}

/// A success reply.
pub fn reply(id: i64, result: Value, session: Option<&str>) -> String {
    with_session(json!({ "id": id, "result": result }), session)
}

/// A success reply whose result is already serialized JSON (from a
/// renderer); a result that is not a JSON object is replaced with `{}`.
pub fn reply_raw(id: i64, result: &str, session: Option<&str>) -> String {
    match serde_json::from_str::<Value>(result) {
        Ok(v @ Value::Object(_)) => reply(id, v, session),
        _ => reply(id, json!({}), session),
    }
}

/// An error reply (`id` 0 when the message had none, as Chrome does).
pub fn error_reply(id: Option<i64>, error: &RpcError, session: Option<&str>) -> String {
    with_session(
        json!({
            "id": id.unwrap_or(0),
            "error": { "code": error.code, "message": error.message },
        }),
        session,
    )
}

/// An event.
pub fn event(method: &str, params: Value, session: Option<&str>) -> String {
    with_session(json!({ "method": method, "params": params }), session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        let c = parse_command(
            r#"{"id":3,"method":"Runtime.evaluate","params":{"expression":"1+2"},"sessionId":"S"}"#,
        )
        .unwrap();
        assert_eq!(c.id, 3);
        assert_eq!(c.domain(), "Runtime");
        assert_eq!(c.str_param("expression"), Some("1+2"));
        assert_eq!(c.session.as_deref(), Some("S"));
        let c = parse_command(r#"{"id":1,"method":"Page.enable"}"#).unwrap();
        assert_eq!(c.params, json!({}));
        assert!(!c.bool_param("missing"));
    }

    #[test]
    fn rejects_bad_messages() {
        let e = parse_command("{nope").unwrap_err();
        assert_eq!((e.id, e.error.code), (None, PARSE_ERROR));
        let e = parse_command("[1]").unwrap_err();
        assert_eq!(e.error.code, INVALID_REQUEST);
        let e = parse_command(r#"{"method":"A.b"}"#).unwrap_err();
        assert_eq!(e.error.message, "Message must have integer 'id' property");
        let e = parse_command(r#"{"id":"1","method":"A.b"}"#).unwrap_err();
        assert_eq!(e.id, None);
        let e = parse_command(r#"{"id":7}"#).unwrap_err();
        assert_eq!((e.id, e.error.code), (Some(7), INVALID_REQUEST));
        let e = parse_command(r#"{"id":7,"method":"A.b","params":[1]}"#).unwrap_err();
        assert_eq!(e.error.code, INVALID_PARAMS);
        let e = parse_command(r#"{"id":7,"method":"A.b","sessionId":5}"#).unwrap_err();
        assert_eq!(e.error.code, INVALID_REQUEST);
    }

    #[test]
    fn formats_replies() {
        let v: Value = serde_json::from_str(&error_reply(
            Some(4),
            &RpcError::method_not_found("Foo.bar"),
            Some("S1"),
        ))
        .unwrap();
        assert_eq!(
            v,
            json!({"id":4,"error":{"code":-32601,"message":"'Foo.bar' wasn't found"},"sessionId":"S1"})
        );
        let v: Value = serde_json::from_str(&reply(1, json!({"a":1}), None)).unwrap();
        assert_eq!(v, json!({"id":1,"result":{"a":1}}));
        let v: Value = serde_json::from_str(&reply_raw(2, "[1]", None)).unwrap();
        assert_eq!(v, json!({"id":2,"result":{}}));
        let v: Value = serde_json::from_str(&event(
            "Page.loadEventFired",
            json!({"timestamp":1.5}),
            None,
        ))
        .unwrap();
        assert_eq!(v["method"], "Page.loadEventFired");
        assert!(v.get("sessionId").is_none());
    }
}
