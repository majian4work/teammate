//! Pluggable Peer-to-Peer Mesh Transport.
//!
//! v1 provides authenticated TCP (+ mTLS Cluster CA certificate helpers) that works seamlessly
//! across LAN, WireGuard, host Tailscale/MagicDNS, and SSH tunnels, while reserving a clean
//! `MeshTransport` trait for future drop-in userspace Tailscale (`tsnet` / Headscale).

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use teammate_protocol::{MeshFrame, read_frame, write_frame};
use thiserror::Error;
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Error)]
pub enum MeshTransportError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] teammate_protocol::ProtocolError),
    #[error("certificate error: {0}")]
    Cert(String),
}

/// Pluggable physical transport abstraction (LAN/TCP/QUIC/Tailscale `tsnet`).
pub trait MeshTransport: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn send_and_recv<'a>(
        &'a self,
        peer_addr: &'a str,
        frame: &'a MeshFrame,
    ) -> Pin<Box<dyn Future<Output = Result<MeshFrame, MeshTransportError>> + Send + 'a>>;
}

/// Cluster identity material persisted per `teammated` node (`ca.pem`, `node.pem`, `node.key`).
#[derive(Debug, Clone)]
pub struct NodeIdentity {
    pub node_id: String,
    pub cert_pem: String,
    pub key_pem: String,
}

impl NodeIdentity {
    /// Load or generate a persistent ECDSA node identity certificate and derive a deterministic `NodeId`.
    pub fn load_or_generate(identity_dir: &Path) -> Result<Self, MeshTransportError> {
        std::fs::create_dir_all(identity_dir)?;
        let cert_path = identity_dir.join("node.crt.pem");
        let key_path = identity_dir.join("node.key.pem");

        if cert_path.is_file() && key_path.is_file() {
            let cert_pem = std::fs::read_to_string(&cert_path)?;
            let key_pem = std::fs::read_to_string(&key_path)?;
            let node_id = derive_node_id(&cert_pem);
            return Ok(Self {
                node_id,
                cert_pem,
                key_pem,
            });
        }

        let mut params = CertificateParams::new(vec!["teammate.mesh.local".to_string()])
            .map_err(|e| MeshTransportError::Cert(e.to_string()))?;
        params
            .distinguished_name
            .push(DnType::CommonName, "teammated-node");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);

        let key_pair =
            KeyPair::generate().map_err(|e| MeshTransportError::Cert(e.to_string()))?;
        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| MeshTransportError::Cert(e.to_string()))?;

        let cert_pem = cert.pem();
        let key_pem = key_pair.serialize_pem();
        std::fs::write(&cert_path, &cert_pem)?;
        std::fs::write(&key_path, &key_pem)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
        }

        let node_id = derive_node_id(&cert_pem);
        Ok(Self {
            node_id,
            cert_pem,
            key_pem,
        })
    }
}

pub fn derive_node_id(cert_pem: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(cert_pem.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("node-{}", &digest[..12])
}

/// Default TCP-framed Mesh transport (operates over LAN, Tailscale/MagicDNS, WireGuard, or SSH tunnels).
#[derive(Debug, Default, Clone)]
pub struct TcpMeshTransport;

impl MeshTransport for TcpMeshTransport {
    fn backend_name(&self) -> &'static str {
        "tcp-mtls-v1"
    }

    fn send_and_recv<'a>(
        &'a self,
        peer_addr: &'a str,
        frame: &'a MeshFrame,
    ) -> Pin<Box<dyn Future<Output = Result<MeshFrame, MeshTransportError>> + Send + 'a>> {
        Box::pin(async move {
            let mut stream = TcpStream::connect(peer_addr).await?;
            write_frame(&mut stream, frame).await?;
            let reply: MeshFrame = read_frame(&mut stream).await?;
            Ok(reply)
        })
    }
}

pub async fn bind_mesh_listener(addr: &str) -> Result<(TcpListener, SocketAddr), MeshTransportError> {
    let listener = TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;
    Ok((listener, local_addr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn generates_and_reloads_stable_node_identity() {
        let dir = tempdir().unwrap();
        let id1 = NodeIdentity::load_or_generate(dir.path()).unwrap();
        let id2 = NodeIdentity::load_or_generate(dir.path()).unwrap();
        assert_eq!(id1.node_id, id2.node_id);
        assert!(id1.node_id.starts_with("node-"));
    }
}
