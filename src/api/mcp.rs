//! Model Context Protocol over Streamable HTTP (2025-06-18).
//!
//! Every tool is a short request/response, so answers are plain
//! application/json rather than an SSE stream, which the spec permits.
//!   POST request            -> one JSON-RPC response
//!   POST notification/reply -> 202, empty body
//!   GET                     -> 405 (no server-initiated messages)
//!   DELETE                  -> ends the session

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use base64::Engine;
use bytes::Bytes;
use serde_json::{json, Map, Value};

use super::{netinfo, Source};
use crate::hid::{Hid, HidError};
use crate::util::{py_repr, token_hex};

pub const SERVER_NAME: &str = "guidenco";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const LATEST_PROTOCOL: &str = "2025-06-18";
pub const SUPPORTED_PROTOCOLS: [&str; 3] = [LATEST_PROTOCOL, "2025-03-26", "2024-11-05"];
const SESSION_TTL: Duration = Duration::from_secs(3600);

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

pub const MAX_BATCH_ACTIONS: usize = 100;
const MAX_WAIT_S: f64 = 10.0;
const MAX_BATCH_WAIT_S: f64 = 30.0;

const ACTION_TOOLS: [&str; 6] = [
    "move_mouse",
    "click",
    "drag",
    "scroll",
    "type_text",
    "press_key",
];

pub const INSTRUCTIONS: &str = include_str!("../../assets/mcp_instructions.txt");
const TOOLS_JSON: &str = include_str!("../../assets/mcp_tools.json");

#[derive(Debug)]
pub struct McpError {
    pub code: i64,
    pub message: String,
}

fn err(code: i64, message: impl Into<String>) -> McpError {
    McpError {
        code,
        message: message.into(),
    }
}

fn invalid(message: impl Into<String>) -> McpError {
    err(INVALID_PARAMS, message)
}

/// Errors raised while a tool runs. They come back to the model as a tool
/// result with isError, because a JSON-RPC error tears down the session.
enum ToolError {
    Mcp(McpError),
    Hid(HidError),
}

impl From<McpError> for ToolError {
    fn from(e: McpError) -> Self {
        ToolError::Mcp(e)
    }
}

impl From<HidError> for ToolError {
    fn from(e: HidError) -> Self {
        ToolError::Hid(e)
    }
}

type ToolResult = Result<Value, ToolError>;
type Args = Map<String, Value>;

fn text(message: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": message.into()}]})
}

fn tool_error(message: String) -> Value {
    json!({"content": [{"type": "text", "text": message}], "isError": true})
}

/// A present, non-null argument (Python's `args.get(k) is not None`).
fn arg<'a>(args: &'a Args, key: &str) -> Option<&'a Value> {
    args.get(key).filter(|v| !v.is_null())
}

fn is_int(v: &Value) -> bool {
    v.is_i64() || v.is_u64()
}

/// Python's `{:.0f}`: halves round to even.
fn f0(v: f64) -> String {
    format!("{:.0}", v.round_ties_even())
}

/// Python's `float(value)` for what JSON can carry.
fn as_float(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn str_or_repr(v: Option<&Value>, default: &str) -> String {
    match v {
        None => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

pub struct Tools {
    source: Source,
    hid: Arc<Hid>,
    settle_default_ms: u64,
    list: Value,
}

impl Tools {
    pub fn new(source: Source, hid: Arc<Hid>, settle_default_ms: u64) -> Tools {
        let list = serde_json::from_str(TOOLS_JSON).expect("bundled tool list is valid JSON");
        Tools {
            source,
            hid,
            settle_default_ms,
            list,
        }
    }

    pub fn list(&self) -> &Value {
        &self.list
    }

    /// Run a tool. Unknown tools are a JSON-RPC error; anything that goes
    /// wrong inside one is an isError result the model can read and act on.
    pub fn call(&self, name: &str, args: &Args) -> Result<Value, McpError> {
        let known =
            ["screenshot", "get_status", "batch"].contains(&name) || ACTION_TOOLS.contains(&name);
        if !known {
            return Err(err(METHOD_NOT_FOUND, format!("no such tool: {name}")));
        }
        let run = || -> ToolResult {
            if let Some(v) = arg(args, "return_frame") {
                if !v.is_boolean() {
                    return Err(invalid("return_frame must be true or false").into());
                }
            }
            let result = self.dispatch(name, args)?;
            if ACTION_TOOLS.contains(&name) || name == "batch" {
                return self.with_frame(result, args);
            }
            Ok(result)
        };
        Ok(match run() {
            Ok(v) => v,
            Err(ToolError::Mcp(e)) => tool_error(e.message),
            Err(ToolError::Hid(HidError::Unavailable(m))) => tool_error(format!(
                "Input is unavailable, so this machine cannot be controlled right now: {m}"
            )),
            Err(ToolError::Hid(HidError::Invalid(m))) => tool_error(m),
        })
    }

    fn dispatch(&self, name: &str, args: &Args) -> ToolResult {
        match name {
            "screenshot" => self.screenshot(),
            "get_status" => Ok(self.get_status()),
            "move_mouse" => self.move_mouse(args),
            "click" => self.click(args),
            "drag" => self.drag(args),
            "scroll" => self.scroll(args),
            "type_text" => self.type_text(args),
            "press_key" => self.press_key(args),
            "batch" => self.batch(args),
            _ => Err(err(METHOD_NOT_FOUND, format!("no such tool: {name}")).into()),
        }
    }

    fn screen(&self) -> Result<(u32, u32), McpError> {
        let fb = self.source.fb();
        if !fb.ready() {
            return Err(err(
                INTERNAL_ERROR,
                "no frame captured yet — is an HDMI source connected?",
            ));
        }
        Ok(fb.size())
    }

    fn coord(&self, args: &Args, xk: &str, yk: &str) -> Result<(f64, f64), McpError> {
        let (w, h) = self.screen()?;
        let (Some(xv), Some(yv)) = (args.get(xk), args.get(yk)) else {
            let missing = if args.contains_key(xk) { yk } else { xk };
            return Err(invalid(format!(
                "missing required argument {}",
                py_repr(missing)
            )));
        };
        let (Some(x), Some(y)) = (as_float(xv), as_float(yv)) else {
            return Err(invalid(format!("{xk} and {yk} must be numbers")));
        };
        if !(0.0 <= x && x < w as f64 && 0.0 <= y && y < h as f64) {
            return Err(invalid(format!(
                "({},{}) is outside the {w}x{h} screen",
                f0(x),
                f0(y)
            )));
        }
        Ok((x, y))
    }

    fn smooth(args: &Args) -> Result<Option<bool>, McpError> {
        match arg(args, "smooth") {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(invalid("smooth must be true or false")),
        }
    }

    fn frame(&self) -> Result<Bytes, McpError> {
        self.source.frame_blocking().ok_or_else(|| {
            err(
                INTERNAL_ERROR,
                "no frame captured — is an HDMI source connected?",
            )
        })
    }

    fn image(frame: &[u8]) -> Value {
        json!({"type": "image", "data": base64::engine::general_purpose::STANDARD.encode(frame),
               "mimeType": "image/jpeg"})
    }

    fn settle(&self, args: &Args) -> Result<Duration, McpError> {
        let ms = match arg(args, "settle_ms") {
            None => self.settle_default_ms,
            Some(v) if is_int(v) => match v.as_i64() {
                Some(n) if (0..=5000).contains(&n) => n as u64,
                _ => return Err(invalid("settle_ms must be between 0 and 5000")),
            },
            Some(_) => return Err(invalid("settle_ms must be a whole number")),
        };
        Ok(Duration::from_millis(ms))
    }

    /// Append a post-action screenshot when asked. Pauses first: an action
    /// returns before the target has redrawn, and an immediate capture shows
    /// the old screen, which reads as the action having done nothing.
    fn with_frame(&self, mut result: Value, args: &Args) -> ToolResult {
        if arg(args, "return_frame") != Some(&Value::Bool(true)) {
            return Ok(result);
        }
        let settle = self.settle(args)?;
        if !settle.is_zero() {
            sleep(settle);
        }
        let image = Self::image(&self.frame()?);
        result["content"]
            .as_array_mut()
            .expect("content is a list")
            .push(image);
        Ok(result)
    }

    fn screenshot(&self) -> ToolResult {
        let frame = self.frame()?;
        let (w, h) = self.source.fb().size();
        Ok(json!({"content": [
            Self::image(&frame),
            {"type": "text", "text": format!(
                "Screen is {w}x{h}. Coordinates for every action tool are pixels in this image, origin top-left.")},
        ]}))
    }

    fn get_status(&self) -> Value {
        let snap = self.source.fb().snapshot();
        let ready = snap.frame.is_some();
        let status = json!({
            "screen": {"ready": ready, "width": snap.width, "height": snap.height,
                       "frames_captured": snap.sequence, "capturing": self.source.capturing()},
            "input": self.hid.status(),
            "network": netinfo::describe(),
        });
        json!({"content": [{"type": "text", "text": serde_json::to_string_pretty(&status).unwrap()}],
               "structuredContent": status})
    }

    fn move_mouse(&self, args: &Args) -> ToolResult {
        let (x, y) = self.coord(args, "x", "y")?;
        self.hid.move_to(x, y, Self::smooth(args)?)?;
        Ok(text(format!("Pointer moved to ({}, {}).", f0(x), f0(y))))
    }

    fn click(&self, args: &Args) -> ToolResult {
        let (x, y) = self.coord(args, "x", "y")?;
        let button = str_or_repr(arg(args, "button"), "left");
        let count = match args.get("count") {
            None => 1,
            Some(v) if is_int(v) => v.as_i64().unwrap_or(i64::MAX),
            Some(_) => return Err(invalid("count must be an integer").into()),
        };
        self.hid.click(x, y, &button, count, Self::smooth(args)?)?;
        let label = match count {
            2 => "Double-clicked",
            3 => "Triple-clicked",
            _ => "Clicked",
        };
        Ok(text(format!(
            "{label} {button} at ({}, {}). Take a screenshot to confirm the result.",
            f0(x),
            f0(y)
        )))
    }

    fn drag(&self, args: &Args) -> ToolResult {
        let (fx, fy) = self.coord(args, "from_x", "from_y")?;
        let (tx, ty) = self.coord(args, "to_x", "to_y")?;
        let button = str_or_repr(arg(args, "button"), "left");
        self.hid
            .drag((fx, fy), (tx, ty), &button, Self::smooth(args)?)?;
        Ok(text(format!(
            "Dragged from ({}, {}) to ({}, {}).",
            f0(fx),
            f0(fy),
            f0(tx),
            f0(ty)
        )))
    }

    fn scroll(&self, args: &Args) -> ToolResult {
        let (x, y) = self.coord(args, "x", "y")?;
        let amount = args
            .get("amount")
            .filter(|v| is_int(v))
            .and_then(Value::as_i64)
            .filter(|a| *a != 0);
        let Some(amount) = amount else {
            return Err(invalid("amount must be a non-zero integer; positive scrolls up").into());
        };
        self.hid.scroll(x, y, amount, Self::smooth(args)?)?;
        let direction = if amount > 0 { "up" } else { "down" };
        Ok(text(format!(
            "Scrolled {direction} {} notches at ({}, {}).",
            amount.unsigned_abs(),
            f0(x),
            f0(y)
        )))
    }

    fn type_text(&self, args: &Args) -> ToolResult {
        let Some(Value::String(t)) = args.get("text") else {
            return Err(invalid("text must be a string").into());
        };
        let skipped = self.hid.type_text(t)?;
        let total = t.chars().count();
        if skipped.is_empty() {
            return Ok(text(format!(
                "Typed {total} characters into whatever has focus."
            )));
        }
        let mut unique = skipped.clone();
        unique.sort_unstable();
        unique.dedup();
        let unique: String = unique.into_iter().collect();
        Ok(text(format!(
            "Typed {} of {total} characters. These have no US-layout mapping and were skipped: {unique}",
            total - skipped.len()
        )))
    }

    fn press_key(&self, args: &Args) -> ToolResult {
        let combo = match args.get("key") {
            Some(Value::String(s)) if !s.trim().is_empty() => s,
            _ => return Err(invalid("key must be a non-empty string").into()),
        };
        self.hid.press_key(combo)?;
        Ok(text(format!("Pressed {combo}.")))
    }

    fn wait_seconds(step: &Args, index: usize) -> Result<f64, McpError> {
        let seconds = match step.get("seconds") {
            Some(v @ Value::Number(_)) => v.as_f64().unwrap_or(f64::NAN),
            _ => {
                return Err(invalid(format!(
                    "action {index}: wait needs a 'seconds' number"
                )))
            }
        };
        if !(0.0..=MAX_WAIT_S).contains(&seconds) {
            return Err(invalid(format!(
                "action {index}: wait must be between 0 and {} seconds",
                f0(MAX_WAIT_S)
            )));
        }
        Ok(seconds)
    }

    fn batch(&self, args: &Args) -> ToolResult {
        let actions = match args.get("actions") {
            Some(Value::Array(a)) if !a.is_empty() => a,
            _ => return Err(invalid("actions must be a non-empty list").into()),
        };
        if actions.len() > MAX_BATCH_ACTIONS {
            return Err(invalid(format!(
                "{} actions is more than the {MAX_BATCH_ACTIONS} allowed in one batch",
                actions.len()
            ))
            .into());
        }

        // Validate the whole list first: a typo in step 9 should not cost
        // steps 1-8 against a screen that has already changed.
        let mut steps = Vec::with_capacity(actions.len());
        let mut total_wait = 0.0;
        for (index, step) in actions.iter().enumerate() {
            let Value::Object(step) = step else {
                return Err(invalid(format!("action {index} is not an object")).into());
            };
            let name = step.get("action");
            match name.and_then(Value::as_str) {
                Some("wait") => {
                    total_wait += Self::wait_seconds(step, index)?;
                    if total_wait > MAX_BATCH_WAIT_S {
                        return Err(invalid(format!(
                            "waits in this batch total {total_wait:.1}s, over the {}s limit",
                            f0(MAX_BATCH_WAIT_S)
                        ))
                        .into());
                    }
                }
                Some(n) if ACTION_TOOLS.contains(&n) => {}
                _ => {
                    let shown = match name {
                        Some(Value::String(s)) => py_repr(s),
                        Some(v) => v.to_string(),
                        None => "None".into(),
                    };
                    return Err(invalid(format!(
                        "action {index}: {shown} cannot be batched. Choose one of: {}, wait",
                        ACTION_TOOLS.join(", ")
                    ))
                    .into());
                }
            }
            steps.push(step);
        }

        let mut done: Vec<&str> = Vec::with_capacity(steps.len());
        for (index, step) in steps.iter().enumerate() {
            let name = step["action"].as_str().unwrap();
            if name == "wait" {
                sleep(Duration::from_secs_f64(Self::wait_seconds(step, index)?));
                done.push("wait");
                continue;
            }
            let mut arguments = (*step).clone();
            for k in ["action", "return_frame", "settle_ms"] {
                arguments.remove(k);
            }
            if let Err(e) = self.dispatch(name, &arguments) {
                // Stop rather than press on: the rest was written assuming this
                // step landed.
                let message = match e {
                    ToolError::Mcp(e) => e.message,
                    ToolError::Hid(e) => e.to_string(),
                };
                return Ok(tool_error(format!(
                    "Ran {} of {} actions, then action {index} ({name}) failed: {message}",
                    done.len(),
                    steps.len()
                )));
            }
            done.push(name);
        }
        Ok(text(format!(
            "Ran {} actions: {}.",
            done.len(),
            done.join(", ")
        )))
    }
}

// ── Sessions ─────────────────────────────────────────────────────────────────

#[derive(Default)]
pub struct Sessions(Mutex<HashMap<String, Instant>>);

impl Sessions {
    fn expire(map: &mut HashMap<String, Instant>) {
        map.retain(|_, seen| seen.elapsed() < SESSION_TTL);
    }

    pub fn create(&self) -> String {
        let id = token_hex(16);
        let mut map = self.0.lock().unwrap();
        Self::expire(&mut map);
        map.insert(id.clone(), Instant::now());
        id
    }

    pub fn touch(&self, id: &str) -> bool {
        let mut map = self.0.lock().unwrap();
        Self::expire(&mut map);
        match map.get_mut(id) {
            Some(seen) => {
                *seen = Instant::now();
                true
            }
            None => false,
        }
    }

    pub fn drop_session(&self, id: &str) -> bool {
        self.0.lock().unwrap().remove(id).is_some()
    }
}

// ── Protocol ─────────────────────────────────────────────────────────────────

pub struct Reply {
    pub status: u16,
    pub session: Option<String>,
    pub body: Option<Vec<u8>>,
}

fn result_body(id: &Value, result: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "result": result})).unwrap()
}

fn error_body(id: &Value, code: i64, message: &str) -> Vec<u8> {
    serde_json::to_vec(
        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    )
    .unwrap()
}

pub struct McpEndpoint {
    pub tools: Tools,
    pub sessions: Sessions,
}

impl McpEndpoint {
    pub fn new(tools: Tools) -> McpEndpoint {
        McpEndpoint {
            tools,
            sessions: Sessions::default(),
        }
    }

    /// Handle one POST body. Blocking: tools sleep while the HID moves.
    pub fn handle_post(&self, body: &[u8], session: Option<&str>) -> Reply {
        let reply = |status, body| Reply {
            status,
            session: None,
            body: Some(body),
        };
        let message: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => return reply(400, error_body(&Value::Null, PARSE_ERROR, "invalid JSON")),
        };
        let message = match message {
            Value::Object(m) => m,
            Value::Array(_) => {
                return reply(
                    400,
                    error_body(
                        &Value::Null,
                        INVALID_REQUEST,
                        "batched requests are not supported",
                    ),
                )
            }
            _ => {
                return reply(
                    400,
                    error_body(&Value::Null, INVALID_REQUEST, "expected an object"),
                )
            }
        };
        let method = arg(&message, "method");
        let id = arg(&message, "id");
        let (Some(method), Some(id)) = (method, id) else {
            // A notification or a response: acknowledge and do nothing.
            return Reply {
                status: 202,
                session: None,
                body: None,
            };
        };

        if method.as_str() == Some("initialize") {
            return self.initialize(id, &message);
        }
        if let Some(sid) = session.filter(|s| !s.is_empty()) {
            if !self.sessions.touch(sid) {
                // A terminated session must 404 so the client re-initialises.
                return reply(
                    404,
                    error_body(
                        id,
                        INVALID_REQUEST,
                        "session expired; send initialize again",
                    ),
                );
            }
        }
        let empty = Map::new();
        let params = match message.get("params") {
            Some(Value::Object(p)) => p,
            _ => &empty,
        };
        match self.dispatch(method, params) {
            Ok(result) => reply(200, result_body(id, result)),
            Err(e) => reply(200, error_body(id, e.code, &e.message)),
        }
    }

    fn initialize(&self, id: &Value, message: &Args) -> Reply {
        let requested = message
            .get("params")
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str);
        let version = requested
            .filter(|v| SUPPORTED_PROTOCOLS.contains(v))
            .unwrap_or(LATEST_PROTOCOL);
        let session = self.sessions.create();
        let result = json!({
            "protocolVersion": version,
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            "instructions": INSTRUCTIONS,
        });
        Reply {
            status: 200,
            session: Some(session),
            body: Some(result_body(id, result)),
        }
    }

    fn dispatch(&self, method: &Value, params: &Args) -> Result<Value, McpError> {
        match method.as_str() {
            Some("ping") => Ok(json!({})),
            Some("tools/list") => Ok(json!({"tools": self.tools.list()})),
            Some("tools/call") => {
                let Some(Value::String(name)) = params.get("name") else {
                    return Err(invalid("tools/call requires a tool name"));
                };
                let empty = Map::new();
                let args = match params.get("arguments") {
                    Some(Value::Object(a)) => a,
                    None | Some(Value::Null) => &empty,
                    Some(_) => return Err(invalid("arguments must be an object")),
                };
                self.tools.call(name, args)
            }
            Some(other) => Err(err(
                METHOD_NOT_FOUND,
                format!("unsupported method: {other}"),
            )),
            None => Err(err(
                METHOD_NOT_FOUND,
                format!("unsupported method: {method}"),
            )),
        }
    }

    pub fn handle_delete(&self, session: Option<&str>) {
        if let Some(sid) = session.filter(|s| !s.is_empty()) {
            self.sessions.drop_session(sid);
        }
    }
}

/// Whether a client's MCP-Protocol-Version is one we speak. Absent is fine:
/// the spec says to assume 2025-03-26.
pub fn protocol_version_ok(header: Option<&str>) -> bool {
    header.map_or(true, |h| SUPPORTED_PROTOCOLS.contains(&h))
}

/// DNS-rebinding guard the transport spec requires: a page on any origin can
/// reach a LAN address. Non-browser clients send no Origin.
pub fn origin_allowed(origin: Option<&str>) -> bool {
    origin.map_or(true, |o| {
        o.starts_with("http://localhost") || o.starts_with("http://127.0.0.1")
    })
}
