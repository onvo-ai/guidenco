//! HTTP and MCP tests, run in-process against the real router with a bare
//! framebuffer and a recording HID gadget.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use super::mcp::*;
use super::*;
use crate::hid::tests::{motion, recording_hid, RecordingGadget};
use crate::hid::to_abs;

struct Server {
    app: Router,
    fb: Arc<Framebuffer>,
    gadget: RecordingGadget,
    jpeg: Bytes,
    token: Option<String>,
    session: Option<String>,
}

fn jpeg(fill: &[u8], n: usize) -> Bytes {
    let mut v = vec![0xff, 0xd8];
    for _ in 0..n {
        v.extend_from_slice(fill);
    }
    v.extend_from_slice(&[0xff, 0xd9]);
    Bytes::from(v)
}

fn server_with(token: &str, hid: Option<Hid>) -> Server {
    let (rec_hid, gadget) = recording_hid(1920, 1080);
    let hid = Arc::new(hid.unwrap_or(rec_hid));
    let fb = Arc::new(Framebuffer::new(1920, 1080));
    let frame = jpeg(b"realframe", 60);
    fb.update(frame.clone());
    let cfg = ApiConfig {
        token: Some(token.to_string()),
        source_name: "test".into(),
        stream_timeout: Duration::from_secs(10),
        settle_ms: 400,
    };
    let state = AppState::new(Source::Bare(fb.clone()), hid, cfg);
    let token = Some(token.to_string()).filter(|t| !t.is_empty());
    Server {
        app: router(state),
        fb,
        gadget,
        jpeg: frame,
        token,
        session: None,
    }
}

fn server(token: &str) -> Server {
    server_with(token, None)
}

struct Resp {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Bytes,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

impl Server {
    async fn raw(&self, req: Request<Body>) -> Resp {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        Resp {
            status,
            headers,
            body,
        }
    }

    async fn get(&self, path: &str, token: Option<&str>) -> Resp {
        let mut b = Request::get(path);
        if let Some(t) = token {
            b = b.header("Authorization", format!("Bearer {t}"));
        }
        self.raw(b.body(Body::empty()).unwrap()).await
    }

    async fn post_with(
        &self,
        payload: Option<&Value>,
        method: &str,
        headers: &[(&str, &str)],
    ) -> Resp {
        let mut b = Request::builder()
            .method(method)
            .uri("/mcp")
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        if let Some(s) = &self.session {
            b = b.header("Mcp-Session-Id", s);
        }
        if let Some(t) = &self.token {
            b = b.header("Authorization", format!("Bearer {t}"));
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let body = payload
            .map(|p| Body::from(serde_json::to_vec(p).unwrap()))
            .unwrap_or_else(Body::empty);
        self.raw(b.body(body).unwrap()).await
    }

    async fn post(&self, payload: Value) -> Resp {
        self.post_with(Some(&payload), "POST", &[]).await
    }

    async fn initialize(&mut self) -> Resp {
        let r = self
            .post(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                         "params": {"protocolVersion": LATEST_PROTOCOL, "capabilities": {},
                                    "clientInfo": {"name": "test", "version": "1"}}}))
            .await;
        self.session = r
            .headers
            .get("Mcp-Session-Id")
            .map(|v| v.to_str().unwrap().to_string());
        r
    }

    async fn call(&self, name: &str, args: Value) -> Value {
        self.post(json!({"jsonrpc": "2.0", "id": 99, "method": "tools/call",
                         "params": {"name": name, "arguments": args}}))
            .await
            .json()
    }

    fn abs(&self, x: f64, y: f64) -> (i32, i32) {
        (to_abs(x, 0, 1920), to_abs(y, 0, 1080))
    }
}

async fn ready() -> Server {
    let mut s = server("");
    s.initialize().await;
    s
}

fn first_text(body: &Value) -> String {
    body["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

fn is_error(body: &Value) -> bool {
    body["result"]["isError"] == json!(true)
}

fn kinds(body: &Value) -> Vec<String> {
    body["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["type"].as_str().unwrap().to_string())
        .collect()
}

// ── Guards ───────────────────────────────────────────────────────────────────

#[test]
fn origin_and_version_guards() {
    assert!(origin_allowed(None));
    assert!(!origin_allowed(Some("https://evil.example")));
    assert!(!origin_allowed(Some("http://192.168.0.99")));
    assert!(origin_allowed(Some("http://localhost:3000")));
    assert!(origin_allowed(Some("http://127.0.0.1:8080")));
    assert!(protocol_version_ok(None));
    for v in SUPPORTED_PROTOCOLS {
        assert!(protocol_version_ok(Some(v)));
    }
    assert!(!protocol_version_ok(Some("1999-01-01")));
}

// ── Discovery and read surface ───────────────────────────────────────────────

#[tokio::test]
async fn the_index_points_at_the_spec_and_mcp() {
    let s = server("");
    let body = s.get("/", None).await.json();
    assert_eq!(body["openapi"], "/openapi.json");
    assert_eq!(body["mcp"], "/mcp");
}

#[tokio::test]
async fn the_spec_is_openapi_31_covering_the_read_surface() {
    let s = server("");
    let r = s.get("/openapi.json", None).await;
    assert_eq!(r.status, 200);
    let spec = r.json();
    assert_eq!(spec["openapi"], "3.1.0");
    assert!(spec["info"]["title"].is_string() && spec["info"]["version"].is_string());
    let paths: Vec<&String> = spec["paths"].as_object().unwrap().keys().collect();
    assert_eq!(paths, ["/health", "/screenshot", "/stream"]);
    assert!(spec["info"]["description"]
        .as_str()
        .unwrap()
        .contains("/mcp"));
    let mut seen = std::collections::HashSet::new();
    for (path, methods) in spec["paths"].as_object().unwrap() {
        for (method, op) in methods.as_object().unwrap() {
            assert!(
                op["operationId"].is_string() && op["summary"].is_string(),
                "{method} {path}"
            );
            assert!(
                seen.insert(op["operationId"].as_str().unwrap().to_string()),
                "duplicate operationId"
            );
        }
    }
}

#[test]
fn health_status_names_the_fault() {
    assert_eq!(
        describe_health(true, &json!({"negotiated": true, "signal": true})),
        "ok"
    );
    let s = describe_health(
        false,
        &json!({"negotiated": false, "signal": false,
        "detail": "no EDID advertised yet, so the source has not been told to send anything"}),
    );
    assert!(s.contains("input link") && s.contains("EDID"));
    let s = describe_health(
        false,
        &json!({"negotiated": true, "signal": false,
        "detail": "EDID is advertised but no signal is arriving"}),
    );
    assert!(s.contains("no signal"));
    assert_eq!(
        describe_health(false, &json!({"negotiated": true, "signal": true})),
        "waiting for capture"
    );
    assert_eq!(describe_health(false, &json!({})), "waiting for capture");
}

#[tokio::test]
async fn health_reports_screen_link_input_and_network() {
    let s = server("");
    let r = s.get("/health", None).await;
    assert_eq!(r.status, 200);
    let body = r.json();
    assert!(body["capture"].get("link").is_some());
    assert_eq!(body["capture"]["width"], 1920);
    assert_eq!(body["capture"]["height"], 1080);
    assert_eq!(body["capture"]["ready"], true);
    assert_eq!(body["input"]["available"], true);
    let net = &body["network"];
    assert!(
        net.get("hostname").is_some()
            && net.get("ssid").is_some()
            && net.get("signal_dbm").is_some()
    );
    assert!(
        ["wifi", "ethernet", "disconnected", "unknown"].contains(&net["type"].as_str().unwrap())
    );
}

#[tokio::test]
async fn health_reads_the_host_link_live() {
    let s = server("");
    *s.gadget.state.lock().unwrap() = Some("not attached".into());
    let body = s.get("/health", None).await.json();
    assert_eq!(body["input"]["available"], false);
    assert!(body["input"]["detail"]
        .as_str()
        .unwrap()
        .contains("not attached"));
    *s.gadget.state.lock().unwrap() = Some("suspended".into());
    let body = s.get("/health", None).await.json();
    assert_eq!(body["input"]["available"], true);
    assert!(body["input"]["detail"].as_str().unwrap().contains("asleep"));
}

#[tokio::test]
async fn the_screenshot_is_the_frame_byte_for_byte() {
    let s = server("");
    let r = s.get("/screenshot", None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["content-type"], "image/jpeg");
    assert_eq!(r.headers["x-screen-width"], "1920");
    assert_eq!(r.headers["x-screen-height"], "1080");
    assert_eq!(r.body, s.jpeg);
    let newer = jpeg(b"second", 50);
    s.fb.update(newer.clone());
    assert_eq!(s.get("/screenshot", None).await.body, newer);
}

#[tokio::test]
async fn auth_guards_everything_but_discovery() {
    let s = server("s3cret");
    assert_eq!(s.get("/", None).await.status, 200);
    let spec = s.get("/openapi.json", None).await.json();
    assert!(spec["components"]["securitySchemes"]
        .get("bearerAuth")
        .is_some());
    assert_eq!(s.get("/health", None).await.status, 401);
    assert_eq!(s.get("/health", Some("s3cret")).await.status, 200);
    assert_eq!(s.get("/health", Some("guess")).await.status, 401);
}

#[tokio::test]
async fn the_stream_delivers_successive_frames() {
    let s = server("");
    let fb = s.fb.clone();
    tokio::spawn(async move {
        for n in 0..3 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            fb.update(jpeg(format!("frame{n}").as_bytes(), 30));
        }
    });
    let res = s
        .app
        .clone()
        .oneshot(Request::get("/stream").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(res.headers()["content-type"]
        .to_str()
        .unwrap()
        .contains("multipart/x-mixed-replace"));
    let mut body = res.into_body();
    let mut data = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while count(&data, b"--guidencoframe") < 2 && Instant::now() < deadline {
        match body.frame().await {
            Some(Ok(f)) => data.extend_from_slice(f.data_ref().unwrap()),
            _ => break,
        }
    }
    assert!(count(&data, b"--guidencoframe") >= 2);
    assert!(count(&data, b"Content-Type: image/jpeg") >= 1);
    assert!(count(&data, b"\xff\xd8") >= 1);
}

fn count(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

#[tokio::test]
async fn the_old_rest_action_paths_are_gone() {
    let s = server("");
    for path in ["/click", "/type", "/move"] {
        let r = s
            .raw(Request::post(path).body(Body::from("{}")).unwrap())
            .await;
        assert_eq!(r.status, 404, "{path}");
    }
    assert_eq!(
        s.get("/screenshot/", None).await.status,
        200,
        "a trailing slash is the same path"
    );
}

// ── MCP lifecycle ────────────────────────────────────────────────────────────

#[tokio::test]
async fn initialize_returns_a_session_capabilities_and_instructions() {
    let mut s = server("");
    let r = s.initialize().await;
    assert_eq!(r.status, 200);
    assert!(s.session.is_some());
    let result = &r.json()["result"];
    assert_eq!(result["protocolVersion"], LATEST_PROTOCOL);
    assert!(result["capabilities"].get("tools").is_some());
    assert_eq!(result["serverInfo"]["name"], "guidenco");
    assert!(result["instructions"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("screenshot"));
}

#[tokio::test]
async fn protocol_versions_are_negotiated() {
    let s = server("");
    let r = s
        .post(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                          "params": {"protocolVersion": "2024-11-05", "capabilities": {}}}))
        .await;
    assert_eq!(r.json()["result"]["protocolVersion"], "2024-11-05");
    let r = s
        .post(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                          "params": {"protocolVersion": "1999-01-01", "capabilities": {}}}))
        .await;
    assert_eq!(r.json()["result"]["protocolVersion"], LATEST_PROTOCOL);
}

#[tokio::test]
async fn notifications_get_202_and_ping_is_answered() {
    let s = ready().await;
    let r = s
        .post(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;
    assert_eq!(r.status, 202);
    assert!(r.body.is_empty());
    let body = s
        .post(json!({"jsonrpc": "2.0", "id": 7, "method": "ping"}))
        .await
        .json();
    assert_eq!(body["id"], 7);
    assert_eq!(body["result"], json!({}));
}

#[tokio::test]
async fn an_expired_session_gets_404() {
    let mut s = ready().await;
    s.session = Some("deadbeefdeadbeefdeadbeefdeadbeef".into());
    let r = s
        .post(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn delete_ends_the_session() {
    let s = ready().await;
    assert_eq!(s.post_with(None, "DELETE", &[]).await.status, 204);
    let r = s
        .post(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
        .await;
    assert_eq!(r.status, 404, "the deleted session must not be usable");
}

#[tokio::test]
async fn transport_errors() {
    let s = server("");
    assert_eq!(s.get("/mcp", None).await.status, 405);
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let r = s
        .post_with(
            Some(&ping),
            "POST",
            &[("MCP-Protocol-Version", "1999-01-01")],
        )
        .await;
    assert_eq!(r.status, 400);
    let r = s
        .post_with(Some(&ping), "POST", &[("Origin", "https://evil.example")])
        .await;
    assert_eq!(r.status, 403);
    let r = s
        .raw(Request::post("/mcp").body(Body::from("{not json")).unwrap())
        .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["error"]["code"], PARSE_ERROR);
    let big = vec![b' '; MAX_BODY_BYTES + 1];
    let r = s
        .raw(Request::post("/mcp").body(Body::from(big)).unwrap())
        .await;
    assert_eq!(r.status, 413);
}

#[tokio::test]
async fn an_unknown_method_is_reported_as_such() {
    let s = ready().await;
    let body = s
        .post(json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}))
        .await
        .json();
    assert_eq!(body["error"]["code"], METHOD_NOT_FOUND);
}

#[tokio::test]
async fn mcp_auth() {
    let mut s = server("mcp-secret");
    assert_eq!(s.initialize().await.status, 200);
    s.token = None;
    s.session = None;
    let r = s
        .post(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .await;
    assert_eq!(r.status, 401);
}

// ── Tool list ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_tool_list_is_complete_and_well_formed() {
    let s = ready().await;
    let body = s
        .post(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .await
        .json();
    let tools = body["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "batch",
            "click",
            "drag",
            "get_status",
            "move_mouse",
            "press_key",
            "screenshot",
            "scroll",
            "type_text"
        ]
    );
    for t in tools {
        assert!(!t["description"].as_str().unwrap().is_empty());
        assert_eq!(t["inputSchema"]["type"], "object");
    }
    let schema = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap()["inputSchema"].clone();
    let req = |n: &str| {
        let mut v: Vec<String> = schema(n)["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().into())
            .collect();
        v.sort();
        v
    };
    assert_eq!(req("click"), ["x", "y"]);
    assert_eq!(req("scroll"), ["amount", "x", "y"]);
    assert_eq!(req("drag"), ["from_x", "from_y", "to_x", "to_y"]);
    assert_eq!(req("type_text"), ["text"]);
}

// ── Tool calls ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn screenshot_returns_the_frame_and_the_coordinate_space() {
    let s = ready().await;
    let body = s.call("screenshot", json!({})).await;
    let content = body["result"]["content"].as_array().unwrap();
    let image = content.iter().find(|b| b["type"] == "image").unwrap();
    assert_eq!(image["mimeType"], "image/jpeg");
    let data = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(data, s.jpeg);
    let text: String = content.iter().filter_map(|b| b["text"].as_str()).collect();
    assert!(text.contains("1920x1080"));
    // It already returns an image; return_frame must not add a second.
    assert_eq!(
        kinds(&s.call("screenshot", json!({"return_frame": true})).await),
        ["image", "text"]
    );
}

#[tokio::test]
async fn actions_reach_the_gadget() {
    let s = ready().await;
    s.call("click", json!({"x": 100, "y": 200, "smooth": false}))
        .await;
    assert!(s.gadget.buttons().contains(&1));
    assert_eq!(*s.gadget.positions().last().unwrap(), s.abs(100.0, 200.0));

    let body = s.call("type_text", json!({"text": "hi \u{1f600}"})).await;
    assert!(first_text(&body).to_lowercase().contains("skipped"));

    s.gadget.clear();
    s.call("press_key", json!({"key": "cmd+shift+4"})).await;
    assert_eq!(
        s.gadget.keyboard()[0][0],
        crate::hid::keys::MOD_LGUI | crate::hid::keys::MOD_LSHIFT
    );

    s.gadget.clear();
    s.call(
        "scroll",
        json!({"x": 10, "y": 10, "amount": -2, "smooth": false}),
    )
    .await;
    assert_eq!(
        s.gadget
            .wheels()
            .into_iter()
            .filter(|w| *w != 0)
            .collect::<Vec<_>>(),
        [-1, -1]
    );

    s.gadget.clear();
    s.call(
        "drag",
        json!({"from_x": 100, "from_y": 100, "to_x": 900, "to_y": 700}),
    )
    .await;
    assert!(s.gadget.buttons().iter().filter(|b| **b == 1).count() > 5);
}

#[tokio::test]
async fn get_status_returns_structured_content() {
    let s = ready().await;
    let body = s.call("get_status", json!({})).await;
    let st = &body["result"]["structuredContent"];
    assert_eq!(st["screen"]["width"], 1920);
    assert!(st.get("network").is_some());
}

#[tokio::test]
async fn mistakes_are_tool_errors_not_protocol_errors() {
    let s = ready().await;
    let body = s.call("click", json!({"x": 5000, "y": 10})).await;
    assert!(body.get("error").is_none());
    assert!(is_error(&body));
    assert!(first_text(&body).contains("outside"));

    let body = s.call("click", json!({"x": 10})).await;
    assert!(is_error(&body));
    assert!(first_text(&body).contains('y'));

    let body = s
        .post(json!({"jsonrpc": "2.0", "id": 50, "method": "ping"}))
        .await
        .json();
    assert_eq!(
        body["result"],
        json!({}),
        "the session survives a tool error"
    );

    let body = s.call("launch_missiles", json!({})).await;
    assert_eq!(body["error"]["code"], METHOD_NOT_FOUND);

    let body = s.call("press_key", json!({"key": "ctrl+wibble"})).await;
    assert!(is_error(&body));
    assert!(first_text(&body).contains("wibble"));
}

#[tokio::test]
async fn input_unavailable_is_a_tool_error() {
    let mut s = server_with(
        "",
        Some(Hid::unavailable(motion(true), "gadget device is not open")),
    );
    s.initialize().await;
    let body = s.call("click", json!({"x": 5, "y": 5})).await;
    assert!(is_error(&body));
    assert!(first_text(&body).to_lowercase().contains("unavailable"));
}

// ── Batch ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn batch_runs_in_order_and_stops_at_the_first_failure() {
    let s = ready().await;
    let body = s
        .call(
            "batch",
            json!({"actions": [
                {"action": "move_mouse", "x": 10, "y": 20, "smooth": false},
                {"action": "move_mouse", "x": 30, "y": 40, "smooth": false},
            ]}),
        )
        .await;
    assert!(body["result"].get("isError").is_none());
    assert_eq!(s.gadget.positions()[0], s.abs(10.0, 20.0));
    assert_eq!(*s.gadget.positions().last().unwrap(), s.abs(30.0, 40.0));

    let body = s
        .call(
            "batch",
            json!({"actions": [
        {"action": "type_text", "text": "hi"}, {"action": "press_key", "key": "Return"}]}),
        )
        .await;
    assert!(body["result"].get("isError").is_none());
    assert!(!s.gadget.keyboard().is_empty());

    s.gadget.clear();
    let body = s
        .call(
            "batch",
            json!({"actions": [
                {"action": "move_mouse", "x": 10, "y": 20, "smooth": false},
                {"action": "move_mouse", "x": 99999, "y": 20, "smooth": false},
                {"action": "move_mouse", "x": 50, "y": 60, "smooth": false},
            ]}),
        )
        .await;
    assert!(is_error(&body));
    assert!(first_text(&body).contains("Ran 1 of 3 actions"));
    assert!(!s.gadget.positions().contains(&s.abs(50.0, 60.0)));
}

#[tokio::test]
async fn bad_batches_are_refused() {
    let s = ready().await;
    let body = s
        .call("batch", json!({"actions": [{"action": "screenshot"}]}))
        .await;
    assert!(is_error(&body));
    assert!(first_text(&body).contains("cannot be batched"));
    assert!(is_error(&s.call("batch", json!({"actions": []})).await));
    let many: Vec<Value> = (0..=MAX_BATCH_ACTIONS)
        .map(|_| json!({"action": "move_mouse", "x": 1, "y": 1}))
        .collect();
    let body = s.call("batch", json!({"actions": many})).await;
    assert!(is_error(&body));
    assert!(first_text(&body).contains("more than"));
}

#[tokio::test]
async fn batch_waits() {
    let s = ready().await;
    let start = Instant::now();
    let body = s
        .call(
            "batch",
            json!({"actions": [
                {"action": "move_mouse", "x": 10, "y": 10, "smooth": false},
                {"action": "wait", "seconds": 0.5},
                {"action": "move_mouse", "x": 20, "y": 20, "smooth": false},
            ]}),
        )
        .await;
    assert!(body["result"].get("isError").is_none());
    assert!(start.elapsed() >= Duration::from_millis(500));
    assert!(first_text(&body).contains("wait"));

    let body = s
        .call("batch", json!({"actions": [{"action": "wait"}]}))
        .await;
    assert!(is_error(&body) && first_text(&body).contains("seconds"));
    assert!(is_error(
        &s.call(
            "batch",
            json!({"actions": [{"action": "wait", "seconds": 999}]})
        )
        .await
    ));
    let waits: Vec<Value> = (0..5)
        .map(|_| json!({"action": "wait", "seconds": 10}))
        .collect();
    let body = s.call("batch", json!({"actions": waits})).await;
    assert!(is_error(&body) && first_text(&body).contains("over the"));

    s.gadget.clear();
    let body = s
        .call(
            "batch",
            json!({"actions": [
                {"action": "move_mouse", "x": 10, "y": 10, "smooth": false},
                {"action": "wait", "seconds": "ages"},
            ]}),
        )
        .await;
    assert!(is_error(&body));
    assert!(
        s.gadget.positions().is_empty(),
        "validation happens before anything runs"
    );
}

// ── return_frame ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn actions_can_return_the_resulting_frame() {
    let s = ready().await;
    assert_eq!(
        kinds(
            &s.call("move_mouse", json!({"x": 5, "y": 5, "smooth": false}))
                .await
        ),
        ["text"]
    );
    let body = s
        .call(
            "move_mouse",
            json!({"x": 5, "y": 5, "smooth": false, "return_frame": true, "settle_ms": 0}),
        )
        .await;
    assert_eq!(kinds(&body), ["text", "image"]);
    let image = &body["result"]["content"][1];
    assert_eq!(image["mimeType"], "image/jpeg");
    let data = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(data, s.jpeg);
    let body = s
        .call(
            "batch",
            json!({"actions": [
        {"action": "move_mouse", "x": 5, "y": 5, "smooth": false},
        {"action": "move_mouse", "x": 6, "y": 6, "smooth": false}],
        "return_frame": true, "settle_ms": 0}),
        )
        .await;
    assert_eq!(
        kinds(&body),
        ["text", "image"],
        "return_frame is not passed down into steps"
    );
}

#[tokio::test]
async fn return_frame_validation_and_settle() {
    let s = ready().await;
    let body = s
        .call("move_mouse", json!({"x": 5, "y": 5, "return_frame": "yes"}))
        .await;
    assert!(is_error(&body) && first_text(&body).contains("true or false"));

    let start = Instant::now();
    s.call(
        "move_mouse",
        json!({"x": 5, "y": 5, "smooth": false, "return_frame": true, "settle_ms": 600}),
    )
    .await;
    assert!(start.elapsed() >= Duration::from_millis(600));

    let start = Instant::now();
    s.call("move_mouse", json!({"x": 5, "y": 5, "smooth": false}))
        .await;
    assert!(start.elapsed() < Duration::from_millis(400));

    let start = Instant::now();
    s.call(
        "move_mouse",
        json!({"x": 5, "y": 5, "smooth": false, "return_frame": true, "settle_ms": 0}),
    )
    .await;
    assert!(start.elapsed() < Duration::from_millis(400));

    let body = s
        .call(
            "move_mouse",
            json!({"x": 5, "y": 5, "return_frame": true, "settle_ms": 60000}),
        )
        .await;
    assert!(is_error(&body) && first_text(&body).contains("between 0 and 5000"));
    assert!(is_error(
        &s.call(
            "move_mouse",
            json!({"x": 5, "y": 5, "return_frame": true, "settle_ms": "soon"})
        )
        .await
    ));
}
