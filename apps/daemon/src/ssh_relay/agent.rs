//! Connection to the real local SSH agent (Unix `SSH_AUTH_SOCK`, Windows OpenSSH named pipe).

use std::io;
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};

use super::proto;

pub trait AgentIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AgentIo for T {}

pub type AgentStream = Box<dyn AgentIo>;

#[cfg(windows)]
pub const WINDOWS_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

/// Default agent endpoint for this daemon. On Unix this is the daemon's own `SSH_AUTH_SOCK`
/// (or the original one when the daemon was itself started from a relayed pane).
pub fn default_agent_path(relay_sock: &Path) -> Option<std::path::PathBuf> {
    #[cfg(unix)]
    {
        let current = std::env::var_os("SSH_AUTH_SOCK").filter(|v| !v.is_empty())?;
        let current = std::path::PathBuf::from(current);
        if current == relay_sock {
            return std::env::var_os("TMATE_ORIG_SSH_AUTH_SOCK")
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from)
                .filter(|p| p != relay_sock);
        }
        Some(current)
    }
    #[cfg(windows)]
    {
        let _ = relay_sock;
        Some(std::path::PathBuf::from(WINDOWS_AGENT_PIPE))
    }
}

pub fn agent_path_available(path: &Path) -> bool {
    // `Path::exists` on a named pipe opens (and consumes) an instance and reports a busy
    // agent as absent, so Windows probes the pipe namespace instead.
    #[cfg(windows)]
    {
        super::win_pipe::pipe_exists(path)
    }
    #[cfg(not(windows))]
    {
        path.exists()
    }
}

pub async fn connect(path: &Path) -> io::Result<AgentStream> {
    #[cfg(unix)]
    {
        let s = tokio::net::UnixStream::connect(path).await?;
        Ok(Box::new(s))
    }
    #[cfg(windows)]
    {
        let c = tokio::net::windows::named_pipe::ClientOptions::new().open(path)?;
        Ok(Box::new(c))
    }
}

pub async fn roundtrip(stream: &mut AgentStream, msg: &[u8]) -> io::Result<Vec<u8>> {
    proto::write_msg(stream, msg).await?;
    proto::read_msg(stream)
        .await?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "ssh agent closed"))
}

/// One-shot REQUEST_IDENTITIES against the local agent.
pub async fn list_identities(path: &Path, timeout: Duration) -> Option<Vec<proto::Identity>> {
    let fut = async {
        let mut s = connect(path).await.ok()?;
        let reply = roundtrip(&mut s, &[proto::SSH_AGENTC_REQUEST_IDENTITIES])
            .await
            .ok()?;
        proto::parse_identities_answer(&reply)
    };
    tokio::time::timeout(timeout, fut).await.ok().flatten()
}
