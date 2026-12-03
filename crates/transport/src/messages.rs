//! Small messages beside the media, on two WebRTC data channels the viewer
//! opens with its offer (encrypted like the media, straight between the
//! PCs): [`Lane::Live`] drops what is late (positions: only the newest
//! matters), [`Lane::Reliable`] delivers everything in order (settings,
//! pictures). Nothing is sent on them unless the app sends it; an idle
//! association costs a keep-alive every ~30 s.
//!
//! Apps without the channels (0.1.0-beta.5 and older) still connect: their
//! peers just have no lanes, and sending to them reports `false`.

use std::collections::VecDeque;

use str0m::channel::{ChannelConfig, ChannelId, Reliability};

/// Which data channel a message goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lane {
    /// Unordered, never retransmitted: a lost message is replaced by the next.
    Live,
    /// Ordered and retransmitted until delivered.
    Reliable,
}

/// Largest message accepted (a cursor picture is ~16 KB at most).
pub const MAX_MESSAGE: usize = 64 * 1024;
/// Received messages waiting for the app; more drop the oldest.
pub const QUEUE: usize = 256;

const LIVE_LABEL: &str = "nitra-live";
const RELIABLE_LABEL: &str = "nitra-reliable";

impl Lane {
    pub(crate) const ALL: [Lane; 2] = [Lane::Live, Lane::Reliable];

    fn label(self) -> &'static str {
        match self {
            Lane::Live => LIVE_LABEL,
            Lane::Reliable => RELIABLE_LABEL,
        }
    }

    pub(crate) fn config(self) -> ChannelConfig {
        match self {
            Lane::Live => ChannelConfig {
                label: LIVE_LABEL.into(),
                ordered: false,
                reliability: Reliability::MaxRetransmits { retransmits: 0 },
                ..ChannelConfig::default()
            },
            Lane::Reliable => ChannelConfig {
                label: RELIABLE_LABEL.into(),
                ..ChannelConfig::default()
            },
        }
    }

    fn of_label(label: &str) -> Option<Lane> {
        Self::ALL.into_iter().find(|lane| lane.label() == label)
    }
}

/// One connection's open lanes and the messages received on them.
#[derive(Debug, Default)]
pub(crate) struct Lanes {
    live: Option<ChannelId>,
    reliable: Option<ChannelId>,
    received: VecDeque<(Lane, Vec<u8>)>,
}

impl Lanes {
    /// A data channel opened: one of ours if its label says so.
    pub fn opened(&mut self, id: ChannelId, label: &str) {
        let lane = Lane::of_label(label);
        match lane {
            Some(Lane::Live) => self.live = Some(id),
            Some(Lane::Reliable) => self.reliable = Some(id),
            None => {}
        }
        tracing::info!(?lane, "message lane open");
    }

    pub fn closed(&mut self, id: ChannelId) {
        if self.live == Some(id) {
            self.live = None;
            tracing::info!(lane = ?Lane::Live, "message lane closed");
        }
        if self.reliable == Some(id) {
            self.reliable = None;
            tracing::info!(lane = ?Lane::Reliable, "message lane closed");
        }
    }

    pub fn id(&self, lane: Lane) -> Option<ChannelId> {
        match lane {
            Lane::Live => self.live,
            Lane::Reliable => self.reliable,
        }
    }

    pub fn is_open(&self, lane: Lane) -> bool {
        self.id(lane).is_some()
    }

    /// Data arrived on channel `id`: kept if it is one of ours and not too
    /// large (the oldest goes when the queue is full).
    pub fn received(&mut self, id: ChannelId, data: Vec<u8>) {
        let lane = if Some(id) == self.live {
            Lane::Live
        } else if Some(id) == self.reliable {
            Lane::Reliable
        } else {
            return;
        };
        if data.len() > MAX_MESSAGE {
            return;
        }
        if self.received.len() >= QUEUE {
            self.received.pop_front();
        }
        self.received.push_back((lane, data));
    }

    pub fn next(&mut self) -> Option<(Lane, Vec<u8>)> {
        self.received.pop_front()
    }

    pub fn has_received(&self) -> bool {
        !self.received.is_empty()
    }
}
