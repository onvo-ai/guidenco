//! The HTTP surface. One port serves:
//!   /mcp      Model Context Protocol, how an agent drives the machine
//!   GET /...  a small read-only surface: screenshot, stream, health
//!
//! Screenshots are the capture device's own JPEG passed through untouched, so
//! an idle service does no work.

pub mod mcp;
pub mod netinfo;

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::Router;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::capture::{CaptureManager, Framebuffer};
use crate::hid::Hid;
use crate::util::ct_eq;
use mcp::{origin_allowed, protocol_version_ok, McpEndpoint, Tools};

pub const MAX_BODY_BYTES: usize = 64 * 1024;
const STREAM_BOUNDARY: &str = "guidencoframe";
/// Reachable without a token so a client can discover the service first.
const PUBLIC_PATHS: [&str; 2] = ["/", "/openapi.json"];
const MCP_PATH: &str = "/mcp";
const OPENAPI_JSON: &str = include_str!("../../assets/openapi.json");

/// Where frames come from: the on-demand capture manager, or (in tests) a bare
/// framebuffer someone else fills.
#[derive(Clone)]
pub enum Source {
    Manager(CaptureManager),
    /// A framebuffer filled elsewhere; the tests drive the API this way.
    #[cfg_attr(not(test), allow(dead_code))]
    Bare(Arc<Framebuffer>),
}

impl Source {
    pub fn fb(&self) -> &Framebuffer {
        match self {
            Source::Manager(m) => m.framebuffer(),
            Source::Bare(fb) => fb,
        }
    }

    /// A frame taken after this call, blocking.
    pub fn frame_blocking(&self) -> Option<Bytes> {
        match self {
            Source::Manager(m) => m.frame(None),
            Source::Bare(fb) => fb.latest(Duration::from_secs(5)).0,
        }
    }

    pub async fn frame(&self) -> Option<Bytes> {
        match self {
            Source::Manager(m) => m.frame_async(None).await,
            Source::Bare(fb) => fb.latest_async(Duration::from_secs(5)).await.0,
        }
    }

    pub fn capturing(&self) -> bool {
        matches!(self, Source::Manager(m) if m.capturing())
    }

    fn link_state(&self) -> Value {
        match self {
            Source::Manager(m) => m.link_state(),
            Source::Bare(_) => json!({}),
        }
    }
}

pub struct ApiConfig {
    pub token: Option<String>,
    pub source_name: String,
    pub stream_timeout: Duration,
    pub settle_ms: u64,
}

pub struct AppState {
    source: Source,
    hid: Arc<Hid>,
    token: Option<String>,
    source_name: String,
    stream_timeout: Duration,
    mcp: McpEndpoint,
    started: Instant,
    /// Set by the tunnel once Cloudflare hands out a hostname.
    pub tunnel_url: Arc<RwLock<Option<String>>>,
}

impl AppState {
    pub fn new(source: Source, hid: Arc<Hid>, cfg: ApiConfig) -> Arc<AppState> {
        let tools = Tools::new(source.clone(), hid.clone(), cfg.settle_ms);
        Arc::new(AppState {
            source,
            hid,
            token: cfg.token.filter(|t| !t.is_empty()),
            source_name: cfg.source_name,
            stream_timeout: cfg.stream_timeout,
            mcp: McpEndpoint::new(tools),
            started: Instant::now(),
            tunnel_url: Arc::default(),
        })
    }

    fn tunnel(&self) -> Value {
        json!(*self.tunnel_url.read().unwrap())
    }

    fn authorised(&self, path: &str, headers: &HeaderMap) -> bool {
        let Some(token) = &self.token else {
            return true;
        };
        if PUBLIC_PATHS.contains(&path) {
            return true;
        }
        let value = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let (scheme, rest) = value.split_once(' ').unwrap_or((value, ""));
        scheme.eq_ignore_ascii_case("bearer") && ct_eq(rest.trim().as_bytes(), token.as_bytes())
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().fallback(handle).with_state(state)
}

// ── Responses ────────────────────────────────────────────────────────────────

fn send(
    status: u16,
    body: impl Into<Body>,
    content_type: &str,
    extra: &[(&str, String)],
) -> Response {
    let mut b = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::SERVER, "guidenco");
    for (k, v) in extra {
        b = b.header(*k, v);
    }
    b.body(body.into()).unwrap()
}

fn empty(status: u16, extra: &[(&str, String)]) -> Response {
    let mut b = Response::builder()
        .status(status)
        .header(header::SERVER, "guidenco");
    for (k, v) in extra {
        b = b.header(*k, v);
    }
    b.body(Body::empty()).unwrap()
}

fn json_response(status: u16, payload: &Value) -> Response {
    let mut body = serde_json::to_vec_pretty(payload).unwrap();
    body.push(b'\n');
    send(status, body, "application/json", &[])
}

fn fail(status: u16, message: &str) -> Response {
    json_response(status, &json!({"error": message}))
}

/// One line saying what is actually wrong, when anything is.
pub fn describe_health(ready: bool, link: &Value) -> String {
    if ready {
        return "ok".into();
    }
    let detail = link
        .get("detail")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty());
    if link.get("negotiated") == Some(&Value::Bool(false)) {
        return format!(
            "waiting for the input link: {}",
            detail.unwrap_or("not negotiated")
        );
    }
    if link.get("signal") == Some(&Value::Bool(false)) {
        return format!(
            "no signal: {}",
            detail.unwrap_or("nothing arriving from the source")
        );
    }
    "waiting for capture".into()
}

pub fn openapi(token_required: bool) -> Value {
    let mut spec: Value = serde_json::from_str(OPENAPI_JSON).expect("bundled spec is valid JSON");
    spec["info"]["version"] = json!(env!("CARGO_PKG_VERSION"));
    if token_required {
        spec["components"] = json!({"securitySchemes": {"bearerAuth": {
            "type": "http", "scheme": "bearer",
            "description": "The device token: shown on the Bluetooth setup page, and saved as \
                            guidenco-token.txt on the SD card's boot partition.",
        }}});
        spec["security"] = json!([{"bearerAuth": []}]);
    }
    spec
}

// ── Routing ──────────────────────────────────────────────────────────────────

async fn handle(State(st): State<Arc<AppState>>, req: Request) -> Response {
    let raw = req.uri().path();
    let path = match raw.trim_end_matches('/') {
        "" => "/".to_string(),
        p => p.to_string(),
    };
    let method = req.method().clone();
    let headers = req.headers().clone();
    let session = headers
        .get("Mcp-Session-Id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    match method {
        Method::GET => get(&st, &path, &headers).await,
        Method::POST => {
            if path != MCP_PATH {
                return fail(
                    404,
                    &format!("no such endpoint: {path}. Actions live at {MCP_PATH}."),
                );
            }
            if !origin_allowed(headers.get(header::ORIGIN).and_then(|v| v.to_str().ok())) {
                return fail(403, "origin not allowed");
            }
            if !protocol_version_ok(
                headers
                    .get("MCP-Protocol-Version")
                    .and_then(|v| v.to_str().ok()),
            ) {
                return fail(400, "unsupported MCP-Protocol-Version");
            }
            if !st.authorised(&path, &headers) {
                return fail(401, "missing or invalid bearer token");
            }
            let declared = headers
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            if declared > MAX_BODY_BYTES {
                return fail(413, "request body too large");
            }
            let Ok(body) = to_bytes(req.into_body(), MAX_BODY_BYTES).await else {
                return fail(413, "request body too large");
            };
            let st2 = st.clone();
            let reply =
                tokio::task::spawn_blocking(move || st2.mcp.handle_post(&body, session.as_deref()))
                    .await;
            let Ok(reply) = reply else {
                tracing::error!("[mcp] request failed");
                return fail(500, "internal error");
            };
            let extra: Vec<(&str, String)> = reply
                .session
                .map(|s| ("Mcp-Session-Id", s))
                .into_iter()
                .collect();
            match reply.body {
                Some(body) => send(reply.status, body, "application/json", &extra),
                None => empty(reply.status, &extra),
            }
        }
        Method::DELETE => {
            if path != MCP_PATH {
                return fail(404, &format!("no such endpoint: {path}"));
            }
            if !st.authorised(&path, &headers) {
                return fail(401, "missing or invalid bearer token");
            }
            st.mcp.handle_delete(session.as_deref());
            empty(204, &[])
        }
        _ => fail(405, "method not allowed"),
    }
}

async fn get(st: &Arc<AppState>, path: &str, headers: &HeaderMap) -> Response {
    if !st.authorised(path, headers) {
        return fail(401, "missing or invalid bearer token");
    }
    match path {
        "/" => json_response(
            200,
            &json!({
                "service": "guidenco",
                "description": "See and control a machine through its HDMI output and a USB HID gadget.",
                "mcp": MCP_PATH,
                "openapi": "/openapi.json",
                "read_endpoints": ["/screenshot", "/stream", "/health"],
                "authentication": if st.token.is_some() { "bearer token required" } else { "open" },
                "tunnel": st.tunnel(),
            }),
        ),
        "/openapi.json" => {
            let body = serde_json::to_vec_pretty(&openapi(st.token.is_some())).unwrap();
            send(200, body, "application/json", &[])
        }
        "/health" => {
            let st2 = st.clone();
            match tokio::task::spawn_blocking(move || health(&st2)).await {
                Ok(v) => json_response(200, &v),
                Err(_) => fail(500, "internal error"),
            }
        }
        "/screenshot" => match st.source.frame().await {
            None => fail(503, "no frame captured — is an HDMI source connected?"),
            Some(frame) => {
                let (w, h) = st.source.fb().size();
                send(
                    200,
                    frame,
                    "image/jpeg",
                    &[
                        ("X-Screen-Width", w.to_string()),
                        ("X-Screen-Height", h.to_string()),
                    ],
                )
            }
        },
        "/stream" => stream(st),
        MCP_PATH => fail(405, "this MCP endpoint does not offer an SSE stream"),
        _ => fail(404, &format!("no such endpoint: {path}")),
    }
}

fn health(st: &AppState) -> Value {
    let snap = st.source.fb().snapshot();
    let ready = snap.frame.is_some();
    let link = st.source.link_state();
    let (x, y, w, h) = snap.active;
    let device = match &st.source {
        Source::Manager(m) => m.device(),
        Source::Bare(_) => String::new(),
    };
    json!({
        "status": describe_health(ready, &link),
        "capture": {
            "ready": ready, "width": snap.width, "height": snap.height,
            "active_area": {"x": x, "y": y, "width": w, "height": h},
            "frames": snap.sequence,
            "source": st.source_name,
            "device": device,
            // Whether the source has been told to send anything, and whether it
            // did: otherwise "no frames yet" and "cable unplugged" look alike.
            "link": link,
        },
        "input": st.hid.status(),
        "network": netinfo::describe(),
        "tunnel": st.tunnel(),
        "uptime_seconds": (st.started.elapsed().as_secs_f64() * 10.0).round_ties_even() / 10.0,
    })
}

/// MJPEG over multipart, which any browser renders natively.
fn stream(st: &Arc<AppState>) -> Response {
    // Holding keeps the pipeline open; the idle reaper would stop it otherwise.
    let hold = match &st.source {
        Source::Manager(m) => Some(m.hold()),
        Source::Bare(_) => None,
    };
    let state = (st.clone(), 0u64, hold);
    let frames = futures_util::stream::unfold(state, |(st, seq, hold)| async move {
        let (frame, seq) = st
            .source
            .fb()
            .next_after_async(seq, st.stream_timeout)
            .await;
        // None: capture stalled, so end and let the client retry.
        let frame = frame?;
        let head = format!(
            "--{STREAM_BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
            frame.len()
        );
        // Three chunks so the frame itself is never copied.
        let parts = [Bytes::from(head), frame, Bytes::from_static(b"\r\n")]
            .map(Ok::<Bytes, std::io::Error>);
        Some((futures_util::stream::iter(parts), (st, seq, hold)))
    })
    .flatten();
    let mut response = Response::new(Body::from_stream(frames));
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("multipart/x-mixed-replace; boundary=guidencoframe"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::SERVER, HeaderValue::from_static("guidenco"));
    *response.status_mut() = StatusCode::OK;
    response
}

#[cfg(test)]
mod tests;
