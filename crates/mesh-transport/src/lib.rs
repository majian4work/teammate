//! Pluggable Peer-to-Peer Mesh Transport with Mutual TLS (mTLS).
//!
//! v1 encrypts and mutually authenticates all peer-to-peer Mesh traffic (terminal streams,
//! Workspace Deltas, causal anti-entropy sync, and zero-plaintext credential relays) over
//! TLS 1.3 (`tokio-rustls` + `ring`) using persistent per-node X.509 certificates whose SHA-256
//! DER fingerprints deterministically bind each peer's `NodeId`. Works seamlessly across LAN,
//! WireGuard, host Tailscale/MagicDNS, and SSH tunnels while reserving `MeshTransport` for future
//! drop-in userspace Tailscale (`tsnet` / Headscale).

use rcgen::{BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error as RustlsError,
    ServerConfig, SignatureScheme,
};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;
use tmate_protocol::{MeshFrame, read_frame, write_frame};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector, server::TlsStream as ServerTlsStream};

const MESH_TLS_SNI: &str = "tmate.mesh.local";

#[derive(Debug, Error)]
pub enum MeshTransportError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] tmate_protocol::ProtocolError),
    #[error("certificate error: {0}")]
    Cert(String),
    #[error("tls error: {0}")]
    Tls(String),
}

/// Pluggable physical transport abstraction (mTLS TCP/QUIC/Tailscale `tsnet`).
pub trait MeshTransport: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn send_and_recv<'a>(
        &'a self,
        peer_addr: &'a str,
        frame: &'a MeshFrame,
    ) -> Pin<Box<dyn Future<Output = Result<MeshFrame, MeshTransportError>> + Send + 'a>>;
}

/// Persistent node cryptographic identity (`node.crt.pem`, `node.key.pem`) used for mTLS.
#[derive(Debug, Clone)]
pub struct NodeIdentity {
    pub node_id: String,
    pub cert_pem: String,
    pub key_pem: String,
}

impl NodeIdentity {
    /// Generate an ephemeral in-memory node identity (useful for isolated tests).
    pub fn generate_ephemeral() -> Result<Self, MeshTransportError> {
        let (cert_pem, key_pem) = generate_node_cert_and_key()?;
        let node_id = derive_node_id(&cert_pem);
        Ok(Self {
            node_id,
            cert_pem,
            key_pem,
        })
    }

    /// Load or generate a persistent ECDSA node identity certificate and derive its `NodeId`
    /// deterministically from the X.509 DER SHA-256 fingerprint.
    pub fn load_or_generate(identity_dir: &Path) -> Result<Self, MeshTransportError> {
        std::fs::create_dir_all(identity_dir)?;
        let cert_path = identity_dir.join("node.crt.pem");
        let key_path = identity_dir.join("node.key.pem");

        if cert_path.is_file() && key_path.is_file() {
            let cert_pem = std::fs::read_to_string(&cert_path)?;
            let key_pem = std::fs::read_to_string(&key_path)?;
            let id = Self {
                node_id: derive_node_id(&cert_pem),
                cert_pem,
                key_pem,
            };
            // Verify stored PEM material is valid for rustls before returning.
            if id.cert_der().is_ok() && id.private_key_der().is_ok() {
                return Ok(id);
            }
        }

        let (cert_pem, key_pem) = generate_node_cert_and_key()?;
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

    pub fn cert_der(&self) -> Result<CertificateDer<'static>, MeshTransportError> {
        CertificateDer::from_pem_slice(self.cert_pem.as_bytes())
            .map_err(|e| MeshTransportError::Cert(format!("invalid node certificate PEM: {e}")))
    }

    pub fn private_key_der(&self) -> Result<PrivateKeyDer<'static>, MeshTransportError> {
        PrivateKeyDer::from_pem_slice(self.key_pem.as_bytes())
            .map_err(|e| MeshTransportError::Cert(format!("invalid node private key PEM: {e}")))
    }
}

fn generate_node_cert_and_key() -> Result<(String, String), MeshTransportError> {
    let mut params = CertificateParams::new(vec![MESH_TLS_SNI.to_string()])
        .map_err(|e| MeshTransportError::Cert(e.to_string()))?;
    params
        .distinguished_name
        .push(DnType::CommonName, "tmated-node");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];

    let key_pair = KeyPair::generate().map_err(|e| MeshTransportError::Cert(e.to_string()))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| MeshTransportError::Cert(e.to_string()))?;

    Ok((cert.pem(), key_pair.serialize_pem()))
}

/// Derive a deterministic `NodeId` directly from raw X.509 certificate DER bytes.
pub fn derive_node_id_from_der(cert_der: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(cert_der);
    let digest = hex::encode(hasher.finalize());
    format!("node-{}", &digest[..12])
}

/// Derive a deterministic `NodeId` from a PEM-encoded X.509 certificate.
pub fn derive_node_id(cert_pem: &str) -> String {
    match CertificateDer::from_pem_slice(cert_pem.as_bytes()) {
        Ok(der) => derive_node_id_from_der(der.as_ref()),
        Err(_) => derive_node_id_from_der(cert_pem.as_bytes()),
    }
}

#[allow(deprecated)]
fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

// ============================================================================
// Mutual TLS Certificate Verifiers (Peer-to-Peer Cryptographic Identity Pinning)
// ============================================================================

/// Verifies server X.509 certificates during peer-to-peer mTLS handshakes:
/// - Verifies TLS 1.2/1.3 handshake signatures proving private-key possession.
/// - When `expected_node_id` is pinned (for already-paired peers), rejects any certificate whose
///   derived `NodeId` fingerprint does not match (prevents MITM / certificate substitution).
#[derive(Debug)]
struct PeerNodeServerVerifier {
    provider: Arc<CryptoProvider>,
    expected_node_id: Option<String>,
}

impl ServerCertVerifier for PeerNodeServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        if end_entity.as_ref().is_empty() {
            return Err(RustlsError::InvalidCertificate(
                CertificateError::BadEncoding,
            ));
        }
        if let Some(expected) = &self.expected_node_id {
            let actual = derive_node_id_from_der(end_entity.as_ref());
            if &actual != expected {
                return Err(RustlsError::InvalidCertificate(
                    CertificateError::ApplicationVerificationFailure,
                ));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Requires every connecting Mesh peer to present a valid X.509 client certificate and prove
/// possession of its private key during the TLS handshake (mandatory mTLS).
#[derive(Debug)]
struct PeerNodeClientVerifier {
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for PeerNodeClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, RustlsError> {
        if end_entity.as_ref().is_empty() {
            return Err(RustlsError::InvalidCertificate(
                CertificateError::BadEncoding,
            ));
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }

    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

fn build_client_tls_config(
    identity: &NodeIdentity,
    expected_node_id: Option<String>,
) -> Result<Arc<ClientConfig>, MeshTransportError> {
    let provider = ring_provider();
    let cert = identity.cert_der()?;
    let key = identity.private_key_der()?;
    let verifier = Arc::new(PeerNodeServerVerifier {
        provider: Arc::clone(&provider),
        expected_node_id,
    });
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| MeshTransportError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![cert], key)
        .map_err(|e| MeshTransportError::Tls(e.to_string()))?;
    Ok(Arc::new(cfg))
}

fn build_server_tls_config(
    identity: &NodeIdentity,
) -> Result<Arc<ServerConfig>, MeshTransportError> {
    let provider = ring_provider();
    let cert = identity.cert_der()?;
    let key = identity.private_key_der()?;
    let verifier = Arc::new(PeerNodeClientVerifier {
        provider: Arc::clone(&provider),
    });
    let cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| MeshTransportError::Tls(e.to_string()))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![cert], key)
        .map_err(|e| MeshTransportError::Tls(e.to_string()))?;
    Ok(Arc::new(cfg))
}

/// Mutual-TLS encrypted Mesh transport (TLS 1.3 + mandatory client certificates + optional peer
/// `NodeId` fingerprint pinning).
#[derive(Clone)]
pub struct TlsMeshTransport {
    identity: NodeIdentity,
    default_connector: TlsConnector,
    pinned_connectors: Arc<std::sync::Mutex<std::collections::HashMap<String, TlsConnector>>>,
}

impl TlsMeshTransport {
    pub fn new(identity: NodeIdentity) -> Result<Self, MeshTransportError> {
        let cfg = build_client_tls_config(&identity, None)?;
        Ok(Self {
            identity,
            default_connector: TlsConnector::from(cfg),
            pinned_connectors: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        })
    }

    /// Connect via mTLS, optionally pinning the server certificate to `expected_node_id`,
    /// exchange one length-prefixed `MeshFrame`, and return `(reply, verified_server_node_id)`.
    pub async fn send_and_recv_pinned(
        &self,
        peer_addr: &str,
        expected_node_id: Option<&str>,
        frame: &MeshFrame,
    ) -> Result<(MeshFrame, String), MeshTransportError> {
        let connector = match expected_node_id {
            Some(pin) => {
                if let Some(cached) = self
                    .pinned_connectors
                    .lock()
                    .ok()
                    .and_then(|map| map.get(pin).cloned())
                {
                    cached
                } else {
                    let cfg = build_client_tls_config(&self.identity, Some(pin.to_string()))?;
                    let c = TlsConnector::from(cfg);
                    if let Ok(mut map) = self.pinned_connectors.lock() {
                        map.insert(pin.to_string(), c.clone());
                    }
                    c
                }
            }
            None => self.default_connector.clone(),
        };

        let tcp = TcpStream::connect(peer_addr).await?;
        let _ = tcp.set_nodelay(true);
        let sni = ServerName::try_from(MESH_TLS_SNI.to_string())
            .map_err(|e| MeshTransportError::Tls(e.to_string()))?;
        let mut tls = connector
            .connect(sni, tcp)
            .await
            .map_err(|e| MeshTransportError::Tls(format!("mTLS handshake failed: {e}")))?;

        let peer_node_id = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
            .map(|c| derive_node_id_from_der(c.as_ref()))
            .ok_or_else(|| {
                MeshTransportError::Tls("server presented no TLS certificate".to_string())
            })?;

        write_frame(&mut tls, frame).await?;
        let reply: MeshFrame = read_frame(&mut tls).await?;
        Ok((reply, peer_node_id))
    }
}

impl MeshTransport for TlsMeshTransport {
    fn backend_name(&self) -> &'static str {
        "tls-mtls-v1"
    }

    fn send_and_recv<'a>(
        &'a self,
        peer_addr: &'a str,
        frame: &'a MeshFrame,
    ) -> Pin<Box<dyn Future<Output = Result<MeshFrame, MeshTransportError>> + Send + 'a>> {
        Box::pin(async move {
            let (reply, _peer_id) = self.send_and_recv_pinned(peer_addr, None, frame).await?;
            Ok(reply)
        })
    }
}

/// Mutual-TLS Mesh TCP listener that authenticates every peer's X.509 certificate and returns
/// the cryptographically verified `peer_node_id` alongside the encrypted stream.
pub struct TlsMeshListener {
    tcp: TcpListener,
    acceptor: TlsAcceptor,
}

impl TlsMeshListener {
    pub async fn accept(&self) -> Result<(ServerTlsStream<TcpStream>, String), MeshTransportError> {
        let (tcp, _) = self.tcp.accept().await?;
        let _ = tcp.set_nodelay(true);
        let tls = self
            .acceptor
            .accept(tcp)
            .await
            .map_err(|e| MeshTransportError::Tls(format!("mTLS accept failed: {e}")))?;
        let peer_node_id = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
            .map(|c| derive_node_id_from_der(c.as_ref()))
            .ok_or_else(|| {
                MeshTransportError::Tls("client presented no TLS certificate".to_string())
            })?;
        Ok((tls, peer_node_id))
    }
}

pub async fn bind_tls_mesh_listener(
    addr: &str,
    identity: &NodeIdentity,
) -> Result<(TlsMeshListener, SocketAddr), MeshTransportError> {
    let tcp = TcpListener::bind(addr).await?;
    let local_addr = tcp.local_addr()?;
    let cfg = build_server_tls_config(identity)?;
    Ok((
        TlsMeshListener {
            tcp,
            acceptor: TlsAcceptor::from(cfg),
        },
        local_addr,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use tempfile::tempdir;

    #[test]
    fn generates_and_reloads_stable_node_identity() {
        let dir = tempdir().unwrap();
        let id1 = NodeIdentity::load_or_generate(dir.path()).unwrap();
        let id2 = NodeIdentity::load_or_generate(dir.path()).unwrap();
        assert_eq!(id1.node_id, id2.node_id);
        assert!(id1.node_id.starts_with("node-"));
        assert_eq!(
            derive_node_id_from_der(id1.cert_der().unwrap().as_ref()),
            id1.node_id
        );
    }

    #[tokio::test]
    async fn mtls_roundtrip_authenticates_both_nodes_and_rejects_wrong_pin_or_plaintext() {
        let srv_id = NodeIdentity::generate_ephemeral().unwrap();
        let cli_id = NodeIdentity::generate_ephemeral().unwrap();
        assert_ne!(srv_id.node_id, cli_id.node_id);

        let (listener, addr) = bind_tls_mesh_listener("127.0.0.1:0", &srv_id)
            .await
            .unwrap();
        let expected_cli_id = cli_id.node_id.clone();
        let srv_id_clone = srv_id.node_id.clone();

        let server_task = tokio::spawn(async move {
            // 1. Valid mTLS connection succeeds and extracts verified client NodeId
            let (mut tls, peer_node_id) = listener.accept().await.unwrap();
            assert_eq!(peer_node_id, expected_cli_id);
            let frame: MeshFrame = read_frame(&mut tls).await.unwrap();
            assert!(matches!(frame, MeshFrame::Heartbeat { .. }));
            write_frame(
                &mut tls,
                &MeshFrame::Heartbeat {
                    node_id: srv_id_clone,
                    timestamp: Utc::now(),
                },
            )
            .await
            .unwrap();

            // 2. Wrong pin triggers TLS alert on client -> server accept fails cleanly
            let _ = listener.accept().await;

            // 3. Plaintext TCP connection MUST fail mTLS accept
            let plain_res = listener.accept().await;
            assert!(plain_res.is_err());
        });

        let transport = TlsMeshTransport::new(cli_id.clone()).unwrap();

        // 1. Valid pinned mTLS request
        let (reply, verified_srv_id) = transport
            .send_and_recv_pinned(
                &addr.to_string(),
                Some(&srv_id.node_id),
                &MeshFrame::Heartbeat {
                    node_id: cli_id.node_id.clone(),
                    timestamp: Utc::now(),
                },
            )
            .await
            .unwrap();
        assert_eq!(verified_srv_id, srv_id.node_id);
        assert!(matches!(reply, MeshFrame::Heartbeat { .. }));

        // 2. Wrong pinned NodeId MUST be rejected during TLS handshake (MITM protection)
        let bad_pin = transport
            .send_and_recv_pinned(
                &addr.to_string(),
                Some("node-000000000000"),
                &MeshFrame::Heartbeat {
                    node_id: cli_id.node_id.clone(),
                    timestamp: Utc::now(),
                },
            )
            .await;
        assert!(bad_pin.is_err());

        // 3. Plaintext TCP frame MUST be rejected by mTLS listener
        let mut raw_tcp = TcpStream::connect(addr).await.unwrap();
        let _ = write_frame(
            &mut raw_tcp,
            &MeshFrame::Heartbeat {
                node_id: "spoof".into(),
                timestamp: Utc::now(),
            },
        )
        .await;
        drop(raw_tcp);

        server_task.await.unwrap();
    }
}
