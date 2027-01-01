# Design draft: SSH Agent forwarding (implements the "Local SSH Agent" switch)

**Status:** approved by `@majian4work` on 2026-12-31 (see DECISIONS.md); Phase 1 (backend + L3) implemented; Phase 2 Windows consumer (named pipe) implemented; Phase 2 Desktop UI and Git for Windows' bundled MSYS ssh pending. **Design change:** adds a new L3 capability and a new frame (a new long-lived wire concept). On approval, record it in DECISIONS.md.
**Existing design:** AGENTS.md §1 "Environment & Dynamic Credentials": on/off switch only; never read, display or store key material. The gh source-node model already exists (`SharedUserSettingsDoc.dynamic_creds[kind].source_node_id`, `MeshFrame::SyncDynamicVars`).

## Goal
In a Teammate pane on a remote machine B, `git push` / `ssh` / `git clone git@...` can sign with the SSH agent of a node that actually holds keys (provider A, not necessarily the active desktop), the same way `ssh -A` works. Private keys never leave A's agent, and Teammate never parses or stores key material.

## Source model (user-decided 2026-12-31; applies to both SSH Agent and gh, and replaces "last node to toggle on wins")
- **The switch** means only "this credential is enabled across the Mesh". It no longer implies a source. **The source has nothing to do with the active client**: credentials follow where they are physically stored, so switching between multiple desktops does not cause drift.
- **Availability broadcast:** each node detects its own local credentials (agent reachable / gh logged in) and broadcasts only a boolean `available` (L3 presence-style state, `#[serde(default)]`). Key material is never broadcast.
- **Pinned preferred source:** `dynamic_creds[kind].preferred_node_id` in `SharedUserSettingsDoc`. By default it is the first node detected as `available`, and the user can change it in Settings.
- **How a pane on each node chooses (deterministic, no drift):**
  1. If the credential is available locally, use it directly (no relay).
  2. Otherwise use the preferred source. If that is offline, pick another online provider with `available` in node_id order.
  3. If no provider exists, return `SSH_AGENT_FAILURE` immediately (or inject no gh token). Never hang.
- **gh** is a single token, so it only uses the order above. Fixes an existing issue: today the source node pushes its `GH_TOKEN` to every node and overwrites a local gh login. After the change, `SyncDynamicVars` is only requested and sent by nodes without local credentials.
- **SSH Agent supports merging across multiple providers** (see "Multi-provider merge").
- Settings shows each node as "local / relayed from <node> / unavailable".
- **Trust note:** when the user sits at the Linux desktop, signing still happens in the Windows agent. Windows must be online with the agent unlocked, which is the same trust boundary as `ssh -A`. `ssh-add -c` confirmation semantics are unchanged; they still apply on the provider side.
- **COMPAT:** the current `source_node_id` field is retained for N-1 peers and is read as the initial value of `preferred_node_id`. Tag: `COMPAT(sunset: …, scope: l3, …)`.

## Multi-provider merge (SSH Agent)
- B's relay acts as an aggregating agent: on `REQUEST_IDENTITIES`, it queries the local agent (if present) and all online providers concurrently, waiting at most 1.5 s per provider. It deduplicates by public-key blob, lists keys in the order **local → preferred source → others**, and records a `key blob → provider` route for this conn_id.
- `SIGN_REQUEST` is routed by public key to the provider that owns it. If the key is on more than one provider, the same order applies. Before forwarding on a cached route, B re-checks that the provider is still usable (online, advertising `ssh_agent_relay`, publishing presence); otherwise it returns FAILURE immediately without contacting it.
- `session-bind@openssh.com`: forward it to every provider that has participated in this conn_id. Return SUCCESS if any of them succeeds.
- When the local agent exists, B's panes still point to Teammate's aggregating socket (so remote keys can be merged in). Local requests are forwarded directly to the local agent.
- The per-host key mapping (below) is merged from every provider's `~/.ssh/config` mapping. Conflicts are resolved in the same order.

## Data path
```
pane on B: ssh/git ──unix socket──> tmated(B) relay ──L3 mTLS frame──> tmated(A) ──> A's local agent
                                    (one conn_id per local connection)          (one agent connection per conn_id)
```
- The agent protocol is request/response: 4-byte length + message. B reads one complete message and sends `SshAgentRelay { conn_id, seq, msg: bytes }`; A replies `SshAgentRelayResult { conn_id, seq, msg }`. No streaming channel is needed.
- A keeps one real agent connection per `conn_id`, so per-connection state such as `session-bind@openssh.com` stays correct. B sends `SshAgentClose { conn_id }` when the local connection closes; A also closes after 60 s idle. A closed connection (Close frame, switch off, idle) is marked cancelled: requests still queued on it fail and never reach the agent. `Close` and `Relay` may travel on different streams, so A remembers each `(peer, conn_id)` it received `Close` for (5 min TTL, at most 4096, oldest evicted first); a `Relay` arriving after its `Close` is refused without opening a new agent connection. Stopping B's socket also ends its accepted local connections.
- **Capability negotiation:** L3 capability `ssh_agent_relay`. Peers that do not advertise it do not get B-side injection. All fields use `#[serde(default)]`. L0 is not touched.

## Security
1. **Message allowlist, enforced on A** (only the message-type byte is read, never the content):
   - **Allowed:** `REQUEST_IDENTITIES(11)`, `SIGN_REQUEST(13)`, `EXTENSION(27)` (only `session-bind@openssh.com` / `query`).
   - **Rejected (returns FAILURE):** add/remove identities, lock/unlock, smartcard, and all other types. A remote machine can therefore only "list public keys and request signatures"; it can never add, delete or lock keys.
2. A provider serves only paired, mTLS-authenticated peers, and only while the switch is on and it is itself available. Relay frames are rejected when the switch is off.
   Outbound, every relay frame and every credential sync (settings, `SyncDynamicVars`, the `SyncRemoteDotenv` fallback) is pinned to the NodeId the sender chose: the mTLS handshake must prove that identity before the frame is written, even if the address now maps to another paired node; a peer without a known NodeId gets nothing.
3. **B-side socket:** `<data_dir>/ssh-agent/agent.sock`, directory 0700 and socket 0600, so only processes of the same user can connect. This is the same trust boundary as `ssh -A`, and the UI states it.
   **Windows:** a dedicated pipe `\\.\pipe\tmate-ssh-agent-<hash(user SID, data_dir)>-<96 random bits>` (never `openssh-ssh-agent`), held by tmated, with a fresh random suffix on every activation so names cannot be guessed in advance and never collide across activations. Security boundary: other users and remote clients are excluded by the owner-SID DACL and `PIPE_REJECT_REMOTE_CLIENTS` (other local users can still enumerate live names; the DACL, not the name, is the boundary). Windows cannot prevent a malicious process of the *same* user from re-creating an exact released name — the same threat model as a same-UID process re-binding an unlinked Unix socket, and such a process already has equivalent local access; shells drop Teammate's old names (any `<base>-` value) when the relay is switched off; the daemon registers that prefix at startup, so its refresh script restores them even if the relay never turns back on after a restart (limit: a pane only receives refresh scripts from the daemon instance whose endpoint and token it was launched with). Every instance carries an explicit protected DACL granting only the current token user (`O:<sid>D:P(A;;GA;;;<sid>)`), rejects remote clients, and the first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`; if the name is already owned (squatter or a second daemon) the relay stays off and nothing is injected. The next instance is created before the current one is handed off, so the name never lapses while active.
   **Limits (both platforms):** at most 32 concurrent local connections, 60 s idle / 10 s per frame (header, body and write), 256 KiB per message received, sent or aggregated; identities 1.5 s per provider, and one 60 s budget shared by every sign fallback. Providers are recorded before a request is sent, so every contacted provider gets `Close` on EOF, timeout or stop.
4. **Audit:** A writes an aggregated audit entry for each sign request ("bmg-dev requested 1 signature"). Key material, public-key blobs and data being signed are never logged.
5. **Zero cost when off:** no listening socket and no background task.

## Injection (per-launch, zero global config)
- When B is a consumer, `SSH_AUTH_SOCK=<B socket>` is injected into the pane at launch, and the existing `/_tmate/env.sh` live refresh pushes it to running shells. Turning the relay on captures the pane's current `SSH_AUTH_SOCK` (unless it already is one of Teammate's endpoints) as the value to restore; turning it off restores that value (or unsets it) only while `SSH_AUTH_SOCK` still points at a Teammate endpoint, so a value the user chose meanwhile is kept.
- Only Teammate panes are affected. Nothing writes `~/.ssh/config`, rc files, or the user's own `SSH_AUTH_SOCK` outside Teammate.
- When the source is B itself, nothing is injected (local panes already inherit the native agent).

## Multiple keys: which key goes to which host (auto-import, chosen by the user)
- **Mapping source:** source A reads its own `~/.ssh/config` read-only (it does not need to parse `Include`; using `ssh -G <host>` per Host block is optional). For each Host pattern that has an `IdentityFile`, A reads the matching `.pub` (**public keys only; private keys are never read**). It keeps only entries that match a key currently in the agent (by fingerprint).
- **Sync:** the result is a `host_pattern → public key (OpenSSH one-line format)` list. It is public data and is carried with the relay capability as Mesh shared state, written only by the source node. A recomputes it when the switch is turned on, when the config mtime changes (checked lazily on each relay connection), and when the settings page is opened.
- **Consumer side, B (pane-scoped only):** B materializes the following under `<data_dir>/agent-hooks/<pane_id>/ssh/`:
  - `ssh_config`: Teammate's mapped entries come first (`Host <pattern>` / `IdentityFile <synced .pub>` / `IdentitiesOnly yes`). The last line is `Include ~/.ssh/config`, so B's own config still applies, but Teammate's mapping wins (ssh takes the first value it finds).
  - Only **usable** providers contribute mappings: online, publishing presence, and advertising `ssh_agent_relay`, in routing order. B re-materializes the pane files when a provider goes online or offline, so `IdentitiesOnly yes` never pins a host to an unreachable node's key. B injects the socket only while at least one usable remote provider exists; a presence entry is accepted only from its own node over that node's authenticated link.
  - `bin/ssh`, `bin/scp`, `bin/sftp`: thin wrappers that call the system binary with `-F <pane ssh_config>`. When the user passes their own `-F`, the wrapper passes it through untouched. The directory is prepended to the pane's `PATH`, so git and rsync are covered automatically.
- **Unmapped hosts:** ssh behaves as before and tries the agent's keys in order.
- **Effect:** the user maintains `~/.ssh/config` only on A. The manually synced `IdentityFile` entries on remote machines can be removed. Nothing outside Teammate panes is affected, and `~/.ssh/config` is never written on either side (§1 read-only rule).
- **Off:** delete the pane ssh directory, restore `PATH`, and `unset SSH_AUTH_SOCK`.
- **Windows:** no `PATH` change and no wrappers. The pane gets `TMATE_SSH_CONFIG=<pane ssh_config>` (paths written with `/`, `Include` of `%ProgramData%\ssh\ssh_config` when present, then `~/.ssh/config`), and Teammate's own per-pane PowerShell init defines `ssh`/`scp`/`sftp` functions that add `-F` unless the user passed one. `git` and `cmd.exe` use the relay through `SSH_AUTH_SOCK` without the host → key mapping. The PowerShell refresh sets the pipe while on and, when off, removes or restores `SSH_AUTH_SOCK` only if it still holds Teammate's value.

## UI (reuse the existing "Servers → Environment & Credentials" panel; user-decided 2026-12-31)
- No new entry point. Upgrade the existing dynamic-credential rows (`apps/desktop/src/views/settings.rs` ~205–320):
  - **Status line:** replace "Source: X" with this node's actual state: "Local agent (N keys)" / "Relayed from <node> · N keys (merged)" / "Unavailable: no online provider" (warning color + actionable fix hint).
  - **The switch is no longer disabled just because it was "not detected locally":** a node without local credentials can still be enabled and use a relay. It is dimmed only when there is no available provider anywhere in the Mesh.
  - **The "Use this machine" button is removed.** "Set as preferred source" and "Re-detect" move to the row's context menu (Tier 2, infrequent).
  - **Expanding a row** shows each node's state (local / relayed from <node> / unavailable) and the host→key mapping (fingerprint + comment only).
  - No persistent badge in panes or the title bar.
- **Sign notifications: none** (user chose off). Signing is recorded only in the provider's audit log.
- USER_GUIDE is updated in the same change.

## Detection and hints (fixes "not detected")
- Detection runs on the source node:
  - **Windows:** the `\\.\pipe\openssh-ssh-agent` pipe.
  - **Linux/macOS:** `SSH_AUTH_SOCK`. When tmated is auto-started by Desktop, Desktop passes its own `SSH_AUTH_SOCK` value (a path, not key material) to tmated so tmated can detect the agent; otherwise tmated uses its own environment.
- Re-detect when the settings page opens and once on startup. No polling.
- When not detected, show an actionable hint:
  - **Windows:** "Start the OpenSSH Authentication Agent service (Services → set it to Automatic)".
  - **Linux:** "Start ssh-agent and add your keys".

## Phases
- **Phase 1:** consumer B on Linux/macOS (unix socket); source A on Windows (OpenSSH pipe) and Linux/macOS (`SSH_AUTH_SOCK`). This covers the main scenario: Windows/laptop as source, Linux dev machine as consumer.
- **Phase 2:** consumer B on Windows (named pipe, Windows OpenSSH client) — implemented. Git for Windows' bundled MSYS ssh cannot use a named-pipe agent (it needs a Cygwin socket emulation) and remains pending; users point `core.sshCommand` at Windows OpenSSH meanwhile.

## Tests
- Relay unit tests: allowlist, conn_id lifecycle, idle close.
- E2E: use a real `ssh-agent` + `ssh-add` test key on A; on B run `ssh-add -l` to list it and `ssh-keygen -Y sign` to complete a signature.
- Rejection cases: source offline (fast failure), switch off (socket removed, env unset), wrong source (A rejects), `ssh-add` from B (rejected).
- Compat: an N-1 peer without the capability is unaffected.
- Multiple keys: A's config maps `github.com` → key2 while key1 sits first in the agent. A `git ls-remote` in a pane on B signs with key2. `ssh` in a non-Teammate terminal is unaffected. With a user-supplied `-F`, the wrapper passes it through.
- Real machines: with Windows as source, run `ssh -T git@github.com` in a bmg-dev pane.
