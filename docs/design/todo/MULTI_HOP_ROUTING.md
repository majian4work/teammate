# TODO: Logical `NodeId` Addressing, Multi-Transport & Multi-Hop Routing

Status: **Not Implemented** *(extracted from `PROJECT_PLAN.md` §17)*

## 1. Problem

Currently, Mesh peers communicate by dialing each target node's single advertised `mesh_addr` directly. When two isolated LANs are bridged through one or more mutually reachable gateway nodes, Gossip propagates internal node metadata across both networks (so internal nodes are visible), but live PTY/RPC calls to a peer behind a remote NAT/LAN cannot connect directly.

---

## 2. Target Architecture

Decouple **logical identity (`NodeId`)** from **physical transport paths** inside `crates/mesh-transport` and `crates/mesh-sync`, with automatic path selection ordered by latency and reachability:

1. **Direct P2P / LAN** (fastest): direct LAN IP or NAT-traversed P2P connection.
2. **Private Overlay / VPN**: Tailscale, ZeroTier, WireGuard, or corporate private mesh IPs advertised as candidate endpoints.
3. **Multi-Hop Node Relay (Bridge Fallback)**: forward encrypted `MeshFrame` traffic through one or more mutually reachable intermediate Mesh nodes when no direct/overlay path exists.

---

## 3. Phased Implementation Plan

### Phase A — Multi-Hop Bridge Relay (Immediate Cross-LAN Unblock)
- Add a `MeshFrame::RelayForward { target_node_id, origin_node_id, ttl, payload }` envelope (preserving `N` / `N-1` wire compatibility with `#[serde(default)]`).
- Maintain a lightweight distance-vector / learned-next-hop routing table per `tmated` (`target_node_id -> (next_hop_node_id, hop_count, rtt_ms)`), updated from Gossip peer announcements and heartbeat probes.
- Keep end-to-end authentication/identity verification pinned to `NodeId` certificates so intermediate relay nodes cannot spoof peer identity.

### Phase B — Multi-Candidate Endpoints & Route Optimization
- Allow each `ServerRecord` to advertise multiple typed candidate endpoints (`lan`, `overlay`, `public`, `relay`) rather than a single `mesh_addr`.
- Race/probe candidate paths asynchronously, cache active best route by RTT + stability (hysteresis to avoid route flapping), and transparently fail over when a link drops.

### Phase C — Optional NAT Traversal & Overlay Transports
- Evaluate embedding a Rust P2P transport (e.g. `iroh`) or userspace Tailscale (`tsnet` / Headscale) / SSH tunnel fallback behind the `crates/mesh-transport` trait for zero-config NAT traversal.
