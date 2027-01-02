//! Snapshot then tail with Resync recovery (`docs/design/EPOCH2.md` §9.2, §9.4).

use std::collections::{HashSet, VecDeque};

use tmate_protocol::epoch2::hello::Offer;
use tmate_protocol::epoch2::l1::{ResyncReason, subscription_event::Event};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{Applied, CoreMirror, Cursor, L1Client, L1ClientError, StreamEvent};

/// Team message IDs remembered to drop a repeated `TeamMessageAppended`. An owner may
/// announce one message again (for example when its row is rewritten); Append is
/// idempotent by message ID, so a repeat is never shown twice.
const SEEN_MESSAGES: usize = 16 * 1024;

/// One item of a [`DeltaTail`].
#[derive(Debug, Clone, PartialEq)]
pub enum TailEvent {
    /// A delta, already applied to [`DeltaTail::mirror`] when it is core state.
    Delta {
        revision: u64,
        event: Event,
        applied: Applied,
    },
    /// A delta this client does not know; the cursor advanced past it.
    Skipped { revision: u64 },
    /// The stream ended with `reason`; the mirror was reloaded from a fresh snapshot and
    /// the tail resumed from its cursor. State kept outside the mirror (dispatches, chat)
    /// may have missed deltas and should be reloaded if it matters.
    Resynced(ResyncReason),
}

/// Follows one daemon: loads the core snapshot, subscribes from its cursor and keeps a
/// [`CoreMirror`] converged. Every Resync refetches the snapshot and resubscribes; it is
/// the only path that fetches a snapshot after [`Self::start`].
pub struct DeltaTail<S> {
    client: L1Client<S>,
    mirror: CoreMirror,
    seen: SeenMessages,
    resyncs: u64,
}

impl<S: AsyncRead + AsyncWrite> DeltaTail<S> {
    /// Connects over `stream` and starts tailing.
    pub async fn connect(stream: S, offer: Offer) -> Result<Self, L1ClientError> {
        Self::start(L1Client::connect(stream, offer).await?).await
    }

    /// Loads the snapshot and subscribes from the revision it reflects.
    pub async fn start(mut client: L1Client<S>) -> Result<Self, L1ClientError> {
        let snapshot = client.get_core_snapshot().await?;
        client.subscribe(Some(&snapshot.cursor)).await?;
        Ok(Self {
            client,
            mirror: CoreMirror::from_snapshot(&snapshot.snapshot),
            seen: SeenMessages::default(),
            resyncs: 0,
        })
    }

    pub fn mirror(&self) -> &CoreMirror {
        &self.mirror
    }

    pub fn cursor(&self) -> Option<&Cursor> {
        self.client.cursor()
    }

    /// Resyncs recovered so far.
    pub fn resyncs(&self) -> u64 {
        self.resyncs
    }

    pub fn client(&self) -> &L1Client<S> {
        &self.client
    }

    /// The next delta. Repeated Team messages are dropped; a Resync is recovered before
    /// it is reported.
    pub async fn next(&mut self) -> Result<TailEvent, L1ClientError> {
        loop {
            match self.client.next_event().await? {
                StreamEvent::Delta { revision, event } => {
                    if let Event::TeamMessageAppended(m) = &event
                        && !self.seen.insert(&m.message_id)
                    {
                        continue;
                    }
                    let applied = self.mirror.apply(&event);
                    return Ok(TailEvent::Delta {
                        revision,
                        event,
                        applied,
                    });
                }
                StreamEvent::Skipped { revision } => return Ok(TailEvent::Skipped { revision }),
                StreamEvent::Resync(reason) => {
                    let snapshot = self.client.get_core_snapshot().await?;
                    self.client.subscribe(Some(&snapshot.cursor)).await?;
                    self.mirror.reset(&snapshot.snapshot);
                    self.resyncs += 1;
                    return Ok(TailEvent::Resynced(reason));
                }
            }
        }
    }
}

/// Bounded set of recently seen message IDs (oldest forgotten first).
#[derive(Default)]
struct SeenMessages {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl SeenMessages {
    /// `false` when `id` was already seen.
    fn insert(&mut self, id: &str) -> bool {
        if self.ids.contains(id) {
            return false;
        }
        if self.order.len() >= SEEN_MESSAGES
            && let Some(old) = self.order.pop_front()
        {
            self.ids.remove(&old);
        }
        self.ids.insert(id.to_owned());
        self.order.push_back(id.to_owned());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_messages_drop_repeats_and_forget_the_oldest() {
        let mut seen = SeenMessages::default();
        assert!(seen.insert("tmsg-1"));
        assert!(!seen.insert("tmsg-1"));
        for i in 0..SEEN_MESSAGES {
            assert!(seen.insert(&format!("m{i}")));
        }
        assert_eq!(seen.ids.len(), SEEN_MESSAGES);
        assert!(seen.insert("tmsg-1"), "evicted once the bound is reached");
    }
}
