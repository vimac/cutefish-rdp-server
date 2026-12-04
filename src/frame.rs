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
            dropped: AtomicU64::new(0),
        }
    }

    /// Replace any pending frame with this one and wake the consumer.
    pub fn publish(&self, frame: Frame) {
        let replaced = self
            .frame
            .lock()
            .expect("frame slot lock poisoned")
            .replace(frame);
        if replaced.is_some() {
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.notify.notify_one();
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
    use std::time::Instant;

    fn frame(marker: u8) -> Frame {
        Frame {
            width: 2,
            height: 2,
            stride: 8,
            bgra: vec![marker; 16],
            captured_at: Instant::now(),
        }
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
