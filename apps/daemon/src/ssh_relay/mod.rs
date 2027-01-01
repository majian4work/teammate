//! SSH agent relay across the user's own Mesh (design: `docs/design/todo/SSH_AGENT_RELAY.md`).
//!
//! - **Provider**: serves allowlisted agent messages from paired, mTLS-authenticated peers to the
//!   real local agent while the Mesh-wide switch is on and the agent is available locally.
//! - **Consumer** (Unix): exposes an aggregating agent socket under `<data_dir>/ssh-agent/` that
//!   merges the local agent (if any) with remote providers and routes signatures by key blob.
//! - **Presence**: every node publishes its own credential availability + `Host` → `.pub`
//!   mapping in the shared user settings document (`node_creds`).

pub mod agent;
mod consumer;
pub mod host_keys;
pub mod inject;
mod presence;
pub mod proto;
mod provider;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use tmate_domain::{DynamicCredentialKind, SshHostKeyMapping};

/// How long REQUEST_IDENTITIES waits for each provider before answering without it.
pub const IDENTITIES_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);
/// Signing may wait on `ssh-add -c` confirmation or a hardware key touch on the provider.
pub const SIGN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Provider-side agent connections idle longer than this are closed.
pub const PROVIDER_IDLE_CLOSE_MS: i64 = 60_000;
pub const MAX_PROVIDER_CONNS_PER_PEER: usize = 32;

#[derive(Default)]
struct HostKeysCache {
    key: Option<(Option<SystemTime>, Option<PathBuf>)>,
    value: Vec<SshHostKeyMapping>,
}

pub(crate) struct ProviderConn {
    stream: tokio::sync::Mutex<Option<agent::AgentStream>>,
    last_used_ms: AtomicI64,
    /// Set (and `cancel` notified) when the connection is removed: `Close`, switch off, idle,
    /// or error. Queued requests check it after acquiring `stream` and never reach the agent.
    closed: std::sync::atomic::AtomicBool,
    cancel: tokio::sync::Notify,
}

impl ProviderConn {
    fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.cancel.notify_waiters();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

type ProviderConnMap = Arc<Mutex<HashMap<(String, String), Arc<ProviderConn>>>>;

#[derive(Default)]
struct ConsumerHandle {
    active: bool,
    shutdown: Option<tokio::sync::watch::Sender<bool>>,
    mappings: Vec<SshHostKeyMapping>,
}

#[derive(Default)]
pub(crate) struct SshRelayRuntime {
    overrides: RwLock<BTreeMap<DynamicCredentialKind, bool>>,
    agent_path: RwLock<Option<PathBuf>>,
    agent_path_initialized: std::sync::atomic::AtomicBool,
    host_keys: Mutex<HostKeysCache>,
    provider_conns: ProviderConnMap,
    consumer: Mutex<ConsumerHandle>,
    reconcile_lock: tokio::sync::Mutex<()>,
    #[cfg_attr(not(unix), allow(dead_code))]
    next_conn: AtomicU64,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
