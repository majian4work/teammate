//! Cross-epoch first frame on a live connection (`docs/design/EPOCH2.md` §8).
//!
//! Both sides of every Epoch 2 connection go through here before any layered frame:
//! [`accept_first_frame`] for the side that accepts (local IPC server, Mesh listener,
//! runner) and [`dial_first_frame`] for the side that connects (local client, Mesh dialer,
//! `tmated` attaching a runner). A peer of another epoch ends in a terminal [`Refusal`]
//! carrying the only allowed [`Recovery`]; it is never retried, spawned over, paired or
//! upgraded, and it is kept distinct from transport failures.
//!
//! Not wired into production yet: the Epoch 1 listeners and dialers stay the default until
//! the cutover, and wiring every one of them through these two functions is a mandatory
//! gate of E2-40 (Mesh with E2-41; `docs/design/EPOCH2.md` §10). Each entry point then
//! calls the matching function on its raw stream before any layered frame:
//!
//! | Entry point | Call | Foreign recovery |
//! |---|---|---|
//! | local IPC server / runner | `accept_first_frame::<IpcHello / RunnerHello>` | [`Recovery::RejectedDialer`] |
//! | local client | `dial_first_frame::<IpcHelloAck>` | [`Recovery::IncompatibleDaemon`] |
//! | `tmated` attaching a runner | `dial_first_frame::<RunnerHelloAck>` | [`Recovery::IsolateRunner`] |
//! | Mesh listener / dialer (after mTLS) | `accept_first_frame::<MeshHello>` / `dial_first_frame::<MeshHelloAck>` | [`Recovery::ReinstallViaSsh`] |

use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{Instant, timeout_at};

use super::hello::{
    self, ForeignPeer, HELLO_LEN_PREFIX, HelloError, HelloMessage, HelloPath, decode_hello,
    encode_hello, foreign_message, hello_len, rejection_frame,
};

/// Default wait for the peer's first frame, on both the accepting and the dialing side.
pub const FIRST_FRAME_DEADLINE: Duration = Duration::from_secs(5);

/// After the one rejection, at most how long the acceptor keeps discarding the rest of the
/// peer's request so closing does not reset the connection before the peer reads the
/// rejection. Never extends past the first-frame deadline.
const LINGER: Duration = Duration::from_millis(250);

/// Upper bound on bytes discarded while lingering.
const LINGER_MAX: usize = hello::HELLO_MAX_LEN as usize;

/// Which end of the connection this process is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Acceptor,
    Dialer,
}

/// The only action left once a peer is Foreign. None of them retries, spawns, pairs or
/// upgrades.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// A local client reached a `tmated` of another epoch: show the incompatible-daemon
    /// notice and stop. A process answered, so never auto-spawn or reconnect in a loop.
    IncompatibleDaemon,
    /// A Mesh peer of another epoch, in either dial direction: record
    /// `ServerStatus::Foreign` with the reported version. The only offered action is
    /// Reinstall via SSH; pairing and trust material stay untouched.
    ReinstallViaSsh,
    /// `tmated` reached a runner of another epoch: isolate it, never re-attach and never
    /// kill it, so its PTY lives until the user closes it.
    IsolateRunner,
    /// A local client or `tmated` of another epoch dialed this IPC server or runner. It
    /// was answered once with the Epoch-1-readable rejection and closed; nothing is stored.
    RejectedDialer,
}

impl Recovery {
    /// The recovery for a Foreign peer on `path`, seen from `role`.
    pub fn for_peer(path: HelloPath, role: Role) -> Self {
        match (path, role) {
            (HelloPath::Mesh, _) => Self::ReinstallViaSsh,
            (HelloPath::Ipc, Role::Dialer) => Self::IncompatibleDaemon,
            (HelloPath::Runner, Role::Dialer) => Self::IsolateRunner,
            (HelloPath::Ipc | HelloPath::Runner, Role::Acceptor) => Self::RejectedDialer,
        }
    }

    /// Stable machine-readable code.
    pub fn code(self) -> &'static str {
        match self {
            Self::IncompatibleDaemon => "incompatible_daemon",
            Self::ReinstallViaSsh => "reinstall_via_ssh",
            Self::IsolateRunner => "isolate_runner",
            Self::RejectedDialer => "rejected_dialer",
        }
    }
}

/// A terminal cross-epoch result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub path: HelloPath,
    pub role: Role,
    pub peer: ForeignPeer,
    pub recovery: Recovery,
}

impl Refusal {
    fn new(path: HelloPath, role: Role, peer: ForeignPeer) -> Self {
        Self {
            path,
            role,
            peer,
            recovery: Recovery::for_peer(path, role),
        }
    }

    /// The peer's reported version, or `"unknown"`.
    pub fn peer_version(&self) -> &str {
        self.peer.app_version.as_deref().unwrap_or("unknown")
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "foreign peer (epoch {}, Teammate {}, {}): {}",
            self.peer.epoch,
            self.peer_version(),
            self.peer.reason.code(),
            match self.recovery {
                Recovery::IncompatibleDaemon =>
                    "the running tmated is incompatible; reinstall Teammate",
                Recovery::ReinstallViaSsh => "reinstall via SSH",
                Recovery::IsolateRunner => "runner isolated and left running",
                Recovery::RejectedDialer => "rejected",
            }
        )
    }
}

/// Why the first frame did not yield a usable Hello/Ack.
#[derive(Debug, thiserror::Error)]
pub enum FirstFrameError {
    /// The peer is of another epoch. Terminal; follow [`Refusal::recovery`].
    #[error("{0}")]
    Foreign(Refusal),
    /// Same-epoch failure (invalid Hello, no common L0, peer rejection) or a transport
    /// failure before a whole frame arrived.
    #[error(transparent)]
    Hello(HelloError),
    /// No whole first frame within the deadline.
    #[error("no first frame within {0:?}")]
    Timeout(Duration),
}

impl FirstFrameError {
    pub fn refusal(&self) -> Option<&Refusal> {
        match self {
            Self::Foreign(refusal) => Some(refusal),
            _ => None,
        }
    }

    /// Only transport failures may be retried, with backoff. A Foreign peer, a rejection
    /// or an invalid Hello is a definite answer from a live process.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Timeout(_) | Self::Hello(HelloError::Io(_) | HelloError::Truncated { .. })
        )
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Foreign(_) => "foreign",
            Self::Hello(e) => e.code(),
            Self::Timeout(_) => "first_frame_timeout",
        }
    }
}

/// Accepting side: reads the peer's first frame (at most [`hello::HELLO_MAX_LEN`] bytes)
/// and decodes it as `T`. A Foreign or invalid first frame is answered once with the
/// Epoch-1-readable rejection for `T::PATH` and the stream is shut down; no layered frame
/// is ever written. `app_version` is this process's version.
///
/// `deadline` is one total budget from the call: reading, the rejection write, the shutdown
/// and the linger share whatever is left, so this returns within `deadline` even against a
/// peer that never reads or never closes.
pub async fn accept_first_frame<T, S>(
    stream: &mut S,
    app_version: &str,
    deadline: Duration,
) -> Result<T, FirstFrameError>
where
    T: HelloMessage,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let end = Instant::now() + deadline;
    let result = match timeout_at(end, read_first_frame(stream)).await {
        Err(_) => Err(FirstFrameError::Timeout(deadline)),
        Ok(payload) => payload
            .and_then(|payload| decode_hello::<T>(&payload))
            .map_err(|e| into_first_frame_error(e, T::PATH, Role::Acceptor)),
    };
    if let Err(e) = &result {
        refuse(stream, T::PATH, app_version, e, end).await;
    }
    result
}

/// Dialing side: sends `hello` and reads the peer's reply (within `deadline`) as `A`.
/// The Hello is sent exactly once; a Foreign reply is a terminal [`Refusal`].
pub async fn dial_first_frame<A, M, S>(
    stream: &mut S,
    hello: &M,
    deadline: Duration,
) -> Result<A, FirstFrameError>
where
    A: HelloMessage,
    M: Serialize,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let frame = encode_hello(hello).map_err(FirstFrameError::Hello)?;
    let exchange = async {
        stream.write_all(&frame).await?;
        stream.flush().await?;
        read_first_frame(stream).await
    };
    let payload = match tokio::time::timeout(deadline, exchange).await {
        Err(_) => return Err(FirstFrameError::Timeout(deadline)),
        Ok(Err(e)) => return Err(into_first_frame_error(e, A::PATH, Role::Dialer)),
        Ok(Ok(payload)) => payload,
    };
    decode_hello::<A>(&payload).map_err(|e| into_first_frame_error(e, A::PATH, Role::Dialer))
}

fn into_first_frame_error(
    e: impl Into<FirstFrameError>,
    path: HelloPath,
    role: Role,
) -> FirstFrameError {
    match e.into() {
        FirstFrameError::Hello(HelloError::Foreign(peer)) => {
            FirstFrameError::Foreign(Refusal::new(path, role, peer))
        }
        other => other,
    }
}

impl From<HelloError> for FirstFrameError {
    fn from(e: HelloError) -> Self {
        Self::Hello(e)
    }
}

impl From<std::io::Error> for FirstFrameError {
    fn from(e: std::io::Error) -> Self {
        Self::Hello(HelloError::Io(e))
    }
}

/// Answers once when the failure warrants it, then shuts the stream down; everything ends
/// by `end`.
///
/// The drain after shutdown is best effort: it discards at most [`LINGER_MAX`] bytes for at
/// most [`LINGER`] so a peer that is still sending usually reads the rejection before the
/// close. A peer that sends more, or keeps sending past the budget, may still see the
/// connection reset (TCP RST on unread input) instead of the rejection; that peer gets no
/// further answer either way.
async fn refuse<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    path: HelloPath,
    app_version: &str,
    error: &FirstFrameError,
    end: Instant,
) {
    let message = match error {
        FirstFrameError::Foreign(_) => Some(foreign_message(app_version)),
        FirstFrameError::Hello(e) if e.warrants_rejection() => Some(e.to_string()),
        _ => None,
    };
    let _ = timeout_at(end, async {
        if let Some(message) = message {
            stream
                .write_all(&rejection_frame(path, app_version, &message))
                .await?;
            stream.flush().await?;
        }
        stream.shutdown().await
    })
    .await;
    let _ = timeout_at(end.min(Instant::now() + LINGER), async {
        let mut sink = [0u8; 4096];
        let mut discarded = 0;
        while discarded < LINGER_MAX {
            match stream.read(&mut sink).await {
                Ok(0) | Err(_) => break,
                Ok(n) => discarded += n,
            }
        }
    })
    .await;
}

/// Reads one length-prefixed first frame, never allocating or reading past
/// [`hello::HELLO_MAX_LEN`] bytes of payload.
async fn read_first_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, HelloError> {
    let mut prefix = [0u8; HELLO_LEN_PREFIX];
    let got = read_full(reader, &mut prefix).await?;
    if got < HELLO_LEN_PREFIX {
        return Err(HelloError::Truncated {
            have: got,
            need: HELLO_LEN_PREFIX,
        });
    }
    let len = hello_len(prefix)?;
    let mut payload = vec![0u8; len];
    let got = read_full(reader, &mut payload).await?;
    if got < len {
        return Err(HelloError::Truncated {
            have: HELLO_LEN_PREFIX + got,
            need: HELLO_LEN_PREFIX + len,
        });
    }
    Ok(payload)
}

async fn read_full<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]).await? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}
