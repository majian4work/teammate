//! Single authorization chokepoint for inbound Mesh operations.
//!
//! All inbound Mesh entry points (`tmate-mesh-sync` and `tmated::handle_mesh_frame`)
//! MUST route through [`authorize`] before performing state reads, mutations, PTY I/O,
//! Team Chat dispatches, L0 lifecycle actions, or credential relays.
//!
//! ## Current Epoch 1 Policy (Behaviour-Preserving)
//! - Single implicit default user (`user_id: None`).
//! - Existing pairing, mTLS identity-binding, and L0 `control_only` rules are enforced here.
//! - Once authenticated & paired (and not in `control_only` for L3 actions), operations
//!   return [`Decision::Allow`].
//! - **Security Invariant (`CredentialRelay`)**: Dynamic credential relays (`SSH Agent`,
//!   GitHub CLI `gh`) **MUST NEVER cross a user boundary**. Even though `user_id` is not
//!   yet carried on the wire in Epoch 1, [`authorize`] already enforces the same-user
//!   invariant when explicit user identities are present.

use std::fmt;

/// Cryptographically authenticated peer identity for an inbound Mesh operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    /// Verified mTLS client certificate `NodeId` (`None` only for unauthenticated or
    /// in-process unit-test invocations).
    pub node_id: Option<String>,
    /// Future user identity above node identity (not yet carried on the wire in Epoch 1;
    /// `None` represents the implicit single default user).
    pub user_id: Option<String>,
    /// Whether `node_id` is currently paired in the local Mesh trust store.
    pub paired: bool,
    /// Whether `node_id` has completed a compatible L0/L3 `Hello` handshake
    /// (`false` when the peer is Foreign or in L0 `control_only` mode).
    pub business_allowed: bool,
}

impl PeerIdentity {
    /// Construct a `PeerIdentity` from mTLS verification state and local Mesh trust queries.
    pub fn from_mtls(node_id: Option<&str>, paired: bool, business_allowed: bool) -> Self {
        Self {
            node_id: node_id.map(str::to_string),
            user_id: None,
            paired,
            business_allowed,
        }
    }

    /// Attach an explicit future user identity (for multi-user policy & tests).
    pub fn with_user_id(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = Some(user_id.into());
        self
    }
}

/// Inbound Mesh action classified at the authorization chokepoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// L0 `MeshFrame::Hello` handshake (requires verified mTLS identity matching
    /// `claimed_node_id`, plus either prior pairing or a valid join token).
    HandshakeHello {
        claimed_node_id: String,
        has_valid_join_token: bool,
    },
    /// L0 `MeshFrame::Heartbeat` liveness probe (allowed in `control_only`).
    Heartbeat { claimed_node_id: Option<String> },
    /// L0 lifecycle & artifact control frames (`ControlUpgrade`, `ControlRestart`,
    /// `ControlUpgradeStatus`, `ControlRollback`, `ControlDiagnostics`,
    /// `StageBinaryChunk`, `CommitBinaryUpgrade`, `ListArtifacts`, `FetchArtifactChunk`,
    /// `StageUpgrade`, `ActivateUpgrade`). Allowed in `control_only`; requires paired mTLS.
    ControlPlane(&'static str),
    /// L3 owner-forwarded `ClientRequest` (general non-PTY/Team/Credential operation).
    ForwardRequest {
        kind: &'static str,
        claimed_origin_node_id: Option<String>,
    },
    /// L3 PTY / terminal stream attach, read, or resize (`ReadTerminal`, `ResizeTerminal`).
    PtyAttach {
        claimed_origin_node_id: Option<String>,
    },
    /// L3 PTY / terminal input (`WriteTerminal`).
    PtyInput {
        claimed_origin_node_id: Option<String>,
    },
    /// L3 state/topology/causal pull (`ExchangeState`, `SyncRequest`).
    SyncPull {
        kind: &'static str,
        claimed_node_id: Option<String>,
    },
    /// L3 state/gossip/causal/settings/delta push (`GossipPeers`, `SyncBatch`,
    /// `SyncUserSettings`, `ApplyWorkspaceDelta`).
    SyncPush(&'static str),
    /// L3 Team Chat send, dispatch, or team membership mutation.
    TeamChatSend {
        claimed_origin_node_id: Option<String>,
    },
    /// L3 dynamic credential relay (`SyncDynamicVars`, `RequestDynamicCredentialUse`,
    /// `ToggleDynamicCredential`).
    ///
    /// **SECURITY INVARIANT**: `CredentialRelay` MUST NEVER cross a user boundary.
    /// SSH Agent and GitHub CLI (`gh`) credentials belong strictly to a single user and
    /// may only be relayed between nodes owned by that exact same user.
    CredentialRelay {
        claimed_origin_node_id: Option<String>,
    },
}

impl Action {
    /// Returns `true` for L0 control-plane actions that remain permitted while a paired
    /// peer is in L0 `control_only` mode (e.g., for remote upgrade / restart / rollback).
    pub fn is_l0_control(&self) -> bool {
        matches!(
            self,
            Self::HandshakeHello { .. } | Self::Heartbeat { .. } | Self::ControlPlane(_)
        )
    }

    /// Human-readable action label for diagnostics and rejection messages.
    pub fn label(&self) -> &'static str {
        match self {
            Self::HandshakeHello { .. } => "Hello",
            Self::Heartbeat { .. } => "Heartbeat",
            Self::ControlPlane(kind) => kind,
            Self::ForwardRequest { kind, .. } => kind,
            Self::PtyAttach { .. } => "PtyAttach",
            Self::PtyInput { .. } => "PtyInput",
            Self::SyncPull { kind, .. } => kind,
            Self::SyncPush(kind) => kind,
            Self::TeamChatSend { .. } => "TeamChatSend",
            Self::CredentialRelay { .. } => "CredentialRelay",
        }
    }

    fn claimed_peer_id(&self) -> Option<&str> {
        match self {
            Self::HandshakeHello {
                claimed_node_id, ..
            } => Some(claimed_node_id.as_str()),
            Self::Heartbeat { claimed_node_id }
            | Self::SyncPull {
                claimed_node_id, ..
            } => claimed_node_id.as_deref(),
            Self::ForwardRequest {
                claimed_origin_node_id,
                ..
            }
            | Self::PtyAttach {
                claimed_origin_node_id,
            }
            | Self::PtyInput {
                claimed_origin_node_id,
            }
            | Self::TeamChatSend {
                claimed_origin_node_id,
            }
            | Self::CredentialRelay {
                claimed_origin_node_id,
            } => claimed_origin_node_id.as_deref(),
            Self::ControlPlane(_) | Self::SyncPush(_) => None,
        }
    }
}

/// Target resource referenced by stable ID (never by mutable `server_id` slug or `wN`/`tN`/`pN`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceRef {
    /// Local daemon node itself (e.g., L0 control, sync, settings, credential relay).
    LocalNode {
        /// Future owner user identity of the local node (`None` in single-user Epoch 1).
        owner_user_id: Option<String>,
    },
    /// A Mesh server identified by its stable `NodeId`.
    Server { node_id: String },
    /// A Workspace identified by its stable `ws-*` ID.
    Workspace { workspace_id: String },
    /// A Pane identified by its stable `pane-*` ID.
    Pane { pane_id: String },
    /// A Team identified by its stable `team-*` ID.
    Team { team_id: String },
}

impl ResourceRef {
    /// Convenience constructor for the local node in single-user Epoch 1.
    pub fn local_node() -> Self {
        Self::LocalNode {
            owner_user_id: None,
        }
    }

    /// Convenience constructor for the local node owned by an explicit user (future multi-user / tests).
    pub fn local_node_for_user(user_id: impl Into<String>) -> Self {
        Self::LocalNode {
            owner_user_id: Some(user_id.into()),
        }
    }

    /// Return the explicit owner `user_id` of the resource, if known.
    pub fn owner_user_id(&self) -> Option<&str> {
        match self {
            Self::LocalNode { owner_user_id } => owner_user_id.as_deref(),
            Self::Server { .. }
            | Self::Workspace { .. }
            | Self::Pane { .. }
            | Self::Team { .. } => None,
        }
    }
}

/// Structured reason why [`authorize`] denied an inbound Mesh action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyReason {
    /// Privileged L0 action called without a verified mTLS peer certificate.
    Unauthenticated { action: &'static str },
    /// Verified mTLS `NodeId` does not match the payload's claimed `node_id`/`origin_node_id`.
    IdentityMismatch {
        auth_id: String,
        claimed_id: String,
        action: &'static str,
    },
    /// Authenticated peer is not paired (and had no valid join token on `Hello`).
    Unpaired {
        peer_id: String,
        action: &'static str,
    },
    /// Paired peer is in L0 `control_only` mode (incompatible / Foreign) and attempted an L3 action.
    ControlOnly { peer_id: String },
    /// `CredentialRelay` attempted across different user boundaries.
    CrossUserBoundary {
        peer_user_id: String,
        resource_owner_user_id: String,
    },
}

impl fmt::Display for DenyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthenticated { action } => {
                write!(f, "unauthenticated peer rejected for {action}")
            }
            Self::IdentityMismatch {
                auth_id,
                claimed_id,
                action,
            } => write!(
                f,
                "mTLS client certificate identity '{auth_id}' does not match {action} node_id '{claimed_id}'"
            ),
            Self::Unpaired { peer_id, action } => {
                write!(f, "unpaired mTLS peer '{peer_id}' rejected for {action}")
            }
            Self::ControlOnly { .. } => write!(
                f,
                "peer is in L0 control-only mode or has not completed a compatible Hello handshake; upgrade or reconnect required"
            ),
            Self::CrossUserBoundary {
                peer_user_id,
                resource_owner_user_id,
            } => write!(
                f,
                "credential relay denied across user boundary (peer='{peer_user_id}', owner='{resource_owner_user_id}')"
            ),
        }
    }
}

/// Authorization outcome returned by [`authorize`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(DenyReason),
}

impl Decision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// Single authorization chokepoint for all inbound Mesh operations.
///
/// Every inbound Mesh entry point MUST call this function before reading or mutating
/// local state, attaching to PTYs, dispatching Team Chat messages, executing L0 control
/// actions, or relaying dynamic credentials.
pub fn authorize(peer: &PeerIdentity, action: Action, resource: &ResourceRef) -> Decision {
    let label = action.label();

    // 1. Handshake (`Hello`): requires verified mTLS identity matching claimed node_id,
    //    plus either prior pairing or a valid one-time join token.
    if let Action::HandshakeHello {
        ref claimed_node_id,
        has_valid_join_token,
    } = action
    {
        let Some(auth_id) = peer.node_id.as_deref() else {
            return Decision::Deny(DenyReason::Unauthenticated { action: label });
        };
        if auth_id != claimed_node_id {
            return Decision::Deny(DenyReason::IdentityMismatch {
                auth_id: auth_id.to_string(),
                claimed_id: claimed_node_id.clone(),
                action: label,
            });
        }
        if !peer.paired && !has_valid_join_token {
            return Decision::Deny(DenyReason::Unpaired {
                peer_id: auth_id.to_string(),
                action: label,
            });
        }
        return Decision::Allow;
    }

    // 2. Privileged L0 control-plane actions (`ControlUpgrade`, `ControlRestart`,
    //    `StageUpgrade`, `ActivateUpgrade`, artifact transfer, etc.) ALWAYS require
    //    cryptographically verified mTLS + paired peer, even in `control_only` mode.
    if let Action::ControlPlane(kind) = action {
        let Some(auth_id) = peer.node_id.as_deref() else {
            return Decision::Deny(DenyReason::Unauthenticated { action: kind });
        };
        if !peer.paired {
            return Decision::Deny(DenyReason::Unpaired {
                peer_id: auth_id.to_string(),
                action: kind,
            });
        }
        return Decision::Allow;
    }

    // 3. Enforce verified mTLS identity binding, pairing, and L0 `control_only` gate.
    //    (`peer.node_id == None` is permitted only for in-process unit tests.)
    if let Some(auth_id) = peer.node_id.as_deref() {
        if let Some(claimed) = action.claimed_peer_id()
            && auth_id != claimed
        {
            return Decision::Deny(DenyReason::IdentityMismatch {
                auth_id: auth_id.to_string(),
                claimed_id: claimed.to_string(),
                action: label,
            });
        }

        if !action.is_l0_control() {
            if !peer.paired {
                return Decision::Deny(DenyReason::Unpaired {
                    peer_id: auth_id.to_string(),
                    action: label,
                });
            }
            if !peer.business_allowed {
                return Decision::Deny(DenyReason::ControlOnly {
                    peer_id: auth_id.to_string(),
                });
            }
        }
    }

    // 4. SECURITY INVARIANT: CredentialRelay MUST NEVER cross a user boundary.
    //    Dynamic credentials (SSH Agent, GitHub CLI `gh`) are strictly per-user and may
    //    only be relayed between nodes owned by the exact same authenticated user.
    //    In single-user Epoch 1 both `user_id` fields are `None` (implicit default user -> Allow).
    //    Once multi-user identities are introduced, any mismatch is unconditionally Denied here.
    if matches!(action, Action::CredentialRelay { .. }) {
        let peer_uid = peer.user_id.as_deref();
        let owner_uid = resource.owner_user_id();
        if peer_uid != owner_uid {
            return Decision::Deny(DenyReason::CrossUserBoundary {
                peer_user_id: peer_uid.unwrap_or("<default>").to_string(),
                resource_owner_user_id: owner_uid.unwrap_or("<default>").to_string(),
            });
        }
    }

    Decision::Allow
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paired_peer(node_id: &str) -> PeerIdentity {
        PeerIdentity::from_mtls(Some(node_id), true, true)
    }

    #[test]
    fn paired_compatible_peer_is_allowed_for_all_l3_actions() {
        let peer = paired_peer("node-a");
        for (action, resource) in [
            (
                Action::ForwardRequest {
                    kind: "ListWorkspaces",
                    claimed_origin_node_id: Some("node-a".into()),
                },
                ResourceRef::local_node(),
            ),
            (
                Action::PtyAttach {
                    claimed_origin_node_id: Some("node-a".into()),
                },
                ResourceRef::Pane {
                    pane_id: "pane-1".into(),
                },
            ),
            (
                Action::PtyInput {
                    claimed_origin_node_id: Some("node-a".into()),
                },
                ResourceRef::Pane {
                    pane_id: "pane-1".into(),
                },
            ),
            (
                Action::SyncPull {
                    kind: "ExchangeState",
                    claimed_node_id: Some("node-a".into()),
                },
                ResourceRef::Server {
                    node_id: "node-a".into(),
                },
            ),
            (Action::SyncPush("SyncBatch"), ResourceRef::local_node()),
            (
                Action::TeamChatSend {
                    claimed_origin_node_id: Some("node-a".into()),
                },
                ResourceRef::Team {
                    team_id: "team-1".into(),
                },
            ),
            (
                Action::CredentialRelay {
                    claimed_origin_node_id: Some("node-a".into()),
                },
                ResourceRef::local_node(),
            ),
        ] {
            assert_eq!(authorize(&peer, action, &resource), Decision::Allow);
        }
    }

    #[test]
    fn unpaired_and_control_only_peers_are_denied_l3_but_control_only_allows_l0() {
        let unpaired = PeerIdentity::from_mtls(Some("node-u"), false, false);
        assert!(matches!(
            authorize(
                &unpaired,
                Action::SyncPush("GossipPeers"),
                &ResourceRef::local_node()
            ),
            Decision::Deny(DenyReason::Unpaired { .. })
        ));
        assert!(matches!(
            authorize(
                &unpaired,
                Action::ControlPlane("ControlRestart"),
                &ResourceRef::local_node()
            ),
            Decision::Deny(DenyReason::Unpaired { .. })
        ));

        let control_only = PeerIdentity::from_mtls(Some("node-old"), true, false);
        assert!(matches!(
            authorize(
                &control_only,
                Action::SyncPull {
                    kind: "SyncRequest",
                    claimed_node_id: None
                },
                &ResourceRef::local_node()
            ),
            Decision::Deny(DenyReason::ControlOnly { .. })
        ));
        assert_eq!(
            authorize(
                &control_only,
                Action::ControlPlane("ControlRestart"),
                &ResourceRef::local_node()
            ),
            Decision::Allow
        );
        assert_eq!(
            authorize(
                &control_only,
                Action::Heartbeat {
                    claimed_node_id: Some("node-old".into())
                },
                &ResourceRef::local_node()
            ),
            Decision::Allow
        );
    }

    #[test]
    fn identity_spoofing_and_unauthenticated_l0_are_denied() {
        let peer = paired_peer("node-a");
        assert!(matches!(
            authorize(
                &peer,
                Action::PtyInput {
                    claimed_origin_node_id: Some("node-b".into())
                },
                &ResourceRef::Pane {
                    pane_id: "pane-1".into()
                }
            ),
            Decision::Deny(DenyReason::IdentityMismatch { .. })
        ));

        let unauth = PeerIdentity::from_mtls(None, false, false);
        assert!(matches!(
            authorize(
                &unauth,
                Action::ControlPlane("ControlUpgrade"),
                &ResourceRef::local_node()
            ),
            Decision::Deny(DenyReason::Unauthenticated { .. })
        ));
        assert!(matches!(
            authorize(
                &unauth,
                Action::HandshakeHello {
                    claimed_node_id: "node-a".into(),
                    has_valid_join_token: true
                },
                &ResourceRef::local_node()
            ),
            Decision::Deny(DenyReason::Unauthenticated { .. })
        ));
    }

    #[test]
    fn credential_relay_never_crosses_a_user_boundary() {
        // Epoch 1 single-user default: both None -> Allow.
        let default_peer = paired_peer("node-a");
        assert_eq!(
            authorize(
                &default_peer,
                Action::CredentialRelay {
                    claimed_origin_node_id: Some("node-a".into())
                },
                &ResourceRef::local_node()
            ),
            Decision::Allow
        );

        // Same explicit user -> Allow.
        let alice_peer = paired_peer("node-a").with_user_id("user-alice");
        assert_eq!(
            authorize(
                &alice_peer,
                Action::CredentialRelay {
                    claimed_origin_node_id: Some("node-a".into())
                },
                &ResourceRef::local_node_for_user("user-alice")
            ),
            Decision::Allow
        );

        // Cross-user -> MUST be Denied.
        assert!(matches!(
            authorize(
                &alice_peer,
                Action::CredentialRelay {
                    claimed_origin_node_id: Some("node-a".into())
                },
                &ResourceRef::local_node_for_user("user-bob")
            ),
            Decision::Deny(DenyReason::CrossUserBoundary { .. })
        ));

        // Explicit user vs implicit default -> MUST be Denied (cannot prove same user).
        assert!(matches!(
            authorize(
                &alice_peer,
                Action::CredentialRelay {
                    claimed_origin_node_id: Some("node-a".into())
                },
                &ResourceRef::local_node()
            ),
            Decision::Deny(DenyReason::CrossUserBoundary { .. })
        ));
    }
}
