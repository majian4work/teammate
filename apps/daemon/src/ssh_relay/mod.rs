//! SSH agent relay across the user's own Mesh (design: `docs/design/todo/SSH_AGENT_RELAY.md`).
//!
//! - **Provider**: serves allowlisted agent messages from paired, mTLS-authenticated peers to the
//!   real local agent while the Mesh-wide switch is on and the agent is available locally.
//! - **Consumer**: exposes an aggregating agent endpoint (Unix socket under `<data_dir>/ssh-agent/`,
//!   Windows owner-only Named Pipe `\\.\pipe\tmate-ssh-agent-<id>`) that merges the local agent
//!   (if any) with remote providers and routes signatures by key blob.
//! - **Presence**: every node publishes its own credential availability + `Host` → `.pub`
//!   mapping in the shared user settings document (`node_creds`).

pub mod agent;
mod consumer;
pub mod host_keys;
pub mod inject;
mod presence;
pub mod proto;
mod provider;
#[cfg(windows)]
mod win_pipe;

pub(crate) use presence::managed_relay_marker;

use std::collections::{BTreeMap, HashMap, VecDeque};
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
/// Concurrent local client connections on the aggregating endpoint; further clients wait (Unix
/// backlog) or see a busy pipe (Windows) instead of piling up tasks.
pub const MAX_CONSUMER_CONNS: usize = 32;
/// A local client connection idle (no request header) for this long is closed.
pub const CONSUMER_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Bound for reading the rest of a started frame and for writing a reply.
pub const FRAME_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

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

/// How long a provider remembers a consumer `Close`.
pub const CLOSED_CONN_TTL_MS: i64 = 5 * 60_000;
/// Upper bound on remembered `Close`s (oldest evicted first).
pub const MAX_CLOSED_CONNS: usize = 4096;

/// Provider-side `(peer, conn_id)` pairs the consumer already closed. `Close` and `Relay` travel
/// on separate TLS streams, so a `Relay` may arrive after its `Close`; it must never reopen a
/// connection to the local agent. Bounded by [`CLOSED_CONN_TTL_MS`] and [`MAX_CLOSED_CONNS`].
#[derive(Default)]
pub(crate) struct ClosedConns {
    at: HashMap<(String, String), i64>,
    order: VecDeque<((String, String), i64)>,
}

impl ClosedConns {
    fn prune(&mut self, now: i64) {
        while let Some((_, t)) = self.order.front() {
            if now - *t < CLOSED_CONN_TTL_MS && self.order.len() <= MAX_CLOSED_CONNS {
                break;
            }
            let (key, t) = self.order.pop_front().expect("front exists");
            if self.at.get(&key) == Some(&t) {
                self.at.remove(&key);
            }
        }
    }

    pub(crate) fn mark(&mut self, key: (String, String), now: i64) {
        self.at.insert(key.clone(), now);
        self.order.push_back((key, now));
        self.prune(now);
    }

    pub(crate) fn contains(&mut self, key: &(String, String), now: i64) -> bool {
        self.prune(now);
        self.at.contains_key(key)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.at.len()
    }
}

#[derive(Default)]
struct ConsumerHandle {
    active: bool,
    shutdown: Option<tokio::sync::watch::Sender<bool>>,
    mappings: Vec<SshHostKeyMapping>,
    /// Endpoint of the current activation (Windows: a fresh pipe name every time it starts).
    endpoint: Option<PathBuf>,
}

#[derive(Default)]
pub(crate) struct SshRelayRuntime {
    overrides: RwLock<BTreeMap<DynamicCredentialKind, bool>>,
    agent_path: RwLock<Option<PathBuf>>,
    agent_path_initialized: std::sync::atomic::AtomicBool,
    host_keys: Mutex<HostKeysCache>,
    provider_conns: ProviderConnMap,
    /// Always locked after `provider_conns` (never the other way round).
    closed_conns: Mutex<ClosedConns>,
    consumer: Mutex<ConsumerHandle>,
    reconcile_lock: tokio::sync::Mutex<()>,
    next_conn: AtomicU64,
    /// Test hook: the pipe name the next activation uses instead of a random one.
    #[cfg(all(test, windows))]
    pipe_name_override: Mutex<Option<String>>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: &str) -> (String, String) {
        ("peer".to_string(), c.to_string())
    }

    #[test]
    fn closed_conn_markers_expire_and_stay_bounded() {
        let mut c = ClosedConns::default();
        c.mark(key("a"), 1_000);
        assert!(c.contains(&key("a"), 1_000 + CLOSED_CONN_TTL_MS - 1));
        assert!(!c.contains(&key("b"), 1_000));
        assert!(!c.contains(&key("a"), 1_000 + CLOSED_CONN_TTL_MS));
        for i in 0..MAX_CLOSED_CONNS + 10 {
            c.mark(key(&i.to_string()), 5_000_000);
        }
        assert_eq!(c.len(), MAX_CLOSED_CONNS);
        assert!(!c.contains(&key("0"), 5_000_000), "oldest evicted first");
        assert!(c.contains(&key(&(MAX_CLOSED_CONNS + 9).to_string()), 5_000_000));
    }
}
