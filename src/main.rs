//! guidenco: captures a machine's HDMI output and presents itself to that
//! machine as a USB keyboard and mouse, over a small HTTP API. Nothing is
//! installed on the target.
//!
//!   POST /mcp          Model Context Protocol, how an agent drives it
//!   GET  /screenshot   what the target is showing
//!   GET  /stream       the same, live, in a browser
//!   GET  /health       capture, input and network state

mod api;
mod ble;
mod capture;
mod config;
mod firstboot;
mod hid;
mod tunnel;
mod util;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use api::{ApiConfig, AppState, Source};
use capture::CaptureManager;
use config::{Config, Toggle, CONFIG_FILE};
use hid::Hid;

fn main() {
    // glibc gives every thread its own malloc arena; on a 512 MB Pi that is
    // memory spent on nothing. Two arenas are plenty for this workload.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("GUIDENCO_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .without_time() // journald stamps every line already
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(16)
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(run());
}

/// Keep the HID module told what pixel space coordinates are in. Resolution
/// and letterboxing can both change while running, and clicks must never be
/// mapped to a geometry the target has left.
fn track_screen(manager: CaptureManager, hid: Arc<Hid>) {
    let mut last = None;
    let mut sequence = 0;
    loop {
        // Block until a NEW frame: latest() would return at once and spin.
        let (_, seq) = manager
            .framebuffer()
            .next_after(sequence, Duration::from_secs(30));
        sequence = seq;
        let snap = manager.framebuffer().snapshot();
        let current = (snap.width, snap.height, snap.active);
        if Some(current) != last && snap.width > 0 && snap.height > 0 {
            let (x, y, w, h) = snap.active;
            hid.set_screen(
                snap.width as i32,
                snap.height as i32,
                Some((x as i32, y as i32, w as i32, h as i32)),
            );
            if let Some((lw, lh, la)) = last {
                if (lw, lh) != (snap.width, snap.height) {
                    tracing::info!(
                        "[main] screen size changed {lw}x{lh} -> {}x{}",
                        snap.width,
                        snap.height
                    );
                }
                if la != snap.active {
                    tracing::info!(
                        "[main] active screen area changed {la:?} -> {:?}",
                        snap.active
                    );
                }
            }
            last = Some(current);
        }
    }
}

/// What the Bluetooth setup page shows.
fn setup_state(
    manager: &CaptureManager,
    hid: &Hid,
    tunnel: &std::sync::RwLock<Option<String>>,
) -> Map<String, Value> {
    let net = api::netinfo::describe();
    let snap = manager.framebuffer().snapshot();
    let screen = if snap.frame.is_some() {
        json!([snap.width, snap.height])
    } else {
        Value::Null
    };
    let v = json!({
        "host": net["hostname"], "net": net["type"], "ssid": net["ssid"], "ip": net["address"],
        "signal": net["signal_dbm"], "url": *tunnel.read().unwrap(), "screen": screen, "input": hid.available(),
    });
    v.as_object().unwrap().clone()
}

async fn run() {
    let config_path = Path::new(CONFIG_FILE);
    // Only on the Pi image, where the service runs as root with the config dir.
    if config_path.parent().is_some_and(Path::exists) {
        match firstboot::ensure_token(config_path, config::boot_dir()) {
            Ok(Some(_)) => tracing::info!(
                "[firstboot] generated this device's API token; it is in {} on the boot partition",
                firstboot::TOKEN_FILE
            ),
            Ok(None) => {}
            Err(e) => tracing::error!("[firstboot] could not write the API token: {e}"),
        }
    }
    let cfg = Config::load();

    if cfg.ble_enabled || cfg.tunnel_enabled {
        firstboot::unblock_radios();
    }

    if cfg.hid_enabled != Toggle::Off && !Path::new("/dev/hidg0").exists() {
        match hid::gadget::setup() {
            Ok(udc) => tracing::info!("[hid] USB gadget bound to {udc}"),
            Err(e) => tracing::warn!("[hid] could not set up the USB gadget: {e}"),
        }
    }

    let manager = CaptureManager::from_config(&cfg);
    manager.start();
    let hid = Arc::new(Hid::init(&cfg));
    {
        let (m, h) = (manager.clone(), hid.clone());
        std::thread::Builder::new()
            .name("screen-size".into())
            .spawn(move || track_screen(m, h))
            .unwrap();
    }
    // Answer the source now rather than at the first screenshot: a CSI adapter
    // with no EDID is invisible to the machine plugged into it.
    {
        let m = manager.clone();
        std::thread::Builder::new()
            .name("link-setup".into())
            .spawn(move || m.ensure_link())
            .unwrap();
    }

    let token = Some(cfg.api_token.clone()).filter(|t| !t.is_empty());
    let state = AppState::new(
        Source::Manager(manager.clone()),
        hid.clone(),
        ApiConfig {
            token: token.clone(),
            source_name: manager.backend_name().to_string(),
            stream_timeout: Duration::from_secs(cfg.stream_timeout_s),
            settle_ms: cfg.action_settle_ms,
        },
    );
    let tunnel_url = state.tunnel_url.clone();

    let addr: SocketAddr = format!("{}:{}", cfg.api_host, cfg.api_port)
        .parse()
        .unwrap_or_else(|_| {
            tracing::warn!(
                "[api] bad API_HOST/API_PORT; using 0.0.0.0:{}",
                cfg.api_port
            );
            SocketAddr::from(([0, 0, 0, 0], cfg.api_port))
        });
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("[api] cannot listen on {addr}: {e}");
            std::process::exit(1);
        }
    };
    let port = listener
        .local_addr()
        .map(|a| a.port())
        .unwrap_or(cfg.api_port);
    if token.is_some() {
        tracing::info!("[api] listening on {addr}; MCP at /mcp (bearer token required)");
    } else {
        tracing::warn!(
            "[api] listening on {addr} with NO TOKEN; anyone who can reach this port can control the target machine"
        );
    }

    let setup = if cfg.ble_enabled {
        let (m, h, t) = (manager.clone(), hid.clone(), tunnel_url.clone());
        let svc = ble::SetupService::new(
            move || setup_state(&m, &h, &t),
            &cfg.ble_name,
            token.clone(),
            cfg.claimed,
            Box::new(|| firstboot::save_claim(Path::new(CONFIG_FILE))),
        );
        svc.start();
        Some(svc)
    } else {
        None
    };

    if cfg.tunnel_enabled {
        if token.is_none() {
            // Refusing is the point: a tunnel without a token publishes
            // keyboard and mouse control of the target to the internet.
            tracing::error!(
                "[main] TUNNEL_ENABLED is on but API_TOKEN is empty. Refusing to open a public tunnel \
                 to an unauthenticated service."
            );
        } else {
            let setup = setup.clone();
            tokio::spawn(tunnel::run(port, move |url| {
                *tunnel_url.write().unwrap() = url;
                if let Some(s) = &setup {
                    s.notify_changed();
                }
            }));
        }
    }

    let shutdown = async {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        tracing::info!("[main] shutting down");
    };
    let served = axum::serve(listener, api::router(state))
        .with_graceful_shutdown(shutdown)
        .await;
    if let Err(e) = served {
        tracing::error!("[api] server failed: {e}");
    }
    manager.stop();
    hid.release_all();
}
