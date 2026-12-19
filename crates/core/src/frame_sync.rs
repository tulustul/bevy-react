//! Same-frame commits: an opt-in wait that lets React answer this frame's
//! input before the frame is laid out (see
//! [`ReactUiPlugin::same_frame_commits`](crate::ReactUiPlugin::same_frame_commits)).
//!
//! React keeps its own thread. Once the input collectors have run,
//! [`wait_for_react`] queues an [`Outbound::Sync`] marker behind the events
//! they sent and blocks until the JS thread reaches it. The JS loop asks for
//! its next message only after the previous one's handler ran and its render
//! committed, so reaching the marker means those commits are already queued for
//! `apply_js_ops`, which runs next.

use std::time::{Duration, Instant};

use bevy::prelude::*;
use crossbeam_channel::Receiver;

use crate::bridge::OutboundResource;
use crate::protocol::outbound::Outbound;

/// The wait in `Update` for React's answer to this frame's input, present with
/// [`ReactUiPlugin::same_frame_commits`](crate::ReactUiPlugin::same_frame_commits).
/// Send [`ReactEvents`](crate::ReactEvents) `.before` it for React's answer to
/// show in the same frame.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReactSyncSet;

/// How the last wait went, for diagnostics.
#[derive(Resource, Debug, Clone, Copy, Default)]
pub struct ReactSyncStats {
    /// How long the last frame waited for React.
    pub waited: Duration,
    /// Frames that gave up at the time limit; their commits land in a later one.
    pub timeouts: u64,
}

#[derive(Resource)]
pub(crate) struct FrameSync {
    pub acks: Receiver<u64>,
    pub limit: Duration,
    pub last: u64,
}

pub(crate) fn wait_for_react(
    mut sync: ResMut<FrameSync>,
    mut stats: ResMut<ReactSyncStats>,
    outbound: Res<OutboundResource>,
) {
    sync.last += 1;
    let marker = sync.last;
    let started = Instant::now();
    let deadline = started + sync.limit;
    if outbound.0.send(Outbound::Sync(marker)).is_err() {
        return; // the JS thread is gone
    }
    loop {
        match sync.acks.recv_deadline(deadline) {
            Ok(reached) if reached >= marker => break,
            Ok(_) => {} // the answer to a frame that gave up
            Err(_) => {
                stats.timeouts += 1;
                break;
            }
        }
    }
    stats.waited = started.elapsed();
}
