//! Latest-frame slot shared between the Wayland worker and the RDP layer.
//!
//! The slot keeps only the newest frame. Following GNOME Remote Desktop
//! (`grd-rdp-pipewire-stream.c`): queued old frames have no value — encoding
//! them stacks stale images into latency. The producer overwrites the pending
//! frame; the consumer always takes the newest one.

use std::sync::atomic::AtomicU64;
use std::sync::Mutex;

use tokio::sync::Notify;

use crate::wayland::capture::Frame;

/// A slot that keeps only the most recent frame; superseded frames are counted
/// as dropped so the pipeline latency stays observable.
pub struct FrameSlot {
    frame: Mutex<Option<Frame>>,
    notify: Notify,
    /// Woken when the captured size changes, so the RDP display can announce
    /// a resize without tearing down the connection.
    size_notify: Notify,
    size: Mutex<(u16, u16)>,
    dropped: AtomicU64,
}

impl Default for FrameSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameSlot {
    pub fn new() -> Self {
        Self {
            frame: Mutex::new(None),
            notify: Notify::new(),
            size_notify: Notify::new(),
            size: Mutex::new((0, 0)),
            dropped: AtomicU64::new(0),
        }
    }

    /// Replace any pending frame with this one and wake the consumer.
    pub fn publish(&self, frame: Frame) {
        let size = (frame.width, frame.height);
        let replaced = self
            .frame
            .lock()
            .expect("frame slot lock poisoned")
            .replace(frame);
        if replaced.is_some() {
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let changed = {
            let mut current = self.size.lock().expect("frame slot lock poisoned");
            if *current != size {
                *current = size;
                true
            } else {
                false
            }
        };
        if changed {
            self.size_notify.notify_waiters();
        }
        self.notify.notify_one();
    }

    /// Report the size a capture session was set up for, before any frame is
    /// published. A new connection negotiates its size from this value; when
    /// the desktop resolution changes while idle (no client), the worker
    /// rebuilds its session and reports the new size here immediately, so a
    /// reconnect reads the current physical resolution rather than the last
    /// frame's stale size.
    pub fn report_size(&self, width: u16, height: u16) {
        let changed = {
            let mut current = self.size.lock().expect("frame slot lock poisoned");
            if *current != (width, height) {
                *current = (width, height);
                true
            } else {
                false
            }
        };
        if changed {
            self.size_notify.notify_waiters();
        }
    }

    /// Current captured size, or `None` before the first frame.
    pub fn size(&self) -> Option<(u16, u16)> {
        let size = *self.size.lock().expect("frame slot lock poisoned");
        (size.0 > 0 && size.1 > 0).then_some(size)
    }

    /// Wait until the captured size differs from `known`.
    pub async fn wait_size_change(&self, known: (u16, u16)) -> (u16, u16) {
        loop {
            let notified = self.size_notify.notified();
            if let Some(size) = self.size() {
                if size != known {
                    return size;
                }
            }
            notified.await;
        }
    }

    /// Number of frames that were overwritten before being consumed.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Wait until a frame is available and return it.
    pub async fn take(&self) -> Option<Frame> {
        loop {
            if let Some(frame) = self.frame.lock().expect("frame slot lock poisoned").take() {
                return Some(frame);
            }
            self.notify.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn frame(marker: u8) -> Frame {
        Frame {
            width: 2,
            height: 2,
            stride: 8,
            bgra: vec![marker; 16],
            captured_at: Instant::now(),
        }
    }

    #[test]
    fn size_tracks_latest_frame() {
        let slot = FrameSlot::new();
        assert_eq!(slot.size(), None);
        slot.publish(frame(1));
        assert_eq!(slot.size(), Some((2, 2)));
    }

    #[test]
    fn report_size_updates_without_a_published_frame() {
        let slot = FrameSlot::new();
        assert_eq!(slot.size(), None);
        // A rebuilt capture session reports its size before any frame is
        // published; a reconnect must read this, not a stale frame size.
        slot.report_size(1920, 1080);
        assert_eq!(slot.size(), Some((1920, 1080)));
    }

    #[tokio::test]
    async fn wait_size_change_wakes_on_new_size() {
        let slot = Arc::new(FrameSlot::new());
        slot.publish(frame(1)); // (2, 2)
        let waiter = tokio::spawn({
            let slot = Arc::clone(&slot);
            async move { slot.wait_size_change((2, 2)).await }
        });
        tokio::task::yield_now().await;
        let mut bigger = frame(2);
        bigger.width = 4;
        bigger.height = 3;
        slot.publish(bigger);
        let size = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter must wake")
            .expect("task must join");
        assert_eq!(size, (4, 3));
    }

    #[tokio::test]
    async fn frame_slot_keeps_only_the_newest_frame() {
        let slot = FrameSlot::new();
        slot.publish(frame(1));
        slot.publish(frame(2));
        slot.publish(frame(3));
        let taken = slot.take().await.expect("a frame is pending");
        assert_eq!(taken.bgra[0], 3, "must return newest, not FIFO head");
        assert_eq!(slot.dropped_frames(), 2);
        assert!(slot.frame.lock().expect("lock").is_none());
    }
}
