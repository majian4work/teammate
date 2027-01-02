//! Local IPC transport for the Epoch 2 L1 client. The endpoint is passed in explicitly:
//! until the cutover (E2-40) no endpoint name is defined for Epoch 2.

use tmate_protocol::epoch2::hello::Offer;

use super::{L1Client, L1ClientError, tail::DeltaTail};

#[cfg(unix)]
pub type IpcStream = tokio::net::UnixStream;
#[cfg(windows)]
pub type IpcStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Opens the local endpoint (a Unix socket path or a Windows named pipe name).
pub async fn open_ipc(endpoint: &str) -> std::io::Result<IpcStream> {
    #[cfg(unix)]
    {
        tokio::net::UnixStream::connect(endpoint).await
    }
    #[cfg(windows)]
    {
        crate::open_windows_named_pipe(endpoint).await
    }
}

/// Connects an L1 client to the Epoch 2 endpoint.
pub async fn connect_ipc(
    endpoint: &str,
    offer: Offer,
) -> Result<L1Client<IpcStream>, L1ClientError> {
    L1Client::connect(open_ipc(endpoint).await?, offer).await
}

/// Connects and starts following the daemon's core state.
pub async fn tail_ipc(endpoint: &str, offer: Offer) -> Result<DeltaTail<IpcStream>, L1ClientError> {
    DeltaTail::start(connect_ipc(endpoint, offer).await?).await
}
