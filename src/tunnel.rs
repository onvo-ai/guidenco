//! A Cloudflare quick tunnel: `cloudflared tunnel --url http://127.0.0.1:PORT`
//! with the assigned hostname scraped from its log. No Cloudflare account and
//! no DNS, at the cost of a new hostname on every start.
//!
//! The tunnel publishes keyboard and mouse control of the target to the open
//! internet, so main refuses to start it without an API token.

use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const INFRASTRUCTURE_HOSTS: [&str; 3] = ["api", "update", "www"];
const SUFFIX: &str = ".trycloudflare.com";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(45);

/// The assigned tunnel URL from a line of cloudflared output, if any.
/// cloudflared also logs its own hosts on the same domain (api. for
/// registration), which look plausible and go nowhere, so those are skipped.
pub fn extract_url(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(start) = rest.find("https://") {
        let after = &rest[start + 8..];
        let label_len = after
            .bytes()
            .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            .count();
        let (label, tail) = after.split_at(label_len);
        if label_len > 0 && tail.starts_with(SUFFIX) && !INFRASTRUCTURE_HOSTS.contains(&label) {
            return Some(format!("https://{label}{SUFFIX}"));
        }
        rest = after;
    }
    None
}

pub fn available() -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join("cloudflared").is_file()))
        .unwrap_or(false)
}

/// Keep a tunnel up for as long as the process lives, reporting each new
/// hostname (and None while it is down, since a reconnect means a new name).
pub async fn run(port: u16, on_url: impl Fn(Option<String>) + Send + Sync + 'static) {
    if !available() {
        tracing::error!("[tunnel] cloudflared is not installed — no public URL");
        return;
    }
    let mut backoff = 5;
    loop {
        if let Err(e) = run_once(port, &on_url).await {
            tracing::error!("[tunnel] failed: {e}");
        }
        on_url(None);
        tracing::warn!("[tunnel] disconnected — retrying in {backoff}s");
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(60);
    }
}

async fn run_once(
    port: u16,
    on_url: &(impl Fn(Option<String>) + Send + Sync),
) -> std::io::Result<()> {
    tracing::info!("[tunnel] starting cloudflared for port {port}");
    let mut child = Command::new("cloudflared")
        .args([
            "tunnel",
            "--no-autoupdate",
            "--url",
            &format!("http://127.0.0.1:{port}"),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let warn = tokio::time::sleep(STARTUP_TIMEOUT);
    tokio::pin!(warn);
    let mut found = false;
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) if !found => {
                    if let Some(url) = extract_url(&line) {
                        found = true;
                        tracing::info!("[tunnel] public URL: {url}");
                        tracing::info!("[tunnel] MCP endpoint: {url}/mcp");
                        on_url(Some(url));
                    }
                }
                Ok(Some(_)) => {}
                _ => break,
            },
            _ = &mut warn, if !found => {
                tracing::warn!("[tunnel] no URL after {}s; still watching", STARTUP_TIMEOUT.as_secs());
                warn.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(86400 * 365));
            }
        }
    }
    child.wait().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::extract_url;

    #[test]
    fn the_assigned_hostname_is_found() {
        let line =
            "2026-09-11T13:10:27Z INF |  https://samba-peer-protective-ton.trycloudflare.com  |";
        assert_eq!(
            extract_url(line).as_deref(),
            Some("https://samba-peer-protective-ton.trycloudflare.com")
        );
    }

    #[test]
    fn infrastructure_hosts_are_ignored() {
        assert_eq!(extract_url("INF Requesting new quick Tunnel on trycloudflare.com... url=https://api.trycloudflare.com"), None);
        for host in ["update", "www"] {
            assert_eq!(
                extract_url(&format!("see https://{host}.trycloudflare.com")),
                None,
                "{host}"
            );
        }
        assert_eq!(extract_url("INF Starting tunnel tunnelID=abc123"), None);
    }

    #[test]
    fn a_real_url_after_an_infrastructure_one_is_found() {
        assert_eq!(
            extract_url("https://api.trycloudflare.com then https://a-b-c.trycloudflare.com")
                .as_deref(),
            Some("https://a-b-c.trycloudflare.com")
        );
    }
}
