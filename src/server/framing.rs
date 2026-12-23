//! NDJSON wire framing for the private server channel (E7S1).
//!
//! The channel speaks the codebase's existing NDJSON conventions —
//! `src/transport.rs` + `docs/bridge-protocol.md` (one JSON object per
//! line, `\n`-delimited, trailing `\r` stripped, blank lines skipped) —
//! and the bridge/RPC envelope shapes (`src/bridge.rs` `envelope` /
//! `error_response`, `docs/rpc.md` §Protocol basics):
//!
//! - request: `{"id": "...", "type": "<command>", "params": {...}}` —
//!   `id` is a UUID v4 string, echoed back on the response; unknown extra
//!   fields are ignored.
//! - response (success): `{"id", "type": "response", "command",
//!   "success": true, "data"}` — `data` present exactly when the handler
//!   produced a value (a JSON `null` is emitted explicitly; an absent
//!   field decodes to no value).
//! - response (failure): `{"id", "type": "response", "command",
//!   "success": false, "error": "..."}` — the bridge `error_response`
//!   shape.
//!
//! This is deliberately NOT the `{id, method, params}` / `{id, ok,
//! result|error}` shape the E7S1 brief floated as a candidate: the
//! codebase's convention wins (the brief says so itself).

use anyhow::{bail, Result};
use serde_json::{Map, Value};

/// One channel request: a command name, its id (echoed on the response),
/// and the command's parameters as a JSON object.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// The request id (a UUID v4 string); the response echoes it.
    pub id: String,
    /// The command name (the wire `type` field — the bridge/RPC convention).
    pub command: String,
    /// The command's parameters (the wire `params` field); always an object.
    pub params: Value,
}

/// One channel response: the bridge envelope — `id` + `command` echoed,
/// `success`, and either `data` (success) or `error` (failure).
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    /// The request id this answers (echoed from the request).
    pub id: String,
    /// The command name answered (echoed from the request's `type`).
    pub command: String,
    /// Whether the command succeeded.
    pub success: bool,
    /// The success payload — `None` when the handler produced no value
    /// (an explicit JSON `null` round-trips as `Some(Value::Null)`).
    pub data: Option<Value>,
    /// The failure message (the bridge `error_response` shape).
    pub error: Option<String>,
    /// The cached encoded line — set by the constructors ([`Response::ok`]
    /// / [`Response::err`]), so `to_line` never re-encodes. Private: the
    /// public surface is [`Response::to_line`].
    encoded: String,
}

impl Request {
    /// A fresh request with a UUID v4 id. `params` must be a JSON object
    /// (the wire invariant — the server-side decode enforces it with a
    /// typed error; construction debug-asserts it, fix-round-1 #12: a
    /// non-object `params` is a programming error, not a runtime shape).
    pub fn new(command: impl Into<String>, params: Value) -> Self {
        debug_assert!(
            params.is_object(),
            "Request::new params must be a JSON object (the wire invariant)"
        );
        Request {
            id: uuid::Uuid::new_v4().to_string(),
            command: command.into(),
            params,
        }
    }

    /// The request as one NDJSON line (no trailing `\n` — the writers add
    /// it; a JSON string can never contain a raw newline, serde escapes it).
    pub fn to_line(&self) -> String {
        let mut v = Map::new();
        v.insert("id".into(), Value::String(self.id.clone()));
        v.insert("type".into(), Value::String(self.command.clone()));
        v.insert("params".into(), self.params.clone());
        encode(&Value::Object(v))
    }
}

impl Response {
    /// A success response (the bridge `envelope` shape; `data` is emitted
    /// when `Some`, even as JSON `null`).
    pub fn ok(id: impl Into<String>, command: impl Into<String>, data: Option<Value>) -> Self {
        let id = id.into();
        let command = command.into();
        let mut v = Map::new();
        v.insert("id".into(), Value::String(id.clone()));
        v.insert("type".into(), Value::String("response".into()));
        v.insert("command".into(), Value::String(command.clone()));
        v.insert("success".into(), Value::Bool(true));
        if let Some(d) = &data {
            v.insert("data".into(), d.clone());
        }
        Response {
            id,
            command,
            success: true,
            data,
            error: None,
            encoded: encode(&Value::Object(v)),
        }
    }

    /// A failure response (the bridge `error_response` shape).
    pub fn err(
        id: impl Into<String>,
        command: impl Into<String>,
        error: impl Into<String>,
    ) -> Self {
        let id = id.into();
        let command = command.into();
        let error = error.into();
        let mut v = Map::new();
        v.insert("id".into(), Value::String(id.clone()));
        v.insert("type".into(), Value::String("response".into()));
        v.insert("command".into(), Value::String(command.clone()));
        v.insert("success".into(), Value::Bool(false));
        v.insert("error".into(), Value::String(error.clone()));
        Response {
            id,
            command,
            success: false,
            data: None,
            error: Some(error),
            encoded: encode(&Value::Object(v)),
        }
    }

    /// The response as one NDJSON line (no trailing `\n`).
    pub fn to_line(&self) -> String {
        self.encoded.clone()
    }
}

/// A parsed NDJSON line as one JSON object, with the framing conventions
/// applied: trailing `\r` stripped, blank lines and non-object lines
/// rejected with a typed error (the caller decides — the server loop
/// answers a parseable-id request's error, drops what it cannot answer).
pub fn parse_object_line(line: &str) -> Result<Map<String, Value>> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.trim().is_empty() {
        bail!("empty line");
    }
    let v: Value = serde_json::from_str(line).map_err(|e| anyhow::anyhow!("not JSON: {e}"))?;
    match v {
        Value::Object(m) => Ok(m),
        _ => bail!("not a JSON object"),
    }
}

/// One NDJSON line as a [`Request`]: `id` a non-empty string, `type` the
/// command (a string), `params` an object (absent → `{}`); unknown fields
/// ignored.
pub fn request_from_line(line: &str) -> Result<Request> {
    let m = parse_object_line(line)?;
    let id = m
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("request without a string `id`"))?;
    let command = m
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("request without a string `type` (the command)"))?;
    let params = match m.get("params") {
        None => serde_json::json!({}),
        Some(Value::Object(p)) => Value::Object(p.clone()),
        Some(_) => bail!("`params` is not a JSON object"),
    };
    Ok(Request {
        id,
        command,
        params,
    })
}

/// One NDJSON line as a [`Response`]: the bridge envelope shape —
/// `type` must be `"response"`, `id`/`command` strings, `success` a bool,
/// `error` a string on failure, `data` optional on success.
pub fn response_from_line(line: &str) -> Result<Response> {
    let m = parse_object_line(line)?;
    let kind = m.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "response" {
        bail!("not a response line (`type` is {kind:?})");
    }
    let id = m
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("response without a string `id`"))?;
    let command = m
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("response without a string `command`"))?;
    let success = m
        .get("success")
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow::anyhow!("response without a bool `success`"))?;
    let data = m.get("data").cloned();
    if success {
        return Ok(Response::ok(id, command, data));
    }
    let error = m
        .get("error")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("failed response without an `error`"))?
        .to_string();
    Ok(Response::err(id, command, error))
}

/// A [`serde_json::Value`] as one line — a `Value` always serializes (no
/// raw newlines can appear: serde escapes them inside strings).
fn encode(v: &Value) -> String {
    serde_json::to_string(v).expect("a JSON value always serializes to a line")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_new_debug_asserts_object_params() {
        // Fix-round-1 #12: the "params always an object" invariant is
        // debug-asserted at construction (release builds still get the
        // server-side typed rejection from request_from_line).
        #[cfg(debug_assertions)]
        {
            let result = std::panic::catch_unwind(|| Request::new("ping", json!(5)));
            assert!(
                result.is_err(),
                "non-object params are a construction-time violation"
            );
        }
        let r = Request::new("ping", json!({"n": 1}));
        assert!(r.params.is_object());
    }

    #[test]
    fn request_round_trip() {
        let r = Request::new("ping", json!({"n": 1}));
        assert!(!r.id.is_empty());
        assert!(uuid::Uuid::parse_str(&r.id).is_ok());
        let line = r.to_line();
        assert!(!line.contains('\n'));
        assert_eq!(request_from_line(&line).unwrap(), r);
    }

    #[test]
    fn request_nested_and_unicode_params_round_trip() {
        let r = Request::new(
            "echo",
            json!({"text": "grüße\nzwei zeilen", "nested": {"a": [1, 2, {"b": null}]}}),
        );
        assert_eq!(request_from_line(&r.to_line()).unwrap(), r);
    }

    #[test]
    fn request_line_strips_trailing_cr() {
        let r = Request::new("ping", json!({}));
        assert_eq!(request_from_line(&format!("{}\r", r.to_line())).unwrap(), r);
    }

    #[test]
    fn request_absent_params_is_empty_object() {
        let r = request_from_line(r#"{"id":"x","type":"ping"}"#).unwrap();
        assert_eq!(r.command, "ping");
        assert_eq!(r.params, json!({}));
    }

    #[test]
    fn request_unknown_fields_ignored() {
        let r = request_from_line(r#"{"id":"x","type":"ping","junk":[1,2]}"#).unwrap();
        assert_eq!(r.id, "x");
    }

    #[test]
    fn request_malformed_lines_are_typed_errors() {
        for bad in [
            "",                                    // blank (the loop skips these before decoding)
            "   ",                                 // whitespace-only
            "not json",                            // no JSON
            "[1,2]",                               // no object
            r#"{"type":"ping"}"#,                  // no id
            r#"{"id":"","type":"p"}"#,             // empty id
            r#"{"id":7,"type":"p"}"#,              // non-string id
            r#"{"id":"x"}"#,                       // no type
            r#"{"id":"x","type":7}"#,              // non-string type
            r#"{"id":"x","type":"p","params":5}"#, // params not an object
        ] {
            assert!(
                request_from_line(bad).is_err(),
                "expected a typed error for {bad:?}"
            );
        }
    }

    #[test]
    fn response_ok_round_trip() {
        let r = Response::ok("id-1", "ping", Some(json!({"pong": true})));
        let line = r.to_line();
        assert!(!line.contains('\n'));
        assert_eq!(response_from_line(&line).unwrap(), r);
        // The bridge envelope shape, field for field.
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], json!("response"));
        assert_eq!(v["command"], json!("ping"));
        assert_eq!(v["success"], json!(true));
        assert_eq!(v["data"], json!({"pong": true}));
    }

    #[test]
    fn response_explicit_null_data_round_trips() {
        let r = Response::ok("id-1", "ping", Some(Value::Null));
        assert_eq!(response_from_line(&r.to_line()).unwrap(), r);
    }

    #[test]
    fn response_absent_data_is_none() {
        let r = Response::ok("id-1", "ping", None);
        assert_eq!(response_from_line(&r.to_line()).unwrap(), r);
        let v: Value = serde_json::from_str(&r.to_line()).unwrap();
        assert!(v.get("data").is_none());
    }

    #[test]
    fn response_err_round_trip() {
        let r = Response::err("id-2", "boom", "the handler said no");
        assert_eq!(response_from_line(&r.to_line()).unwrap(), r);
        let v: Value = serde_json::from_str(&r.to_line()).unwrap();
        assert_eq!(v["success"], json!(false));
        assert_eq!(v["error"], json!("the handler said no"));
        assert!(v.get("data").is_none());
    }

    #[test]
    fn response_malformed_lines_are_typed_errors() {
        for bad in [
            r#"{"id":"x","type":"something","success":true}"#, // wrong type
            r#"{"type":"response","success":true}"#,           // no id
            r#"{"id":"x","success":true}"#,                    // no command
            r#"{"id":"x","type":"response","command":"c"}"#,   // no success
            r#"{"id":"x","type":"response","command":"c","success":false}"#, // no error
        ] {
            assert!(
                response_from_line(bad).is_err(),
                "expected a typed error for {bad:?}"
            );
        }
    }
}
