//! `tmate upgrade` — trigger, inspect, and check `tmated` upgrades over L0 Control so they keep
//! working when the local daemon's L1 business protocol no longer matches this CLI.

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use tmate_client::{ClientError, TmateClient};
use tmate_protocol::l0::L0Response;
use tmate_protocol::{UpdateCheckReport, UpdateSource, is_version_older};

const ERR_INSTALL_DIR_NOT_WRITABLE: &str = "install_dir_not_writable";
const ERR_UPGRADE_FAILED: &str = "upgrade_failed";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum UpgradeSourceArg {
    /// Let `tmated` choose the source.
    Auto,
    /// Official GitHub Release artifact.
    Github,
    /// Copy binaries from a local build directory.
    Local,
}

impl From<UpgradeSourceArg> for UpdateSource {
    fn from(v: UpgradeSourceArg) -> Self {
        match v {
            UpgradeSourceArg::Auto => UpdateSource::Auto,
            UpgradeSourceArg::Github => UpdateSource::GithubRelease,
            UpgradeSourceArg::Local => UpdateSource::LocalCopy,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum UpgradeCmd {
    /// Show the last upgrade record of a server (L0; works across L1 protocol mismatches).
    Status {
        /// Target server slug/ID (omit or pass "local" for the local daemon).
        server: Option<String>,
    },
    /// Check whether a newer GitHub Release or local build is available.
    Check {
        /// Bypass the cached release lookup.
        #[arg(long, default_value_t = false)]
        refresh: bool,
    },
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct UpgradeArgs {
    #[command(subcommand)]
    pub action: Option<UpgradeCmd>,
    /// Target server slug/ID (omit or pass "local" for the local daemon).
    pub server: Option<String>,
    /// Upgrade artifact source.
    #[arg(long, value_enum, default_value_t = UpgradeSourceArg::Auto)]
    pub source: UpgradeSourceArg,
    /// Local build directory containing `tmated` / `tmate-runner` (with `--source local|auto`).
    #[arg(long)]
    pub local_bin_dir: Option<String>,
    /// Target release tag (e.g. `v0.4.1`); defaults to the latest release.
    #[arg(long)]
    pub tag: Option<String>,
    /// Only confirm the daemon accepts the request; nothing is downloaded or replaced.
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
    /// Same as `tmate upgrade status [SERVER]`.
    #[arg(
        long,
        default_value_t = false,
        conflicts_with_all = ["check", "source", "local_bin_dir", "tag", "dry_run"]
    )]
    pub status: bool,
    /// Same as `tmate upgrade check`.
    #[arg(
        long,
        default_value_t = false,
        conflicts_with_all = ["server", "source", "local_bin_dir", "tag", "dry_run"]
    )]
    pub check: bool,
    /// With `--check`: bypass the cached release lookup.
    #[arg(long, default_value_t = false, requires = "check")]
    pub refresh: bool,
}

/// Normalized upgrade action after folding `--status` / `--check` flags into subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeAction {
    Trigger {
        server: Option<String>,
        source: UpgradeSourceArg,
        local_bin_dir: Option<String>,
        tag: Option<String>,
        dry_run: bool,
    },
    Status {
        server: Option<String>,
    },
    Check {
        refresh: bool,
    },
}

impl UpgradeArgs {
    pub fn into_action(self) -> anyhow::Result<UpgradeAction> {
        let action = match self.action {
            Some(UpgradeCmd::Status { server }) => UpgradeAction::Status { server },
            Some(UpgradeCmd::Check { refresh }) => UpgradeAction::Check { refresh },
            None if self.status => UpgradeAction::Status {
                server: self.server,
            },
            None if self.check => UpgradeAction::Check {
                refresh: self.refresh,
            },
            None => {
                if self.source == UpgradeSourceArg::Github && self.local_bin_dir.is_some() {
                    anyhow::bail!("--local-bin-dir cannot be combined with --source github");
                }
                UpgradeAction::Trigger {
                    server: self.server,
                    source: self.source,
                    local_bin_dir: self.local_bin_dir,
                    tag: self.tag,
                    dry_run: self.dry_run,
                }
            }
        };
        Ok(action)
    }
}

/// Outcome of an L0 `ControlUpgrade`, shared by text and `--json` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeReport {
    pub target: String,
    pub ok: bool,
    pub dry_run: bool,
    pub strategy: Option<String>,
    pub previous_version: Option<String>,
    pub new_version: Option<String>,
    pub error_code: Option<String>,
    pub message: String,
}

impl UpgradeReport {
    pub fn to_json(&self) -> Value {
        json!({
            "target": self.target,
            "ok": self.ok,
            "dry_run": self.dry_run,
            "strategy": self.strategy,
            "previous_version": self.previous_version,
            "new_version": self.new_version,
            "error_code": self.error_code,
            "message": self.message,
        })
    }

    fn failed(target: &str, code: String, message: String) -> Self {
        Self {
            target: target.to_string(),
            ok: false,
            dry_run: false,
            strategy: None,
            previous_version: None,
            new_version: None,
            error_code: Some(code),
            message,
        }
    }
}

fn failure_code(message: &str) -> String {
    if message.contains("install_dir_not_writable:") {
        ERR_INSTALL_DIR_NOT_WRITABLE.to_string()
    } else {
        ERR_UPGRADE_FAILED.to_string()
    }
}

/// Converts an L0 `ControlUpgrade` reply into a report. Daemon-side refusals (`Error`,
/// `Unsupported`, `upgraded: false`) become failed reports; transport errors propagate.
pub fn upgrade_report(
    requested_target: &str,
    reply: Result<L0Response, ClientError>,
) -> Result<UpgradeReport, ClientError> {
    match reply {
        Ok(L0Response::UpgradeResult {
            target,
            upgraded,
            strategy,
            previous_version,
            new_version,
            dry_run,
            message,
        }) => {
            let ok = upgraded || dry_run;
            Ok(UpgradeReport {
                target: if target.is_empty() {
                    requested_target.to_string()
                } else {
                    target
                },
                ok,
                dry_run,
                strategy: Some(strategy).filter(|s| !s.is_empty()),
                previous_version,
                new_version,
                error_code: (!ok).then(|| failure_code(&message)),
                message,
            })
        }
        Ok(L0Response::Error { code, message }) | Err(ClientError::Remote { code, message }) => {
            Ok(UpgradeReport::failed(requested_target, code, message))
        }
        Ok(L0Response::Unsupported { message }) => Ok(UpgradeReport::failed(
            requested_target,
            "unsupported".to_string(),
            message,
        )),
        Ok(_) => Err(ClientError::UnexpectedResponse),
        Err(e) => Err(e),
    }
}

fn target_label(server: Option<&str>) -> String {
    server
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local")
        .to_string()
}

/// Auto-spawns `tmated` like other commands, but tolerates an L1 mismatch because L0 Control
/// (upgrade / status) stays usable exactly when the business protocol has drifted.
async fn ensure_l0_reachable(client: &TmateClient) -> Result<(), ClientError> {
    match client.ensure_connected().await {
        Ok(())
        | Err(ClientError::ProtocolMismatch {
            l0_overlap: true,
            foreign: false,
            ..
        }) => Ok(()),
        Err(e) => Err(e),
    }
}

pub async fn run(client: &TmateClient, args: UpgradeArgs, json_out: bool) -> anyhow::Result<()> {
    match args.into_action()? {
        UpgradeAction::Trigger {
            server,
            source,
            local_bin_dir,
            tag,
            dry_run,
        } => {
            let target = target_label(server.as_deref());
            let report = match ensure_l0_reachable(client).await {
                Ok(()) => {
                    let reply = client
                        .control_upgrade(
                            server.filter(|s| !s.trim().is_empty()),
                            source.into(),
                            local_bin_dir,
                            tag,
                            dry_run,
                        )
                        .await;
                    upgrade_report(&target, reply)
                }
                Err(e) => Err(e),
            }
            .unwrap_or_else(|e| {
                UpgradeReport::failed(&target, client_error_code(&e), e.to_string())
            });
            if json_out {
                println!("{}", serde_json::to_string_pretty(&report.to_json())?);
            } else if report.ok {
                print_upgrade_success(&report);
            }
            if !report.ok {
                anyhow::bail!(
                    "upgrade failed on '{}' ({}): {}",
                    report.target,
                    report.error_code.as_deref().unwrap_or(ERR_UPGRADE_FAILED),
                    report.message
                );
            }
        }
        UpgradeAction::Status { server } => {
            let target = target_label(server.as_deref());
            let reply = match ensure_l0_reachable(client).await {
                Ok(()) => {
                    client
                        .control_upgrade_status(server.filter(|s| !s.trim().is_empty()))
                        .await
                }
                Err(e) => Err(e),
            };
            match reply {
                Ok(L0Response::UpgradeStatus {
                    target: reported,
                    has_record,
                    phase,
                    result,
                    rolled_back,
                    previous_version,
                    target_version,
                    message,
                    started_at,
                    completed_at,
                }) => {
                    let target = if reported.is_empty() {
                        target
                    } else {
                        reported
                    };
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "target": target,
                                "ok": true,
                                "has_record": has_record,
                                "phase": phase,
                                "result": result,
                                "rolled_back": rolled_back,
                                "previous_version": previous_version,
                                "target_version": target_version,
                                "message": message,
                                "started_at": started_at,
                                "completed_at": completed_at,
                            }))?
                        );
                    } else if !has_record {
                        println!("{target}: no upgrade record");
                    } else {
                        let versions = match (previous_version, target_version) {
                            (Some(p), Some(t)) => format!(" {p} → {t}"),
                            (None, Some(t)) => format!(" → {t}"),
                            _ => String::new(),
                        };
                        let rolled = if rolled_back { ", rolled back" } else { "" };
                        println!("{target}: {phase} / {result}{rolled}{versions}");
                        if !message.is_empty() {
                            println!("  {message}");
                        }
                        if let Some(at) = started_at {
                            println!("  started:   {at}");
                        }
                        if let Some(at) = completed_at {
                            println!("  completed: {at}");
                        }
                    }
                }
                Ok(L0Response::Error { code, message })
                | Err(ClientError::Remote { code, message }) => {
                    return fail(json_out, &target, &code, &message, "upgrade status failed");
                }
                Ok(L0Response::Unsupported { message }) => {
                    return fail(
                        json_out,
                        &target,
                        "unsupported",
                        &message,
                        "upgrade status failed",
                    );
                }
                Ok(other) => {
                    return fail(
                        json_out,
                        &target,
                        "unexpected_response",
                        &format!("unexpected L0 response to ControlUpgradeStatus: {other:?}"),
                        "upgrade status failed",
                    );
                }
                Err(e) => {
                    return fail(
                        json_out,
                        &target,
                        &client_error_code(&e),
                        &e.to_string(),
                        "upgrade status failed",
                    );
                }
            }
        }
        UpgradeAction::Check { refresh } => {
            let report = match client.check_updates(refresh).await {
                Ok(report) => report,
                Err(e) => {
                    return fail(
                        json_out,
                        "local",
                        &client_error_code(&e),
                        &e.to_string(),
                        "update check failed",
                    );
                }
            };
            let current = client.control_hello().await.ok().map(|h| h.app_version);
            let summary = check_summary(current.as_deref(), &report);
            if json_out {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                print_check(current.as_deref(), &report);
            }
            if let Some(err) = report.error.as_deref() {
                anyhow::bail!("update check failed ({ERR_RELEASE_CHECK_FAILED}): {err}");
            }
        }
    }
    Ok(())
}

/// Stable `error_code` for a CLI ↔ daemon failure that happened before any daemon verdict.
pub fn client_error_code(e: &ClientError) -> String {
    match e {
        ClientError::Remote { code, .. } => code.clone(),
        ClientError::DaemonUnavailable { .. } => "daemon_unavailable".to_string(),
        ClientError::ProtocolMismatch { .. } => "protocol_mismatch".to_string(),
        ClientError::Io(_) => "io_error".to_string(),
        ClientError::Protocol(_) => "protocol_error".to_string(),
        ClientError::UnexpectedResponse => "unexpected_response".to_string(),
    }
}

/// Failure object printed in `--json` mode, so scripts always get `ok: false` + `error_code`.
pub fn failure_json(target: &str, code: &str, message: &str) -> Value {
    json!({
        "target": target,
        "ok": false,
        "error_code": code,
        "message": message,
    })
}

fn fail(json_out: bool, target: &str, code: &str, message: &str, what: &str) -> anyhow::Result<()> {
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&failure_json(target, code, message))?
        );
    }
    anyhow::bail!("{what} on '{target}' ({code}): {message}")
}

fn print_upgrade_success(report: &UpgradeReport) {
    let strategy = report.strategy.as_deref().unwrap_or("-");
    if report.dry_run {
        println!(
            "{}: dry run OK ({strategy}) — {}",
            report.target, report.message
        );
        return;
    }
    let versions = match (&report.previous_version, &report.new_version) {
        (Some(p), Some(n)) => format!(" {p} → {n}"),
        (None, Some(n)) => format!(" → {n}"),
        _ => String::new(),
    };
    println!(
        "{}: upgraded{versions} ({strategy}) — {}",
        report.target, report.message
    );
}

/// `true` when the latest GitHub Release is strictly newer than the running daemon.
pub fn release_update_available(current: Option<&str>, report: &UpdateCheckReport) -> bool {
    match (current, report.latest_release_version.as_deref()) {
        (Some(cur), Some(latest)) => is_version_older(cur, latest),
        _ => false,
    }
}

pub const ERR_RELEASE_CHECK_FAILED: &str = "release_check_failed";

/// `upgrade check --json` output. A failed release query is the same failure object every other
/// `--json` failure prints (`ok: false`, `error_code`, `message`), plus whatever was still known.
pub fn check_summary(current: Option<&str>, report: &UpdateCheckReport) -> Value {
    let mut summary = match report.error.as_deref() {
        Some(err) => failure_json("local", ERR_RELEASE_CHECK_FAILED, err),
        None => json!({ "target": "local", "ok": true }),
    };
    let details = json!({
        "current_version": current,
        "latest_release_tag": report.latest_release_tag,
        "latest_release_version": report.latest_release_version,
        "latest_release_url": report.latest_release_url,
        "release_update_available": release_update_available(current, report),
        "local_dev_build_dir": report.local_dev_build_dir,
        "local_dev_build_version": report.local_dev_build_version,
        "has_newer_local_dev_build": report.has_newer_local_dev_build,
        "checked_at": report.checked_at,
    });
    if let (Some(summary), Value::Object(details)) = (summary.as_object_mut(), details) {
        summary.extend(details);
    }
    summary
}

fn print_check(current: Option<&str>, report: &UpdateCheckReport) {
    println!("tmated: {}", current.unwrap_or("unknown"));
    match report.latest_release_tag.as_deref() {
        Some(tag) if release_update_available(current, report) => {
            println!("Latest release: {tag} — update available (tmate upgrade --source github)");
        }
        Some(tag) => println!("Latest release: {tag} — up to date"),
        None => println!("Latest release: unknown"),
    }
    if report.has_newer_local_dev_build {
        println!(
            "Local build: {} at {} — newer than the latest release (tmate upgrade --source local)",
            report.local_dev_build_version.as_deref().unwrap_or("?"),
            report.local_dev_build_dir.as_deref().unwrap_or("?")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upgrade_result(upgraded: bool, dry_run: bool, message: &str) -> L0Response {
        L0Response::UpgradeResult {
            target: String::new(),
            upgraded,
            strategy: if dry_run { "dry_run" } else { "upgrade_failed" }.to_string(),
            previous_version: Some("0.4.0".into()),
            new_version: Some("0.4.1".into()),
            dry_run,
            message: message.into(),
        }
    }

    #[test]
    fn dry_run_reply_is_ok_even_though_nothing_was_upgraded() {
        let r = upgrade_report("local", Ok(upgrade_result(false, true, "validated"))).unwrap();
        assert!(r.ok && r.dry_run);
        assert_eq!(r.target, "local");
        assert_eq!(r.error_code, None);
        assert_eq!(r.to_json()["ok"], true);
    }

    #[test]
    fn unwritable_install_dir_reports_its_error_code() {
        let msg = "install_dir_not_writable: C:\\Program Files\\Teammate";
        let r = upgrade_report("local", Ok(upgrade_result(false, false, msg))).unwrap();
        assert!(!r.ok);
        assert_eq!(r.error_code.as_deref(), Some("install_dir_not_writable"));
        let r = upgrade_report("local", Ok(upgrade_result(false, false, "boom"))).unwrap();
        assert_eq!(r.error_code.as_deref(), Some("upgrade_failed"));
    }

    #[test]
    fn daemon_errors_become_failed_reports_but_transport_errors_propagate() {
        let r = upgrade_report(
            "bmg-dev",
            Ok(L0Response::Error {
                code: "server_not_found".into(),
                message: "no such server".into(),
            }),
        )
        .unwrap();
        assert_eq!(
            (r.ok, r.target.as_str(), r.error_code.as_deref()),
            (false, "bmg-dev", Some("server_not_found"))
        );
        let r = upgrade_report(
            "local",
            Err(ClientError::Remote {
                code: "ssh_failed".into(),
                message: "x".into(),
            }),
        )
        .unwrap();
        assert_eq!(r.error_code.as_deref(), Some("ssh_failed"));
        assert!(matches!(
            upgrade_report("local", Err(ClientError::UnexpectedResponse)),
            Err(ClientError::UnexpectedResponse)
        ));
        assert!(matches!(
            upgrade_report("local", Ok(L0Response::Unknown)),
            Err(ClientError::UnexpectedResponse)
        ));
    }

    #[test]
    fn release_update_is_available_only_when_strictly_newer() {
        let report = UpdateCheckReport {
            latest_release_version: Some("0.4.1".into()),
            ..Default::default()
        };
        assert!(release_update_available(Some("0.4.0+abc"), &report));
        assert!(!release_update_available(Some("0.4.1"), &report));
        assert!(!release_update_available(None, &report));
    }

    #[test]
    fn failed_release_check_json_is_the_shared_failure_object() {
        let failed = UpdateCheckReport {
            error: Some("GitHub API rate limited".into()),
            ..Default::default()
        };
        let summary = check_summary(Some("0.4.0"), &failed);
        assert_eq!(summary["ok"], false);
        assert_eq!(summary["error_code"], ERR_RELEASE_CHECK_FAILED);
        assert_eq!(summary["message"], "GitHub API rate limited");
        assert_eq!(summary["target"], "local");
        assert_eq!(summary["current_version"], "0.4.0");

        let ok = check_summary(Some("0.4.0"), &UpdateCheckReport::default());
        assert_eq!(ok["ok"], true);
        assert!(ok.get("error_code").is_none());
    }
}
