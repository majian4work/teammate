//! `tmate-runner hook-emit` — fast, zero-dependency loopback hook emitter for command-based
//! coding agents (Copilot CLI, Codex CLI, Gemini CLI).
//!
//! Preserves all Epoch 1 guarantees:
//! - Outside Teammate (`TMATE_HOOK_URL` or `TMATE_HOOK_TOKEN` unset): prints `{}` and exits 0.
//! - Connects directly to `127.0.0.1` over raw TCP (bypassing HTTP_PROXY / HTTPS_PROXY).
//! - Short timeout with best-effort `{}` fallback so a restarting daemon never blocks an agent.
//! - Never sends forgeable `X-Tmate-Pane-Id` or `?pane=` (identity is bound to runner port + token).

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const HOOK_EMIT_TIMEOUT: Duration = Duration::from_secs(4);

pub async fn run_hook_emit(
    agent: Option<String>,
    url: Option<String>,
    token: Option<String>,
    event: Option<String>,
) -> anyhow::Result<()> {
    let raw_url = url
        .or_else(|| std::env::var("TMATE_HOOK_URL").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let raw_token = token
        .or_else(|| std::env::var("TMATE_HOOK_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // Never fail an agent hook if invoked outside a Teammate-managed pane.
    let (Some(hook_url), Some(hook_token)) = (raw_url, raw_token) else {
        println!("{{}}");
        return Ok(());
    };

    let mut stdin_buf = String::new();
    {
        use std::io::{IsTerminal, Read};
        if !std::io::stdin().is_terminal() {
            let _ = std::io::stdin().read_to_string(&mut stdin_buf);
        }
    }

    let body = build_hook_body(&stdin_buf, event);

    match post_loopback_hook(&hook_url, &hook_token, agent.as_deref(), &body).await {
        Ok(resp_body) => {
            let trimmed = resp_body.trim();
            if trimmed.is_empty() {
                println!("{{}}");
            } else {
                println!("{trimmed}");
            }
        }
        Err(_) => {
            // Best-effort: return empty JSON so a transient error never blocks an agent.
            println!("{{}}");
        }
    }
    Ok(())
}

pub fn build_hook_body(stdin_buf: &str, event: Option<String>) -> Vec<u8> {
    if !stdin_buf.trim().is_empty() {
        if let Some(ev) = event {
            if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(stdin_buf) {
                if let Some(obj) = parsed.as_object_mut() {
                    let has_event = obj.contains_key("hook_event_name")
                        || obj.contains_key("hookEventName")
                        || obj.contains_key("event");
                    if !has_event {
                        obj.insert("hook_event_name".to_string(), serde_json::Value::String(ev));
                    }
                }
                serde_json::to_vec(&parsed).unwrap_or_else(|_| stdin_buf.as_bytes().to_vec())
            } else {
                stdin_buf.as_bytes().to_vec()
            }
        } else {
            stdin_buf.as_bytes().to_vec()
        }
    } else if let Some(ev) = event {
        serde_json::to_vec(&serde_json::json!({ "hook_event_name": ev }))
            .unwrap_or_else(|_| b"{}".to_vec())
    } else {
        b"{}".to_vec()
    }
}

pub fn parse_loopback_http_url(url: &str) -> anyhow::Result<(String, String)> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| anyhow::anyhow!("expected http:// loopback URL, got '{url}'"))?;
    let (host_port, path_and_query) = match rest.split_once('/') {
        Some((hp, pq)) => (hp.to_string(), format!("/{pq}")),
        None => (rest.to_string(), "/hook".to_string()),
    };
    if !(host_port.starts_with("127.0.0.1:")
        || host_port.starts_with("localhost:")
        || host_port.starts_with("[::1]:"))
    {
        anyhow::bail!("refusing non-loopback hook URL '{url}'");
    }
    Ok((host_port, path_and_query))
}

pub async fn post_loopback_hook(
    hook_url: &str,
    token: &str,
    agent: Option<&str>,
    body: &[u8],
) -> anyhow::Result<String> {
    let (host_port, mut path_and_query) = parse_loopback_http_url(hook_url)?;
    if let Some(a) = agent
        && !a.trim().is_empty()
        && !path_and_query.contains("agent=")
    {
        let sep = if path_and_query.contains('?') {
            '&'
        } else {
            '?'
        };
        path_and_query.push_str(&format!("{sep}agent={}", a.trim()));
    }

    let req = format!(
        "POST {path_and_query} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );

    let fut = async move {
        let mut stream = tokio::net::TcpStream::connect(&host_port).await?;
        stream.write_all(req.as_bytes()).await?;
        stream.write_all(body).await?;
        stream.flush().await?;

        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await?;
        let text = String::from_utf8_lossy(&resp);
        let (_, resp_body) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
        Ok::<String, anyhow::Error>(resp_body.to_string())
    };

    tokio::time::timeout(HOOK_EMIT_TIMEOUT, fut)
        .await
        .map_err(|_| anyhow::anyhow!("hook-emit timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_loopback_urls_and_rejects_remote_hosts() {
        let (hp, pq) =
            parse_loopback_http_url("http://127.0.0.1:41234/hook").expect("valid loopback");
        assert_eq!(hp, "127.0.0.1:41234");
        assert_eq!(pq, "/hook");

        assert!(parse_loopback_http_url("http://example.com:80/hook").is_err());
        assert!(parse_loopback_http_url("https://127.0.0.1:41234/hook").is_err());
    }

    #[tokio::test]
    async fn post_loopback_hook_sends_bearer_and_never_sends_pane_id_header() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req_text.contains("POST /hook?agent=codex HTTP/1.1"));
            assert!(req_text.contains("Authorization: Bearer rtok-xyz\r\n"));
            assert!(
                !req_text.to_ascii_lowercase().contains("x-tmate-pane-id"),
                "runner-hosted hook-emit must never transmit X-Tmate-Pane-Id: {req_text}"
            );
            assert!(
                !req_text.contains("pane="),
                "runner-hosted hook-emit must never transmit ?pane=: {req_text}"
            );
            assert!(req_text.contains("\"Stop\""));

            let reply = r#"{"hookSpecificOutput":{"hookEventName":"Stop"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let body = br#"{"hook_event_name":"Stop"}"#;
        let out = post_loopback_hook(
            &format!("http://{addr}/hook"),
            "rtok-xyz",
            Some("codex"),
            body,
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert!(out.contains("hookSpecificOutput"));
    }
}
