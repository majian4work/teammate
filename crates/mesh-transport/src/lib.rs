//! Pluggable Peer-to-Peer Mesh Transport with Mutual TLS (mTLS).
//!
//! v1 encrypts and mutually authenticates all peer-to-peer Mesh traffic (terminal streams,
//! causal anti-entropy sync, and zero-plaintext credential relays) over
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
use tokio_rustls::{
    TlsAcceptor, TlsConnector, client::TlsStream as ClientTlsStream,
    server::TlsStream as ServerTlsStream,
};

const MESH_TLS_SNI: &str = "tmate.mesh.local";
const MAX_IDLE_CONNS_PER_PEER: usize = 4;
const IDLE_CONN_TTL: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, Error)]
pub enum MeshTransportError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] tmate_protocol::ProtocolError),
    #[error("certificate error: {0}")]
    Cert(String),
    #[error("mTLS peer certificate did not match pinned node_id '{expected}'")]
    PeerPinMismatch { expected: String },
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

struct PooledMeshConn {
    tls: ClientTlsStream<TcpStream>,
    peer_node_id: String,
    last_used: std::time::Instant,
}

type ConnPoolKey = (String, Option<String>);
type ConnPoolMap = std::collections::HashMap<ConnPoolKey, Vec<PooledMeshConn>>;

/// Mutual-TLS encrypted Mesh transport (TLS 1.3 + mandatory client certificates + optional peer
/// `NodeId` fingerprint pinning + persistent keep-alive connection pool).
#[derive(Clone)]
pub struct TlsMeshTransport {
    identity: NodeIdentity,
    default_connector: TlsConnector,
    pinned_connectors: Arc<std::sync::Mutex<std::collections::HashMap<String, TlsConnector>>>,
    conn_pool: Arc<std::sync::Mutex<ConnPoolMap>>,
}

impl TlsMeshTransport {
    pub fn new(identity: NodeIdentity) -> Result<Self, MeshTransportError> {
        let cfg = build_client_tls_config(&identity, None)?;
        Ok(Self {
            identity,
            default_connector: TlsConnector::from(cfg),
            pinned_connectors: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            conn_pool: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        })
    }

    fn pop_pooled_conn(
        &self,
        peer_addr: &str,
        expected_node_id: Option<&str>,
    ) -> Option<PooledMeshConn> {
        let key = (
            peer_addr.to_string(),
            expected_node_id.map(ToString::to_string),
        );
        let mut pool = self.conn_pool.lock().ok()?;
        let entries = pool.get_mut(&key)?;
        while let Some(conn) = entries.pop() {
            if conn.last_used.elapsed() < IDLE_CONN_TTL {
                return Some(conn);
            }
        }
        None
    }

    fn push_pooled_conn(
        &self,
        peer_addr: &str,
        expected_node_id: Option<&str>,
        tls: ClientTlsStream<TcpStream>,
        peer_node_id: String,
    ) {
        let key = (
            peer_addr.to_string(),
            expected_node_id.map(ToString::to_string),
        );
        if let Ok(mut pool) = self.conn_pool.lock() {
            let entries = pool.entry(key).or_default();
            entries.retain(|c| c.last_used.elapsed() < IDLE_CONN_TTL);
            if entries.len() < MAX_IDLE_CONNS_PER_PEER {
                entries.push(PooledMeshConn {
                    tls,
                    peer_node_id,
                    last_used: std::time::Instant::now(),
                });
            }
        }
    }

    /// Opens a fresh mTLS stream (never pooled) without sending anything, returning it with
    /// the verified server `NodeId`. Used by the Epoch 2 first-frame exchange
    /// (`docs/design/EPOCH2.md` §8), which writes its own Hello.
    pub async fn connect_stream(
        &self,
        peer_addr: &str,
        expected_node_id: Option<&str>,
    ) -> Result<(ClientTlsStream<TcpStream>, String), MeshTransportError> {
        self.connect_fresh(peer_addr, expected_node_id).await
    }

    async fn connect_fresh(
        &self,
        peer_addr: &str,
        expected_node_id: Option<&str>,
    ) -> Result<(ClientTlsStream<TcpStream>, String), MeshTransportError> {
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
        let tls = connector.connect(sni, tcp).await.map_err(|e| {
            let is_pin_mismatch = e
                .get_ref()
                .and_then(|r| r.downcast_ref::<RustlsError>())
                .is_some_and(|re| {
                    matches!(
                        re,
                        RustlsError::InvalidCertificate(
                            CertificateError::ApplicationVerificationFailure
                        )
                    )
                })
                || e.to_string().contains("ApplicationVerificationFailure")
                || e.to_string().contains("application verification failure");
            if let Some(expected) = expected_node_id
                && is_pin_mismatch
            {
                return MeshTransportError::PeerPinMismatch {
                    expected: expected.to_string(),
                };
            }
            MeshTransportError::Tls(format!("mTLS handshake failed: {e}"))
        })?;

        let peer_node_id = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
            .map(|c| derive_node_id_from_der(c.as_ref()))
            .ok_or_else(|| {
                MeshTransportError::Tls("server presented no TLS certificate".to_string())
            })?;

        Ok((tls, peer_node_id))
    }

    /// Connect via mTLS (reusing a pooled persistent keep-alive stream when available),
    /// optionally pinning the server certificate to `expected_node_id`, exchange one
    /// length-prefixed `MeshFrame`, and return `(reply, verified_server_node_id)`.
    pub async fn send_and_recv_pinned(
        &self,
        peer_addr: &str,
        expected_node_id: Option<&str>,
        frame: &MeshFrame,
    ) -> Result<(MeshFrame, String), MeshTransportError> {
        // Fast path: reuse an idle persistent mTLS stream (0 TCP/TLS handshake RTTs).
        // If the remote peer closed the idle stream (e.g. older N-1 daemon that closes after
        // 1 frame, or NAT timeout), transparently fall back to dialing a fresh stream once.
        if let Some(mut pooled) = self.pop_pooled_conn(peer_addr, expected_node_id)
            && write_frame(&mut pooled.tls, frame).await.is_ok()
            && let Ok(reply) = read_frame::<_, MeshFrame>(&mut pooled.tls).await
        {
            let verified_id = pooled.peer_node_id.clone();
            self.push_pooled_conn(peer_addr, expected_node_id, pooled.tls, pooled.peer_node_id);
            return Ok((reply, verified_id));
        }

        let (mut tls, peer_node_id) = self.connect_fresh(peer_addr, expected_node_id).await?;
        write_frame(&mut tls, frame).await?;
        let reply: MeshFrame = read_frame(&mut tls).await?;
        let verified_id = peer_node_id.clone();
        self.push_pooled_conn(peer_addr, expected_node_id, tls, peer_node_id);
        Ok((reply, verified_id))
    }

    /// Two-phase variant of [`send_and_recv_pinned`] that bounds delivery (mTLS connect +
    /// frame write/flush) separately from waiting for the peer's response frame.
    ///
    /// Always dials a fresh mTLS stream so a half-closed pooled connection cannot cause an
    /// ambiguous write-then-EOF on non-idempotent requests.
    pub async fn send_and_recv_pinned_phased(
        &self,
        peer_addr: &str,
        expected_node_id: Option<&str>,
        frame: &MeshFrame,
        deliver_timeout: std::time::Duration,
        response_timeout: std::time::Duration,
    ) -> Result<(MeshFrame, String), PhasedSendError> {
        let deliver_res = tokio::time::timeout(deliver_timeout, async {
            let (mut tls, peer_node_id) = self.connect_fresh(peer_addr, expected_node_id).await?;
            write_frame(&mut tls, frame).await?;
            Ok::<_, MeshTransportError>((tls, peer_node_id))
        })
        .await;
        let (mut tls, peer_node_id) = match deliver_res {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => return Err(PhasedSendError::DeliveryFailed(e)),
            Err(_) => return Err(PhasedSendError::DeliveryTimeout),
        };
        let reply: MeshFrame = match tokio::time::timeout(
            response_timeout,
            read_frame::<_, MeshFrame>(&mut tls),
        )
        .await
        {
            Ok(Ok(reply)) => reply,
            Ok(Err(e)) => {
                return Err(PhasedSendError::ResponseFailed(
                    MeshTransportError::Protocol(e),
                ));
            }
            Err(_) => return Err(PhasedSendError::ResponseTimeout),
        };
        let verified_id = peer_node_id.clone();
        self.push_pooled_conn(peer_addr, expected_node_id, tls, peer_node_id);
        Ok((reply, verified_id))
    }

    /// Like [`Self::send_and_recv_pinned_phased`], but first exchanges `handshake` on the same
    /// fresh stream pinned to `expected_node_id` and writes `frame` only when `accept` approves
    /// that reply, so a precondition proven by the handshake can never be carried over to a
    /// different connection. Never redials.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_after_handshake_phased<F>(
        &self,
        peer_addr: &str,
        expected_node_id: &str,
        handshake: &MeshFrame,
        accept: F,
        frame: &MeshFrame,
        deliver_timeout: std::time::Duration,
        response_timeout: std::time::Duration,
    ) -> Result<(MeshFrame, String), PhasedSendError>
    where
        F: FnOnce(&MeshFrame) -> Result<(), String>,
    {
        let deliver_res = tokio::time::timeout(deliver_timeout, async {
            let (mut tls, peer_node_id) = self
                .connect_fresh(peer_addr, Some(expected_node_id))
                .await
                .map_err(Err)?;
            if peer_node_id != expected_node_id {
                return Err(Err(MeshTransportError::PeerPinMismatch {
                    expected: expected_node_id.to_string(),
                }));
            }
            write_frame(&mut tls, handshake)
                .await
                .map_err(|e| Err(e.into()))?;
            let ack: MeshFrame = read_frame(&mut tls).await.map_err(|e| Err(e.into()))?;
            accept(&ack).map_err(Ok)?;
            write_frame(&mut tls, frame)
                .await
                .map_err(|e| Err(e.into()))?;
            Ok::<_, Result<String, MeshTransportError>>((tls, peer_node_id))
        })
        .await;
        let (mut tls, peer_node_id) = match deliver_res {
            Ok(Ok(pair)) => pair,
            Ok(Err(Ok(reason))) => return Err(PhasedSendError::HandshakeRejected(reason)),
            Ok(Err(Err(e))) => return Err(PhasedSendError::DeliveryFailed(e)),
            Err(_) => return Err(PhasedSendError::DeliveryTimeout),
        };
        let reply: MeshFrame = match tokio::time::timeout(
            response_timeout,
            read_frame::<_, MeshFrame>(&mut tls),
        )
        .await
        {
            Ok(Ok(reply)) => reply,
            Ok(Err(e)) => {
                return Err(PhasedSendError::ResponseFailed(
                    MeshTransportError::Protocol(e),
                ));
            }
            Err(_) => return Err(PhasedSendError::ResponseTimeout),
        };
        Ok((reply, peer_node_id))
    }
}

/// Failure classification for [`TlsMeshTransport::send_and_recv_pinned_phased`].
#[derive(Debug)]
pub enum PhasedSendError {
    /// Timed out before mTLS handshake and request frame write completed.
    DeliveryTimeout,
    /// Transport/protocol error during mTLS connect or request frame write.
    DeliveryFailed(MeshTransportError),
    /// Request frame was delivered over mTLS, then timed out waiting for the reply frame.
    ResponseTimeout,
    /// Transport/protocol error while reading the reply frame after delivery.
    ResponseFailed(MeshTransportError),
    /// The handshake reply on the delivery stream did not satisfy the caller; nothing was sent.
    HandshakeRejected(String),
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

    #[tokio::test]
    async fn persistent_pool_reuses_mtls_stream_and_recovers_from_n_minus_1_close() {
        let srv_id = NodeIdentity::generate_ephemeral().unwrap();
        let cli_id = NodeIdentity::generate_ephemeral().unwrap();
        let (listener, addr) = bind_tls_mesh_listener("127.0.0.1:0", &srv_id)
            .await
            .unwrap();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let srv_node = srv_id.node_id.clone();

        let server_task = tokio::spawn(async move {
            // Connection 1: serve 3 frames on the same keep-alive stream, then close (simulating
            // idle drop or N-1 single-frame server).
            let (mut tls, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            for _ in 0..3 {
                let frame: MeshFrame = read_frame(&mut tls).await.unwrap();
                assert!(matches!(frame, MeshFrame::Heartbeat { .. }));
                write_frame(
                    &mut tls,
                    &MeshFrame::Heartbeat {
                        node_id: srv_node.clone(),
                        timestamp: Utc::now(),
                    },
                )
                .await
                .unwrap();
            }
            drop(tls);

            // Connection 2: client must transparently reconnect after Connection 1 closed.
            let (mut tls2, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let frame: MeshFrame = read_frame(&mut tls2).await.unwrap();
            assert!(matches!(frame, MeshFrame::Heartbeat { .. }));
            write_frame(
                &mut tls2,
                &MeshFrame::Heartbeat {
                    node_id: srv_node,
                    timestamp: Utc::now(),
                },
            )
            .await
            .unwrap();
        });

        let transport = TlsMeshTransport::new(cli_id.clone()).unwrap();
        for _ in 0..3 {
            let (reply, _) = transport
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
            assert!(matches!(reply, MeshFrame::Heartbeat { .. }));
        }
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 4th request sees EOF on the closed pooled stream and seamlessly reconnects once.
        let (reply, _) = transport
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
        assert!(matches!(reply, MeshFrame::Heartbeat { .. }));
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 2);

        server_task.await.unwrap();
    }
}
