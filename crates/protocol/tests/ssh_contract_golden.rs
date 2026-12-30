//! Golden JSON snapshot & compatibility guards for the Epoch 1 Frozen SSH / CLI contract.
//!
//! Scope boundary: locks FORMATS, PATHS, COMMANDS, and EXIT CODES only — never trust semantics
//! (e.g. `paired => full trust` is current behaviour, not a frozen contract; extra attestations
//! such as user-signed node attestations may be exchanged post-handshake at L3).
//!
//! Mirrors `l0_golden_snapshots.rs`: changing any frozen path, IPC endpoint, Mesh port,
//! `tmated --build-info` field, or CLI exit code fails unless the corresponding snapshot under
//! `crates/protocol/snapshots/ssh/` is intentionally updated via `UPDATE_SSH_SNAPSHOTS=1`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tmate_protocol::PROTOCOL_VERSION;
use tmate_protocol::l0::{EPOCH, L0_VERSION};
use tmate_protocol::ssh_contract::{
    AGENT_HOOKS_DIRNAME, ARTIFACTS_DIRNAME, ARTIFACTS_SUMS_FILENAME, BACKUPS_DIRNAME,
    BOOT_GUARD_FILENAME, CliExitCode, ContractOs, DAEMON_READY_FILENAME, DB_FILENAME,
    DEFAULT_MESH_LISTEN_ADDR, DEFAULT_MESH_PORT, DaemonBuildInfoJson, ENV_SYNC_GEN_REL,
    IDENTITY_DIRNAME, LOCK_FILENAME, LOG_FILENAME, MEMORY_DB_FILENAME, MESH_TLS_SNI,
    NODE_CERT_FILENAME, NODE_KEY_FILENAME, OTA_STAGE_DIRNAME, PRE_UPGRADE_BACKUP_PREFIX,
    RUNNERS_DIRNAME, SANDBOX_MESH_LISTEN_ADDR, SCP_STAGE_DIRNAME, SERVERS_TOML_FILENAME,
    SOCKET_FILENAME, UPGRADE_RESULT_FILENAME, binary_names, default_config_dir, default_data_dir,
    default_install_dir, ipc_endpoint_name, prev_binary_name, runner_ipc_endpoint_name,
};

const SSH_CONTRACT_HINT: &str = "Frozen SSH/CLI contract changed! See docs/design/EPOCH1.md (Frozen SSH / CLI Contract) and AGENTS.md §2: changes must be additive-only within the >=12 month / >=2 minor compat window, carry a COMPAT(sunset, scope: l0) tag when applicable, and update snapshots intentionally with UPDATE_SSH_SNAPSHOTS=1.";

fn snapshots_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("snapshots")
        .join("ssh")
}

fn assert_golden_json<T: Serialize>(name: &str, value: &T) -> String {
    let dir = snapshots_dir();
    let path = dir.join(format!("{name}.json"));
    let actual = format!(
        "{}\n",
        serde_json::to_string_pretty(value)
            .expect("serialize SSH contract value")
            .replace("\r\n", "\n")
    );

    if std::env::var("UPDATE_SSH_SNAPSHOTS").as_deref() == Ok("1") {
        std::fs::create_dir_all(&dir).expect("create snapshots/ssh dir");
        std::fs::write(&path, actual.as_bytes()).expect("write SSH contract snapshot");
    }

    let expected_raw = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "Missing SSH contract golden snapshot `{}` ({e}). {SSH_CONTRACT_HINT}",
            path.display()
        )
    });
    let expected = expected_raw.replace("\r\n", "\n");
    assert_eq!(
        actual, expected,
        "SSH contract golden snapshot mismatch for `{name}.json`!\n{SSH_CONTRACT_HINT}"
    );
    expected
}

#[derive(Serialize)]
struct OsInstallContract {
    install_dir: String,
    binaries: Vec<&'static str>,
    prev_binaries: Vec<String>,
    scp_stage_dir: String,
}

#[derive(Serialize)]
struct InstallPathsSnapshot {
    linux: OsInstallContract,
    windows: OsInstallContract,
}

#[test]
fn ssh_contract_install_paths_golden() {
    let linux_bins = binary_names(ContractOs::Linux).to_vec();
    let win_bins = binary_names(ContractOs::Windows).to_vec();
    let linux_install = default_install_dir(ContractOs::Linux, "/home/alice");
    let win_install = default_install_dir(ContractOs::Windows, r"C:\Users\alice\AppData\Local");

    let snap = InstallPathsSnapshot {
        linux: OsInstallContract {
            scp_stage_dir: format!("{linux_install}/{SCP_STAGE_DIRNAME}"),
            prev_binaries: linux_bins.iter().map(|b| prev_binary_name(b)).collect(),
            install_dir: linux_install,
            binaries: linux_bins,
        },
        windows: OsInstallContract {
            scp_stage_dir: format!(r"{win_install}\{SCP_STAGE_DIRNAME}"),
            prev_binaries: win_bins.iter().map(|b| prev_binary_name(b)).collect(),
            install_dir: win_install,
            binaries: win_bins,
        },
    };
    assert_golden_json("install_paths_and_binaries", &snap);
}

#[derive(Serialize)]
struct DataConfigLayoutSnapshot {
    linux_data_dir_prod: String,
    linux_data_dir_sandbox: String,
    linux_config_dir_prod: String,
    linux_config_dir_sandbox: String,
    windows_data_dir_prod: String,
    windows_data_dir_sandbox: String,
    windows_config_dir_prod: String,
    windows_config_dir_sandbox: String,
    db_filename: &'static str,
    memory_db_filename: &'static str,
    lock_filename: &'static str,
    log_filename: &'static str,
    socket_filename: &'static str,
    runners_dirname: &'static str,
    identity_dirname: &'static str,
    node_cert_filename: &'static str,
    node_key_filename: &'static str,
    artifacts_dirname: &'static str,
    artifacts_sums_filename: &'static str,
    ota_stage_dirname: &'static str,
    backups_dirname: &'static str,
    pre_upgrade_backup_prefix: &'static str,
    boot_guard_filename: &'static str,
    upgrade_result_filename: &'static str,
    daemon_ready_filename: &'static str,
    agent_hooks_dirname: &'static str,
    env_sync_gen_rel: &'static str,
    servers_toml_filename: &'static str,
}

#[test]
fn ssh_contract_data_and_config_layout_golden() {
    let snap = DataConfigLayoutSnapshot {
        linux_data_dir_prod: default_data_dir(ContractOs::Linux, "/home/alice/.local/share", false),
        linux_data_dir_sandbox: default_data_dir(
            ContractOs::Linux,
            "/home/alice/.local/share",
            true,
        ),
        linux_config_dir_prod: default_config_dir(ContractOs::Linux, "/home/alice/.config", false),
        linux_config_dir_sandbox: default_config_dir(
            ContractOs::Linux,
            "/home/alice/.config",
            true,
        ),
        windows_data_dir_prod: default_data_dir(
            ContractOs::Windows,
            r"C:\Users\alice\AppData\Local",
            false,
        ),
        windows_data_dir_sandbox: default_data_dir(
            ContractOs::Windows,
            r"C:\Users\alice\AppData\Local",
            true,
        ),
        windows_config_dir_prod: default_config_dir(
            ContractOs::Windows,
            r"C:\Users\alice\AppData\Roaming",
            false,
        ),
        windows_config_dir_sandbox: default_config_dir(
            ContractOs::Windows,
            r"C:\Users\alice\AppData\Roaming",
            true,
        ),
        db_filename: DB_FILENAME,
        memory_db_filename: MEMORY_DB_FILENAME,
        lock_filename: LOCK_FILENAME,
        log_filename: LOG_FILENAME,
        socket_filename: SOCKET_FILENAME,
        runners_dirname: RUNNERS_DIRNAME,
        identity_dirname: IDENTITY_DIRNAME,
        node_cert_filename: NODE_CERT_FILENAME,
        node_key_filename: NODE_KEY_FILENAME,
        artifacts_dirname: ARTIFACTS_DIRNAME,
        artifacts_sums_filename: ARTIFACTS_SUMS_FILENAME,
        ota_stage_dirname: OTA_STAGE_DIRNAME,
        backups_dirname: BACKUPS_DIRNAME,
        pre_upgrade_backup_prefix: PRE_UPGRADE_BACKUP_PREFIX,
        boot_guard_filename: BOOT_GUARD_FILENAME,
        upgrade_result_filename: UPGRADE_RESULT_FILENAME,
        daemon_ready_filename: DAEMON_READY_FILENAME,
        agent_hooks_dirname: AGENT_HOOKS_DIRNAME,
        env_sync_gen_rel: ENV_SYNC_GEN_REL,
        servers_toml_filename: SERVERS_TOML_FILENAME,
    };
    assert_golden_json("data_and_config_layout", &snap);
}

#[derive(Serialize)]
struct IpcEndpointsSnapshot {
    linux_prod: String,
    linux_sandbox: String,
    windows_prod: String,
    windows_sandbox: String,
    linux_runner: String,
    windows_runner: String,
}

#[test]
fn ssh_contract_ipc_endpoints_golden() {
    let linux_prod_dir = default_data_dir(ContractOs::Linux, "/home/alice/.local/share", false);
    let linux_sbx_dir = default_data_dir(ContractOs::Linux, "/home/alice/.local/share", true);
    let win_prod_dir =
        default_data_dir(ContractOs::Windows, r"C:\Users\alice\AppData\Local", false);
    let win_sbx_dir = default_data_dir(ContractOs::Windows, r"C:\Users\alice\AppData\Local", true);

    let snap = IpcEndpointsSnapshot {
        linux_prod: ipc_endpoint_name(ContractOs::Linux, &linux_prod_dir, false),
        linux_sandbox: ipc_endpoint_name(ContractOs::Linux, &linux_sbx_dir, true),
        windows_prod: ipc_endpoint_name(ContractOs::Windows, &win_prod_dir, false),
        windows_sandbox: ipc_endpoint_name(ContractOs::Windows, &win_sbx_dir, true),
        linux_runner: runner_ipc_endpoint_name(ContractOs::Linux, &linux_prod_dir, "run-abc123"),
        windows_runner: runner_ipc_endpoint_name(ContractOs::Windows, &win_prod_dir, "run-abc123"),
    };
    assert_golden_json("ipc_endpoints", &snap);
}

#[derive(Serialize)]
struct MeshIdentitySnapshot {
    default_mesh_port: u16,
    default_mesh_listen_addr: &'static str,
    sandbox_mesh_listen_addr: &'static str,
    mesh_tls_sni: &'static str,
    linux_node_cert: String,
    linux_node_key: String,
    windows_node_cert: String,
    windows_node_key: String,
}

#[test]
fn ssh_contract_mesh_and_identity_golden() {
    let linux_data = default_data_dir(ContractOs::Linux, "/home/alice/.local/share", false);
    let win_data = default_data_dir(ContractOs::Windows, r"C:\Users\alice\AppData\Local", false);
    let snap = MeshIdentitySnapshot {
        default_mesh_port: DEFAULT_MESH_PORT,
        default_mesh_listen_addr: DEFAULT_MESH_LISTEN_ADDR,
        sandbox_mesh_listen_addr: SANDBOX_MESH_LISTEN_ADDR,
        mesh_tls_sni: MESH_TLS_SNI,
        linux_node_cert: format!("{linux_data}/{IDENTITY_DIRNAME}/{NODE_CERT_FILENAME}"),
        linux_node_key: format!("{linux_data}/{IDENTITY_DIRNAME}/{NODE_KEY_FILENAME}"),
        windows_node_cert: format!(r"{win_data}\{IDENTITY_DIRNAME}\{NODE_CERT_FILENAME}"),
        windows_node_key: format!(r"{win_data}\{IDENTITY_DIRNAME}\{NODE_KEY_FILENAME}"),
    };
    assert_golden_json("mesh_and_identity", &snap);
}

#[test]
fn ssh_contract_daemon_build_info_golden_and_compat() {
    let sample = DaemonBuildInfoJson {
        app_version: "0.4.0+0e3a002 (release, 2026-12-30 04:00Z)".to_string(),
        epoch: EPOCH,
        l0_version: L0_VERSION,
        protocol_version: PROTOCOL_VERSION,
        storage_schema: 1,
    };
    let expected = assert_golden_json("daemon_build_info_v0_4_0", &sample);

    // Backward-compat: recorded v0.4.0 output must deserialize cleanly.
    let recorded_v040 = r#"{"app_version":"0.4.0+0e3a002 (release, 2026-12-30 04:00Z)","epoch":1,"l0_version":1,"protocol_version":1,"storage_schema":1}"#;
    let parsed_old: DaemonBuildInfoJson =
        serde_json::from_str(recorded_v040).expect("parse recorded v0.4.0 --build-info output");
    assert_eq!(parsed_old, sample);

    // Forward-compat: future additive fields must be ignored cleanly.
    let mut val: Value = serde_json::from_str(&expected).expect("parse golden as Value");
    val.as_object_mut().expect("object").insert(
        "target_triple".to_string(),
        Value::String("x86_64-unknown-linux-musl".to_string()),
    );
    let with_extra = serde_json::to_string(&val).expect("re-serialize");
    let parsed_future: DaemonBuildInfoJson =
        serde_json::from_str(&with_extra).expect("ignore unknown additive fields");
    assert_eq!(parsed_future, sample);
}

#[derive(Serialize, Deserialize)]
struct ExitCodeEntry {
    variant: CliExitCode,
    code: i32,
}

#[test]
fn ssh_contract_cli_exit_codes_golden() {
    let entries = vec![
        ExitCodeEntry {
            variant: CliExitCode::Success,
            code: CliExitCode::Success.code(),
        },
        ExitCodeEntry {
            variant: CliExitCode::GeneralError,
            code: CliExitCode::GeneralError.code(),
        },
        ExitCodeEntry {
            variant: CliExitCode::ProtocolMismatch,
            code: CliExitCode::ProtocolMismatch.code(),
        },
    ];
    let expected = assert_golden_json("cli_exit_codes", &entries);
    let round_tripped: Vec<ExitCodeEntry> =
        serde_json::from_str(&expected).expect("deserialize cli_exit_codes golden");
    assert_eq!(round_tripped.len(), 3);
    assert_eq!(round_tripped[0].code, 0);
    assert_eq!(round_tripped[1].code, 1);
    assert_eq!(round_tripped[2].code, 2);
}

#[test]
fn ssh_contract_snapshots_directory_matches_exact_manifest() {
    // Static guard: every file under `crates/protocol/snapshots/ssh/` must be accounted for
    // by either this test suite or `crates/ssh-bootstrap/tests/ssh_commands_golden.rs`.
    let expected_files: BTreeSet<&str> = [
        "cli_exit_codes.json",
        "daemon_build_info_v0_4_0.json",
        "data_and_config_layout.json",
        "install_paths_and_binaries.json",
        "ipc_endpoints.json",
        "mesh_and_identity.json",
        "release_plan_linux.json",
        "release_plan_windows.json",
        "remote_cmd_bootstrap_posix.json",
        "remote_cmd_bootstrap_windows.json",
        "remote_cmd_existing_join_posix.json",
        "remote_cmd_existing_join_windows.json",
        "remote_cmd_probe_posix.json",
        "remote_cmd_restart_posix.json",
        "remote_cmd_scp_install_extra_join_posix.json",
        "remote_cmd_scp_install_posix.json",
        "remote_cmd_scp_prep_posix.json",
        "remote_cmd_teardown_posix.json",
    ]
    .into_iter()
    .collect();

    let dir = snapshots_dir();
    let actual_files: BTreeSet<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().to_string();
            name.ends_with(".json").then_some(name)
        })
        .collect();
    let actual_refs: BTreeSet<&str> = actual_files.iter().map(String::as_str).collect();
    assert_eq!(
        actual_refs, expected_files,
        "crates/protocol/snapshots/ssh/ manifest drift!\n{SSH_CONTRACT_HINT}"
    );
}
