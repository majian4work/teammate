use crate::*;

fn write_upgrade_in_progress_marker(
    data_dir: &Path,
    helper_pid: u32,
    old_pid: u32,
    target_version: &str,
) {
    let marker_path = data_dir.join(tmate_protocol::platform::UPGRADE_IN_PROGRESS_FILENAME);
    let tmp_path = data_dir.join(format!(".upgrade-in-progress.{old_pid}.tmp"));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let payload = serde_json::json!({
        "helper_pid": helper_pid,
        "old_pid": old_pid,
        "target_version": target_version,
        "deadline_epoch_secs": now.saturating_add(60),
    });
    if let Ok(bytes) = serde_json::to_vec(&payload)
        && std::fs::write(&tmp_path, bytes).is_ok()
    {
        let _ = std::fs::rename(&tmp_path, &marker_path);
    }
}

/// Remote L0 control target resolved from one record: the address is only where to dial,
/// `node_id` is who must answer.
pub(crate) struct PeerMeshRoute {
    pub(crate) name: String,
    pub(crate) mesh_addr: String,
    pub(crate) node_id: String,
    pub(crate) previous_version: Option<String>,
    pub(crate) foreign: bool,
}

pub(crate) const ERR_PEER_IDENTITY_MISMATCH: &str = "peer_identity_mismatch";
pub(crate) const ERR_SOURCE_UNAVAILABLE: &str = "source_unavailable";
pub(crate) const ERR_RELEASE_NOT_FOUND: &str = "release_not_found";

/// Dry-run release-asset check: a missing asset (404) is refused exactly as the real download
/// would fail; an unreachable probe is not decisive (the real run may use another network path).
async fn check_release_asset(archive_url: &str, tag: &str) -> Result<(), (String, String)> {
    let url = archive_url.to_string();
    let probe = tokio::task::spawn_blocking(move || probe_github_release_asset_status(&url))
        .await
        .unwrap_or(ReleaseAssetProbe::Unreachable);
    if probe == ReleaseAssetProbe::NotFound {
        return Err((
            ERR_RELEASE_NOT_FOUND.to_string(),
            format!("release {tag} has no asset at {archive_url}"),
        ));
    }
    Ok(())
}

/// L0 error for a failed pinned Mesh send; an identity mismatch is reported distinctly so no
/// caller mistakes another node's answer (or silence) for the requested node's.
pub(crate) fn peer_route_error(
    route: &PeerMeshRoute,
    err: &tmate_mesh_sync::MeshSyncError,
) -> L0Response {
    if err.is_peer_identity_mismatch() {
        L0Response::Error {
            code: ERR_PEER_IDENTITY_MISMATCH.to_string(),
            message: format!(
                "the node answering at {} is not '{}' ({}); refusing to act on another node",
                route.mesh_addr, route.name, route.node_id
            ),
        }
    } else {
        L0Response::Error {
            code: "mesh_error".to_string(),
            message: err.to_string(),
        }
    }
}

pub(crate) const ERR_DOWNGRADE_REFUSED: &str = "downgrade_refused";

/// Why installing release `tag` over the running daemon is refused, if it is a downgrade.
/// Shared by the real local release upgrade and every dry-run that plans one.
pub(crate) fn release_downgrade_refusal(tag: &str) -> Option<String> {
    downgrade_refusal_from(DAEMON_VERSION, tag)
}

/// `current` is a full build version (`0.4.0+abc1234 (2026-12-28 15:46Z)`, or
/// `0.4.0 (2026-12-28 15:46Z)` when built without git metadata).
fn downgrade_refusal_from(current: &str, tag: &str) -> Option<String> {
    match (parse_semver_tuple(current), parse_semver_tuple(tag)) {
        (Some(cur), Some(tgt)) if tgt < cur => Some(format!(
            "Refusing downgrade from v{current} to {tag}; use ControlRollback to restore *.prev"
        )),
        _ => None,
    }
}

impl TmatedEngine {
    /// Archive and checksums URLs the local release upgrade downloads for `tag` (the Desktop
    /// bundle when `tmate-desktop` is installed next to `tmated`).
    fn local_release_archive_urls(&self, tag: &str, install_dir: &Path) -> (String, String) {
        let plan = build_github_release_plan(
            "local",
            None,
            std::env::consts::OS,
            std::env::consts::ARCH,
            tag,
            &self.advertise_mesh_addr(),
            "",
        );
        let desktop_bin = if cfg!(windows) {
            "tmate-desktop.exe"
        } else {
            "tmate-desktop"
        };
        let url = if install_dir.join(desktop_bin).is_file() {
            plan.archive_url.replace("tmate-server-", "tmate-desktop-")
        } else {
            plan.archive_url
        };
        (url, plan.checksums_url)
    }

    /// Dry-run of `handle_local_release_upgrade`: the same tag resolution, downgrade refusal
    /// and release-asset check, without downloading or installing. Returns the plan message.
    pub(crate) async fn dry_run_local_release(
        &self,
        release_tag: Option<String>,
        has_artifact_url: bool,
    ) -> Result<String, (String, String)> {
        let install_dir = self.resolve_install_bin_dir();
        check_install_dir_writable(&install_dir)
            .map_err(|msg| (ERR_INSTALL_DIR_NOT_WRITABLE.to_string(), msg))?;
        let raw_tag = release_tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("latest")
            .to_string();
        let tag = if raw_tag.eq_ignore_ascii_case("latest") && !has_artifact_url {
            let allow_gh = self.is_github_cli_fallback_allowed();
            match tokio::task::spawn_blocking(move || fetch_latest_github_release(allow_gh)).await {
                Ok(Ok((tag, _))) => tag,
                Ok(Err(e)) => {
                    return Err((
                        ERR_SOURCE_UNAVAILABLE.to_string(),
                        format!("Failed to resolve 'latest' release tag: {e}"),
                    ));
                }
                Err(e) => {
                    return Err((
                        ERR_SOURCE_UNAVAILABLE.to_string(),
                        format!("Failed to resolve 'latest' release tag: {e}"),
                    ));
                }
            }
        } else {
            raw_tag
        };
        if let Some(message) = release_downgrade_refusal(&tag) {
            return Err((ERR_DOWNGRADE_REFUSED.to_string(), message));
        }
        if has_artifact_url {
            return Ok(format!(
                "would install release {tag} from the given artifact URL into {}",
                install_dir.display()
            ));
        }
        let (archive_url, _) = self.local_release_archive_urls(&tag, &install_dir);
        check_release_asset(&archive_url, &tag).await?;
        Ok(format!(
            "would install release {tag} into {}",
            install_dir.display()
        ))
    }

    pub(crate) fn resolve_install_bin_dir(&self) -> PathBuf {
        let running_dir = initial_current_exe()
            .filter(|_| is_real_daemon_process())
            .and_then(Path::parent);
        let explicit_install_dir = std::env::var_os(tmate_protocol::platform::INSTALL_DIR_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let home_dir = dirs::home_dir();
        let local_app_data = tmate_protocol::platform::local_app_data_dir();
        let temp_dir = std::env::temp_dir();
        upgrade_install_dir(UpgradeInstallDirInputs {
            sandbox: self.config.sandbox_mode,
            running_dir,
            explicit_install_dir: explicit_install_dir.as_deref(),
            standard_dir: tmate_protocol::platform::standard_install_dir().as_deref(),
            sandbox_dir: &self.config.data_dir.join("bin"),
            fallback: &fallback_install_bin_dir(
                tmate_protocol::ssh_contract::ContractOs::current(),
                home_dir.as_deref(),
                local_app_data.as_deref(),
                &temp_dir,
            ),
        })
    }

    /// When this upgrade moves the install (running copy outside `install_dir`), put the running
    /// binaries into `install_dir` first so the install keeps them as `.prev`: a failed health
    /// check then restores the version that was actually running, matching the DB backup it took.
    pub(crate) fn seed_install_dir_for_upgrade<'a>(
        &self,
        install_dir: &Path,
        names: impl IntoIterator<Item = &'a str>,
    ) -> std::io::Result<()> {
        let running_exe = initial_current_exe().filter(|_| is_real_daemon_process());
        let own_name = running_exe
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str());
        let image = if cfg!(target_os = "linux") {
            Some(PathBuf::from("/proc/self/exe"))
        } else {
            running_exe.map(Path::to_path_buf)
        };
        seed_install_dir_with_running_binaries(
            running_exe.and_then(Path::parent),
            own_name.zip(image.as_deref()),
            install_dir,
            names,
        )
    }

    pub(crate) fn discover_upgrade_source_binaries(
        &self,
        local_bin_dir: Option<&str>,
        include_desktop: bool,
    ) -> Result<(PathBuf, Vec<(String, PathBuf)>), String> {
        let mut names: Vec<&str> = if cfg!(windows) {
            vec!["tmated.exe", "tmate-runner.exe", "tmate.exe"]
        } else {
            vec!["tmated", "tmate-runner", "tmate"]
        };
        if include_desktop {
            names.push(if cfg!(windows) {
                "tmate-desktop.exe"
            } else {
                "tmate-desktop"
            });
        }
        let tmated_name = names[0];

        let chosen_dir = if let Some(explicit) = local_bin_dir.filter(|s| !s.trim().is_empty()) {
            let p = PathBuf::from(explicit.trim());
            if !p.join(tmated_name).is_file() {
                return Err(format!(
                    "No `{tmated_name}` found in specified directory {}",
                    p.display()
                ));
            }
            p
        } else {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(repo) = &self.config.repo_root_hint {
                candidates.push(repo.join("target").join("release"));
            }
            if let Ok(cwd) = std::env::current_dir() {
                candidates.push(cwd.join("target").join("release"));
            }
            if let Ok(exe) = std::env::current_exe()
                && let Some(parent) = exe.parent()
            {
                candidates.push(parent.to_path_buf());
            }
            if let Some(install_dir) = tmate_protocol::platform::standard_install_dir() {
                candidates.push(install_dir);
            }
            let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
            for dir in candidates {
                let bin = dir.join(tmated_name);
                if let Ok(meta) = std::fs::metadata(&bin)
                    && meta.is_file()
                {
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    if best.as_ref().is_none_or(|(b_t, _)| mtime > *b_t) {
                        best = Some((mtime, dir));
                    }
                }
            }
            match best {
                Some((_, dir)) => dir,
                None => {
                    return Err(format!(
                        "Could not locate local `{tmated_name}` binary in target/release or the standard install directory"
                    ));
                }
            }
        };

        let mut found = Vec::new();
        for name in names {
            let p = chosen_dir.join(name);
            if p.is_file() {
                found.push((name.to_string(), p));
            }
        }
        if found.is_empty() {
            return Err(format!(
                "No Teammate binaries found in {}",
                chosen_dir.display()
            ));
        }
        Ok((chosen_dir, found))
    }

    pub(crate) fn backup_db_before_upgrade(&self) -> Option<PathBuf> {
        let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
        let backup_path = self
            .config
            .data_dir
            .join("backups")
            .join(format!("tmated-pre-upgrade-{ts}.db"));
        match self.store.checkpoint_and_backup(&backup_path) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!("pre-upgrade SQLite backup skipped: {e}");
                None
            }
        }
    }

    pub fn write_daemon_ready_marker(&self) {
        let ready_path = self.config.data_dir.join("daemon-ready.json");
        let tmp_path = self
            .config
            .data_dir
            .join(format!(".daemon-ready.{}.tmp", std::process::id()));
        let payload = serde_json::json!({
            "pid": std::process::id(),
            "app_version": DAEMON_VERSION,
            "started_at": Utc::now().to_rfc3339(),
        });
        if let Ok(bytes) = serde_json::to_vec(&payload)
            && std::fs::write(&tmp_path, bytes).is_ok()
        {
            let _ = std::fs::rename(&tmp_path, &ready_path);
        }
        crate::boot_guard::mark_boot_ready(&self.config.data_dir, std::process::id());
    }

    pub(crate) fn upgrade_result_path(&self) -> PathBuf {
        self.config.data_dir.join("upgrade-result.json")
    }

    pub(crate) fn write_upgrade_result(&self, rec: &UpgradeResultRecord) {
        let path = self.upgrade_result_path();
        let tmp = self
            .config
            .data_dir
            .join(format!(".upgrade-result.{}.tmp", std::process::id()));
        if let Ok(bytes) = serde_json::to_vec_pretty(rec)
            && std::fs::write(&tmp, bytes).is_ok()
        {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    pub(crate) fn read_upgrade_result(&self) -> Option<UpgradeResultRecord> {
        let bytes = std::fs::read(self.upgrade_result_path()).ok()?;
        let clean = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        serde_json::from_slice(clean).ok()
    }

    /// `ControlUpgrade { dry_run: true }`: resolves the target and checks the source and
    /// preconditions exactly as the real upgrade would, without downloading, copying, or
    /// restarting anything. Anything the real run would refuse is an `Error` here too.
    pub(crate) async fn handle_l0_upgrade_dry_run(
        &self,
        target: String,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        target_version: Option<String>,
        has_artifact_url: bool,
    ) -> L0Response {
        let planned = |target: String, previous_version: Option<String>, message: String| {
            L0Response::UpgradeResult {
                target,
                upgraded: false,
                strategy: L0_STRATEGY_DRY_RUN.to_string(),
                previous_version,
                new_version: target_version.clone(),
                dry_run: true,
                message,
            }
        };
        let refused = |code: &str, message: String| L0Response::Error {
            code: code.to_string(),
            message,
        };
        if self.is_local_server_id(&target) {
            let message = if source == UpdateSource::GithubRelease || has_artifact_url {
                match self
                    .dry_run_local_release(target_version.clone(), has_artifact_url)
                    .await
                {
                    Ok(message) => message,
                    Err((code, message)) => return refused(&code, message),
                }
            } else {
                let install_dir = self.resolve_install_bin_dir();
                if let Err(msg) = check_install_dir_writable(&install_dir) {
                    return refused(ERR_INSTALL_DIR_NOT_WRITABLE, msg);
                }
                let (src_dir, bins) =
                    match self.discover_upgrade_source_binaries(local_bin_dir.as_deref(), true) {
                        Ok(found) => found,
                        Err(e) => return refused(ERR_SOURCE_UNAVAILABLE, e),
                    };
                // The same candidate probe and storage-schema gate `install_local_binaries_atomic`
                // runs before touching the live install.
                let data_dir = self.config.data_dir.clone();
                let checked = tokio::task::spawn_blocking(move || {
                    verify_candidate_binaries(&bins).map_err(|e| (ERR_SOURCE_UNAVAILABLE, e))?;
                    for (name, src) in &bins {
                        if name == "tmated" || name == "tmated.exe" {
                            check_storage_schema_downgrade(&data_dir, src)
                                .map_err(|e| (ERR_DOWNGRADE_REFUSED, e))?;
                        }
                    }
                    Ok::<(), (&str, String)>(())
                })
                .await
                .unwrap_or_else(|e| Err((ERR_SOURCE_UNAVAILABLE, e.to_string())));
                if let Err((code, message)) = checked {
                    return refused(code, message);
                }
                format!(
                    "would copy binaries from {} into {}",
                    src_dir.display(),
                    install_dir.display()
                )
            };
            return planned(target, Some(DAEMON_VERSION.to_string()), message);
        }

        // Remote: the same Mesh-first route as the real upgrade, pinned to the target NodeId;
        // the peer checks its own preconditions for a dry-run frame without acting on it.
        if matches!(source, UpdateSource::Auto | UpdateSource::GithubRelease)
            && let Some(route) = self.resolve_peer_mesh_route(&target).filter(|r| !r.foreign)
        {
            let frame = MeshFrame::ControlUpgrade {
                target_version: target_version.clone(),
                artifact_url: None,
                sha256: None,
                dry_run: true,
            };
            match self
                .mesh
                .send_frame_to_node(&route.mesh_addr, Some(&route.node_id), &frame)
                .await
            {
                Ok(MeshFrame::ControlUpgradeAck {
                    accepted: true,
                    message,
                    ..
                }) => return planned(target, route.previous_version, message),
                Ok(MeshFrame::ControlUpgradeAck {
                    accepted: false,
                    message,
                    ..
                }) => return refused("remote_rejected", message),
                Err(e) if e.is_peer_identity_mismatch() => return peer_route_error(&route, &e),
                // Unreachable over Mesh: the real upgrade falls back to `handle_upgrade_node`.
                _ => {}
            }
        }

        let Some(srv) = self.resolve_control_target_record(&target) else {
            return refused("server_not_found", format!("Unknown server '{target}'"));
        };
        let target_id = srv.id.clone();
        let prev_ver = srv.daemon_version.clone();
        let mut remote_os = srv.capabilities.os.clone();
        let mut remote_arch = srv.capabilities.arch.clone();
        if (remote_os.is_empty() || remote_arch.is_empty()) && srv.ssh.is_some() {
            let sid = target_id.clone();
            let ssh = srv.ssh.clone();
            if let Ok(probe) =
                tokio::task::spawn_blocking(move || probe_remote_ssh_host(&sid, ssh.as_ref(), 10))
                    .await
                && probe.reachable
            {
                if let Some(os) = probe.detected_os {
                    remote_os = os;
                }
                if let Some(arch) = probe.detected_arch {
                    remote_arch = arch;
                }
            }
        }
        let same_platform =
            remote_os == std::env::consts::OS && remote_arch == std::env::consts::ARCH;
        let use_github = match source {
            UpdateSource::GithubRelease => true,
            UpdateSource::LocalCopy => {
                if !same_platform {
                    return refused(
                        "platform_mismatch",
                        format!(
                            "Platform mismatch: local is {}/{}, remote is {remote_os}/{remote_arch}. Use Auto or GitHub Release.",
                            std::env::consts::OS,
                            std::env::consts::ARCH,
                        ),
                    );
                }
                false
            }
            UpdateSource::Auto => !same_platform,
        };
        let has_mesh = self.peer_mesh_addr(&target_id).is_some();
        if !has_mesh && srv.ssh.is_none() {
            return refused(
                "no_upgrade_route",
                format!("'{target}' is neither online over Mesh nor reachable over SSH"),
            );
        }
        let route = if has_mesh { "Mesh" } else { "SSH" };
        let message = if use_github {
            // `handle_execute_remote_bootstrap` pins an unspecified tag to this daemon's version.
            let tag =
                resolve_bootstrap_release_tag(target_version.clone(), env!("CARGO_PKG_VERSION"));
            let os = if remote_os.is_empty() {
                "linux"
            } else {
                remote_os.as_str()
            };
            let arch = if remote_arch.is_empty() {
                "x86_64"
            } else {
                remote_arch.as_str()
            };
            let plan =
                build_github_release_plan(&target_id, srv.ssh.as_ref(), os, arch, &tag, "", "");
            if let Err((code, message)) = check_release_asset(&plan.archive_url, &tag).await {
                return refused(&code, message);
            }
            format!("would install release {tag} on '{target}' (via {route})")
        } else {
            let (src_dir, bins) =
                match self.discover_upgrade_source_binaries(local_bin_dir.as_deref(), false) {
                    Ok(found) => found,
                    Err(e) => return refused(ERR_SOURCE_UNAVAILABLE, e),
                };
            let probe = tokio::task::spawn_blocking(move || verify_candidate_binaries(&bins))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            if let Err(e) = probe {
                return refused(ERR_SOURCE_UNAVAILABLE, e);
            }
            format!(
                "would copy binaries from {} to '{target}' over {route}",
                src_dir.display()
            )
        };
        planned(target, prev_ver, message)
    }

    /// Stored record an L0 control target names, by strict precedence: exact record id, then
    /// stable NodeId, then slug, and only then display name. A looser match never shadows an
    /// exact one, so pinning always lands on the record the caller named.
    pub(crate) fn resolve_control_target_record(
        &self,
        target: &str,
    ) -> Option<tmate_domain::ServerRecord> {
        let list = self.dedupe_local_servers(self.store.list_servers().ok()?);
        let by_id = |s: &tmate_domain::ServerRecord| s.id == target;
        let by_node = |s: &tmate_domain::ServerRecord| s.node_id.as_deref() == Some(target);
        let by_slug = |s: &tmate_domain::ServerRecord| s.server_slug.as_deref() == Some(target);
        let by_name = |s: &tmate_domain::ServerRecord| s.display_name == target;
        let tiers: [&dyn Fn(&tmate_domain::ServerRecord) -> bool; 4] =
            [&by_id, &by_node, &by_slug, &by_name];
        tiers
            .iter()
            .find_map(|matches| list.iter().find(|s| matches(s)).cloned())
    }

    /// Mesh route to a remote L0 control target. `node_id` comes from the same record as
    /// `mesh_addr`, so outbound frames are pinned to the requested node rather than to
    /// whichever record currently shares that address. Exact ids (record id / NodeId) win over
    /// the incompatible-peer table, which wins over slug and display-name matches.
    pub(crate) fn resolve_peer_mesh_route(&self, target: &str) -> Option<PeerMeshRoute> {
        let incompatible = self.mesh.list_incompatible_peers();
        let from_peer = |p: &tmate_protocol::IncompatiblePeerInfo| PeerMeshRoute {
            name: p.display_name.clone(),
            mesh_addr: p.mesh_addr.clone(),
            node_id: p.node_id.clone(),
            previous_version: Some(p.app_version.clone()),
            foreign: p.foreign,
        };
        let from_record = |s: tmate_domain::ServerRecord| -> Option<PeerMeshRoute> {
            let node_id = s
                .node_id
                .filter(|n| !n.trim().is_empty() && *n != self.node_id)?;
            // The same node may also be in the incompatible table: keep its Foreign verdict.
            if let Some(p) = incompatible.iter().find(|p| p.node_id == node_id) {
                return Some(from_peer(p));
            }
            let mesh_addr = s.mesh_addr.filter(|a| !a.trim().is_empty())?;
            Some(PeerMeshRoute {
                name: s.server_slug.unwrap_or(s.display_name),
                mesh_addr,
                node_id,
                previous_version: s.daemon_version,
                foreign: false,
            })
        };
        let record = self.resolve_control_target_record(target);
        if let Some(rec) = record
            .as_ref()
            .filter(|s| s.id == target || s.node_id.as_deref() == Some(target))
        {
            return from_record(rec.clone());
        }
        if let Some(p) = incompatible
            .iter()
            .find(|p| p.node_id == target || p.server_id == target)
        {
            return Some(from_peer(p));
        }
        if let Some(rec) = record {
            return from_record(rec);
        }
        incompatible
            .iter()
            .find(|p| p.display_name == target)
            .map(from_peer)
    }

    pub(crate) fn perform_local_rollback(&self) -> Result<(Vec<String>, String), String> {
        let install_dir = self.resolve_install_bin_dir();
        let entries = std::fs::read_dir(&install_dir)
            .map_err(|e| format!("cannot read install dir {}: {e}", install_dir.display()))?;
        let mut prev_files: Vec<(String, PathBuf, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if let Some(orig_owned) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".prev"))
                .filter(|orig| is_allowed_upgrade_binary(orig))
                .map(ToOwned::to_owned)
            {
                let dst = install_dir.join(&orig_owned);
                prev_files.push((orig_owned, path, dst));
            }
        }
        if prev_files.is_empty() {
            return Err(format!(
                "No *.prev binaries found in {} to roll back to",
                install_dir.display()
            ));
        }

        // Bind rollback strictly to the exact DB backup recorded for the last upgrade;
        // never scan `backups/` with `.max()` and NEVER overwrite the live open WAL DB in-process.
        let recorded_upgrade = self.read_upgrade_result();
        let recorded_db_backup: Option<PathBuf> = match recorded_upgrade
            .as_ref()
            .and_then(|r| r.db_backup_path.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            Some(bak_str) => {
                let bak_path = PathBuf::from(bak_str);
                if !bak_path.is_file() {
                    return Err(format!(
                        "Recorded pre-upgrade DB backup '{}' is missing; refusing rollback",
                        bak_path.display()
                    ));
                }
                if let Some(rec) = recorded_upgrade.as_ref() {
                    if let Ok(started) = chrono::DateTime::parse_from_rfc3339(&rec.started_at)
                        && let Ok(meta) = std::fs::metadata(&bak_path)
                        && let Ok(mtime) = meta.modified()
                    {
                        let mtime_dt: chrono::DateTime<Utc> = mtime.into();
                        let boundary = started.with_timezone(&Utc) - chrono::Duration::seconds(120);
                        if mtime_dt < boundary {
                            return Err(format!(
                                "Recorded DB backup '{}' predates the last upgrade boundary ({}); refusing automatic DB rollback",
                                bak_path.display(),
                                rec.started_at
                            ));
                        }
                    }

                    // Defense-in-depth: ensure the `*.prev` binaries currently on disk still
                    // match the upgrade that created `recorded_db_backup`. If an external
                    // installer (e.g., `install.sh`) overwrote `*.prev` afterwards, rolling back
                    // with this stale DB backup would silently lose data written since then.
                    validate_prev_binaries_against_recorded_upgrade(
                        &install_dir,
                        &prev_files,
                        rec,
                    )?;
                }
                Some(bak_path)
            }
            None => None,
        };

        let restored_names: Vec<String> = prev_files.iter().map(|(n, _, _)| n.clone()).collect();
        let daemon_name = if cfg!(windows) {
            "tmated.exe"
        } else {
            "tmated"
        };
        let is_real_daemon = is_real_daemon_process();

        let now = Utc::now().to_rfc3339();
        if is_real_daemon {
            let tmated_bin = install_dir.join(daemon_name);
            let msg = format!(
                "Scheduled detached rollback for {} binary(ies) ({}){}",
                restored_names.len(),
                restored_names.join(", "),
                if recorded_db_backup.is_some() {
                    " + recorded DB backup"
                } else {
                    ""
                }
            );
            self.write_upgrade_result(&UpgradeResultRecord {
                target: "local".to_string(),
                phase: "rolling_back".to_string(),
                result: "pending".to_string(),
                rolled_back: false,
                previous_version: Some(DAEMON_VERSION.to_string()),
                target_version: recorded_upgrade
                    .as_ref()
                    .and_then(|r| r.previous_version.clone()),
                message: msg.clone(),
                started_at: now,
                completed_at: None,
                db_backup_path: recorded_db_backup
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string()),
                swapped_binaries: restored_names.clone(),
                prev_binary_sha256: Default::default(),
            });
            self.schedule_detached_rollback(
                tmated_bin,
                install_dir,
                restored_names.clone(),
                recorded_db_backup,
                recorded_upgrade
                    .as_ref()
                    .and_then(|r| r.previous_version.clone()),
            );
            return Ok((restored_names, msg));
        }

        // In-process test harness path (not a real `tmated` process): restore `*.prev` binaries
        // without touching the live open SQLite WAL DB.
        for (orig_name, prev_path, dst_path) in prev_files {
            #[cfg(windows)]
            {
                if dst_path.exists() {
                    let parked = install_dir
                        .join(format!(".{orig_name}.rollback-old.{}", std::process::id()));
                    let _ = std::fs::remove_file(&parked);
                    std::fs::rename(&dst_path, &parked).map_err(|e| {
                        format!("failed to park running '{orig_name}' for rollback: {e}")
                    })?;
                }
            }
            std::fs::rename(&prev_path, &dst_path)
                .or_else(|_| std::fs::copy(&prev_path, &dst_path).map(|_| ()))
                .map_err(|e| format!("failed to restore '{orig_name}' from .prev: {e}"))?;
        }

        let msg = format!(
            "Restored {} binary(ies) from *.prev ({}) and scheduled restart",
            restored_names.len(),
            restored_names.join(", ")
        );
        self.write_upgrade_result(&UpgradeResultRecord {
            target: "local".to_string(),
            phase: "rolled_back".to_string(),
            result: "rolled_back".to_string(),
            rolled_back: true,
            previous_version: Some(DAEMON_VERSION.to_string()),
            target_version: recorded_upgrade
                .as_ref()
                .and_then(|r| r.previous_version.clone()),
            message: msg.clone(),
            started_at: now.clone(),
            completed_at: Some(now),
            db_backup_path: recorded_db_backup
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
            swapped_binaries: restored_names.clone(),
            prev_binary_sha256: Default::default(),
        });
        Ok((restored_names, msg))
    }

    pub(crate) fn collect_local_diagnostics(
        &self,
        tail_lines: Option<u32>,
    ) -> (u64, Option<String>, Vec<String>) {
        let uptime_secs = (Utc::now() - self.started_at).num_seconds().max(0) as u64;
        let last_upgrade = self
            .read_upgrade_result()
            .map(|r| format!("{}/{}: {}", r.phase, r.result, r.message));
        let limit = tail_lines.unwrap_or(100).clamp(1, 500) as usize;
        let log_candidates = [
            self.config.data_dir.join("tmated.log"),
            self.config.data_dir.join("logs").join("tmated.log"),
        ];
        let mut lines = Vec::new();
        for path in log_candidates {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let all: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
                let start = all.len().saturating_sub(limit);
                lines = all[start..].to_vec();
                break;
            }
        }
        (uptime_secs, last_upgrade, lines)
    }

    pub(crate) async fn handle_l0_upgrade_status(&self, server_id: Option<&str>) -> L0Response {
        let target = server_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
        if let Some(remote) = target {
            let Some(route) = self.resolve_peer_mesh_route(remote) else {
                return L0Response::Error {
                    code: "server_not_found".to_string(),
                    message: format!("Server '{remote}' has no reachable Mesh address"),
                };
            };
            let req_id = format!(
                "upg-st-{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            );
            return match self
                .mesh
                .send_frame_to_node(
                    &route.mesh_addr,
                    Some(&route.node_id),
                    &MeshFrame::ControlUpgradeStatus { request_id: req_id },
                )
                .await
            {
                Ok(MeshFrame::ControlUpgradeStatusAck {
                    accepted: true,
                    has_record,
                    phase,
                    result,
                    rolled_back,
                    previous_version,
                    target_version,
                    message,
                    started_at,
                    completed_at,
                    ..
                }) => L0Response::UpgradeStatus {
                    target: route.name.clone(),
                    has_record,
                    phase,
                    result,
                    rolled_back,
                    previous_version,
                    target_version,
                    message,
                    started_at,
                    completed_at,
                },
                Ok(MeshFrame::ControlUpgradeStatusAck {
                    accepted: false,
                    message,
                    ..
                }) => L0Response::Error {
                    code: "remote_rejected".to_string(),
                    message,
                },
                Ok(other) => L0Response::Error {
                    code: "unexpected_mesh_reply".to_string(),
                    message: format!("unexpected mesh reply: {other:?}"),
                },
                Err(e) => peer_route_error(&route, &e),
            };
        }
        match self.read_upgrade_result() {
            Some(rec) => L0Response::UpgradeStatus {
                target: "local".to_string(),
                has_record: true,
                phase: rec.phase,
                result: rec.result,
                rolled_back: rec.rolled_back,
                previous_version: rec.previous_version,
                target_version: rec.target_version,
                message: rec.message,
                started_at: Some(rec.started_at),
                completed_at: rec.completed_at,
            },
            None => L0Response::UpgradeStatus {
                target: "local".to_string(),
                has_record: false,
                phase: "idle".to_string(),
                result: "none".to_string(),
                rolled_back: false,
                previous_version: None,
                target_version: None,
                message: "no upgrade recorded on this node".to_string(),
                started_at: None,
                completed_at: None,
            },
        }
    }

    pub(crate) async fn handle_l0_rollback(&self, server_id: Option<&str>) -> L0Response {
        let target = server_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
        if let Some(remote) = target {
            let Some(route) = self.resolve_peer_mesh_route(remote) else {
                return L0Response::Error {
                    code: "server_not_found".to_string(),
                    message: format!("Server '{remote}' has no reachable Mesh address"),
                };
            };
            let req_id = format!(
                "rb-{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            );
            return match self
                .mesh
                .send_frame_to_node(
                    &route.mesh_addr,
                    Some(&route.node_id),
                    &MeshFrame::ControlRollback { request_id: req_id },
                )
                .await
            {
                Ok(MeshFrame::ControlRollbackAck {
                    accepted,
                    restored_binaries,
                    message,
                    ..
                }) => L0Response::RollbackResult {
                    target: route.name.clone(),
                    rolled_back: accepted,
                    restored_binaries,
                    message,
                },
                Ok(other) => L0Response::Error {
                    code: "unexpected_mesh_reply".to_string(),
                    message: format!("unexpected mesh reply: {other:?}"),
                },
                Err(e) => peer_route_error(&route, &e),
            };
        }
        match self.perform_local_rollback() {
            Ok((restored_binaries, message)) => L0Response::RollbackResult {
                target: "local".to_string(),
                rolled_back: true,
                restored_binaries,
                message,
            },
            Err(message) => L0Response::RollbackResult {
                target: "local".to_string(),
                rolled_back: false,
                restored_binaries: Vec::new(),
                message,
            },
        }
    }

    pub(crate) async fn handle_l0_diagnostics(
        &self,
        server_id: Option<&str>,
        tail_lines: Option<u32>,
    ) -> L0Response {
        let target = server_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
        if let Some(remote) = target {
            let Some(route) = self.resolve_peer_mesh_route(remote) else {
                return L0Response::Error {
                    code: "server_not_found".to_string(),
                    message: format!("Server '{remote}' has no reachable Mesh address"),
                };
            };
            let req_id = format!(
                "diag-{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            );
            return match self
                .mesh
                .send_frame_to_node(
                    &route.mesh_addr,
                    Some(&route.node_id),
                    &MeshFrame::ControlDiagnostics {
                        request_id: req_id,
                        tail_lines,
                    },
                )
                .await
            {
                Ok(MeshFrame::ControlDiagnosticsAck {
                    accepted: true,
                    app_version,
                    pid,
                    uptime_secs,
                    last_upgrade_result,
                    log_tail,
                    ..
                }) => L0Response::Diagnostics {
                    target: route.name.clone(),
                    app_version,
                    pid,
                    uptime_secs,
                    last_upgrade_result,
                    log_tail,
                },
                Ok(MeshFrame::ControlDiagnosticsAck {
                    accepted: false,
                    message,
                    ..
                }) => L0Response::Error {
                    code: "remote_rejected".to_string(),
                    message,
                },
                Ok(other) => L0Response::Error {
                    code: "unexpected_mesh_reply".to_string(),
                    message: format!("unexpected mesh reply: {other:?}"),
                },
                Err(e) => peer_route_error(&route, &e),
            };
        }
        let (uptime_secs, last_upgrade_result, log_tail) =
            self.collect_local_diagnostics(tail_lines);
        L0Response::Diagnostics {
            target: "local".to_string(),
            app_version: DAEMON_VERSION.to_string(),
            pid: std::process::id(),
            uptime_secs,
            last_upgrade_result,
            log_tail,
        }
    }

    pub(crate) fn resolve_self_daemon_binary(&self) -> Result<PathBuf, String> {
        let daemon_name = if cfg!(windows) {
            "tmated.exe"
        } else {
            "tmated"
        };
        if is_real_daemon_process()
            && let Some(exe) = initial_current_exe()
            && exe.is_file()
        {
            return Ok(exe.to_path_buf());
        }
        let installed = self.resolve_install_bin_dir().join(daemon_name);
        if installed.is_file() {
            return Ok(installed);
        }
        if let Some(exe) = initial_current_exe() {
            for dir in [
                exe.parent().map(Path::to_path_buf),
                exe.parent().and_then(Path::parent).map(Path::to_path_buf),
            ]
            .into_iter()
            .flatten()
            {
                let cand = dir.join(daemon_name);
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
        Err(format!(
            "cannot locate `{daemon_name}` binary for detached self-restart"
        ))
    }

    pub(crate) fn build_self_restart_args(&self) -> Vec<std::ffi::OsString> {
        let is_real_daemon = is_real_daemon_process();

        let mut args: Vec<std::ffi::OsString> = if is_real_daemon {
            std::env::args_os().skip(1).collect()
        } else {
            let mut v = vec![
                std::ffi::OsString::from("--data-dir"),
                self.config.data_dir.clone().into_os_string(),
                std::ffi::OsString::from("--ipc"),
                std::ffi::OsString::from(&self.config.ipc_endpoint),
            ];
            if self.config.sandbox_mode {
                v.push(std::ffi::OsString::from("--sandbox"));
            }
            if let Some(name) = self
                .config
                .node_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                v.push(std::ffi::OsString::from("--node-name"));
                v.push(std::ffi::OsString::from(name));
            }
            v
        };

        // Preserve the actual bound Mesh port across restarts (critical when launched with
        // `--sandbox` or `--mesh-listen 127.0.0.1:0` so peers can reconnect to the same port).
        if let Some(actual_mesh) = self.mesh.mesh_addr().filter(|s| !s.trim().is_empty()) {
            let mut replaced = false;
            let mut i = 0;
            while i < args.len() {
                let s = args[i].to_string_lossy();
                if s == "--mesh-listen" && i + 1 < args.len() {
                    args[i + 1] = std::ffi::OsString::from(&actual_mesh);
                    replaced = true;
                    break;
                } else if s.starts_with("--mesh-listen=") {
                    args[i] = std::ffi::OsString::from(format!("--mesh-listen={actual_mesh}"));
                    replaced = true;
                    break;
                }
                i += 1;
            }
            if !replaced && self.config.sandbox_mode {
                args.push(std::ffi::OsString::from("--mesh-listen"));
                args.push(std::ffi::OsString::from(&actual_mesh));
            }
        }
        args
    }

    pub(crate) fn schedule_detached_self_restart(&self, new_tmated_bin: PathBuf) {
        // Never spawn a detached restart helper when running inside an in-process `cargo test`
        // binary (where `current_exe()` is the test harness, not `tmated`).
        if !is_real_daemon_process() {
            return;
        }
        let shutdown_tx = self.shutdown_tx.clone();
        let orig_args = self.build_self_restart_args();
        let data_dir = self.config.data_dir.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let bin_str = new_tmated_bin.to_string_lossy().to_string();
            let (log_out, log_err) = crate::logging::open_daemon_log_stdio(&data_dir);
            #[cfg(unix)]
            {
                let old_pid = std::process::id();
                let mut cmd = std::process::Command::new("sh");
                cmd.arg("-c")
                    .arg(format!(
                        "i=0; while kill -0 {old_pid} 2>/dev/null && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; exec \"$0\" \"$@\""
                    ))
                    .arg(&bin_str);
                for a in &orig_args {
                    cmd.arg(a);
                }
                cmd.stdin(Stdio::null()).stdout(log_out).stderr(log_err);
                if let Err(e) = cmd.spawn() {
                    tracing::error!("failed to spawn detached tmated restart: {e}");
                    return;
                }
            }
            #[cfg(windows)]
            {
                // Wait deterministically for the current tmated PID to exit (releasing `tmated.lock`
                // and the Named Pipe) before launching the upgraded binary invisibly.
                // Use ProcessStartInfo with CommandLineToArgvW-quoted Arguments so paths with
                // spaces, quotes, or trailing backslashes are never split (PowerShell's
                // `Start-Process -ArgumentList @(...)` joins without quoting).
                let old_pid = std::process::id();
                let ps_bin = bin_str.replace('\'', "''");
                let ps_arg_line = join_windows_cmdline_args(&orig_args).replace('\'', "''");
                let script = format!(
                    "Wait-Process -Id {old_pid} -ErrorAction SilentlyContinue; \
                     Start-Sleep -Milliseconds 150; \
                     $psi = New-Object System.Diagnostics.ProcessStartInfo; \
                     $psi.FileName = '{ps_bin}'; \
                     $psi.Arguments = '{ps_arg_line}'; \
                     $psi.UseShellExecute = $false; \
                     $psi.CreateNoWindow = $true; \
                     [void][System.Diagnostics.Process]::Start($psi)"
                );
                let mut cmd = hidden_command("powershell");
                cmd.args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
                    .stdin(Stdio::null())
                    .stdout(log_out)
                    .stderr(log_err);
                if let Err(e) = cmd.spawn() {
                    tracing::error!("failed to spawn detached tmated restart: {e}");
                    return;
                }
            }
            let _ = shutdown_tx.send(true);
        });
    }

    /// R2: Detached upgrade restart helper with 15s health check (`daemon-ready.json` matching
    /// candidate PID + process liveness). On early exit or timeout, restores every swapped
    /// `*.prev` binary and the pre-upgrade SQLite backup, relaunches the previous `tmated`,
    /// and records the outcome in `data_dir/upgrade-result.json`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn schedule_detached_upgrade_restart(
        &self,
        new_tmated_bin: PathBuf,
        install_dir: PathBuf,
        swapped_bins: Vec<String>,
        db_backup_path: Option<PathBuf>,
        downgrade_db_source: Option<PathBuf>,
        prev_ver: Option<String>,
        target_ver: Option<String>,
    ) {
        let started_at = Utc::now().to_rfc3339();
        let db_backup_str = db_backup_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());
        let prev_binary_sha256 = compute_prev_binary_sha256(&install_dir, &swapped_bins);
        self.write_upgrade_result(&UpgradeResultRecord {
            target: "local".to_string(),
            phase: "scheduled".to_string(),
            result: "pending".to_string(),
            rolled_back: false,
            previous_version: prev_ver.clone(),
            target_version: target_ver.clone(),
            message: "Upgrade binaries swapped; detached restart and health check scheduled"
                .to_string(),
            started_at: started_at.clone(),
            completed_at: None,
            db_backup_path: db_backup_str.clone(),
            swapped_binaries: swapped_bins.clone(),
            prev_binary_sha256: prev_binary_sha256.clone(),
        });

        if !is_real_daemon_process() {
            return;
        }

        // P0-6: Arm persistent boot-loop guard so repeated crashes after restart also
        // trigger automatic `*.prev` + SQLite WAL backup rollback on the next startup.
        crate::boot_guard::arm_pending_upgrade(
            &self.config.data_dir,
            crate::boot_guard::PendingUpgradeGuard {
                upgraded_at: Utc::now(),
                previous_version: prev_ver.clone(),
                target_version: target_ver.clone(),
                install_dir: install_dir.clone(),
                swapped_binaries: swapped_bins.clone(),
                db_backup_path: db_backup_path.clone(),
            },
        );

        let shutdown_tx = self.shutdown_tx.clone();
        let orig_args = self.build_self_restart_args();
        let data_dir = self.config.data_dir.clone();
        let ipc_endpoint = self.config.ipc_endpoint.clone();
        let ready_path = data_dir.join("daemon-ready.json");
        let boot_guard_path = crate::boot_guard::boot_guard_path(&data_dir);
        let result_path = self.upgrade_result_path();
        let db_path = data_dir.join("tmated.db");

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let old_pid = std::process::id();
            let bin_str = new_tmated_bin.to_string_lossy().to_string();
            let prev_ver_s = prev_ver.unwrap_or_default();
            let target_ver_s = target_ver.unwrap_or_default();
            let in_progress_path =
                data_dir.join(tmate_protocol::platform::UPGRADE_IN_PROGRESS_FILENAME);

            #[cfg(unix)]
            {
                let sh_escape = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
                let prev_sha_json =
                    serde_json::to_string(&prev_binary_sha256).unwrap_or_else(|_| "{}".to_string());
                let bins_list = swapped_bins
                    .iter()
                    .map(|b| sh_escape(&install_dir.join(b).to_string_lossy()))
                    .collect::<Vec<_>>()
                    .join(" ");
                let db_backup_s = db_backup_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let downgrade_db_s = downgrade_db_source
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let log_path_s = crate::logging::daemon_log_path(&data_dir)
                    .to_string_lossy()
                    .to_string();
                let script = format!(
                    r#"
OLD_PID={old_pid}
BIN={bin}
PROBE_BIN="$BIN.prev"
if [ ! -x "$PROBE_BIN" ]; then PROBE_BIN="$BIN"; fi
DATA_DIR={data_dir}
IN_PROGRESS={in_progress}
LOG={log}
IPC={ipc}
READY={ready}
BOOT_GUARD={boot_guard}
RESULT={result}
DB={db}
DB_BAK={db_bak}
DOWNGRADE_DB={downgrade_db}
PREV_VER={prev_ver}
TGT_VER={tgt_ver}
STARTED={started}
PREV_SHA={prev_sha}
trap 'rm -f "$IN_PROGRESS" 2>/dev/null || true' EXIT
i=0
while kill -0 "$OLD_PID" 2>/dev/null && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
rm -f "$READY"
HEALTHY=0
HEALTHY_PID=""
NEW_PID=""
DOWNGRADE_APPLY_OK=1
if [ -n "$DOWNGRADE_DB" ]; then
  DG_TMP="$DB.downgrade.$OLD_PID.tmp"
  rm -f "$DG_TMP" 2>/dev/null || true
  if [ -f "$DOWNGRADE_DB" ] && cp -f "$DOWNGRADE_DB" "$DG_TMP" 2>/dev/null; then
    rm -f "$DB-wal" "$DB-shm"
    if ! mv -f "$DG_TMP" "$DB" 2>/dev/null; then
      rm -f "$DG_TMP" 2>/dev/null || true
      DOWNGRADE_APPLY_OK=0
    fi
  else
    rm -f "$DG_TMP" 2>/dev/null || true
    DOWNGRADE_APPLY_OK=0
  fi
fi
if [ "$DOWNGRADE_APPLY_OK" = "1" ]; then
  "$BIN" "$@" >>"$LOG" 2>&1 </dev/null &
  NEW_PID=$!
  HEALTH_DEADLINE=$(( $(date +%s) + 15 ))
  DEAD_NO_LOCK=0
  while :; do
    if [ -n "$TGT_VER" ]; then
      PROBED_PID="$("$PROBE_BIN" --health-probe --ipc "$IPC" --expect-version "$TGT_VER" --exclude-pid "$OLD_PID" --print-pid 2>/dev/null)"
      if [ $? -eq 0 ] && [ -n "$PROBED_PID" ]; then
        HEALTHY=1
        HEALTHY_PID="$PROBED_PID"
        break
      fi
    fi
    if [ -n "$NEW_PID" ] && kill -0 "$NEW_PID" 2>/dev/null; then
      if [ -f "$READY" ] && grep -q "\"pid\": *$NEW_PID" "$READY" 2>/dev/null; then
        if "$PROBE_BIN" --health-probe --ipc "$IPC" --expect-pid "$NEW_PID" >/dev/null 2>&1; then
          HEALTHY=1
          HEALTHY_PID="$NEW_PID"
          break
        fi
      fi
    else
      if "$PROBE_BIN" --check-lock-free --data-dir "$DATA_DIR" >/dev/null 2>&1; then
        DEAD_NO_LOCK=$((DEAD_NO_LOCK+1))
        if [ $DEAD_NO_LOCK -ge 2 ]; then
          break
        fi
      else
        DEAD_NO_LOCK=0
      fi
    fi
    [ "$(date +%s)" -ge "$HEALTH_DEADLINE" ] && break
    sleep 0.2
  done
fi
NOW="$(date -u +"%Y-%m-%dT%H:%M:%SZ" 2>/dev/null || echo "")"
if [ "$HEALTHY" = "1" ]; then
  printf '{{"target":"local","phase":"completed","result":"ok","rolled_back":false,"previous_version":"%s","target_version":"%s","message":"Upgrade healthy (pid %s, IPC L0 Hello verified)","started_at":"%s","completed_at":"%s","db_backup_path":"%s","prev_binary_sha256":%s}}\n' "$PREV_VER" "$TGT_VER" "$HEALTHY_PID" "$STARTED" "$NOW" "$DB_BAK" "$PREV_SHA" > "$RESULT"
  exit 0
fi
if [ -n "$NEW_PID" ]; then
  kill "$NEW_PID" 2>/dev/null || true
  sleep 0.2
  kill -9 "$NEW_PID" 2>/dev/null || true
fi
ROLLBACK_ERR=""
HOLDER_PID="$("$PROBE_BIN" --check-lock-free --data-dir "$DATA_DIR" 2>/dev/null)"
if [ $? -ne 0 ]; then
  if [ -z "$HOLDER_PID" ]; then
    HOLDER_PID="$("$PROBE_BIN" --health-probe --ipc "$IPC" --print-pid 2>/dev/null || true)"
  fi
  if [ -n "$HOLDER_PID" ] && [ "$HOLDER_PID" != "$$" ]; then
    kill "$HOLDER_PID" 2>/dev/null || true
    STOP_DEADLINE=$(( $(date +%s) + 3 ))
    while [ "$(date +%s)" -lt "$STOP_DEADLINE" ]; do
      if "$PROBE_BIN" --check-lock-free --data-dir "$DATA_DIR" >/dev/null 2>&1; then
        break
      fi
      sleep 0.1
    done
    if ! "$PROBE_BIN" --check-lock-free --data-dir "$DATA_DIR" >/dev/null 2>&1; then
      kill -9 "$HOLDER_PID" 2>/dev/null || true
      sleep 0.3
    fi
  fi
fi
LOCK_STILL_HELD=1
LOCK_DEADLINE=$(( $(date +%s) + 5 ))
while :; do
  if "$PROBE_BIN" --check-lock-free --data-dir "$DATA_DIR" >/dev/null 2>&1; then
    LOCK_STILL_HELD=0
    break
  fi
  [ "$(date +%s)" -ge "$LOCK_DEADLINE" ] && break
  sleep 0.2
done
if [ "$LOCK_STILL_HELD" = "1" ]; then
  ROLLBACK_ERR="refusing rollback: tmated.lock is still held by a live process"
fi
if [ -z "$ROLLBACK_ERR" ] && [ -n "$DB_BAK" ] && [ ! -f "$DB_BAK" ]; then
  ROLLBACK_ERR="recorded DB backup missing"
fi
SWAPPED=""
if [ -z "$ROLLBACK_ERR" ]; then
  for f in {bins_list}; do
    if [ -f "$f.prev" ]; then
      d="$(dirname "$f")"
      n="$(basename "$f")"
      aside="$d/.$n.rollback-old.$OLD_PID"
      rm -f "$aside" 2>/dev/null || true
      HAD_LIVE=0
      if [ -f "$f" ]; then
        if ! mv -f "$f" "$aside" 2>/dev/null; then
          ROLLBACK_ERR="failed to rename live binary $f aside"
          break
        fi
        HAD_LIVE=1
      fi
      if ! mv -f "$f.prev" "$f" 2>/dev/null; then
        if [ "$HAD_LIVE" = "1" ] && [ -f "$aside" ]; then
          mv -f "$aside" "$f" 2>/dev/null || true
        fi
        ROLLBACK_ERR="failed to restore $f.prev"
        break
      fi
      SWAPPED="$f|$aside|$HAD_LIVE
$SWAPPED"
    fi
  done
fi
if [ -z "$ROLLBACK_ERR" ] && [ -n "$DB_BAK" ]; then
  DB_TMP="$DB.restore.$OLD_PID.tmp"
  rm -f "$DB_TMP" 2>/dev/null || true
  if cp -f "$DB_BAK" "$DB_TMP" 2>/dev/null; then
    rm -f "$DB-wal" "$DB-shm"
    if ! mv -f "$DB_TMP" "$DB" 2>/dev/null; then
      rm -f "$DB_TMP" 2>/dev/null || true
      ROLLBACK_ERR="failed to atomically replace DB from backup"
    fi
  else
    rm -f "$DB_TMP" 2>/dev/null || true
    ROLLBACK_ERR="failed to stage DB backup"
  fi
fi
if [ -n "$ROLLBACK_ERR" ]; then
  printf '%s' "$SWAPPED" | while IFS='|' read -r sf saside shad; do
    [ -n "$sf" ] || continue
    mv -f "$sf" "$sf.prev" 2>/dev/null || true
    if [ "$shad" = "1" ] && [ -f "$saside" ]; then
      mv -f "$saside" "$sf" 2>/dev/null || true
    fi
  done
else
  printf '%s' "$SWAPPED" | while IFS='|' read -r sf saside shad; do
    if [ "$shad" = "1" ] && [ -n "$saside" ]; then
      rm -f "$saside" 2>/dev/null || true
    fi
  done
fi
if [ "$LOCK_STILL_HELD" = "0" ]; then
  rm -f "$READY" "$BOOT_GUARD"
  "$BIN" "$@" >>"$LOG" 2>&1 </dev/null &
fi
if [ -z "$ROLLBACK_ERR" ]; then
  printf '{{"target":"local","phase":"rolled_back","result":"rolled_back","rolled_back":true,"previous_version":"%s","target_version":"%s","message":"Candidate failed health check; rolled back to previous binary and DB backup","started_at":"%s","completed_at":"%s","db_backup_path":"%s"}}\n' "$PREV_VER" "$TGT_VER" "$STARTED" "$NOW" "$DB_BAK" > "$RESULT"
else
  printf '{{"target":"local","phase":"rollback_failed","result":"error","rolled_back":false,"previous_version":"%s","target_version":"%s","message":"Candidate failed health check; rollback error: %s","started_at":"%s","completed_at":"%s","db_backup_path":"%s"}}\n' "$PREV_VER" "$TGT_VER" "$ROLLBACK_ERR" "$STARTED" "$NOW" "$DB_BAK" > "$RESULT"
fi
"#,
                    old_pid = old_pid,
                    bin = sh_escape(&bin_str),
                    data_dir = sh_escape(&data_dir.to_string_lossy()),
                    in_progress = sh_escape(&in_progress_path.to_string_lossy()),
                    log = sh_escape(&log_path_s),
                    ipc = sh_escape(&ipc_endpoint),
                    ready = sh_escape(&ready_path.to_string_lossy()),
                    boot_guard = sh_escape(&boot_guard_path.to_string_lossy()),
                    result = sh_escape(&result_path.to_string_lossy()),
                    db = sh_escape(&db_path.to_string_lossy()),
                    db_bak = sh_escape(&db_backup_s),
                    downgrade_db = sh_escape(&downgrade_db_s),
                    prev_ver = sh_escape(&prev_ver_s),
                    tgt_ver = sh_escape(&target_ver_s),
                    started = sh_escape(&started_at),
                    prev_sha = sh_escape(&prev_sha_json),
                    bins_list = bins_list,
                );
                let (log_out, log_err) = crate::logging::open_daemon_log_stdio(&data_dir);
                let mut cmd = std::process::Command::new("sh");
                cmd.arg("-c").arg(&script).arg("tmated-upgrade-helper");
                for a in &orig_args {
                    cmd.arg(a);
                }
                cmd.stdin(Stdio::null()).stdout(log_out).stderr(log_err);
                match cmd.spawn() {
                    Ok(child) => {
                        write_upgrade_in_progress_marker(
                            &data_dir,
                            child.id(),
                            old_pid,
                            &target_ver_s,
                        );
                    }
                    Err(e) => {
                        tracing::error!("failed to spawn detached upgrade helper: {e}");
                        return;
                    }
                }
            }

            #[cfg(windows)]
            {
                let ps_esc = |s: &str| s.replace('\'', "''");
                let ps_prev_sha_entries = prev_binary_sha256
                    .iter()
                    .map(|(k, v)| format!("'{}'='{}'", ps_esc(k), ps_esc(v)))
                    .collect::<Vec<_>>()
                    .join("; ");
                let ps_arg_line = ps_esc(&join_windows_cmdline_args(&orig_args));
                let ps_bins_array = swapped_bins
                    .iter()
                    .map(|b| format!("'{}'", ps_esc(&install_dir.join(b).to_string_lossy())))
                    .collect::<Vec<_>>()
                    .join(",");
                let db_backup_s = db_backup_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let downgrade_db_s = downgrade_db_source
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let script = format!(
                    "$oldPid = {old_pid}\n\
                     $bin = '{bin}'\n\
                     $probeBin = $bin + '.prev'\n\
                     if (-not (Test-Path -LiteralPath $probeBin)) {{ $probeBin = $bin }}\n\
                     $dataDir = '{data_dir}'\n\
                     $inProgress = '{in_progress}'\n\
                     $ipc = '{ipc}'\n\
                     $argLine = '{arg_line}'\n\
                     $ready = '{ready}'\n\
                     $bootGuard = '{boot_guard}'\n\
                     $result = '{result}'\n\
                     $db = '{db}'\n\
                     $dbBak = '{db_bak}'\n\
                     $downgradeDb = '{downgrade_db}'\n\
                     $prevVer = '{prev_ver}'\n\
                     $tgtVer = '{tgt_ver}'\n\
                     $started = '{started}'\n\
                     $prevSha = @{{ {prev_sha} }}\n\
                     $bins = @({bins})\n\
                     function Start-TmatedDetached($exePath, $argsStr) {{\n\
                       $psi = New-Object System.Diagnostics.ProcessStartInfo\n\
                       $psi.FileName = $exePath\n\
                       $psi.Arguments = $argsStr\n\
                       $psi.UseShellExecute = $false\n\
                       $psi.CreateNoWindow = $true\n\
                       return [System.Diagnostics.Process]::Start($psi)\n\
                     }}\n\
                     function Invoke-TmatedProbe($exePath, $argList) {{\n\
                       try {{\n\
                         $psi = New-Object System.Diagnostics.ProcessStartInfo\n\
                         $psi.FileName = $exePath\n\
                         $psi.Arguments = (($argList | ForEach-Object {{\n\
                           $s = [string]$_\n\
                           if ($s -match '[\\s\"]') {{ '\"' + ($s -replace '\"', '\\\"') + '\"' }} else {{ $s }}\n\
                         }}) -join ' ')\n\
                         $psi.UseShellExecute = $false\n\
                         $psi.CreateNoWindow = $true\n\
                         $psi.RedirectStandardOutput = $true\n\
                         $psi.RedirectStandardError = $true\n\
                         $p = [System.Diagnostics.Process]::Start($psi)\n\
                         $errTask = $p.StandardError.ReadToEndAsync()\n\
                         $out = $p.StandardOutput.ReadToEnd()\n\
                         $null = $errTask.GetAwaiter().GetResult()\n\
                         $p.WaitForExit()\n\
                         return @{{ ExitCode = $p.ExitCode; Stdout = $out.Trim() }}\n\
                       }} catch {{\n\
                         return @{{ ExitCode = 1; Stdout = '' }}\n\
                       }}\n\
                     }}\n\
                     function Write-JsonNoBom($path, $obj) {{\n\
                       $json = $obj | ConvertTo-Json -Compress\n\
                       [System.IO.File]::WriteAllText($path, $json, [System.Text.UTF8Encoding]::new($false))\n\
                     }}\n\
                     try {{\n\
                     Wait-Process -Id $oldPid -Timeout 5 -ErrorAction SilentlyContinue\n\
                     Start-Sleep -Milliseconds 150\n\
                     Remove-Item -LiteralPath $ready -Force -ErrorAction SilentlyContinue\n\
                     $downgradeOk = $true\n\
                     if ($downgradeDb) {{\n\
                       $dgTmp = $db + '.downgrade.' + $oldPid + '.tmp'\n\
                       Remove-Item -LiteralPath $dgTmp -Force -ErrorAction SilentlyContinue\n\
                       try {{\n\
                         if (-not (Test-Path -LiteralPath $downgradeDb)) {{ throw 'missing downgrade backup' }}\n\
                         Copy-Item -LiteralPath $downgradeDb -Destination $dgTmp -Force -ErrorAction Stop\n\
                         Remove-Item -LiteralPath ($db + '-wal') -Force -ErrorAction SilentlyContinue\n\
                         Remove-Item -LiteralPath ($db + '-shm') -Force -ErrorAction SilentlyContinue\n\
                         Move-Item -LiteralPath $dgTmp -Destination $db -Force -ErrorAction Stop\n\
                       }} catch {{\n\
                         Remove-Item -LiteralPath $dgTmp -Force -ErrorAction SilentlyContinue\n\
                         $downgradeOk = $false\n\
                       }}\n\
                     }}\n\
                     $proc = $null\n\
                     if ($downgradeOk) {{\n\
                       try {{ $proc = Start-TmatedDetached $bin $argLine }} catch {{ $proc = $null }}\n\
                     }}\n\
                     $healthy = $false\n\
                     $healthyPid = ''\n\
                     if ($downgradeOk) {{\n\
                       $deadNoLock = 0\n\
                       $probeDeadline = [DateTime]::UtcNow.AddSeconds(15)\n\
                       while ([DateTime]::UtcNow -lt $probeDeadline) {{\n\
                         if ($tgtVer) {{\n\
                           $pr = Invoke-TmatedProbe $probeBin @('--health-probe', '--ipc', $ipc, '--expect-version', $tgtVer, '--exclude-pid', [string]$oldPid, '--print-pid')\n\
                           if ($pr.ExitCode -eq 0 -and $pr.Stdout) {{ $healthy = $true; $healthyPid = $pr.Stdout; break }}\n\
                         }}\n\
                         if ($proc -and (-not $proc.HasExited)) {{\n\
                           if (Test-Path -LiteralPath $ready) {{\n\
                             try {{\n\
                               $j = Get-Content -LiteralPath $ready -Raw | ConvertFrom-Json\n\
                               if ($j.pid -eq $proc.Id) {{\n\
                                 $pr2 = Invoke-TmatedProbe $probeBin @('--health-probe', '--ipc', $ipc, '--expect-pid', [string]$proc.Id)\n\
                                 if ($pr2.ExitCode -eq 0) {{ $healthy = $true; $healthyPid = [string]$proc.Id; break }}\n\
                               }}\n\
                             }} catch {{}}\n\
                           }}\n\
                         }} else {{\n\
                           $lk = Invoke-TmatedProbe $probeBin @('--check-lock-free', '--data-dir', $dataDir)\n\
                           if ($lk.ExitCode -eq 0) {{\n\
                             $deadNoLock++\n\
                             if ($deadNoLock -ge 2) {{ break }}\n\
                           }} else {{\n\
                             $deadNoLock = 0\n\
                           }}\n\
                         }}\n\
                         Start-Sleep -Milliseconds 200\n\
                       }}\n\
                     }}\n\
                     $now = (Get-Date).ToUniversalTime().ToString('o')\n\
                     if ($healthy) {{\n\
                       Write-JsonNoBom $result @{{ target='local'; phase='completed'; result='ok'; rolled_back=$false; previous_version=$prevVer; target_version=$tgtVer; message=('Upgrade healthy (pid ' + $healthyPid + ', IPC L0 Hello verified)'); started_at=$started; completed_at=$now; db_backup_path=$dbBak; prev_binary_sha256=$prevSha }}\n\
                       exit 0\n\
                     }}\n\
                     if ($proc -and (-not $proc.HasExited)) {{ Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 200 }}\n\
                     $lkCheck = Invoke-TmatedProbe $probeBin @('--check-lock-free', '--data-dir', $dataDir)\n\
                     if ($lkCheck.ExitCode -ne 0) {{\n\
                       $holderPid = $lkCheck.Stdout\n\
                       if (-not $holderPid) {{\n\
                         $holderPid = (Invoke-TmatedProbe $probeBin @('--health-probe', '--ipc', $ipc, '--print-pid')).Stdout\n\
                       }}\n\
                       if ($holderPid -and ([int]$holderPid -ne $PID)) {{\n\
                         Stop-Process -Id ([int]$holderPid) -ErrorAction SilentlyContinue\n\
                         $stopDeadline = [DateTime]::UtcNow.AddSeconds(3)\n\
                         while ([DateTime]::UtcNow -lt $stopDeadline) {{\n\
                           if ((Invoke-TmatedProbe $probeBin @('--check-lock-free', '--data-dir', $dataDir)).ExitCode -eq 0) {{ break }}\n\
                           Start-Sleep -Milliseconds 100\n\
                         }}\n\
                         if ((Invoke-TmatedProbe $probeBin @('--check-lock-free', '--data-dir', $dataDir)).ExitCode -ne 0) {{\n\
                           Stop-Process -Id ([int]$holderPid) -Force -ErrorAction SilentlyContinue\n\
                           Start-Sleep -Milliseconds 300\n\
                         }}\n\
                       }}\n\
                     }}\n\
                     $lockStillHeld = $true\n\
                     $lockDeadline = [DateTime]::UtcNow.AddSeconds(5)\n\
                     while ($true) {{\n\
                       if ((Invoke-TmatedProbe $probeBin @('--check-lock-free', '--data-dir', $dataDir)).ExitCode -eq 0) {{ $lockStillHeld = $false; break }}\n\
                       if ([DateTime]::UtcNow -ge $lockDeadline) {{ break }}\n\
                       Start-Sleep -Milliseconds 200\n\
                     }}\n\
                     $rbErr = $null\n\
                     $swapped = New-Object System.Collections.ArrayList\n\
                     try {{\n\
                       if ($lockStillHeld) {{ throw 'refusing rollback: tmated.lock is still held by a live process' }}\n\
                       if ($dbBak -and (-not (Test-Path -LiteralPath $dbBak))) {{ throw ('Recorded DB backup missing: ' + $dbBak) }}\n\
                       foreach ($f in $bins) {{\n\
                         $p = $f + '.prev'\n\
                         if (Test-Path -LiteralPath $p) {{\n\
                           $dir = [System.IO.Path]::GetDirectoryName($f)\n\
                           $name = [System.IO.Path]::GetFileName($f)\n\
                           $aside = Join-Path $dir ('.' + $name + '.rollback-old.' + $oldPid)\n\
                           if (Test-Path -LiteralPath $aside) {{ Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue }}\n\
                           $movedLive = $false\n\
                           if (Test-Path -LiteralPath $f) {{\n\
                             Move-Item -LiteralPath $f -Destination $aside -Force -ErrorAction Stop\n\
                             $movedLive = $true\n\
                           }}\n\
                           try {{\n\
                             Move-Item -LiteralPath $p -Destination $f -Force -ErrorAction Stop\n\
                           }} catch {{\n\
                             if ($movedLive -and (Test-Path -LiteralPath $aside)) {{ Move-Item -LiteralPath $aside -Destination $f -Force -ErrorAction SilentlyContinue }}\n\
                             throw\n\
                           }}\n\
                           [void]$swapped.Add(@{{ Live=$f; Prev=$p; Aside=$aside; HadLive=$movedLive }})\n\
                         }}\n\
                       }}\n\
                       if ($dbBak) {{\n\
                         $dbTmp = $db + '.restore.' + $oldPid + '.tmp'\n\
                         Remove-Item -LiteralPath $dbTmp -Force -ErrorAction SilentlyContinue\n\
                         try {{\n\
                           Copy-Item -LiteralPath $dbBak -Destination $dbTmp -Force -ErrorAction Stop\n\
                           Remove-Item -LiteralPath ($db + '-wal') -Force -ErrorAction SilentlyContinue\n\
                           Remove-Item -LiteralPath ($db + '-shm') -Force -ErrorAction SilentlyContinue\n\
                           Move-Item -LiteralPath $dbTmp -Destination $db -Force -ErrorAction Stop\n\
                         }} catch {{\n\
                           Remove-Item -LiteralPath $dbTmp -Force -ErrorAction SilentlyContinue\n\
                           throw\n\
                         }}\n\
                       }}\n\
                       foreach ($s in $swapped) {{\n\
                         if ($s.HadLive -and (Test-Path -LiteralPath $s.Aside)) {{ Remove-Item -LiteralPath $s.Aside -Force -ErrorAction SilentlyContinue }}\n\
                       }}\n\
                     }} catch {{\n\
                       $rbErr = $_.Exception.Message\n\
                       for ($idx = $swapped.Count - 1; $idx -ge 0; $idx--) {{\n\
                         $s = $swapped[$idx]\n\
                         if (Test-Path -LiteralPath $s.Live) {{ Move-Item -LiteralPath $s.Live -Destination $s.Prev -Force -ErrorAction SilentlyContinue }}\n\
                         if ($s.HadLive -and (Test-Path -LiteralPath $s.Aside)) {{ Move-Item -LiteralPath $s.Aside -Destination $s.Live -Force -ErrorAction SilentlyContinue }}\n\
                       }}\n\
                     }}\n\
                     if (-not $lockStillHeld) {{\n\
                       Remove-Item -LiteralPath $ready -Force -ErrorAction SilentlyContinue\n\
                       Remove-Item -LiteralPath $bootGuard -Force -ErrorAction SilentlyContinue\n\
                       [void](Start-TmatedDetached $bin $argLine)\n\
                     }}\n\
                     if (-not $rbErr) {{\n\
                       Write-JsonNoBom $result @{{ target='local'; phase='rolled_back'; result='rolled_back'; rolled_back=$true; previous_version=$prevVer; target_version=$tgtVer; message='Candidate failed health check; rolled back to previous binary and DB backup'; started_at=$started; completed_at=$now; db_backup_path=$dbBak }}\n\
                     }} else {{\n\
                       Write-JsonNoBom $result @{{ target='local'; phase='rollback_failed'; result='error'; rolled_back=$false; previous_version=$prevVer; target_version=$tgtVer; message=('Candidate failed health check; rollback error: ' + $rbErr); started_at=$started; completed_at=$now; db_backup_path=$dbBak }}\n\
                     }}\n\
                     }} finally {{\n\
                       Remove-Item -LiteralPath $inProgress -Force -ErrorAction SilentlyContinue\n\
                     }}\n",
                    old_pid = old_pid,
                    bin = ps_esc(&bin_str),
                    data_dir = ps_esc(&data_dir.to_string_lossy()),
                    in_progress = ps_esc(&in_progress_path.to_string_lossy()),
                    ipc = ps_esc(&ipc_endpoint),
                    arg_line = ps_arg_line,
                    ready = ps_esc(&ready_path.to_string_lossy()),
                    boot_guard = ps_esc(&boot_guard_path.to_string_lossy()),
                    result = ps_esc(&result_path.to_string_lossy()),
                    db = ps_esc(&db_path.to_string_lossy()),
                    db_bak = ps_esc(&db_backup_s),
                    downgrade_db = ps_esc(&downgrade_db_s),
                    prev_ver = ps_esc(&prev_ver_s),
                    tgt_ver = ps_esc(&target_ver_s),
                    started = ps_esc(&started_at),
                    prev_sha = ps_prev_sha_entries,
                    bins = ps_bins_array,
                );
                let helper_ps1 = data_dir.join(format!(".upgrade-helper-{old_pid}.ps1"));
                if let Err(e) = std::fs::write(&helper_ps1, &script) {
                    tracing::error!("failed to write upgrade helper script: {e}");
                    return;
                }
                let (log_out, log_err) = crate::logging::open_daemon_log_stdio(&data_dir);
                let mut cmd = hidden_command("powershell");
                cmd.args([
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-WindowStyle",
                    "Hidden",
                    "-File",
                ])
                .arg(&helper_ps1)
                .stdin(Stdio::null())
                .stdout(log_out)
                .stderr(log_err);
                match cmd.spawn() {
                    Ok(child) => {
                        write_upgrade_in_progress_marker(
                            &data_dir,
                            child.id(),
                            old_pid,
                            &target_ver_s,
                        );
                    }
                    Err(e) => {
                        tracing::error!("failed to spawn detached upgrade helper: {e}");
                        return;
                    }
                }
            }
            let _ = shutdown_tx.send(true);
        });
    }

    /// V1: Detached rollback helper — waits for the running `tmated` PID to exit (closing the
    /// live SQLite WAL store) BEFORE restoring the exact recorded DB backup and swapping `*.prev`
    /// binaries back in-place, then relaunches `tmated` and writes `upgrade-result.json`.
    pub(crate) fn schedule_detached_rollback(
        &self,
        tmated_bin: PathBuf,
        install_dir: PathBuf,
        rollback_bins: Vec<String>,
        db_backup_path: Option<PathBuf>,
        target_ver: Option<String>,
    ) {
        let shutdown_tx = self.shutdown_tx.clone();
        let orig_args = self.build_self_restart_args();
        let data_dir = self.config.data_dir.clone();
        let ipc_endpoint = self.config.ipc_endpoint.clone();
        let ready_path = data_dir.join("daemon-ready.json");
        let result_path = self.upgrade_result_path();
        let db_path = data_dir.join("tmated.db");
        let started_at = Utc::now().to_rfc3339();
        let prev_ver_s = DAEMON_VERSION.to_string();
        let target_ver_s = target_ver.unwrap_or_default();

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let old_pid = std::process::id();
            let bin_str = tmated_bin.to_string_lossy().to_string();
            let db_backup_s = db_backup_path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let in_progress_path =
                data_dir.join(tmate_protocol::platform::UPGRADE_IN_PROGRESS_FILENAME);

            #[cfg(unix)]
            {
                let sh_escape = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
                let bins_list = rollback_bins
                    .iter()
                    .map(|b| sh_escape(&install_dir.join(b).to_string_lossy()))
                    .collect::<Vec<_>>()
                    .join(" ");
                let log_path_s = crate::logging::daemon_log_path(&data_dir)
                    .to_string_lossy()
                    .to_string();
                let script = format!(
                    r#"
OLD_PID={old_pid}
BIN={bin}
DATA_DIR={data_dir}
IPC={ipc}
IN_PROGRESS={in_progress}
LOG={log}
READY={ready}
RESULT={result}
DB={db}
DB_BAK={db_bak}
PREV_VER={prev_ver}
TGT_VER={tgt_ver}
STARTED={started}
trap 'rm -f "$IN_PROGRESS" 2>/dev/null || true' EXIT
i=0
while kill -0 "$OLD_PID" 2>/dev/null && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
ERR=""
HOLDER_PID="$("$BIN" --check-lock-free --data-dir "$DATA_DIR" 2>/dev/null)"
if [ $? -ne 0 ]; then
  if [ -z "$HOLDER_PID" ]; then
    HOLDER_PID="$("$BIN" --health-probe --ipc "$IPC" --print-pid 2>/dev/null || true)"
  fi
  if [ -n "$HOLDER_PID" ] && [ "$HOLDER_PID" != "$$" ]; then
    kill "$HOLDER_PID" 2>/dev/null || true
    STOP_DEADLINE=$(( $(date +%s) + 3 ))
    while [ "$(date +%s)" -lt "$STOP_DEADLINE" ]; do
      if "$BIN" --check-lock-free --data-dir "$DATA_DIR" >/dev/null 2>&1; then
        break
      fi
      sleep 0.1
    done
    if ! "$BIN" --check-lock-free --data-dir "$DATA_DIR" >/dev/null 2>&1; then
      kill -9 "$HOLDER_PID" 2>/dev/null || true
      sleep 0.3
    fi
  fi
fi
LOCK_STILL_HELD=1
LOCK_DEADLINE=$(( $(date +%s) + 5 ))
while :; do
  if "$BIN" --check-lock-free --data-dir "$DATA_DIR" >/dev/null 2>&1; then
    LOCK_STILL_HELD=0
    break
  fi
  [ "$(date +%s)" -ge "$LOCK_DEADLINE" ] && break
  sleep 0.2
done
if [ "$LOCK_STILL_HELD" = "1" ]; then
  ERR="refusing rollback: tmated.lock is still held by a live process"
fi
if [ -z "$ERR" ] && [ -n "$DB_BAK" ] && [ ! -f "$DB_BAK" ]; then
  ERR="recorded DB backup missing"
fi
SWAPPED=""
if [ -z "$ERR" ]; then
  for f in {bins_list}; do
    if [ -f "$f.prev" ]; then
      d="$(dirname "$f")"
      n="$(basename "$f")"
      aside="$d/.$n.rollback-old.$OLD_PID"
      rm -f "$aside" 2>/dev/null || true
      HAD_LIVE=0
      if [ -f "$f" ]; then
        if ! mv -f "$f" "$aside" 2>/dev/null; then
          ERR="failed to rename live binary $f aside"
          break
        fi
        HAD_LIVE=1
      fi
      if ! mv -f "$f.prev" "$f" 2>/dev/null; then
        if [ "$HAD_LIVE" = "1" ] && [ -f "$aside" ]; then
          mv -f "$aside" "$f" 2>/dev/null || true
        fi
        ERR="failed to restore $f.prev"
        break
      fi
      SWAPPED="$f|$aside|$HAD_LIVE
$SWAPPED"
    fi
  done
fi
if [ -z "$ERR" ] && [ -n "$DB_BAK" ]; then
  rm -f "$DB-wal" "$DB-shm"
  if ! cp -f "$DB_BAK" "$DB" 2>/dev/null; then
    ERR="failed to restore DB backup"
  fi
fi
if [ -n "$ERR" ]; then
  printf '%s' "$SWAPPED" | while IFS='|' read -r sf saside shad; do
    [ -n "$sf" ] || continue
    mv -f "$sf" "$sf.prev" 2>/dev/null || true
    if [ "$shad" = "1" ] && [ -f "$saside" ]; then
      mv -f "$saside" "$sf" 2>/dev/null || true
    fi
  done
else
  printf '%s' "$SWAPPED" | while IFS='|' read -r sf saside shad; do
    if [ "$shad" = "1" ] && [ -n "$saside" ]; then
      rm -f "$saside" 2>/dev/null || true
    fi
  done
fi
if [ "$LOCK_STILL_HELD" = "0" ]; then
  rm -f "$READY"
  "$BIN" "$@" >>"$LOG" 2>&1 </dev/null &
fi
NOW="$(date -u +"%Y-%m-%dT%H:%M:%SZ" 2>/dev/null || echo "")"
if [ -z "$ERR" ]; then
  printf '{{"target":"local","phase":"rolled_back","result":"rolled_back","rolled_back":true,"previous_version":"%s","target_version":"%s","message":"Rolled back binaries and recorded DB backup after clean shutdown","started_at":"%s","completed_at":"%s","db_backup_path":"%s"}}\n' "$PREV_VER" "$TGT_VER" "$STARTED" "$NOW" "$DB_BAK" > "$RESULT"
else
  printf '{{"target":"local","phase":"rollback_failed","result":"error","rolled_back":false,"previous_version":"%s","target_version":"%s","message":"Rollback error: %s","started_at":"%s","completed_at":"%s","db_backup_path":"%s"}}\n' "$PREV_VER" "$TGT_VER" "$ERR" "$STARTED" "$NOW" "$DB_BAK" > "$RESULT"
fi
"#,
                    old_pid = old_pid,
                    bin = sh_escape(&bin_str),
                    data_dir = sh_escape(&data_dir.to_string_lossy()),
                    ipc = sh_escape(&ipc_endpoint),
                    in_progress = sh_escape(&in_progress_path.to_string_lossy()),
                    log = sh_escape(&log_path_s),
                    ready = sh_escape(&ready_path.to_string_lossy()),
                    result = sh_escape(&result_path.to_string_lossy()),
                    db = sh_escape(&db_path.to_string_lossy()),
                    db_bak = sh_escape(&db_backup_s),
                    prev_ver = sh_escape(&prev_ver_s),
                    tgt_ver = sh_escape(&target_ver_s),
                    started = sh_escape(&started_at),
                    bins_list = bins_list,
                );
                let (log_out, log_err) = crate::logging::open_daemon_log_stdio(&data_dir);
                let mut cmd = std::process::Command::new("sh");
                cmd.arg("-c").arg(&script).arg("tmated-rollback-helper");
                for a in &orig_args {
                    cmd.arg(a);
                }
                cmd.stdin(Stdio::null()).stdout(log_out).stderr(log_err);
                match cmd.spawn() {
                    Ok(child) => {
                        write_upgrade_in_progress_marker(
                            &data_dir,
                            child.id(),
                            old_pid,
                            &target_ver_s,
                        );
                    }
                    Err(e) => {
                        tracing::error!("failed to spawn detached rollback helper: {e}");
                        return;
                    }
                }
            }

            #[cfg(windows)]
            {
                let ps_esc = |s: &str| s.replace('\'', "''");
                let ps_arg_line = ps_esc(&join_windows_cmdline_args(&orig_args));
                let ps_bins_array = rollback_bins
                    .iter()
                    .map(|b| format!("'{}'", ps_esc(&install_dir.join(b).to_string_lossy())))
                    .collect::<Vec<_>>()
                    .join(",");
                let script = format!(
                    "$oldPid = {old_pid}\n\
                     $bin = '{bin}'\n\
                     $dataDir = '{data_dir}'\n\
                     $ipc = '{ipc}'\n\
                     $inProgress = '{in_progress}'\n\
                     $argLine = '{arg_line}'\n\
                     $ready = '{ready}'\n\
                     $result = '{result}'\n\
                     $db = '{db}'\n\
                     $dbBak = '{db_bak}'\n\
                     $prevVer = '{prev_ver}'\n\
                     $tgtVer = '{tgt_ver}'\n\
                     $started = '{started}'\n\
                     $bins = @({bins})\n\
                     function Invoke-TmatedProbe($exePath, $argList) {{\n\
                       try {{\n\
                         $psi = New-Object System.Diagnostics.ProcessStartInfo\n\
                         $psi.FileName = $exePath\n\
                         $psi.Arguments = (($argList | ForEach-Object {{\n\
                           $s = [string]$_\n\
                           if ($s -match '[\\s\"]') {{ '\"' + ($s -replace '\"', '\\\"') + '\"' }} else {{ $s }}\n\
                         }}) -join ' ')\n\
                         $psi.UseShellExecute = $false\n\
                         $psi.CreateNoWindow = $true\n\
                         $psi.RedirectStandardOutput = $true\n\
                         $psi.RedirectStandardError = $true\n\
                         $p = [System.Diagnostics.Process]::Start($psi)\n\
                         $errTask = $p.StandardError.ReadToEndAsync()\n\
                         $out = $p.StandardOutput.ReadToEnd()\n\
                         $null = $errTask.GetAwaiter().GetResult()\n\
                         $p.WaitForExit()\n\
                         return @{{ ExitCode = $p.ExitCode; Stdout = $out.Trim() }}\n\
                       }} catch {{\n\
                         return @{{ ExitCode = 1; Stdout = '' }}\n\
                       }}\n\
                     }}\n\
                     try {{\n\
                     Wait-Process -Id $oldPid -Timeout 5 -ErrorAction SilentlyContinue\n\
                     Start-Sleep -Milliseconds 150\n\
                     $lkCheck = Invoke-TmatedProbe $bin @('--check-lock-free', '--data-dir', $dataDir)\n\
                     if ($lkCheck.ExitCode -ne 0) {{\n\
                       $holderPid = $lkCheck.Stdout\n\
                       if (-not $holderPid) {{\n\
                         $holderPid = (Invoke-TmatedProbe $bin @('--health-probe', '--ipc', $ipc, '--print-pid')).Stdout\n\
                       }}\n\
                       if ($holderPid -and ([int]$holderPid -ne $PID)) {{\n\
                         Stop-Process -Id ([int]$holderPid) -ErrorAction SilentlyContinue\n\
                         $stopDeadline = [DateTime]::UtcNow.AddSeconds(3)\n\
                         while ([DateTime]::UtcNow -lt $stopDeadline) {{\n\
                           if ((Invoke-TmatedProbe $bin @('--check-lock-free', '--data-dir', $dataDir)).ExitCode -eq 0) {{ break }}\n\
                           Start-Sleep -Milliseconds 100\n\
                         }}\n\
                         if ((Invoke-TmatedProbe $bin @('--check-lock-free', '--data-dir', $dataDir)).ExitCode -ne 0) {{\n\
                           Stop-Process -Id ([int]$holderPid) -Force -ErrorAction SilentlyContinue\n\
                           Start-Sleep -Milliseconds 300\n\
                         }}\n\
                       }}\n\
                     }}\n\
                     $lockStillHeld = $true\n\
                     $lockDeadline = [DateTime]::UtcNow.AddSeconds(5)\n\
                     while ($true) {{\n\
                       if ((Invoke-TmatedProbe $bin @('--check-lock-free', '--data-dir', $dataDir)).ExitCode -eq 0) {{ $lockStillHeld = $false; break }}\n\
                       if ([DateTime]::UtcNow -ge $lockDeadline) {{ break }}\n\
                       Start-Sleep -Milliseconds 200\n\
                     }}\n\
                     $err = $null\n\
                     $swapped = New-Object System.Collections.ArrayList\n\
                     try {{\n\
                       if ($lockStillHeld) {{ throw 'refusing rollback: tmated.lock is still held by a live process' }}\n\
                       if ($dbBak -and (-not (Test-Path -LiteralPath $dbBak))) {{ throw ('Recorded DB backup missing: ' + $dbBak) }}\n\
                       foreach ($f in $bins) {{\n\
                         $p = $f + '.prev'\n\
                         if (Test-Path -LiteralPath $p) {{\n\
                           $dir = [System.IO.Path]::GetDirectoryName($f)\n\
                           $name = [System.IO.Path]::GetFileName($f)\n\
                           $aside = Join-Path $dir ('.' + $name + '.rollback-old.' + $oldPid)\n\
                           if (Test-Path -LiteralPath $aside) {{ Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue }}\n\
                           $movedLive = $false\n\
                           if (Test-Path -LiteralPath $f) {{\n\
                             Move-Item -LiteralPath $f -Destination $aside -Force -ErrorAction Stop\n\
                             $movedLive = $true\n\
                           }}\n\
                           try {{\n\
                             Move-Item -LiteralPath $p -Destination $f -Force -ErrorAction Stop\n\
                           }} catch {{\n\
                             if ($movedLive -and (Test-Path -LiteralPath $aside)) {{ Move-Item -LiteralPath $aside -Destination $f -Force -ErrorAction SilentlyContinue }}\n\
                             throw\n\
                           }}\n\
                           [void]$swapped.Add(@{{ Live=$f; Prev=$p; Aside=$aside; HadLive=$movedLive }})\n\
                         }}\n\
                       }}\n\
                       if ($dbBak) {{\n\
                         Remove-Item -LiteralPath ($db + '-wal') -Force -ErrorAction SilentlyContinue\n\
                         Remove-Item -LiteralPath ($db + '-shm') -Force -ErrorAction SilentlyContinue\n\
                         Copy-Item -LiteralPath $dbBak -Destination $db -Force -ErrorAction Stop\n\
                       }}\n\
                       foreach ($s in $swapped) {{\n\
                         if ($s.HadLive -and (Test-Path -LiteralPath $s.Aside)) {{ Remove-Item -LiteralPath $s.Aside -Force -ErrorAction SilentlyContinue }}\n\
                       }}\n\
                     }} catch {{\n\
                       $err = $_.Exception.Message\n\
                       for ($idx = $swapped.Count - 1; $idx -ge 0; $idx--) {{\n\
                         $s = $swapped[$idx]\n\
                         if (Test-Path -LiteralPath $s.Live) {{ Move-Item -LiteralPath $s.Live -Destination $s.Prev -Force -ErrorAction SilentlyContinue }}\n\
                         if ($s.HadLive -and (Test-Path -LiteralPath $s.Aside)) {{ Move-Item -LiteralPath $s.Aside -Destination $s.Live -Force -ErrorAction SilentlyContinue }}\n\
                       }}\n\
                     }}\n\
                     if (-not $lockStillHeld) {{\n\
                       Remove-Item -LiteralPath $ready -Force -ErrorAction SilentlyContinue\n\
                       $psi = New-Object System.Diagnostics.ProcessStartInfo\n\
                       $psi.FileName = $bin\n\
                       $psi.Arguments = $argLine\n\
                       $psi.UseShellExecute = $false\n\
                       $psi.CreateNoWindow = $true\n\
                       [void][System.Diagnostics.Process]::Start($psi)\n\
                     }}\n\
                     $now = (Get-Date).ToUniversalTime().ToString('o')\n\
                     if (-not $err) {{\n\
                       $obj = @{{ target='local'; phase='rolled_back'; result='rolled_back'; rolled_back=$true; previous_version=$prevVer; target_version=$tgtVer; message='Rolled back binaries and recorded DB backup after clean shutdown'; started_at=$started; completed_at=$now; db_backup_path=$dbBak }}\n\
                     }} else {{\n\
                       $obj = @{{ target='local'; phase='rollback_failed'; result='error'; rolled_back=$false; previous_version=$prevVer; target_version=$tgtVer; message=('Rollback error: ' + $err); started_at=$started; completed_at=$now; db_backup_path=$dbBak }}\n\
                     }}\n\
                     [System.IO.File]::WriteAllText($result, ($obj | ConvertTo-Json -Compress), [System.Text.UTF8Encoding]::new($false))\n\
                     }} finally {{\n\
                       Remove-Item -LiteralPath $inProgress -Force -ErrorAction SilentlyContinue\n\
                     }}\n",
                    old_pid = old_pid,
                    bin = ps_esc(&bin_str),
                    data_dir = ps_esc(&data_dir.to_string_lossy()),
                    ipc = ps_esc(&ipc_endpoint),
                    in_progress = ps_esc(&in_progress_path.to_string_lossy()),
                    arg_line = ps_arg_line,
                    ready = ps_esc(&ready_path.to_string_lossy()),
                    result = ps_esc(&result_path.to_string_lossy()),
                    db = ps_esc(&db_path.to_string_lossy()),
                    db_bak = ps_esc(&db_backup_s),
                    prev_ver = ps_esc(&prev_ver_s),
                    tgt_ver = ps_esc(&target_ver_s),
                    started = ps_esc(&started_at),
                    bins = ps_bins_array,
                );
                let helper_ps1 = data_dir.join(format!(".rollback-helper-{old_pid}.ps1"));
                if let Err(e) = std::fs::write(&helper_ps1, &script) {
                    tracing::error!("failed to write rollback helper script: {e}");
                    return;
                }
                let (log_out, log_err) = crate::logging::open_daemon_log_stdio(&data_dir);
                let mut cmd = hidden_command("powershell");
                cmd.args([
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-WindowStyle",
                    "Hidden",
                    "-File",
                ])
                .arg(&helper_ps1)
                .stdin(Stdio::null())
                .stdout(log_out)
                .stderr(log_err);
                match cmd.spawn() {
                    Ok(child) => {
                        write_upgrade_in_progress_marker(
                            &data_dir,
                            child.id(),
                            old_pid,
                            &target_ver_s,
                        );
                    }
                    Err(e) => {
                        tracing::error!("failed to spawn detached rollback helper: {e}");
                        return;
                    }
                }
            }
            let _ = shutdown_tx.send(true);
        });
    }

    pub(crate) fn handle_stage_binary_chunk(
        &self,
        transfer_id: String,
        binary_name: String,
        offset: u64,
        total_size: u64,
        data: Vec<u8>,
    ) -> MeshFrame {
        const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
        if !validate_transfer_id(&transfer_id) {
            return MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some("invalid transfer_id".to_string()),
            };
        }
        if !is_allowed_upgrade_binary(&binary_name) {
            return MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some(format!("binary '{binary_name}' is not allowed")),
            };
        }
        if total_size == 0 || total_size > MAX_BINARY_BYTES {
            return MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some(format!("invalid total_size {total_size}")),
            };
        }
        let end = match offset.checked_add(data.len() as u64) {
            Some(v) if v <= total_size => v,
            _ => {
                return MeshFrame::StageBinaryChunkAck {
                    transfer_id,
                    bytes_written: 0,
                    error: Some("chunk range exceeds total_size".to_string()),
                };
            }
        };

        let stage_dir = self.config.data_dir.join("ota-stage").join(&transfer_id);
        if let Err(e) = std::fs::create_dir_all(&stage_dir) {
            return MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some(format!("create stage dir: {e}")),
            };
        }
        let part_path = stage_dir.join(format!("{binary_name}.part"));
        let res = (|| -> std::io::Result<u64> {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(offset == 0)
                .open(&part_path)?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(&data)?;
            Ok(end)
        })();
        match res {
            Ok(written) => MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: written,
                error: None,
            },
            Err(e) => MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some(format!("write chunk failed: {e}")),
            },
        }
    }

    pub(crate) fn handle_commit_binary_upgrade(
        &self,
        transfer_id: String,
        files: Vec<StagedBinaryDigest>,
        restart_daemon: bool,
    ) -> MeshFrame {
        let install_dir = self.resolve_install_bin_dir();
        if let Err(err_msg) = check_install_dir_writable(&install_dir) {
            return MeshFrame::CommitBinaryUpgradeAck {
                succeeded: false,
                installed_dir: install_dir.to_string_lossy().to_string(),
                new_version: None,
                restarting: false,
                error: Some(err_msg),
            };
        }
        if !validate_transfer_id(&transfer_id) || files.is_empty() {
            return MeshFrame::CommitBinaryUpgradeAck {
                succeeded: false,
                installed_dir: install_dir.to_string_lossy().to_string(),
                new_version: None,
                restarting: false,
                error: Some("invalid transfer_id or empty file list".to_string()),
            };
        }

        let stage_dir = self.config.data_dir.join("ota-stage").join(&transfer_id);
        let mut verified: Vec<(String, PathBuf)> = Vec::with_capacity(files.len());
        for spec in &files {
            if !is_allowed_upgrade_binary(&spec.binary_name) {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::CommitBinaryUpgradeAck {
                    succeeded: false,
                    installed_dir: install_dir.to_string_lossy().to_string(),
                    new_version: None,
                    restarting: false,
                    error: Some(format!("disallowed binary '{}'", spec.binary_name)),
                };
            }
            let part_path = stage_dir.join(format!("{}.part", spec.binary_name));
            let meta = match std::fs::metadata(&part_path) {
                Ok(m) => m,
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::CommitBinaryUpgradeAck {
                        succeeded: false,
                        installed_dir: install_dir.to_string_lossy().to_string(),
                        new_version: None,
                        restarting: false,
                        error: Some(format!("missing staged '{}': {e}", spec.binary_name)),
                    };
                }
            };
            if meta.len() != spec.total_size {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::CommitBinaryUpgradeAck {
                    succeeded: false,
                    installed_dir: install_dir.to_string_lossy().to_string(),
                    new_version: None,
                    restarting: false,
                    error: Some(format!(
                        "size mismatch for '{}': got {}, expected {}",
                        spec.binary_name,
                        meta.len(),
                        spec.total_size
                    )),
                };
            }
            match sha256_file(&part_path) {
                Ok(actual) if actual.eq_ignore_ascii_case(&spec.sha256) => {
                    verified.push((spec.binary_name.clone(), part_path));
                }
                Ok(actual) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::CommitBinaryUpgradeAck {
                        succeeded: false,
                        installed_dir: install_dir.to_string_lossy().to_string(),
                        new_version: None,
                        restarting: false,
                        error: Some(format!(
                            "SHA-256 mismatch for '{}': got {actual}, expected {}",
                            spec.binary_name, spec.sha256
                        )),
                    };
                }
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::CommitBinaryUpgradeAck {
                        succeeded: false,
                        installed_dir: install_dir.to_string_lossy().to_string(),
                        new_version: None,
                        restarting: false,
                        error: Some(format!("hash '{}': {e}", spec.binary_name)),
                    };
                }
            }
        }

        // FU106: Probe every candidate binary before touching any live binary or DB backup.
        if let Err(err_msg) = verify_candidate_binaries(&verified) {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return MeshFrame::CommitBinaryUpgradeAck {
                succeeded: false,
                installed_dir: install_dir.to_string_lossy().to_string(),
                new_version: None,
                restarting: false,
                error: Some(err_msg),
            };
        }

        // P0-6: Reject storage_schema downgrade unless a matching pre-upgrade DB backup exists.
        let mut downgrade_backup: Option<PathBuf> = None;
        for (name, part_path) in &verified {
            if name == "tmated" || name == "tmated.exe" {
                match check_storage_schema_downgrade(&self.config.data_dir, part_path) {
                    Ok(bak) => downgrade_backup = bak,
                    Err(err_msg) => {
                        let _ = std::fs::remove_dir_all(&stage_dir);
                        return MeshFrame::CommitBinaryUpgradeAck {
                            succeeded: false,
                            installed_dir: install_dir.to_string_lossy().to_string(),
                            new_version: None,
                            restarting: false,
                            error: Some(err_msg),
                        };
                    }
                }
            }
        }

        // Always take a fresh checkpointed backup of the current live DB for rollback.
        // If downgrading storage_schema, `downgrade_backup` is restored atomically by the
        // detached helper AFTER this process exits and BEFORE the downgraded binary boots.
        let db_backup = self.backup_db_before_upgrade();
        if downgrade_backup.is_some() && db_backup.is_none() {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return MeshFrame::CommitBinaryUpgradeAck {
                succeeded: false,
                installed_dir: install_dir.to_string_lossy().to_string(),
                new_version: None,
                restarting: false,
                error: Some(
                    "refusing storage_schema downgrade: failed to create fresh pre-downgrade DB backup for rollback"
                        .to_string(),
                ),
            };
        }

        if let Err(e) = std::fs::create_dir_all(&install_dir) {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return MeshFrame::CommitBinaryUpgradeAck {
                succeeded: false,
                installed_dir: install_dir.to_string_lossy().to_string(),
                new_version: None,
                restarting: false,
                error: Some(format!("create install dir: {e}")),
            };
        }
        if let Err(e) = self
            .seed_install_dir_for_upgrade(&install_dir, verified.iter().map(|(n, _)| n.as_str()))
        {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return MeshFrame::CommitBinaryUpgradeAck {
                succeeded: false,
                installed_dir: install_dir.to_string_lossy().to_string(),
                new_version: None,
                restarting: false,
                error: Some(format!("keep running binaries for rollback: {e}")),
            };
        }
        let mut installed_tmated: Option<PathBuf> = None;
        let mut swapped_bins: Vec<String> = Vec::new();
        for (name, part_path) in &verified {
            let dst = install_dir.join(name);
            if let Err(e) = atomic_install_binary(part_path, &dst) {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::CommitBinaryUpgradeAck {
                    succeeded: false,
                    installed_dir: install_dir.to_string_lossy().to_string(),
                    new_version: None,
                    restarting: false,
                    error: Some(format!("install '{name}' failed: {e}")),
                };
            }
            swapped_bins.push(name.clone());
            if name == "tmated" || name == "tmated.exe" {
                installed_tmated = Some(dst);
            }
        }
        let _ = std::fs::remove_dir_all(&stage_dir);

        let new_version = installed_tmated.as_deref().and_then(probe_binary_version);
        let restarting = restart_daemon && installed_tmated.is_some();
        if restarting && let Some(bin) = installed_tmated {
            self.schedule_detached_upgrade_restart(
                bin,
                install_dir.clone(),
                swapped_bins,
                db_backup,
                downgrade_backup,
                Some(DAEMON_VERSION.to_string()),
                new_version.clone(),
            );
        }

        self.record_audit(
            "mesh",
            "node.ota_commit",
            &install_dir.to_string_lossy(),
            &format!(
                "Installed {} binaries via Mesh mTLS (restarting={restarting})",
                verified.len()
            ),
        );

        MeshFrame::CommitBinaryUpgradeAck {
            succeeded: true,
            installed_dir: install_dir.to_string_lossy().to_string(),
            new_version,
            restarting,
            error: None,
        }
    }

    /// **L0 Stage/Activate Split (Phase 1: Stage)**:
    /// Validate previously streamed `ota-stage/<transfer_id>/*.part` files against their
    /// expected sizes and SHA-256 digests and persist `staged-manifest.json` without touching
    /// the live install directory or restarting `tmated`.
    pub(crate) fn handle_stage_upgrade(
        &self,
        request_id: String,
        transfer_id: String,
        files: Vec<StagedBinaryDigest>,
        target_version: Option<String>,
    ) -> MeshFrame {
        if !validate_transfer_id(&transfer_id) || files.is_empty() {
            return MeshFrame::StageUpgradeAck {
                request_id,
                transfer_id,
                staged: false,
                verified_files: Vec::new(),
                error: Some("invalid transfer_id or empty file list".to_string()),
            };
        }

        let stage_dir = self.config.data_dir.join("ota-stage").join(&transfer_id);
        let mut verified_files = Vec::with_capacity(files.len());
        for spec in &files {
            if !is_allowed_upgrade_binary(&spec.binary_name) {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::StageUpgradeAck {
                    request_id,
                    transfer_id,
                    staged: false,
                    verified_files: Vec::new(),
                    error: Some(format!("disallowed binary '{}'", spec.binary_name)),
                };
            }
            let part_path = stage_dir.join(format!("{}.part", spec.binary_name));
            let meta = match std::fs::metadata(&part_path) {
                Ok(m) => m,
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::StageUpgradeAck {
                        request_id,
                        transfer_id,
                        staged: false,
                        verified_files: Vec::new(),
                        error: Some(format!("missing staged '{}': {e}", spec.binary_name)),
                    };
                }
            };
            if meta.len() != spec.total_size {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::StageUpgradeAck {
                    request_id,
                    transfer_id,
                    staged: false,
                    verified_files: Vec::new(),
                    error: Some(format!(
                        "size mismatch for '{}': got {}, expected {}",
                        spec.binary_name,
                        meta.len(),
                        spec.total_size
                    )),
                };
            }
            match sha256_file(&part_path) {
                Ok(actual) if actual.eq_ignore_ascii_case(&spec.sha256) => {
                    verified_files.push(spec.binary_name.clone());
                }
                Ok(actual) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::StageUpgradeAck {
                        request_id,
                        transfer_id,
                        staged: false,
                        verified_files: Vec::new(),
                        error: Some(format!(
                            "SHA-256 mismatch for '{}': got {actual}, expected {}",
                            spec.binary_name, spec.sha256
                        )),
                    };
                }
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::StageUpgradeAck {
                        request_id,
                        transfer_id,
                        staged: false,
                        verified_files: Vec::new(),
                        error: Some(format!("hash '{}': {e}", spec.binary_name)),
                    };
                }
            }
        }

        #[derive(serde::Serialize)]
        struct StagedUpgradeManifest<'a> {
            transfer_id: &'a str,
            target_version: Option<&'a str>,
            files: &'a [StagedBinaryDigest],
        }
        let manifest_path = stage_dir.join("staged-manifest.json");
        let manifest_json = match serde_json::to_vec_pretty(&StagedUpgradeManifest {
            transfer_id: &transfer_id,
            target_version: target_version.as_deref(),
            files: &files,
        }) {
            Ok(bytes) => bytes,
            Err(e) => {
                return MeshFrame::StageUpgradeAck {
                    request_id,
                    transfer_id,
                    staged: false,
                    verified_files: Vec::new(),
                    error: Some(format!("serialize staged manifest: {e}")),
                };
            }
        };
        if let Err(e) = std::fs::write(&manifest_path, manifest_json) {
            return MeshFrame::StageUpgradeAck {
                request_id,
                transfer_id,
                staged: false,
                verified_files: Vec::new(),
                error: Some(format!("write staged manifest: {e}")),
            };
        }

        MeshFrame::StageUpgradeAck {
            request_id,
            transfer_id,
            staged: true,
            verified_files,
            error: None,
        }
    }

    /// **L0 Stage/Activate Split (Phase 2: Activate)**:
    /// Atomically install previously staged & verified binaries with `*.prev` + DB WAL backup.
    /// If installing any binary fails midway, immediately rolls back already-swapped binaries
    /// from `*.prev` (`rolled_back = true`).
    pub(crate) fn handle_activate_upgrade(
        &self,
        request_id: String,
        transfer_id: String,
        restart_daemon: bool,
    ) -> MeshFrame {
        let install_dir = self.resolve_install_bin_dir();
        let install_dir_str = install_dir.to_string_lossy().to_string();
        if let Err(err_msg) = check_install_dir_writable(&install_dir) {
            return MeshFrame::ActivateUpgradeAck {
                request_id,
                transfer_id,
                activated: false,
                installed_dir: install_dir_str,
                new_version: None,
                restarting: false,
                rolled_back: false,
                error: Some(err_msg),
            };
        }
        if !validate_transfer_id(&transfer_id) {
            return MeshFrame::ActivateUpgradeAck {
                request_id,
                transfer_id,
                activated: false,
                installed_dir: install_dir_str,
                new_version: None,
                restarting: false,
                rolled_back: false,
                error: Some("invalid transfer_id".to_string()),
            };
        }

        let stage_dir = self.config.data_dir.join("ota-stage").join(&transfer_id);
        let manifest_path = stage_dir.join("staged-manifest.json");
        #[derive(serde::Deserialize)]
        struct StagedUpgradeManifestOwned {
            files: Vec<StagedBinaryDigest>,
        }
        let manifest: StagedUpgradeManifestOwned = match std::fs::read(&manifest_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
        {
            Some(m) => m,
            None => {
                let err_msg = format!(
                    "missing or unreadable staged manifest for transfer `{transfer_id}` (run StageUpgrade first)"
                );
                return MeshFrame::ActivateUpgradeAck {
                    request_id,
                    transfer_id,
                    activated: false,
                    installed_dir: install_dir_str,
                    new_version: None,
                    restarting: false,
                    rolled_back: false,
                    error: Some(err_msg),
                };
            }
        };

        let mut verified: Vec<(String, PathBuf)> = Vec::with_capacity(manifest.files.len());
        for spec in &manifest.files {
            if !is_allowed_upgrade_binary(&spec.binary_name) {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::ActivateUpgradeAck {
                    request_id,
                    transfer_id,
                    activated: false,
                    installed_dir: install_dir_str,
                    new_version: None,
                    restarting: false,
                    rolled_back: false,
                    error: Some(format!("disallowed binary '{}'", spec.binary_name)),
                };
            }
            let part_path = stage_dir.join(format!("{}.part", spec.binary_name));
            match sha256_file(&part_path) {
                Ok(actual) if actual.eq_ignore_ascii_case(&spec.sha256) => {
                    verified.push((spec.binary_name.clone(), part_path));
                }
                Ok(actual) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::ActivateUpgradeAck {
                        request_id,
                        transfer_id,
                        activated: false,
                        installed_dir: install_dir_str,
                        new_version: None,
                        restarting: false,
                        rolled_back: false,
                        error: Some(format!(
                            "staged SHA-256 mismatch for '{}': got {actual}, expected {}",
                            spec.binary_name, spec.sha256
                        )),
                    };
                }
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::ActivateUpgradeAck {
                        request_id,
                        transfer_id,
                        activated: false,
                        installed_dir: install_dir_str,
                        new_version: None,
                        restarting: false,
                        rolled_back: false,
                        error: Some(format!("missing staged '{}': {e}", spec.binary_name)),
                    };
                }
            }
        }

        // FU106: Probe every candidate binary before touching any live binary or DB backup.
        if let Err(err_msg) = verify_candidate_binaries(&verified) {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return MeshFrame::ActivateUpgradeAck {
                request_id,
                transfer_id,
                activated: false,
                installed_dir: install_dir_str,
                new_version: None,
                restarting: false,
                rolled_back: false,
                error: Some(err_msg),
            };
        }

        // P0-6: Reject storage_schema downgrade unless a matching pre-upgrade DB backup exists.
        let mut downgrade_backup: Option<PathBuf> = None;
        for (name, part_path) in &verified {
            if name == "tmated" || name == "tmated.exe" {
                match check_storage_schema_downgrade(&self.config.data_dir, part_path) {
                    Ok(bak) => downgrade_backup = bak,
                    Err(err_msg) => {
                        let _ = std::fs::remove_dir_all(&stage_dir);
                        return MeshFrame::ActivateUpgradeAck {
                            request_id,
                            transfer_id,
                            activated: false,
                            installed_dir: install_dir_str,
                            new_version: None,
                            restarting: false,
                            rolled_back: false,
                            error: Some(err_msg),
                        };
                    }
                }
            }
        }

        // Always take a fresh checkpointed backup of the current live DB for rollback.
        let db_backup = self.backup_db_before_upgrade();
        if downgrade_backup.is_some() && db_backup.is_none() {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return MeshFrame::ActivateUpgradeAck {
                request_id,
                transfer_id,
                activated: false,
                installed_dir: install_dir_str,
                new_version: None,
                restarting: false,
                rolled_back: false,
                error: Some(
                    "refusing storage_schema downgrade: failed to create fresh pre-downgrade DB backup for rollback"
                        .to_string(),
                ),
            };
        }
        if let Err(e) = std::fs::create_dir_all(&install_dir) {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return MeshFrame::ActivateUpgradeAck {
                request_id,
                transfer_id,
                activated: false,
                installed_dir: install_dir_str,
                new_version: None,
                restarting: false,
                rolled_back: false,
                error: Some(format!("create install dir: {e}")),
            };
        }
        if let Err(e) = self
            .seed_install_dir_for_upgrade(&install_dir, verified.iter().map(|(n, _)| n.as_str()))
        {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return MeshFrame::ActivateUpgradeAck {
                request_id,
                transfer_id,
                activated: false,
                installed_dir: install_dir_str,
                new_version: None,
                restarting: false,
                rolled_back: false,
                error: Some(format!("keep running binaries for rollback: {e}")),
            };
        }

        let mut installed_tmated: Option<PathBuf> = None;
        let mut swapped_bins: Vec<String> = Vec::new();
        for (name, part_path) in &verified {
            let dst = install_dir.join(name);
            if let Err(e) = atomic_install_binary(part_path, &dst) {
                let mut rolled_back = false;
                for prev_name in &swapped_bins {
                    let prev_dst = install_dir.join(prev_name);
                    let prev_bak = install_dir.join(format!("{prev_name}.prev"));
                    if prev_bak.exists() && std::fs::rename(&prev_bak, &prev_dst).is_ok() {
                        rolled_back = true;
                    }
                }
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::ActivateUpgradeAck {
                    request_id,
                    transfer_id,
                    activated: false,
                    installed_dir: install_dir_str,
                    new_version: None,
                    restarting: false,
                    rolled_back,
                    error: Some(format!("install '{name}' failed: {e}")),
                };
            }
            swapped_bins.push(name.clone());
            if name == "tmated" || name == "tmated.exe" {
                installed_tmated = Some(dst);
            }
        }
        let _ = std::fs::remove_dir_all(&stage_dir);

        let new_version = installed_tmated.as_deref().and_then(probe_binary_version);
        let restarting = restart_daemon && installed_tmated.is_some();
        if restarting && let Some(bin) = installed_tmated {
            self.schedule_detached_upgrade_restart(
                bin,
                install_dir.clone(),
                swapped_bins,
                db_backup,
                downgrade_backup,
                Some(DAEMON_VERSION.to_string()),
                new_version.clone(),
            );
        }

        self.record_audit(
            "mesh",
            "node.ota_activate",
            &install_dir_str,
            &format!(
                "Activated {} staged binaries via Mesh L0 (restarting={restarting})",
                verified.len()
            ),
        );

        MeshFrame::ActivateUpgradeAck {
            request_id,
            transfer_id,
            activated: true,
            installed_dir: install_dir_str,
            new_version,
            restarting,
            rolled_back: false,
            error: None,
        }
    }

    pub(crate) fn is_github_cli_fallback_allowed(&self) -> bool {
        self.store
            .list_dynamic_credentials()
            .unwrap_or_default()
            .into_iter()
            .find(|c| c.kind == tmate_domain::DynamicCredentialKind::GithubCli)
            .map(|c| c.detected_locally && c.enabled)
            .unwrap_or(false)
    }

    pub(crate) async fn handle_check_updates(&self, force_refresh: bool) -> ClientResponse {
        let mut report = self
            .cached_release_check
            .lock()
            .expect("cached_release_check lock")
            .cached_response(std::time::Instant::now(), force_refresh);

        if report.is_none() {
            let allow_gh = self.is_github_cli_fallback_allowed();
            let fetched =
                tokio::task::spawn_blocking(move || fetch_latest_github_release(allow_gh))
                    .await
                    .unwrap_or_else(|e| Err(format!("release check task failed: {e}")));
            let rep = self
                .cached_release_check
                .lock()
                .expect("cached_release_check lock")
                .record_fetch_result(std::time::Instant::now(), Utc::now(), fetched);
            self.emit_event(
                "update.checked",
                "local",
                "Completed release update check",
                serde_json::json!({
                    "latest_release_version": rep.latest_release_version,
                    "error": rep.error,
                }),
            );
            report = Some(rep);
        }

        let mut report = report.unwrap_or_default();

        // Always inspect local developer build artifacts so newly compiled `target/release` or
        // `target/debug` binaries surface the Dev Build Sync section immediately.
        let (local_dir, local_ver) = match self.discover_upgrade_source_binaries(None, false) {
            Ok((dir, bins)) => {
                let ver = bins
                    .iter()
                    .find(|(n, _)| n == "tmated" || n == "tmated.exe")
                    .and_then(|(_, p)| probe_binary_version(p))
                    .or_else(|| Some(DAEMON_VERSION.to_string()));
                (Some(dir.to_string_lossy().to_string()), ver)
            }
            Err(_) => (None, Some(DAEMON_VERSION.to_string())),
        };
        let has_newer_dev = match (
            local_ver.as_deref(),
            report.latest_release_version.as_deref(),
        ) {
            (Some(dev_v), Some(rel_v)) => {
                is_version_newer(dev_v, rel_v) || is_version_newer(DAEMON_VERSION, rel_v)
            }
            _ => false,
        };
        report.local_dev_build_dir = local_dir;
        report.local_dev_build_version = local_ver;
        report.has_newer_local_dev_build = has_newer_dev;

        ClientResponse::UpdateCheck(report)
    }

    pub(crate) async fn handle_upgrade_node(
        &self,
        server_id: String,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
    ) -> Result<NodeUpgradeOutcome, (String, String)> {
        self.handle_upgrade_node_pinned(server_id, source, local_bin_dir, release_tag, None)
            .await
    }

    /// `expected_node_id` is the NodeId an earlier phase of the same upgrade (the Mesh
    /// `ControlUpgrade` attempt) already bound `server_id` to. The fallback re-resolves the input
    /// only to find that same machine again: if the record it resolves to now names another
    /// node, the upgrade aborts with `peer_identity_mismatch` instead of retargeting.
    pub(crate) async fn handle_upgrade_node_pinned(
        &self,
        server_id: String,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
        expected_node_id: Option<String>,
    ) -> Result<NodeUpgradeOutcome, (String, String)> {
        self.emit_event(
            "update.progress",
            &server_id,
            format!("Starting upgrade for {server_id}"),
            serde_json::json!({ "stage": "starting" }),
        );
        if server_id == "local" || server_id == self.node_id {
            let res = self
                .handle_upgrade_local_node(source, local_bin_dir, release_tag)
                .await;
            match &res {
                Ok(out) => self.emit_event(
                    "update.progress",
                    &server_id,
                    format!("Upgrade staged for {server_id}"),
                    serde_json::json!({ "stage": "completed", "new_version": out.new_version }),
                ),
                Err((code, msg)) => self.emit_event(
                    "update.progress",
                    &server_id,
                    format!("Upgrade failed for {server_id}: {msg}"),
                    serde_json::json!({ "stage": "failed", "code": code }),
                ),
            }
            return res;
        }

        let _ = self.sync_ssh_config_servers();
        let Some(srv) = self.resolve_control_target_record(&server_id) else {
            return Err((
                "server_not_found".into(),
                format!("Unknown server '{server_id}'"),
            ));
        };
        // Everything below (record lookups, bootstrap, SSH) uses the resolved record's own id.
        let server_id = srv.id.clone();
        let prev_ver = srv.daemon_version.clone();
        // Every Mesh send below (direct push or the bootstrap fallback) is pinned to this
        // record's stable NodeId; without one there is no Mesh route, only SSH.
        let pinned_node = srv.node_id.clone().filter(|n| !n.trim().is_empty());
        if let Some(expected) = expected_node_id.as_deref()
            && pinned_node.as_deref() != Some(expected)
        {
            return Err((
                ERR_PEER_IDENTITY_MISMATCH.to_string(),
                format!(
                    "Server '{server_id}' now resolves to node {} instead of {expected} bound earlier in this upgrade; aborting",
                    pinned_node.as_deref().unwrap_or("<none>")
                ),
            ));
        }
        let mut remote_os = srv.capabilities.os.clone();
        let mut remote_arch = srv.capabilities.arch.clone();
        if (remote_os.is_empty() || remote_arch.is_empty()) && srv.ssh.is_some() {
            let sid = server_id.clone();
            let ssh = srv.ssh.clone();
            if let Ok(probe) =
                tokio::task::spawn_blocking(move || probe_remote_ssh_host(&sid, ssh.as_ref(), 10))
                    .await
                && probe.reachable
            {
                if let Some(os) = probe.detected_os {
                    remote_os = os;
                }
                if let Some(arch) = probe.detected_arch {
                    remote_arch = arch;
                }
            }
        }
        let same_platform =
            remote_os == std::env::consts::OS && remote_arch == std::env::consts::ARCH;

        let use_github = match source {
            UpdateSource::GithubRelease => true,
            UpdateSource::LocalCopy => {
                if !same_platform {
                    return Ok(NodeUpgradeOutcome {
                        server_id,
                        succeeded: false,
                        method: "local_copy".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: format!(
                            "Platform mismatch: local is {}/{}, remote is {}/{}. Use Auto or GitHub Release.",
                            std::env::consts::OS,
                            std::env::consts::ARCH,
                            remote_os,
                            remote_arch
                        ),
                        error_code: None,
                    });
                }
                false
            }
            UpdateSource::Auto => !same_platform,
        };

        if use_github {
            let target_os = if remote_os.is_empty() {
                "linux".to_string()
            } else {
                remote_os
            };
            let target_arch = if remote_arch.is_empty() {
                "x86_64".to_string()
            } else {
                remote_arch
            };
            let resp = self
                .handle_execute_remote_bootstrap(
                    crate::handlers::servers::ExecuteRemoteBootstrapArgs {
                        server_id: server_id.clone(),
                        target_os,
                        target_arch,
                        release_tag,
                        target_host: None,
                        target_user: None,
                        target_port: None,
                        delegated: false,
                        initiator_mesh_addr: None,
                        initiator_join_token: None,
                        expected_node_id: pinned_node.clone(),
                    },
                )
                .await;
            return match resp {
                ClientResponse::BootstrapOutcome(out) => {
                    let new_ver = self
                        .store
                        .get_server(&server_id)
                        .ok()
                        .flatten()
                        .and_then(|s| s.daemon_version);
                    Ok(NodeUpgradeOutcome {
                        server_id,
                        succeeded: out.succeeded,
                        method: "github_release".to_string(),
                        previous_version: prev_ver,
                        new_version: new_ver,
                        restarted_daemon: out.succeeded,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: if out.succeeded {
                            format!("Updated from GitHub Release ({})", out.plan.release_tag)
                        } else {
                            format!("GitHub Release update failed: {}", out.stderr)
                        },
                        error_code: None,
                    })
                }
                ClientResponse::Error { code, message } if code == ERR_PEER_IDENTITY_MISMATCH => {
                    Err((code, message))
                }
                ClientResponse::Error { message, .. } => Ok(NodeUpgradeOutcome {
                    server_id,
                    succeeded: false,
                    method: "github_release".to_string(),
                    previous_version: prev_ver,
                    new_version: None,
                    restarted_daemon: false,
                    desktop_updated: false,
                    desktop_bin_path: None,
                    message,
                    error_code: None,
                }),
                _ => Err(("upgrade".into(), "unexpected bootstrap response".into())),
            };
        }

        let (src_dir, bins) =
            match self.discover_upgrade_source_binaries(local_bin_dir.as_deref(), false) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(NodeUpgradeOutcome {
                        server_id,
                        succeeded: false,
                        method: "mesh_local_copy".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: e,
                        error_code: None,
                    });
                }
            };

        if let (Some(peer_addr), Some(pinned_node)) =
            (self.peer_mesh_addr(&server_id), pinned_node.as_deref())
        {
            match self
                .upgrade_remote_via_mesh(
                    &server_id,
                    &peer_addr,
                    pinned_node,
                    &src_dir,
                    &bins,
                    prev_ver.clone(),
                )
                .await
            {
                Ok(outcome) => return Ok(outcome),
                Err(MeshOtaError::IdentityMismatch(msg)) => {
                    return Err((ERR_PEER_IDENTITY_MISMATCH.to_string(), msg));
                }
                Err(MeshOtaError::UnsupportedByPeer(reason)) => {
                    tracing::info!(
                        "remote node '{server_id}' does not support Mesh OTA yet ({reason}); falling back to SSH/SCP"
                    );
                }
                Err(MeshOtaError::Failed(msg)) => {
                    return Ok(NodeUpgradeOutcome {
                        server_id,
                        succeeded: false,
                        method: "mesh_local_copy".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: msg,
                        error_code: None,
                    });
                }
            }
        }

        let ssh = srv.ssh.clone();
        let token = self
            .mesh
            .create_join_token_for(self.desired_slug_for_server(&server_id));
        let peer_addr = self.advertise_mesh_addr();
        let plan = build_github_release_plan(
            &server_id,
            ssh.as_ref(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            "local-dev",
            &peer_addr,
            &token,
        );
        let bin_paths: Vec<PathBuf> = bins.into_iter().map(|(_, p)| p).collect();
        let res = tokio::task::spawn_blocking(move || {
            execute_remote_local_binary_bootstrap(
                ssh.as_ref(),
                plan,
                &bin_paths,
                &peer_addr,
                &token,
                20,
            )
        })
        .await;
        match res {
            Ok(out) => {
                if out.succeeded {
                    let _ = self.sync_mesh_and_refresh_caches().await;
                } else {
                    tracing::warn!(
                        server_id = %server_id,
                        stderr = %out.stderr,
                        "SSH/SCP upgrade fallback failed"
                    );
                }
                let new_ver = self
                    .store
                    .get_server(&server_id)
                    .ok()
                    .flatten()
                    .and_then(|s| s.daemon_version);
                Ok(NodeUpgradeOutcome {
                    server_id,
                    succeeded: out.succeeded,
                    method: "ssh_local_fallback".to_string(),
                    previous_version: prev_ver,
                    new_version: new_ver,
                    restarted_daemon: out.succeeded,
                    desktop_updated: false,
                    desktop_bin_path: None,
                    message: if out.succeeded {
                        format!(
                            "Updated via SSH/SCP fallback from {} (next update will use Mesh)",
                            src_dir.display()
                        )
                    } else {
                        format!("SSH/SCP fallback failed: {}", out.stderr)
                    },
                    error_code: None,
                })
            }
            Err(e) => Err(("upgrade_join".into(), e.to_string())),
        }
    }

    /// Mesh send for a remote upgrade, always pinned to the target's `node_id`. A different node
    /// answering at `peer_addr` is the outer `Err`, so every caller aborts instead of falling
    /// back to SCP/SSH or treating it as an ordinary transport failure.
    async fn send_upgrade_frame(
        &self,
        peer_addr: &str,
        node_id: &str,
        frame: &MeshFrame,
    ) -> Result<Result<MeshFrame, tmate_mesh_sync::MeshSyncError>, MeshOtaError> {
        match self
            .mesh
            .send_frame_to_node(peer_addr, Some(node_id), frame)
            .await
        {
            Err(e) if e.is_peer_identity_mismatch() => {
                Err(MeshOtaError::IdentityMismatch(format!(
                    "the node answering at {peer_addr} is not {node_id}; refusing to push binaries to another node ({e})"
                )))
            }
            other => Ok(other),
        }
    }

    pub(crate) async fn upgrade_remote_via_mesh(
        &self,
        server_id: &str,
        peer_addr: &str,
        node_id: &str,
        src_dir: &Path,
        bins: &[(String, PathBuf)],
        prev_ver: Option<String>,
    ) -> Result<NodeUpgradeOutcome, MeshOtaError> {
        const CHUNK_BYTES: usize = 1024 * 1024;
        let transfer_id = new_id("ota");
        let mut manifests = Vec::with_capacity(bins.len());

        for (bin_idx, (name, path)) in bins.iter().enumerate() {
            let bytes = std::fs::read(path)
                .map_err(|e| MeshOtaError::Failed(format!("read {}: {e}", path.display())))?;
            let total_size = bytes.len() as u64;
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let digest = hex::encode(hasher.finalize());

            let mut offset: u64 = 0;
            for chunk in bytes.chunks(CHUNK_BYTES) {
                let frame = MeshFrame::StageBinaryChunk {
                    transfer_id: transfer_id.clone(),
                    binary_name: name.clone(),
                    offset,
                    total_size,
                    data: chunk.to_vec(),
                };
                match self.send_upgrade_frame(peer_addr, node_id, &frame).await? {
                    Ok(MeshFrame::StageBinaryChunkAck { error: None, .. }) => {}
                    Ok(MeshFrame::StageBinaryChunkAck {
                        error: Some(err), ..
                    }) => return Err(MeshOtaError::Failed(format!("stage '{name}': {err}"))),
                    Ok(MeshFrame::Reject { reason }) => {
                        if bin_idx == 0 && offset == 0 {
                            return Err(MeshOtaError::UnsupportedByPeer(reason));
                        }
                        return Err(MeshOtaError::Failed(format!(
                            "peer rejected chunk: {reason}"
                        )));
                    }
                    Ok(other) => {
                        return Err(MeshOtaError::Failed(format!(
                            "unexpected stage reply: {other:?}"
                        )));
                    }
                    Err(e) => {
                        if bin_idx == 0 && offset == 0 {
                            return Err(MeshOtaError::UnsupportedByPeer(format!(
                                "first chunk rejected/closed by peer ({e})"
                            )));
                        }
                        return Err(MeshOtaError::Failed(format!(
                            "Mesh chunk transfer to {peer_addr} failed: {e}"
                        )));
                    }
                }
                offset += chunk.len() as u64;
            }
            manifests.push(StagedBinaryDigest {
                binary_name: name.clone(),
                sha256: digest,
                total_size,
            });
        }

        // Prefer L0 Stage/Activate split; fall back to legacy CommitBinaryUpgrade when talking
        // to an N-1 peer that responds with Unsupported.
        let stage_req = MeshFrame::StageUpgrade {
            request_id: format!("stage-{transfer_id}"),
            transfer_id: transfer_id.clone(),
            files: manifests.clone(),
            target_version: Some(DAEMON_VERSION.to_string()),
        };
        let (installed_dir, mut new_version, restarting) = match self
            .send_upgrade_frame(peer_addr, node_id, &stage_req)
            .await?
        {
            Ok(MeshFrame::StageUpgradeAck { staged: true, .. }) => {
                let activate_req = MeshFrame::ActivateUpgrade {
                    request_id: format!("activate-{transfer_id}"),
                    transfer_id: transfer_id.clone(),
                    restart_daemon: true,
                };
                match self
                    .send_upgrade_frame(peer_addr, node_id, &activate_req)
                    .await?
                {
                    Ok(MeshFrame::ActivateUpgradeAck {
                        activated: true,
                        installed_dir,
                        new_version,
                        restarting,
                        ..
                    }) => (installed_dir, new_version, restarting),
                    Ok(MeshFrame::ActivateUpgradeAck {
                        activated: false,
                        rolled_back,
                        error,
                        ..
                    }) => {
                        let suffix = if rolled_back { " (rolled back)" } else { "" };
                        return Err(MeshOtaError::Failed(format!(
                            "{}{suffix}",
                            error.unwrap_or_else(|| "remote activate failed".to_string())
                        )));
                    }
                    Ok(MeshFrame::Reject { reason }) => {
                        return Err(MeshOtaError::UnsupportedByPeer(reason));
                    }
                    Ok(other) => {
                        return Err(MeshOtaError::Failed(format!(
                            "unexpected activate reply: {other:?}"
                        )));
                    }
                    Err(e) => {
                        return Err(MeshOtaError::Failed(format!(
                            "Mesh activate to {peer_addr} failed: {e}"
                        )));
                    }
                }
            }
            Ok(MeshFrame::StageUpgradeAck {
                staged: false,
                error,
                ..
            }) => {
                return Err(MeshOtaError::Failed(
                    error.unwrap_or_else(|| "remote stage verification failed".to_string()),
                ));
            }
            Ok(MeshFrame::Unsupported { .. }) => {
                let commit = MeshFrame::CommitBinaryUpgrade {
                    transfer_id,
                    files: manifests,
                    restart_daemon: true,
                };
                match self.send_upgrade_frame(peer_addr, node_id, &commit).await? {
                    Ok(MeshFrame::CommitBinaryUpgradeAck {
                        succeeded: true,
                        installed_dir,
                        new_version,
                        restarting,
                        ..
                    }) => (installed_dir, new_version, restarting),
                    Ok(MeshFrame::CommitBinaryUpgradeAck {
                        succeeded: false,
                        error,
                        ..
                    }) => {
                        return Err(MeshOtaError::Failed(
                            error.unwrap_or_else(|| "remote commit failed".to_string()),
                        ));
                    }
                    Ok(MeshFrame::Reject { reason }) => {
                        return Err(MeshOtaError::UnsupportedByPeer(reason));
                    }
                    Ok(other) => {
                        return Err(MeshOtaError::Failed(format!(
                            "unexpected commit reply: {other:?}"
                        )));
                    }
                    Err(e) => {
                        return Err(MeshOtaError::Failed(format!(
                            "Mesh commit to {peer_addr} failed: {e}"
                        )));
                    }
                }
            }
            Ok(MeshFrame::Reject { reason }) => {
                return Err(MeshOtaError::UnsupportedByPeer(reason));
            }
            Ok(other) => {
                return Err(MeshOtaError::Failed(format!(
                    "unexpected stage reply: {other:?}"
                )));
            }
            Err(e) => {
                return Err(MeshOtaError::Failed(format!(
                    "Mesh stage to {peer_addr} failed: {e}"
                )));
            }
        };

        if restarting {
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            for _ in 0..18 {
                let _ = self.sync_mesh_and_refresh_caches().await;
                if let Ok(Some(s)) = self.store.get_server(server_id)
                    && s.status == ServerStatus::Online
                {
                    if s.daemon_version.is_some() {
                        new_version = s.daemon_version;
                    }
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }

        self.record_audit(
            "client",
            "server.upgrade_mesh",
            server_id,
            &format!("Pushed {} binaries over mTLS Mesh", bins.len()),
        );

        Ok(NodeUpgradeOutcome {
            server_id: server_id.to_string(),
            succeeded: true,
            method: "mesh_local_copy".to_string(),
            previous_version: prev_ver,
            new_version,
            restarted_daemon: restarting,
            desktop_updated: false,
            desktop_bin_path: None,
            message: format!(
                "Updated {} binaries over Mesh mTLS from {} -> {}",
                bins.len(),
                src_dir.display(),
                installed_dir
            ),
            error_code: None,
        })
    }

    pub(crate) async fn handle_remote_control_restart(&self, target: &str) -> L0Response {
        // Resolve target against both incompatible Mesh peers (control_only) and stored servers
        // (matching id, formal server_slug, ssh_alias, or node_id).
        let incomp = self
            .mesh
            .list_incompatible_peers()
            .into_iter()
            .find(|p| p.server_id == target || p.display_name == target || p.node_id == target);
        if let Some(peer) = incomp.as_ref().filter(|p| p.foreign) {
            return L0Response::Error {
                code: "foreign_peer".to_string(),
                message: format!(
                    "Server '{}' is running an unrecognized / foreign version — reinstall over SSH instead of restarting",
                    peer.display_name
                ),
            };
        }
        let stored = self.store.list_servers().ok().and_then(|list| {
            list.into_iter().find(|s| {
                s.id == target
                    || s.server_slug.as_deref() == Some(target)
                    || s.display_name == target
                    || s.node_id.as_deref() == Some(target)
            })
        });

        let canonical_target = stored
            .as_ref()
            .map(|s| {
                s.server_slug
                    .clone()
                    .unwrap_or_else(|| s.display_name.clone())
            })
            .or_else(|| incomp.as_ref().map(|p| p.display_name.clone()))
            .unwrap_or_else(|| target.to_string());
        let mesh_addr = incomp
            .as_ref()
            .map(|p| p.mesh_addr.clone())
            .or_else(|| stored.as_ref().and_then(|s| s.mesh_addr.clone()));
        let prev_ver = incomp
            .as_ref()
            .map(|p| p.app_version.clone())
            .or_else(|| stored.as_ref().and_then(|s| s.daemon_version.clone()));
        let ssh_endpoint = stored.as_ref().and_then(|s| s.ssh.clone());
        let ssh_alias = stored
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_else(|| target.to_string());

        if mesh_addr.is_none() && ssh_endpoint.is_none() {
            return L0Response::Error {
                code: "server_not_found".to_string(),
                message: format!("Server '{target}' has neither a Mesh address nor SSH endpoint"),
            };
        }

        let mut mesh_err: Option<String> = None;
        if let Some(addr) = mesh_addr.as_deref() {
            let req_id = format!(
                "restart-{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            );
            let frame = MeshFrame::ControlRestart { request_id: req_id };
            match self.mesh.send_frame(addr, &frame).await {
                Ok(MeshFrame::ControlRestartAck {
                    accepted: true,
                    strategy,
                    pid: old_pid,
                    app_version,
                    message,
                    ..
                }) => {
                    // Give the detached self-restart helper time to cycle the daemon, then probe L0 Heartbeat briefly
                    // so we confirm the peer is responsive again when possible.
                    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
                    let mut back_online = false;
                    while tokio::time::Instant::now() < deadline {
                        let hb = MeshFrame::Heartbeat {
                            node_id: self.node_id.clone(),
                            timestamp: Utc::now(),
                        };
                        if matches!(
                            self.mesh.send_frame(addr, &hb).await,
                            Ok(MeshFrame::Heartbeat { .. })
                        ) {
                            back_online = true;
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                    self.record_audit(
                        "local",
                        "daemon.remote_control_restart",
                        &canonical_target,
                        &format!("via=mesh strategy={strategy} back_online={back_online}"),
                    );
                    let detail = if back_online {
                        format!("{message}; peer reconnected over Mesh")
                    } else {
                        format!("{message}; peer restart scheduled")
                    };
                    return L0Response::RestartResult {
                        target: canonical_target,
                        restarted: true,
                        method: "mesh".to_string(),
                        mode: "graceful".to_string(),
                        pid: old_pid,
                        app_version: app_version.or(prev_ver),
                        message: detail,
                    };
                }
                Ok(MeshFrame::ControlRestartAck {
                    accepted: false,
                    strategy,
                    message,
                    ..
                }) => {
                    if strategy == L0_STRATEGY_REJECTED {
                        return L0Response::Error {
                            code: "remote_restart_rejected".to_string(),
                            message,
                        };
                    }
                    mesh_err = Some(format!("{strategy}: {message}"));
                }
                Ok(other) => {
                    mesh_err = Some(format!("unexpected mesh reply: {other:?}"));
                }
                Err(e) => {
                    mesh_err = Some(e.to_string());
                }
            }
        }

        // Fallback: SSH restart when Mesh is unreachable/offline or remote self-restart was unavailable.
        if let Some(ssh) = ssh_endpoint {
            let ssh_target = ssh_alias.clone();
            let res = tokio::task::spawn_blocking(move || {
                tmate_ssh_bootstrap::restart_remote_daemon_via_ssh(&ssh_target, &ssh, 20)
            })
            .await;
            match res {
                Ok(Ok((pid, detail))) => {
                    self.record_audit(
                        "local",
                        "daemon.remote_control_restart",
                        &canonical_target,
                        &format!("via=ssh pid={pid:?}"),
                    );
                    return L0Response::RestartResult {
                        target: canonical_target,
                        restarted: true,
                        method: "ssh".to_string(),
                        mode: "graceful".to_string(),
                        pid,
                        app_version: prev_ver,
                        message: detail,
                    };
                }
                Ok(Err(ssh_err)) => {
                    let combined = match mesh_err {
                        Some(m) => {
                            format!("Mesh restart failed ({m}); SSH fallback failed: {ssh_err}")
                        }
                        None => format!("SSH restart failed: {ssh_err}"),
                    };
                    return L0Response::Error {
                        code: "remote_restart_failed".to_string(),
                        message: combined,
                    };
                }
                Err(join_err) => {
                    return L0Response::Error {
                        code: "remote_restart_failed".to_string(),
                        message: format!("SSH restart task panicked: {join_err}"),
                    };
                }
            }
        }

        L0Response::Error {
            code: "remote_restart_failed".to_string(),
            message: mesh_err.unwrap_or_else(|| {
                format!("Failed to restart '{canonical_target}': Mesh unreachable and no SSH endpoint configured")
            }),
        }
    }

    pub(crate) async fn handle_local_release_upgrade(
        &self,
        release_tag: Option<String>,
        artifact_url: Option<String>,
        expected_sha256: Option<String>,
    ) -> NodeUpgradeOutcome {
        let prev_ver = Some(DAEMON_VERSION.to_string());
        let install_dir = self.resolve_install_bin_dir();
        if let Err(err_msg) = check_install_dir_writable(&install_dir) {
            return NodeUpgradeOutcome {
                server_id: "local".to_string(),
                succeeded: false,
                method: "github_release".to_string(),
                previous_version: prev_ver,
                new_version: None,
                restarted_daemon: false,
                desktop_updated: false,
                desktop_bin_path: None,
                message: err_msg,
                error_code: Some(ERR_INSTALL_DIR_NOT_WRITABLE.to_string()),
            };
        }
        let explicit_url = artifact_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let raw_tag = release_tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("latest")
            .to_string();

        // R1: Resolve "latest" to a concrete release tag before downloading (when not using an
        // explicit artifact_url).
        let resolved_tag = if raw_tag.eq_ignore_ascii_case("latest") && explicit_url.is_none() {
            let allow_gh = self.is_github_cli_fallback_allowed();
            match tokio::task::spawn_blocking(move || fetch_latest_github_release(allow_gh)).await {
                Ok(Ok((tag, _))) => tag,
                Ok(Err(e)) => {
                    return NodeUpgradeOutcome {
                        server_id: "local".to_string(),
                        succeeded: false,
                        method: "github_release".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: format!("Failed to resolve 'latest' release tag: {e}"),
                        error_code: None,
                    };
                }
                Err(e) => {
                    return NodeUpgradeOutcome {
                        server_id: "local".to_string(),
                        succeeded: false,
                        method: "github_release".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: format!("Failed to resolve 'latest' release tag: {e}"),
                        error_code: None,
                    };
                }
            }
        } else {
            raw_tag
        };

        // R1: Refuse downgrades below the running daemon version (use ControlRollback for `*.prev`).
        if let Some(message) = release_downgrade_refusal(&resolved_tag) {
            return NodeUpgradeOutcome {
                server_id: "local".to_string(),
                succeeded: false,
                method: "github_release".to_string(),
                previous_version: prev_ver,
                new_version: None,
                restarted_daemon: false,
                desktop_updated: false,
                desktop_bin_path: None,
                message,
                error_code: Some(ERR_DOWNGRADE_REFUSED.to_string()),
            };
        }

        let (archive_url, checksums_url) = if let Some(url) = explicit_url {
            (url, None)
        } else {
            let (url, checksums) = self.local_release_archive_urls(&resolved_tag, &install_dir);
            (url, Some(checksums))
        };

        let tmp_dir = self
            .config
            .data_dir
            .join("ota-stage")
            .join(new_id("gh-local"));
        let tmp_clone = tmp_dir.clone();
        let dl = tokio::task::spawn_blocking(move || {
            download_and_extract_github_release(
                &archive_url,
                checksums_url.as_deref(),
                expected_sha256.as_deref(),
                &tmp_clone,
            )
        })
        .await;
        let extracted_bins = match dl {
            Ok(Ok(bins)) => bins,
            Ok(Err(e)) => {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return NodeUpgradeOutcome {
                    server_id: "local".to_string(),
                    succeeded: false,
                    method: "github_release".to_string(),
                    previous_version: prev_ver,
                    new_version: None,
                    restarted_daemon: false,
                    desktop_updated: false,
                    desktop_bin_path: None,
                    message: e,
                    error_code: None,
                };
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return NodeUpgradeOutcome {
                    server_id: "local".to_string(),
                    succeeded: false,
                    method: "github_release".to_string(),
                    previous_version: prev_ver,
                    new_version: None,
                    restarted_daemon: false,
                    desktop_updated: false,
                    desktop_bin_path: None,
                    message: format!("upgrade task failed: {e}"),
                    error_code: None,
                };
            }
        };
        let res = self.install_local_binaries_atomic(
            &install_dir,
            &extracted_bins,
            prev_ver,
            "github_release",
            &format!("GitHub Release ({resolved_tag})"),
            Some(resolved_tag),
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
        res
    }

    pub(crate) async fn handle_upgrade_local_node(
        &self,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
    ) -> Result<NodeUpgradeOutcome, (String, String)> {
        let prev_ver = Some(DAEMON_VERSION.to_string());
        let install_dir = self.resolve_install_bin_dir();

        if source == UpdateSource::GithubRelease {
            return Ok(self
                .handle_local_release_upgrade(release_tag, None, None)
                .await);
        }

        let (src_dir, bins) =
            match self.discover_upgrade_source_binaries(local_bin_dir.as_deref(), true) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(NodeUpgradeOutcome {
                        server_id: "local".to_string(),
                        succeeded: false,
                        method: "local_atomic".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: e,
                        error_code: None,
                    });
                }
            };

        let outcome = self.install_local_binaries_atomic(
            &install_dir,
            &bins,
            prev_ver,
            "local_atomic",
            &src_dir.to_string_lossy(),
            None,
        );
        Ok(outcome)
    }

    pub(crate) fn install_local_binaries_atomic(
        &self,
        install_dir: &Path,
        bins: &[(String, PathBuf)],
        prev_ver: Option<String>,
        method: &str,
        source_label: &str,
        explicit_target_ver: Option<String>,
    ) -> NodeUpgradeOutcome {
        // A source directory that is the install directory (or an alias of it) would have its
        // candidates overwritten when the install directory is seeded with the running binaries.
        let stage_root = self.config.data_dir.join("ota-stage");
        let (bins, stage_dir) =
            match stage_candidates_aliasing_install_dir(bins, install_dir, &stage_root) {
                Ok(staged) => staged,
                Err(e) => {
                    return NodeUpgradeOutcome {
                        server_id: "local".to_string(),
                        succeeded: false,
                        method: method.to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: format!("stage candidates outside {}: {e}", install_dir.display()),
                        error_code: None,
                    };
                }
            };
        let outcome = self.install_staged_local_binaries(
            install_dir,
            &bins,
            prev_ver,
            method,
            source_label,
            explicit_target_ver,
        );
        if let Some(dir) = stage_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        outcome
    }

    fn install_staged_local_binaries(
        &self,
        install_dir: &Path,
        bins: &[(String, PathBuf)],
        prev_ver: Option<String>,
        method: &str,
        source_label: &str,
        explicit_target_ver: Option<String>,
    ) -> NodeUpgradeOutcome {
        if let Err(err_msg) = check_install_dir_writable(install_dir) {
            return NodeUpgradeOutcome {
                server_id: "local".to_string(),
                succeeded: false,
                method: method.to_string(),
                previous_version: prev_ver,
                new_version: None,
                restarted_daemon: false,
                desktop_updated: false,
                desktop_bin_path: None,
                message: err_msg,
                error_code: Some(ERR_INSTALL_DIR_NOT_WRITABLE.to_string()),
            };
        }
        if let Err(e) = std::fs::create_dir_all(install_dir) {
            return NodeUpgradeOutcome {
                server_id: "local".to_string(),
                succeeded: false,
                method: method.to_string(),
                previous_version: prev_ver,
                new_version: None,
                restarted_daemon: false,
                desktop_updated: false,
                desktop_bin_path: None,
                message: format!("create {}: {e}", install_dir.display()),
                error_code: None,
            };
        }

        // FU106: Probe every candidate binary before touching any live binary or DB backup.
        if let Err(err_msg) = verify_candidate_binaries(bins) {
            return NodeUpgradeOutcome {
                server_id: "local".to_string(),
                succeeded: false,
                method: method.to_string(),
                previous_version: prev_ver,
                new_version: None,
                restarted_daemon: false,
                desktop_updated: false,
                desktop_bin_path: None,
                message: err_msg,
                error_code: None,
            };
        }

        // P0-6: Reject storage_schema downgrade unless a matching pre-upgrade DB backup exists.
        let mut downgrade_backup: Option<PathBuf> = None;
        for (name, src) in bins {
            if name == "tmated" || name == "tmated.exe" {
                match check_storage_schema_downgrade(&self.config.data_dir, src) {
                    Ok(bak) => downgrade_backup = bak,
                    Err(err_msg) => {
                        return NodeUpgradeOutcome {
                            server_id: "local".to_string(),
                            succeeded: false,
                            method: method.to_string(),
                            previous_version: prev_ver,
                            new_version: None,
                            restarted_daemon: false,
                            desktop_updated: false,
                            desktop_bin_path: None,
                            message: err_msg,
                            error_code: None,
                        };
                    }
                }
            }
        }

        // Always take a fresh checkpointed backup of the current live DB for rollback.
        let db_backup = self.backup_db_before_upgrade();
        if downgrade_backup.is_some() && db_backup.is_none() {
            return NodeUpgradeOutcome {
                server_id: "local".to_string(),
                succeeded: false,
                method: method.to_string(),
                previous_version: prev_ver,
                new_version: None,
                restarted_daemon: false,
                desktop_updated: false,
                desktop_bin_path: None,
                message: "refusing storage_schema downgrade: failed to create fresh pre-downgrade DB backup for rollback"
                    .to_string(),
                error_code: None,
            };
        }

        // Before the hash comparison below, so `changed` is judged against the running version.
        if let Err(e) =
            self.seed_install_dir_for_upgrade(install_dir, bins.iter().map(|(n, _)| n.as_str()))
        {
            return NodeUpgradeOutcome {
                server_id: "local".to_string(),
                succeeded: false,
                method: method.to_string(),
                previous_version: prev_ver,
                new_version: None,
                restarted_daemon: false,
                desktop_updated: false,
                desktop_bin_path: None,
                message: format!("keep running binaries for rollback: {e}"),
                error_code: None,
            };
        }

        let mut installed_count = 0usize;
        let mut daemon_changed = false;
        let mut desktop_updated = false;
        let mut desktop_bin_path: Option<String> = None;
        let mut installed_tmated: Option<PathBuf> = None;
        let mut swapped_bins: Vec<String> = Vec::new();

        for (name, src) in bins {
            let dst = install_dir.join(name);
            let same_path = std::fs::canonicalize(src)
                .ok()
                .zip(std::fs::canonicalize(&dst).ok())
                .is_some_and(|(a, b)| a == b);
            let src_hash = sha256_file(src).ok();
            let dst_hash = if dst.is_file() {
                sha256_file(&dst).ok()
            } else {
                None
            };
            let changed = !same_path && src_hash != dst_hash;

            if changed {
                if let Err(e) = atomic_install_binary(src, &dst) {
                    return NodeUpgradeOutcome {
                        server_id: "local".to_string(),
                        succeeded: false,
                        method: method.to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: format!("install '{name}' failed: {e}"),
                        error_code: None,
                    };
                }
                swapped_bins.push(name.clone());
                installed_count += 1;
            }
            if name == "tmated" || name == "tmated.exe" {
                installed_tmated = Some(dst.clone());
                if changed {
                    daemon_changed = true;
                }
            }
            if name == "tmate-desktop" || name == "tmate-desktop.exe" {
                desktop_bin_path = Some(dst.to_string_lossy().to_string());
                if changed {
                    desktop_updated = true;
                }
            }
        }

        let new_version = installed_tmated
            .as_deref()
            .and_then(probe_binary_version)
            .or(explicit_target_ver)
            .or_else(|| Some(DAEMON_VERSION.to_string()));
        let version_differs = new_version.as_deref().is_some_and(|v| v != DAEMON_VERSION);
        let restarting = daemon_changed || version_differs;
        if restarting && let Some(bin) = installed_tmated {
            self.schedule_detached_upgrade_restart(
                bin,
                install_dir.to_path_buf(),
                swapped_bins,
                db_backup,
                downgrade_backup,
                prev_ver.clone(),
                new_version.clone(),
            );
        }

        self.record_audit(
            "client",
            "node.upgrade_local",
            "local",
            &format!("Updated {installed_count} local binaries from {source_label}"),
        );

        NodeUpgradeOutcome {
            server_id: "local".to_string(),
            succeeded: true,
            method: method.to_string(),
            previous_version: prev_ver,
            new_version,
            restarted_daemon: restarting,
            desktop_updated,
            desktop_bin_path,
            message: if installed_count == 0 {
                format!(
                    "Local binaries in {} are already up to date",
                    install_dir.display()
                )
            } else {
                format!(
                    "Updated {installed_count} binaries from {source_label} -> {}",
                    install_dir.display()
                )
            },
            error_code: None,
        }
    }
}

pub(crate) const ERR_INSTALL_DIR_NOT_WRITABLE: &str = "install_dir_not_writable";

/// Checks whether `install_dir` (or its nearest existing ancestor if not yet created) is writable
/// by creating and immediately removing a temporary probe file. Never touches any existing binary
/// or creates `install_dir` when it is not writable.
pub(crate) fn check_install_dir_writable(install_dir: &Path) -> Result<(), String> {
    let mut probe_dir = install_dir;
    while !probe_dir.exists() {
        match probe_dir.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe_dir = parent,
            _ => {
                return Err(format!(
                    "{ERR_INSTALL_DIR_NOT_WRITABLE}:{}",
                    install_dir.display()
                ));
            }
        }
    }
    if !probe_dir.is_dir() {
        return Err(format!(
            "{ERR_INSTALL_DIR_NOT_WRITABLE}:{}",
            install_dir.display()
        ));
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe_path = probe_dir.join(format!(".tmate-write-probe-{}-{nanos}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe_path);
            Ok(())
        }
        Err(_) => Err(format!(
            "{ERR_INSTALL_DIR_NOT_WRITABLE}:{}",
            install_dir.display()
        )),
    }
}

fn validate_prev_binaries_against_recorded_upgrade(
    install_dir: &Path,
    prev_files: &[(String, PathBuf, PathBuf)],
    rec: &UpgradeResultRecord,
) -> Result<(), String> {
    if !rec.prev_binary_sha256.is_empty() {
        for (bin_name, expected_sha) in &rec.prev_binary_sha256 {
            let prev_path = install_dir.join(format!("{bin_name}.prev"));
            let actual_sha = sha256_file_hex(&prev_path);
            if actual_sha.as_deref() != Some(expected_sha.as_str()) {
                return Err(format!(
                    "'{bin_name}.prev' does not match the recorded upgrade (checksum mismatch); refusing rollback to avoid restoring a stale DB backup"
                ));
            }
        }
    } else if let Ok(started) = chrono::DateTime::parse_from_rfc3339(&rec.started_at) {
        let mut upper = started.with_timezone(&Utc);
        if let Some(comp) = rec.completed_at.as_deref()
            && let Ok(comp_dt) = chrono::DateTime::parse_from_rfc3339(comp)
        {
            let comp_utc = comp_dt.with_timezone(&Utc);
            if comp_utc > upper {
                upper = comp_utc;
            }
        }
        let upper_bound = upper + chrono::Duration::seconds(120);
        for (orig_name, prev_path, _) in prev_files {
            if let Ok(meta) = std::fs::metadata(prev_path)
                && let Ok(mtime) = meta.modified()
            {
                let mtime_dt: chrono::DateTime<Utc> = mtime.into();
                if mtime_dt > upper_bound {
                    return Err(format!(
                        "'{orig_name}.prev' was modified after the recorded upgrade ({}); refusing rollback to avoid restoring a stale DB backup",
                        rec.started_at
                    ));
                }
            }
        }
    }
    Ok(())
}

struct UpgradeInstallDirInputs<'a> {
    sandbox: bool,
    /// Directory of the running `tmated` (only when this process really is `tmated`).
    running_dir: Option<&'a Path>,
    explicit_install_dir: Option<&'a Path>,
    standard_dir: Option<&'a Path>,
    sandbox_dir: &'a Path,
    fallback: &'a Path,
}

/// Where a local upgrade writes its binaries and restarts `tmated` from.
///
/// A normal upgrade lands where auto-spawn looks first (`TMATE_INSTALL_DIR`, else the standard
/// install directory, see `tmate_protocol::platform::BinarySearch`), even when the running copy
/// sits elsewhere, so "upgrade → kill → auto-spawn" always brings back the new version. A
/// `--sandbox` upgrade replaces its own non-build copy or lands in its data dir, and never
/// touches the standard install directory.
fn upgrade_install_dir(inputs: UpgradeInstallDirInputs<'_>) -> PathBuf {
    let own_copy = inputs.running_dir.filter(|dir| {
        let dir_str = dir.to_string_lossy();
        let is_cargo_target = dir_str.ends_with("/target/debug")
            || dir_str.ends_with("/target/release")
            || dir_str.ends_with("\\target\\debug")
            || dir_str.ends_with("\\target\\release");
        !is_cargo_target && dir.is_dir()
    });
    if inputs.sandbox {
        return own_copy
            .filter(|dir| {
                !inputs
                    .standard_dir
                    .is_some_and(|std_dir| tmate_protocol::platform::same_dir(dir, std_dir))
            })
            .unwrap_or(inputs.sandbox_dir)
            .to_path_buf();
    }
    inputs
        .explicit_install_dir
        .or(inputs.standard_dir)
        .or(own_copy)
        .unwrap_or(inputs.fallback)
        .to_path_buf()
}

fn fallback_install_bin_dir(
    os: tmate_protocol::ssh_contract::ContractOs,
    home_dir: Option<&Path>,
    data_local_dir: Option<&Path>,
    temp_dir: &Path,
) -> PathBuf {
    tmate_protocol::platform::standard_install_dir_for(
        os,
        Some(home_dir.unwrap_or(temp_dir)),
        Some(data_local_dir.unwrap_or(temp_dir)),
    )
    .unwrap_or_else(|| temp_dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmate_protocol::ssh_contract::ContractOs;

    #[test]
    fn non_sandbox_upgrade_lands_where_auto_spawn_looks_first() {
        use tmate_protocol::platform::{BinarySearch, ServiceBinary};
        let bin = ServiceBinary::Daemon;
        let tmp = tempfile::tempdir().expect("tempdir");
        let std_dir = tmp.path().join("home/.local/bin");
        let running = tmp.path().join("opt/tm");
        let client_dir = tmp.path().join("repo/target/release");
        for dir in [&std_dir, &running, &client_dir] {
            std::fs::create_dir_all(dir).expect("mkdir");
            std::fs::write(dir.join(bin.file_name()), b"old").expect("write old");
        }
        let sandbox_dir = tmp.path().join("data/bin");
        let fallback = tmp.path().join("fallback");
        let inputs = |sandbox, explicit: Option<&'static str>| {
            let explicit = explicit.map(|e| tmp.path().join(e));
            upgrade_install_dir(UpgradeInstallDirInputs {
                sandbox,
                running_dir: Some(&running),
                explicit_install_dir: explicit.as_deref(),
                standard_dir: Some(&std_dir),
                sandbox_dir: &sandbox_dir,
                fallback: &fallback,
            })
        };

        // The running copy is outside the standard dir, which holds an old copy: the upgrade
        // must land (and restart) in the standard dir, where auto-spawn looks first.
        let landing = inputs(false, None);
        assert_eq!(landing, std_dir);
        std::fs::write(landing.join(bin.file_name()), b"new").expect("install new");
        let spawned = BinarySearch {
            standard_dir: Some(std_dir.clone()),
            exe_dirs: vec![client_dir.clone()],
            path_dirs: vec![running.clone()],
            ..Default::default()
        }
        .resolve(bin, Path::is_file)
        .expect("auto-spawn target");
        assert_eq!(std::fs::read(spawned).expect("read"), b"new");

        // TMATE_INSTALL_DIR moves both the landing and the auto-spawn lookup.
        assert_eq!(inputs(false, Some("custom")), tmp.path().join("custom"));
        // No standard dir on this host: the running copy is replaced in place.
        assert_eq!(
            upgrade_install_dir(UpgradeInstallDirInputs {
                sandbox: false,
                running_dir: Some(&running),
                explicit_install_dir: None,
                standard_dir: None,
                sandbox_dir: &sandbox_dir,
                fallback: &fallback,
            }),
            running
        );
        // A sandbox upgrade replaces its own copy, never the standard dir (even under another
        // spelling), and falls back to its data dir.
        assert_eq!(inputs(true, Some("custom")), running);
        for alias in [std_dir.clone(), std_dir.join("."), std_dir.join("../bin")] {
            assert_eq!(
                upgrade_install_dir(UpgradeInstallDirInputs {
                    sandbox: true,
                    running_dir: Some(&alias),
                    explicit_install_dir: None,
                    standard_dir: Some(&std_dir),
                    sandbox_dir: &sandbox_dir,
                    fallback: &fallback,
                }),
                sandbox_dir
            );
        }
    }

    #[test]
    fn fallback_install_bin_dir_matches_os_ssh_contract() {
        let home = Path::new("/home/alice");
        let local_app_data = Path::new("/mnt/c/Users/alice/AppData/Local");
        let tmp = Path::new("/tmp");

        assert_eq!(
            fallback_install_bin_dir(ContractOs::Linux, Some(home), Some(local_app_data), tmp),
            home.join(".local").join("bin")
        );
        assert_eq!(
            fallback_install_bin_dir(ContractOs::Windows, Some(home), Some(local_app_data), tmp),
            local_app_data.join("tmate").join("bin")
        );
        // Falls back to temp_dir when OS-specific root is unavailable.
        assert_eq!(
            fallback_install_bin_dir(ContractOs::Linux, None, Some(local_app_data), tmp),
            tmp.join(".local").join("bin")
        );
        assert_eq!(
            fallback_install_bin_dir(ContractOs::Windows, Some(home), None, tmp),
            tmp.join("tmate").join("bin")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn readonly_install_dir_refuses_upgrade_without_any_writes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ro_dir = tmp.path().join("ro-bin");
        std::fs::create_dir_all(&ro_dir).expect("mkdir");
        let sentinel = ro_dir.join("tmated");
        std::fs::write(&sentinel, b"old-binary-v1").expect("write sentinel");

        let src_dir = tmp.path().join("src-bin");
        std::fs::create_dir_all(&src_dir).expect("mkdir src");
        let new_bin = src_dir.join("tmated");
        std::fs::write(&new_bin, b"new-binary-v2").expect("write new bin");

        // Make install dir read-only (r-xr-xr-x).
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555))
            .expect("chmod 555");

        let is_writable_despite_chmod = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(ro_dir.join(".root-probe"))
            .map(|f| {
                drop(f);
                let _ = std::fs::remove_file(ro_dir.join(".root-probe"));
                true
            })
            .unwrap_or(false);

        if !is_writable_despite_chmod {
            let err = check_install_dir_writable(&ro_dir)
                .expect_err("read-only install dir must fail writable check");
            assert!(
                err.starts_with("install_dir_not_writable:"),
                "unexpected error: {err}"
            );
            assert!(err.contains(&ro_dir.display().to_string()));

            let mut cfg = DaemonConfig::default_paths(true);
            cfg.data_dir = tmp.path().join("data");
            cfg.ipc_endpoint = tmp.path().join("ro.sock").to_string_lossy().to_string();
            let engine = TmatedEngine::initialize(cfg).await.expect("engine");
            let outcome = engine.install_local_binaries_atomic(
                &ro_dir,
                &[("tmated".to_string(), new_bin)],
                Some("0.4.0".to_string()),
                "local_atomic",
                "test",
                None,
            );
            assert!(!outcome.succeeded);
            assert!(outcome.is_install_dir_not_writable());
            assert_eq!(
                outcome.error_code.as_deref(),
                Some(ERR_INSTALL_DIR_NOT_WRITABLE)
            );

            // Verify zero writes occurred in the read-only directory.
            let entries: Vec<String> = std::fs::read_dir(&ro_dir)
                .expect("read_dir")
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
            assert_eq!(entries, vec!["tmated".to_string()]);
            assert_eq!(std::fs::read(&sentinel).expect("read"), b"old-binary-v1");
        }

        // Restore write permission so TempDir cleans up cleanly.
        let _ = std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755));
    }

    #[test]
    fn h_rollback_refuses_when_prev_binary_checksum_or_mtime_mismatches() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("mkdir");
        let prev_path = bin_dir.join("tmated.prev");
        std::fs::write(&prev_path, b"original-v1-binary").expect("write prev");

        let hashes = compute_prev_binary_sha256(&bin_dir, &["tmated".to_string()]);
        let prev_files = vec![(
            "tmated".to_string(),
            prev_path.clone(),
            bin_dir.join("tmated"),
        )];

        let rec = UpgradeResultRecord {
            target: "local".into(),
            phase: "completed".into(),
            result: "ok".into(),
            rolled_back: false,
            previous_version: Some("0.4.0".into()),
            target_version: Some("0.4.1".into()),
            message: "ok".into(),
            started_at: Utc::now().to_rfc3339(),
            completed_at: Some(Utc::now().to_rfc3339()),
            db_backup_path: Some("/tmp/fake.db".into()),
            swapped_binaries: vec!["tmated".into()],
            prev_binary_sha256: hashes,
        };
        assert!(
            validate_prev_binaries_against_recorded_upgrade(&bin_dir, &prev_files, &rec).is_ok(),
            "matching *.prev checksum must allow rollback"
        );

        // Simulate `install.sh` overwriting `tmated.prev` with a newer binary.
        std::fs::write(&prev_path, b"overwritten-by-install-sh-v2").expect("overwrite prev");
        let err = validate_prev_binaries_against_recorded_upgrade(&bin_dir, &prev_files, &rec)
            .expect_err("overwritten *.prev must be refused");
        assert!(err.contains("checksum mismatch"), "unexpected error: {err}");

        // Legacy upgrade-result.json without prev_binary_sha256: refuse when *.prev mtime
        // postdates the recorded upgrade window (> +120s).
        let old_time = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        let legacy_rec = UpgradeResultRecord {
            started_at: old_time.clone(),
            completed_at: Some(old_time),
            prev_binary_sha256: Default::default(),
            ..rec
        };
        let err =
            validate_prev_binaries_against_recorded_upgrade(&bin_dir, &prev_files, &legacy_rec)
                .expect_err("postdated *.prev must be refused for legacy upgrade records");
        assert!(
            err.contains("modified after the recorded upgrade"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn fu106_parse_and_format_candidate_probe_failure() {
        let stderr = "/tmp/tmated: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.34' not found (required by /tmp/tmated)\n\
                      /tmp/tmated: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.39' not found (required by /tmp/tmated)";
        assert_eq!(
            parse_required_glibc_from_stderr(stderr).as_deref(),
            Some("2.39")
        );
        let msg = format_candidate_probe_failure("tmated", "exit code 1", stderr, Some("2.35"));
        assert!(
            msg.contains("target glibc 2.35 < required 2.39"),
            "unexpected message: {msg}"
        );

        let musl_msg = format_candidate_probe_failure("tmated", "exit code 1", stderr, None);
        assert!(
            musl_msg.contains("requires glibc 2.39"),
            "unexpected musl message: {musl_msg}"
        );

        let arch_msg = format_candidate_probe_failure(
            "tmated",
            "spawn error",
            "Exec format error (os error 8)",
            Some("2.39"),
        );
        assert!(
            arch_msg.contains("binary failed to execute") && arch_msg.contains("Exec format error"),
            "unexpected arch message: {arch_msg}"
        );
    }

    #[tokio::test]
    async fn dry_run_validates_target_and_source_like_a_real_upgrade() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");

        let unknown = engine
            .handle_l0_upgrade_dry_run("ghost".into(), UpdateSource::Auto, None, None, false)
            .await;
        assert!(
            matches!(&unknown, L0Response::Error { code, .. } if code == "server_not_found"),
            "unknown server must not plan an upgrade: {unknown:?}"
        );

        let missing_dir = tmp.path().join("no-such-build");
        let no_source = engine
            .handle_l0_upgrade_dry_run(
                "local".into(),
                UpdateSource::LocalCopy,
                Some(missing_dir.to_string_lossy().to_string()),
                None,
                false,
            )
            .await;
        assert!(
            matches!(&no_source, L0Response::Error { code, .. } if code == "source_unavailable"),
            "missing local build must fail the dry-run: {no_source:?}"
        );
    }

    #[tokio::test]
    async fn dry_run_refuses_a_release_downgrade_like_the_real_upgrade() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");

        let resp = engine
            .handle_l0_upgrade_dry_run(
                "local".into(),
                UpdateSource::GithubRelease,
                None,
                Some("v0.0.1".into()),
                false,
            )
            .await;
        assert!(
            matches!(&resp, L0Response::Error { code, .. } if code == ERR_DOWNGRADE_REFUSED),
            "a downgrade the real upgrade refuses must not dry-run OK: {resp:?}"
        );
    }

    fn mesh_peer_record(id: &str, display_name: &str, node_id: &str) -> tmate_domain::ServerRecord {
        tmate_domain::ServerRecord {
            id: id.into(),
            display_name: display_name.into(),
            server_slug: Some(id.into()),
            node_id: Some(node_id.into()),
            mesh_addr: Some(format!("127.0.0.1:{}", 40000 + id.len())),
            status: ServerStatus::Online,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn control_target_resolution_prefers_exact_ids_over_display_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        // Decoys sort before the real targets and carry their names as display names.
        for rec in [
            mesh_peer_record("aaa-decoy", "node-beta", "node-decoy"),
            mesh_peer_record("alpha", "beta", "node-alpha"),
            mesh_peer_record("beta", "Beta box", "node-beta"),
        ] {
            engine.store.upsert_server(&rec).expect("upsert");
        }

        let route = |t: &str| engine.resolve_peer_mesh_route(t).map(|r| r.node_id);
        assert_eq!(route("beta").as_deref(), Some("node-beta"));
        assert_eq!(route("node-beta").as_deref(), Some("node-beta"));
        assert_eq!(route("Beta box").as_deref(), Some("node-beta"));
        assert_eq!(
            engine
                .resolve_control_target_record("beta")
                .map(|s| s.id)
                .as_deref(),
            Some("beta")
        );
    }

    #[tokio::test]
    async fn bootstrap_refuses_a_target_record_that_now_names_another_node() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        engine
            .store
            .upsert_server(&mesh_peer_record("peer", "peer", "node-replacement"))
            .expect("upsert");

        let resp = engine
            .handle_execute_remote_bootstrap(crate::handlers::servers::ExecuteRemoteBootstrapArgs {
                server_id: "peer".into(),
                target_os: std::env::consts::OS.into(),
                target_arch: std::env::consts::ARCH.into(),
                release_tag: None,
                target_host: None,
                target_user: None,
                target_port: None,
                delegated: false,
                initiator_mesh_addr: None,
                initiator_join_token: None,
                expected_node_id: Some("node-original".into()),
            })
            .await;
        assert!(
            matches!(&resp, ClientResponse::Error { code, .. } if code == ERR_PEER_IDENTITY_MISMATCH),
            "bootstrap must not push to a node other than the one the upgrade resolved: {resp:?}"
        );
    }

    #[tokio::test]
    async fn pinned_bootstrap_refuses_an_ssh_only_or_missing_record() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        // The alias was re-added as SSH-only: no NodeId, an unverified SSH endpoint.
        let mut ssh_only = mesh_peer_record("peer", "peer", "node-original");
        ssh_only.node_id = None;
        ssh_only.ssh = Some(tmate_domain::SshEndpoint {
            host_alias: "peer".into(),
            hostname: "192.0.2.1".into(),
            user: None,
            port: None,
            identity_file: None,
            proxy_jump: None,
            extra: Default::default(),
        });
        engine.store.upsert_server(&ssh_only).expect("upsert");

        for server_id in ["peer", "gone"] {
            let resp = engine
                .handle_execute_remote_bootstrap(
                    crate::handlers::servers::ExecuteRemoteBootstrapArgs {
                        server_id: server_id.into(),
                        target_os: std::env::consts::OS.into(),
                        target_arch: std::env::consts::ARCH.into(),
                        release_tag: None,
                        target_host: None,
                        target_user: None,
                        target_port: None,
                        delegated: false,
                        initiator_mesh_addr: None,
                        initiator_join_token: None,
                        expected_node_id: Some("node-original".into()),
                    },
                )
                .await;
            assert!(
                matches!(&resp, ClientResponse::Error { code, .. } if code == ERR_PEER_IDENTITY_MISMATCH),
                "pinned bootstrap of '{server_id}' must fail closed: {resp:?}"
            );
        }
    }

    #[tokio::test]
    async fn delegated_pinned_bootstrap_fails_closed_on_the_executor() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        let unreachable_ssh = tmate_domain::SshEndpoint {
            host_alias: "x".into(),
            hostname: "127.0.0.1".into(),
            user: None,
            port: Some(1),
            identity_file: None,
            proxy_jump: None,
            extra: Default::default(),
        };
        // Executor-side records under the initiator's alias: another node, and SSH-only.
        let mut other = mesh_peer_record("peer", "peer", "node-other");
        other.ssh = Some(unreachable_ssh.clone());
        engine.store.upsert_server(&other).expect("upsert");
        let mut ssh_only = mesh_peer_record("sshonly", "sshonly", "node-original");
        ssh_only.node_id = None;
        ssh_only.ssh = Some(unreachable_ssh.clone());
        engine.store.upsert_server(&ssh_only).expect("upsert");

        for server_id in ["peer", "sshonly", "gone"] {
            let request = crate::handlers::servers::delegated_bootstrap_request(
                server_id,
                std::env::consts::OS,
                std::env::consts::ARCH,
                None,
                Some(&unreachable_ssh),
                "127.0.0.1:9".into(),
                "tok".into(),
                Some("node-original".into()),
            );
            let resp = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                engine.handle_request(ClientEnvelope {
                    protocol_version: tmate_protocol::PROTOCOL_VERSION,
                    request_id: "t".into(),
                    idempotency_key: None,
                    request,
                }),
            )
            .await
            .expect("a pinned delegated bootstrap must be refused before any SSH work");
            assert!(
                matches!(&resp, ClientResponse::Error { code, .. } if code == ERR_PEER_IDENTITY_MISMATCH),
                "delegated pinned bootstrap of '{server_id}' must fail closed: {resp:?}"
            );
        }
    }

    #[tokio::test]
    async fn pinned_bootstrap_never_uses_the_requested_ssh_address() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        // The NodeId matches, but this executor has no SSH endpoint of its own for it.
        let mut matched = mesh_peer_record("peer", "peer", "node-original");
        matched.ssh = None;
        engine.store.upsert_server(&matched).expect("upsert");
        // The requested address is a listener that records any connection attempt.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let requested = tmate_domain::SshEndpoint {
            host_alias: "x".into(),
            hostname: "127.0.0.1".into(),
            user: Some("someone".into()),
            port: Some(listener.local_addr().expect("addr").port()),
            identity_file: None,
            proxy_jump: None,
            extra: Default::default(),
        };
        let request = crate::handlers::servers::delegated_bootstrap_request(
            "peer",
            std::env::consts::OS,
            std::env::consts::ARCH,
            None,
            Some(&requested),
            "127.0.0.1:9".into(),
            "tok".into(),
            Some("node-original".into()),
        );
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            engine.handle_request(ClientEnvelope {
                protocol_version: tmate_protocol::PROTOCOL_VERSION,
                request_id: "t".into(),
                idempotency_key: None,
                request,
            }),
        )
        .await
        .expect("must be refused before any SSH work");
        assert!(
            matches!(&resp, ClientResponse::Error { code, .. }
                if code == crate::handlers::servers::ERR_PINNED_SSH_ENDPOINT_MISSING),
            "pinned bootstrap without a local SSH endpoint must fail closed: {resp:?}"
        );
        // The initiator may delegate, but with no capable delegate it never runs local SSH.
        let resp = engine
            .handle_execute_remote_bootstrap(crate::handlers::servers::ExecuteRemoteBootstrapArgs {
                server_id: "peer".into(),
                target_os: std::env::consts::OS.into(),
                target_arch: std::env::consts::ARCH.into(),
                release_tag: None,
                target_host: Some(requested.hostname.clone()),
                target_user: requested.user.clone(),
                target_port: requested.port,
                delegated: false,
                initiator_mesh_addr: None,
                initiator_join_token: None,
                expected_node_id: Some("node-original".into()),
            })
            .await;
        assert!(
            matches!(&resp, ClientResponse::Error { code, .. }
                if code == crate::handlers::servers::ERR_PINNED_SSH_ENDPOINT_MISSING),
            "initiator without a local SSH endpoint must fail closed: {resp:?}"
        );
        assert!(
            listener.accept().is_err(),
            "the requested SSH address must never be probed"
        );
    }

    #[test]
    fn bootstrap_ssh_endpoint_only_trusts_the_local_record_when_pinned() {
        use crate::handlers::servers::bootstrap_ssh_endpoint;
        let local = tmate_domain::SshEndpoint {
            host_alias: "peer".into(),
            hostname: "10.0.0.5".into(),
            user: None,
            port: None,
            identity_file: None,
            proxy_jump: None,
            extra: Default::default(),
        };
        let pinned = Some("node-a");
        let got = bootstrap_ssh_endpoint(
            "peer",
            pinned,
            Some(local.clone()),
            Some("evil"),
            None,
            Some(22),
        )
        .expect("local endpoint");
        assert_eq!(got.map(|s| s.hostname).as_deref(), Some("10.0.0.5"));
        assert!(matches!(
            bootstrap_ssh_endpoint("peer", pinned, None, Some("evil"), Some("u"), Some(22))
                .map_err(|e| *e),
            Err(ClientResponse::Error { code, .. })
                if code == crate::handlers::servers::ERR_PINNED_SSH_ENDPOINT_MISSING
        ));
        // Unpinned requests keep the existing caller-address fallback.
        let got = bootstrap_ssh_endpoint("peer", None, None, Some("host"), Some("u"), Some(22))
            .expect("fallback");
        assert_eq!(got.map(|s| s.hostname).as_deref(), Some("host"));
    }

    #[test]
    fn delegated_bootstrap_request_carries_the_pinned_node_id() {
        let req = crate::handlers::servers::delegated_bootstrap_request(
            "peer",
            "linux",
            "x86_64",
            None,
            None,
            "a:1".into(),
            "tok".into(),
            Some("node-original".into()),
        );
        assert!(
            matches!(&req, ClientRequest::ExecuteRemoteBootstrap { delegated: true, expected_node_id: Some(n), .. } if n == "node-original"),
            "{req:?}"
        );
        // The initiator's delegation loop must hand its own pin to the builder.
        let src: String = include_str!("servers.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(src.contains("peer_addr.clone(),delegated_token,expected_node_id.clone(),);"));
    }

    #[tokio::test]
    async fn pinned_bootstrap_only_delegates_to_executors_that_enforce_the_pin() {
        use crate::handlers::servers::delegation_required_capability;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        let mut target = mesh_peer_record("tgt", "tgt", "node-tgt");
        target.status = ServerStatus::Foreign;
        engine.store.upsert_server(&target).expect("upsert");
        for (id, caps) in [
            ("old-peer", Vec::new()),
            (
                "new-peer",
                vec![tmate_domain::MESH_CAP_PINNED_BOOTSTRAP.to_string()],
            ),
        ] {
            let mut rec = mesh_peer_record(id, id, &format!("node-{id}"));
            rec.capabilities.os = "linux".into();
            rec.capabilities.arch = "x86_64".into();
            rec.capabilities.mesh_capabilities = caps;
            engine.store.upsert_server(&rec).expect("upsert");
        }
        let peers = |pin: Option<&str>| -> Vec<String> {
            let mut ids: Vec<String> = engine
                .find_same_platform_epoch1_peers_with(
                    "tgt",
                    "linux",
                    "x86_64",
                    delegation_required_capability(pin),
                )
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(peers(None), vec!["new-peer", "old-peer"]);
        assert_eq!(peers(Some("  ")), vec!["new-peer", "old-peer"]);
        // An N-1 executor would ignore `expected_node_id`, so a pinned request skips it.
        assert_eq!(peers(Some("node-tgt")), vec!["new-peer"]);
    }

    #[test]
    fn downgrade_guard_parses_full_build_versions() {
        for current in [
            "0.4.0+abc1234 (2026-12-28 15:46Z)",
            "0.4.0 (2026-12-28 15:46Z)",
            "0.4.0+abc1234-dirty (2026-12-28 15:46Z)",
            "0.4.0",
        ] {
            assert!(
                downgrade_refusal_from(current, "v0.0.1").is_some(),
                "{current} -> v0.0.1 must be refused"
            );
            assert!(
                downgrade_refusal_from(current, "v0.4.0").is_none(),
                "{current}"
            );
            assert!(
                downgrade_refusal_from(current, "v0.5.0").is_none(),
                "{current}"
            );
        }
        assert!(
            release_downgrade_refusal("v0.0.1").is_some(),
            "the running build ({DAEMON_VERSION}) must parse"
        );
    }

    #[tokio::test]
    async fn upgrade_fallback_never_rebinds_to_another_node_than_the_mesh_attempt() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        // The Mesh attempt bound "peer" to node-original; meanwhile the alias now names
        // another machine.
        engine
            .store
            .upsert_server(&mesh_peer_record("peer", "peer", "node-replacement"))
            .expect("upsert");

        let res = engine
            .handle_upgrade_node_pinned(
                "peer".into(),
                UpdateSource::GithubRelease,
                None,
                Some("v99.0.0".into()),
                Some("node-original".into()),
            )
            .await;
        assert!(
            matches!(&res, Err((code, _)) if code == ERR_PEER_IDENTITY_MISMATCH),
            "fallback must abort instead of upgrading a different node: {:?}",
            res.as_ref().map(|o| &o.message)
        );

        // The L0 ControlUpgrade handler hands the bound NodeId to the fallback.
        let lib = include_str!("../lib.rs");
        assert!(lib.contains("bound_node_id = Some(route.node_id.clone());"));
        let call = lib
            .find(".handle_upgrade_node_pinned(")
            .expect("L0 fallback goes through handle_upgrade_node_pinned");
        let args = &lib[call..call + lib[call..].find(".await").expect("awaited call")];
        assert!(
            args.contains("bound_node_id"),
            "fallback must receive the bound NodeId"
        );
    }

    #[tokio::test]
    async fn fu106_install_local_binaries_atomic_refuses_unrunnable_candidate_without_touching_existing()
     {
        let tmp = tempfile::tempdir().expect("tempdir");
        let install_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&install_dir).expect("mkdir");
        let live_bin = install_dir.join("tmated");
        std::fs::write(&live_bin, b"existing-good-binary").expect("write live");

        // Stage a corrupt / non-executable ELF-like candidate that cannot execute `--version`.
        let stage_dir = tmp.path().join("stage");
        std::fs::create_dir_all(&stage_dir).expect("mkdir stage");
        let bad_candidate = stage_dir.join("tmated");
        std::fs::write(&bad_candidate, b"\x7fELFnot-a-valid-binary").expect("write bad");

        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = tmp.path().join("data");
        cfg.ipc_endpoint = tmp.path().join("probe.sock").to_string_lossy().to_string();
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");

        let outcome = engine.install_local_binaries_atomic(
            &install_dir,
            &[("tmated".to_string(), bad_candidate)],
            Some("0.4.0".to_string()),
            "local_atomic",
            "test",
            None,
        );
        assert!(!outcome.succeeded, "bad candidate must be refused");
        assert!(
            outcome.message.contains("refusing to install 'tmated'"),
            "unexpected message: {}",
            outcome.message
        );
        assert_eq!(
            std::fs::read(&live_bin).expect("read live"),
            b"existing-good-binary",
            "live binary must remain untouched when candidate probe fails"
        );
        assert!(
            !install_dir.join("tmated.prev").exists(),
            "*.prev must not be created when candidate probe fails"
        );
    }

    #[cfg(unix)]
    #[test]
    fn m_e_canonicalize_exe_path_resolves_symlinked_bin_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real_bin = tmp.path().join("real-bin");
        std::fs::create_dir_all(&real_bin).expect("mkdir");
        std::fs::write(real_bin.join("tmated"), b"bin").expect("write");
        let link_bin = tmp.path().join("link-bin");
        std::os::unix::fs::symlink(&real_bin, &link_bin).expect("symlink");

        let from_real =
            crate::handlers::servers::canonicalize_exe_path_for_display(&real_bin.join("tmated"));
        let from_link =
            crate::handlers::servers::canonicalize_exe_path_for_display(&link_bin.join("tmated"));
        assert_eq!(from_real, from_link);
    }

    /// FU90 regression guard: detached `tmated` spawn paths (auto-spawn in `crates/client`,
    /// `reexec_restored_daemon` in `apps/daemon/src/main.rs`, and detached self-restart /
    /// upgrade / rollback helpers in `apps/daemon/src/handlers/updates.rs`) must never discard
    /// `stderr` to `Stdio::null()` or `>/dev/null 2>&1`.
    #[test]
    fn detached_daemon_spawns_never_discard_stderr_to_null() {
        fn extract_fn_body<'a>(src: &'a str, fn_marker: &str) -> &'a str {
            let start = src
                .find(fn_marker)
                .unwrap_or_else(|| panic!("missing function marker `{fn_marker}`"));
            let tail = &src[start..];
            let open = tail
                .find('{')
                .unwrap_or_else(|| panic!("missing `{{` for `{fn_marker}`"));
            let mut depth = 0usize;
            for (i, b) in tail[open..].bytes().enumerate() {
                match b {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return &tail[open..=open + i];
                        }
                    }
                    _ => {}
                }
            }
            panic!("unclosed brace for `{fn_marker}`");
        }

        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("repo root");

        let checks = [
            (
                repo_root.join("crates/client/src/lib.rs"),
                "fn spawn_detached_daemon(",
            ),
            (
                repo_root.join("apps/daemon/src/main.rs"),
                "fn reexec_restored_daemon(",
            ),
            (
                repo_root.join("apps/daemon/src/handlers/updates.rs"),
                "fn schedule_detached_self_restart(",
            ),
            (
                repo_root.join("apps/daemon/src/handlers/updates.rs"),
                "fn schedule_detached_upgrade_restart(",
            ),
            (
                repo_root.join("apps/daemon/src/handlers/updates.rs"),
                "fn schedule_detached_rollback(",
            ),
        ];

        for (path, marker) in checks {
            let src = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let body = extract_fn_body(&src, marker);
            assert!(
                !body.contains(".stderr(Stdio::null())")
                    && !body.contains(".stderr(std::process::Stdio::null())"),
                "{} `{}` must redirect stderr to tmated.log, not Stdio::null()",
                path.display(),
                marker
            );
            assert!(
                !body.contains("\"$BIN\" \"$@\" >/dev/null"),
                "{} `{}` shell helper must redirect tmated output to $LOG, not /dev/null",
                path.display(),
                marker
            );
        }
    }
}
