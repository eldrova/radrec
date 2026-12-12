//! The real-time threads' way into the [`Router`]; see the parent module's documentation.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::TryLockError;
use std::sync::atomic::Ordering;

use rc_core::{Packet, Track};

use super::{Router, Sink, len_u64};

/// What a real-time thread hands to the router.
#[derive(Debug)]
pub(super) enum Item {
    Packet(Packet),
    /// The encoder took a forced key frame on the frame with this `pts`: recordings waiting
    /// to start begin there.
    KeyRequested(i64),
}

/// Most items a feed holds while the lock is taken: more than eight seconds of video. A lock
/// held that long is a bug, and the stream is restarted rather than delayed further.
pub(super) const FEED_CAPACITY: usize = 512;

/// One real-time thread's way into the router; see the module documentation.
///
/// Every method returns at once. None blocks, and none allocates: the queue is allocated when
/// the feed is created.
#[derive(Debug)]
pub struct Feed {
    router: Arc<Router>,
    track: Track,
    /// For an audio feed, the number its pipeline was announced with.
    source: u64,
    pending: VecDeque<Item>,
    /// Packets were dropped and the router has not been told yet.
    lost: bool,
}

impl Feed {
    /// The video thread's feed.
    pub fn video(router: Arc<Router>) -> Self {
        Self::new(router, Track::Video, 0)
    }

    /// The feed of the audio pipeline that will be announced as `source`
    /// ([`Router::set_audio_track`]); until then its packets are dropped.
    pub fn audio(router: Arc<Router>, source: u64) -> Self {
        Self::new(router, Track::Audio, source)
    }

    fn new(router: Arc<Router>, track: Track, source: u64) -> Self {
        Self {
            router,
            track,
            source,
            pending: VecDeque::with_capacity(FEED_CAPACITY),
            lost: false,
        }
    }

    pub fn packet(&mut self, packet: Packet) {
        self.push(Item::Packet(packet));
    }

    /// See [`Item::KeyRequested`].
    pub fn key_requested(&mut self, pts: i64) {
        self.push(Item::KeyRequested(pts));
    }

    fn push(&mut self, item: Item) {
        let router = Arc::clone(&self.router);
        match router.sink.try_lock() {
            Ok(mut sink) => {
                self.drain(&mut sink);
                router.apply(&mut sink, self.source, item);
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                let mut sink = poisoned.into_inner();
                self.drain(&mut sink);
                router.apply(&mut sink, self.source, item);
            }
            Err(TryLockError::WouldBlock) => {
                router.deferred.fetch_add(1, Ordering::Relaxed);
                if self.pending.len() >= FEED_CAPACITY {
                    let dropped = len_u64(self.pending.len()).saturating_add(1);
                    router.lost_packets.fetch_add(dropped, Ordering::Relaxed);
                    self.pending.clear();
                    self.lost = true;
                } else {
                    self.pending.push_back(item);
                }
            }
        }
    }

    /// Hands over what is queued if the lock is free now. Call it when no packet is due for a
    /// while, so a queued packet does not wait for the next one.
    pub fn flush(&mut self) {
        if self.pending.is_empty() && !self.lost {
            return;
        }
        let router = Arc::clone(&self.router);
        match router.sink.try_lock() {
            Ok(mut sink) => self.drain(&mut sink),
            Err(TryLockError::Poisoned(poisoned)) => self.drain(&mut poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => {}
        }
    }

    /// Hands over what is queued, waiting for the lock. Only for moments when the thread is
    /// not producing frames anyway: before a stream is announced, and when it stops.
    pub fn flush_blocking(&mut self) {
        let router = Arc::clone(&self.router);
        let mut sink = router.lock();
        self.drain(&mut sink);
    }

    fn drain(&mut self, sink: &mut Sink) {
        if std::mem::take(&mut self.lost) {
            self.router.packets_lost(sink, self.track);
        }
        while let Some(item) = self.pending.pop_front() {
            self.router.apply(sink, self.source, item);
        }
    }

    /// Items waiting for the lock.
    #[cfg(test)]
    pub(super) fn queued(&self) -> usize {
        self.pending.len()
    }
}
