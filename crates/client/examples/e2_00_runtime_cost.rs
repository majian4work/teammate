//! E2-00 runtime cost baseline driver (`docs/design/EPOCH2.md` §7, §11).
//!
//! Talks to an **isolated `--sandbox` `tmated`** in a throwaway data directory through the real
//! `crates/client` L1 path. Before doing anything else, every mode checks that the data dir is a
//! fresh `tmate-e2-00-*` directory under the system temp dir (never a live or default sandbox
//! data dir) and that the daemon answering on its endpoint reports `sandbox_mode` and exactly
//! that endpoint; otherwise it exits non-zero without touching the daemon. Process CPU/RSS
//! sampling is done by `scripts/e2-00-baseline.ps1`, which calls the modes below in order.
//!
//! ```text
//! e2_00_runtime_cost --daemon <tmated> --data-dir <tmp>/tmate-e2-00-* --mode ready|rpc|pane|shutdown
//! ```
//!
//! Every mode prints one JSON object on stdout; any failure or timeout exits non-zero.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tmate_client::{ClientOptions, TmateClient, default_client_ipc_endpoint};
use tmate_domain::RuntimeKind;

type Res<T> = Result<T, String>;

fn arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn percentiles(mut ms: Vec<f64>) -> serde_json::Value {
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pick = |p: f64| ms[((ms.len() as f64 - 1.0) * p).round() as usize];
    serde_json::json!({
        "n": ms.len(),
        "p50_ms": pick(0.50),
        "p99_ms": pick(0.99),
        "max_ms": pick(1.0),
    })
}

/// The data dir must be a `tmate-e2-00-*` directory directly under the system temp dir and
/// must not resolve to the live or default sandbox data dir, whose endpoints must differ too.
fn check_isolated_data_dir(data_dir: &Path, endpoint: &str) -> Res<()> {
    let canon = |p: &Path| std::fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()));
    let dir = canon(data_dir)?;
    let leaf_ok = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("tmate-e2-00-"));
    if !leaf_ok || dir.parent() != Some(canon(&std::env::temp_dir())?.as_path()) {
        return Err(format!(
            "refusing data dir {}: must be <temp>/tmate-e2-00-*",
            dir.display()
        ));
    }
    let root = dirs::data_local_dir().unwrap_or_else(std::env::temp_dir);
    for (live, sandbox) in [("tmate", false), ("tmate", true), ("tmate-sandbox", true)] {
        let live_dir = root.join(live);
        if canon(&live_dir).is_ok_and(|l| l == dir) {
            return Err(format!("refusing live data dir {}", dir.display()));
        }
        if default_client_ipc_endpoint(&live_dir, sandbox) == endpoint {
            return Err(format!("refusing live endpoint {endpoint}"));
        }
    }
    Ok(())
}

/// The daemon on our endpoint must be a sandbox daemon serving exactly this endpoint.
async fn check_sandbox_daemon(
    client: &TmateClient,
    endpoint: &str,
) -> Res<tmate_protocol::DaemonStatus> {
    let status = client.status().await.map_err(|e| format!("status: {e}"))?;
    if !status.sandbox_mode || status.ipc_endpoint != endpoint {
        return Err(format!(
            "refusing daemon pid {} (sandbox_mode={}, endpoint={}): not the isolated sandbox at {endpoint}",
            status.pid, status.sandbox_mode, status.ipc_endpoint
        ));
    }
    Ok(status)
}

async fn time_rpc<F, Fut, T>(n: usize, mut f: F) -> Res<serde_json::Value>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, tmate_client::ClientError>>,
{
    for _ in 0..20 {
        f().await.map_err(|e| format!("warmup rpc: {e}"))?;
    }
    let mut samples = Vec::with_capacity(n);
    for _ in 0..n {
        let t = Instant::now();
        f().await.map_err(|e| format!("rpc: {e}"))?;
        samples.push(t.elapsed().as_secs_f64() * 1e3);
    }
    Ok(percentiles(samples))
}

/// Terminal text with CSI / OSC / other escape sequences and CR/LF removed, so a payload the
/// terminal wrapped across rows can be matched as one run.
fn strip_terminal(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\x1b' => match it.next() {
                Some('[') => {
                    for c in it.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = it.next() {
                        if c == '\x07' || (c == '\x1b' && it.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' | '\n' => {}
            c => out.push(c),
        }
    }
    out
}

/// Markers for round `i`. The typed command never contains them contiguously (see
/// [`burst_command`]), so only the command's real output can match.
fn burst_markers(i: usize) -> (String, String) {
    (format!("<<E2S{i}>>"), format!("<<E2E{i}>>"))
}

/// 64 rows of 64 `x` (4 KiB of payload) between the round's markers. Rows stay narrower
/// than the terminal so no wrap repaint (cursor moves that redraw cells) can distort the count.
fn burst_command(i: usize) -> String {
    let row = "x".repeat(64);
    if cfg!(windows) {
        format!(
            "Write-Output ('<<E2S' + '{i}>>'); 1..64 | ForEach-Object {{ '{row}' }}; Write-Output ('<<E2E' + '{i}>>')\r"
        )
    } else {
        format!("printf '<<E2S%s>>\\n' {i}; yes {row} | head -n 64; printf '<<E2E%s>>\\n' {i}\r")
    }
}

/// True once this round's output holds the start marker, exactly 4096 `x`, then the end marker.
fn burst_arrived(output: &[u8], i: usize) -> Res<bool> {
    let text = strip_terminal(output);
    let (start, end) = burst_markers(i);
    let Some(s) = text.find(&start) else {
        return Ok(false);
    };
    let body = &text[s + start.len()..];
    let Some(e) = body.find(&end) else {
        return Ok(false);
    };
    let payload = &body[..e];
    if payload.len() == 4096 && payload.bytes().all(|b| b == b'x') {
        Ok(true)
    } else {
        let other: String = payload.chars().filter(|c| *c != 'x').take(64).collect();
        Err(format!(
            "round {i}: payload between markers is {} bytes, not 4096 'x' (other chars: {:?})",
            payload.len(),
            other
        ))
    }
}

/// Runs a whole measured phase under a hard absolute deadline and returns its elapsed
/// milliseconds since `start`. `timeout_at` bounds a peer that never answers; the absolute
/// re-check afterwards rejects a result that only became ready after the deadline (Tokio polls
/// the inner future before its timer), so a late payload is never sampled.
async fn within_deadline<T>(
    start: tokio::time::Instant,
    limit: Duration,
    what: &str,
    phase: impl std::future::Future<Output = Res<T>>,
) -> Res<(T, f64)> {
    let deadline = start + limit;
    let out = tokio::time::timeout_at(deadline, phase)
        .await
        .map_err(|_| format!("{what}: not done within {limit:?}"))??;
    let now = tokio::time::Instant::now();
    if now > deadline {
        return Err(format!("{what}: finished after the {limit:?} deadline"));
    }
    Ok((out, (now - start).as_secs_f64() * 1e3))
}

async fn run() -> Res<serde_json::Value> {
    let data_dir = PathBuf::from(arg("--data-dir").ok_or("--data-dir is required")?);
    let daemon = arg("--daemon").map(PathBuf::from);
    let mode = arg("--mode").unwrap_or_else(|| "ready".into());
    let endpoint = default_client_ipc_endpoint(&data_dir, true);
    check_isolated_data_dir(&data_dir, &endpoint)?;
    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: endpoint.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: mode == "ready",
        daemon_binary: daemon,
    });

    Ok(match mode.as_str() {
        // Cold start: client auto-spawns the sandbox daemon; time until the first L1 reply.
        "ready" => {
            let t = Instant::now();
            let status = check_sandbox_daemon(&client, &endpoint).await?;
            let ready_ms = t.elapsed().as_secs_f64() * 1e3;
            serde_json::json!({
                "mode": "ready",
                "startup_to_first_status_ms": ready_ms,
                "daemon_pid": status.pid,
                "daemon_version": status.daemon_version,
            })
        }
        // Small control RPC round trips (new IPC connection per request, like CLI/Desktop).
        "rpc" => {
            let status = check_sandbox_daemon(&client, &endpoint).await?;
            let n: usize = arg("--n").and_then(|v| v.parse().ok()).unwrap_or(500);
            let panes = client.list_panes().await.map_err(|e| e.to_string())?;
            let workspaces = client.list_workspaces().await.map_err(|e| e.to_string())?;
            serde_json::json!({
                "mode": "rpc",
                "status_payload_bytes": serde_json::to_vec(&status).unwrap().len(),
                "list_panes_payload_bytes": serde_json::to_vec(&panes).unwrap().len(),
                "list_workspaces_payload_bytes": serde_json::to_vec(&workspaces).unwrap().len(),
                "pane_count": panes.len(),
                "get_status": time_rpc(n, || client.status()).await?,
                "list_panes": time_rpc(n, || client.list_panes()).await?,
                "list_workspaces": time_rpc(n, || client.list_workspaces()).await?,
            })
        }
        // Spawn a Login Shell pane, time until its first output, then time 4 KiB PTY output
        // bursts (command written over L1 -> runner -> shell -> 4 KiB output read back over L1).
        // Each round prints its own markers and only that round's verified payload stops the
        // clock; command echo and prompts never count. Any timeout fails the run.
        "pane" => {
            check_sandbox_daemon(&client, &endpoint).await?;
            let dir = data_dir.join("pane-cwd");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            // One 30 s deadline covers both the create RPC and the first output.
            let t = tokio::time::Instant::now();
            let ((pane, create_ms, mut offset), first_output_ms) = within_deadline(
                t,
                Duration::from_secs(30),
                "create pane + first PTY output",
                async {
                    let pane = client
                        .create_pane(
                            "local".into(),
                            dir.to_string_lossy().into_owned(),
                            None,
                            Some("e2-00".into()),
                            RuntimeKind::LoginShell,
                            false,
                            Vec::new(),
                            None,
                            Vec::new(),
                        )
                        .await
                        .map_err(|e| format!("create pane: {e}"))?;
                    let create_ms = t.elapsed().as_secs_f64() * 1e3;
                    let mut offset = 0u64;
                    while offset == 0 {
                        offset = client
                            .read_terminal_wait(pane.id.clone(), offset, Some(1_000))
                            .await
                            .map_err(|e| format!("read: {e}"))?
                            .next_offset;
                    }
                    Ok((pane, create_ms, offset))
                },
            )
            .await?;
            // Let the prompt settle so the burst timing does not include shell startup.
            tokio::time::sleep(Duration::from_secs(5)).await;
            offset = client
                .read_terminal(pane.id.clone(), offset)
                .await
                .map_err(|e| format!("read: {e}"))?
                .next_offset;
            let runs: usize = arg("--n").and_then(|v| v.parse().ok()).unwrap_or(30);
            let mut samples = Vec::with_capacity(runs);
            for i in 0..runs {
                let what = format!("round {i}: 4 KiB burst");
                let (next, ms) = within_deadline(
                    tokio::time::Instant::now(),
                    Duration::from_secs(10),
                    &what,
                    async {
                        client
                            .write_terminal(pane.id.clone(), burst_command(i).into_bytes())
                            .await
                            .map_err(|e| format!("write: {e}"))?;
                        let mut offset = offset;
                        let mut output = Vec::new();
                        loop {
                            let c = client
                                .read_terminal_wait(pane.id.clone(), offset, Some(1_000))
                                .await
                                .map_err(|e| format!("read: {e}"))?;
                            offset = c.next_offset;
                            output.extend_from_slice(&c.data);
                            if burst_arrived(&output, i)? {
                                return Ok(offset);
                            }
                        }
                    },
                )
                .await?;
                offset = next;
                samples.push(ms);
                // Drain the trailing prompt before the next round.
                tokio::time::sleep(Duration::from_millis(300)).await;
                offset = client
                    .read_terminal(pane.id.clone(), offset)
                    .await
                    .map_err(|e| format!("read: {e}"))?
                    .next_offset;
            }
            serde_json::json!({
                "mode": "pane",
                "pane_id": pane.id,
                "create_pane_rpc_ms": create_ms,
                "create_to_first_output_ms": first_output_ms,
                "pty_4k_burst_round_trip": percentiles(samples),
            })
        }
        "shutdown" => {
            check_sandbox_daemon(&client, &endpoint).await?;
            for pane in client.list_panes().await.unwrap_or_default() {
                let _ = client.stop_pane(pane.id).await;
            }
            let msg = client.shutdown_daemon().await.unwrap_or_default();
            serde_json::json!({ "mode": "shutdown", "message": msg })
        }
        other => return Err(format!("unknown --mode {other}")),
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    match run().await {
        Ok(out) => println!("{out}"),
        Err(e) => {
            eprintln!("e2_00_runtime_cost: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_phase_that_never_answers_fails_at_the_deadline() {
        let start = tokio::time::Instant::now();
        let r = within_deadline(
            start,
            Duration::from_millis(50),
            "never",
            std::future::pending::<Res<()>>(),
        )
        .await;
        assert!(r.unwrap_err().contains("not done within"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_payload_ready_only_after_the_deadline_is_not_sampled() {
        // Becomes ready on its first poll but only after the deadline has passed; Tokio's
        // timeout polls it first and would hand it back, so only the absolute re-check stops it.
        let late = async {
            std::thread::sleep(Duration::from_millis(80));
            Ok::<_, String>(7u64)
        };
        let r = within_deadline(
            tokio::time::Instant::now(),
            Duration::from_millis(20),
            "late",
            late,
        )
        .await;
        assert!(r.unwrap_err().contains("after the"));
    }

    #[tokio::test]
    async fn phase_errors_and_in_time_results_pass_through() {
        let start = tokio::time::Instant::now();
        let err = within_deadline(start, Duration::from_secs(5), "e", async {
            Err::<u8, _>("read: boom".to_string())
        })
        .await;
        assert_eq!(err.unwrap_err(), "read: boom");
        let (v, ms) = within_deadline(start, Duration::from_secs(5), "ok", async { Ok(3u8) })
            .await
            .unwrap();
        assert_eq!(v, 3);
        assert!((0.0..5_000.0).contains(&ms));
    }

    #[test]
    fn only_this_rounds_verified_payload_counts() {
        let x = "x".repeat(4096);
        // The typed command echo never matches.
        assert!(!burst_arrived(burst_command(3).as_bytes(), 3).unwrap());
        // A previous round's output does not satisfy this round.
        let old = format!("<<E2S2>>{x}<<E2E2>>\r\n");
        assert!(!burst_arrived(old.as_bytes(), 3).unwrap());
        // Wrapped across rows with escapes in between: still one verified payload.
        let wrapped = format!(
            "PS> \x1b[?25l<<E2S3>>{}\r\n\x1b[2K{}\x1b]0;t\x07<<E2E3>>\r\n",
            &x[..100],
            &x[100..]
        );
        assert!(burst_arrived(wrapped.as_bytes(), 3).unwrap());
        // A truncated payload between this round's markers is an error, not a sample.
        let short = format!("<<E2S3>>{}<<E2E3>>", &x[..4000]);
        assert!(burst_arrived(short.as_bytes(), 3).is_err());
    }

    #[test]
    fn refuses_non_isolated_data_dirs() {
        let live = dirs::data_local_dir().unwrap().join("tmate");
        assert!(check_isolated_data_dir(&live, &default_client_ipc_endpoint(&live, true)).is_err());
        let wrong = tempfile_dir("not-e2-00-");
        assert!(
            check_isolated_data_dir(&wrong, &default_client_ipc_endpoint(&wrong, true)).is_err()
        );
        let ok = tempfile_dir("tmate-e2-00-");
        check_isolated_data_dir(&ok, &default_client_ipc_endpoint(&ok, true)).unwrap();
        let _ = std::fs::remove_dir(&wrong);
        let _ = std::fs::remove_dir(&ok);
    }

    fn tempfile_dir(prefix: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("{prefix}{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
