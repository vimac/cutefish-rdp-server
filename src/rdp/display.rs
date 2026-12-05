//! Display handler: turns captured frames into RDP display updates.

use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ironrdp::server::{
    BitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, GfxServerHandle, PixelFormat,
    RGBAPointer, RdpServerDisplay, RdpServerDisplayUpdates, ServerErrorExt, ServerResult,
};
use tokio::task::JoinHandle;

use super::gfx::{spawn_egfx_pump, EventSender};
use crate::frame::FrameSlot;

pub struct DisplayUpdates {
    frames: Arc<FrameSlot>,
    pointer: RGBAPointer,
    sent_pointer: bool,
    egfx: Option<(GfxServerHandle, EventSender)>,
}

#[async_trait]
impl RdpServerDisplayUpdates for DisplayUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        // Send the pointer shape once up front. Afterwards the client renders
        // the pointer locally instead of waiting a ~45 ms capture round trip.
        if !self.sent_pointer {
            self.sent_pointer = true;
            return Ok(Some(DisplayUpdate::RGBAPointer(self.pointer.clone())));
        }
        if self.egfx.is_some() {
            // Frames are pushed by the EGFX pump; keep the update stream open
            // without dropping frames here.
            tokio::time::sleep(Duration::from_secs(3600)).await;
            return Ok(None);
        }
        // A Resize update here triggers a full deactivation-reactivation even
        // when the size is unchanged, which several clients do not survive.
        // The negotiated size always equals `self.size` (the client honors
        // the server's capability announcement), so never resize proactively.
        let Some(frame) = self.frames.take().await else {
            return Ok(None);
        };
        let width = NonZeroU16::new(frame.width).ok_or_else(|| {
            ServerErrorExt::reason("display frame", "captured frame has zero width")
        })?;
        let height = NonZeroU16::new(frame.height).ok_or_else(|| {
            ServerErrorExt::reason("display frame", "captured frame has zero height")
        })?;
        let stride = NonZeroUsize::new(frame.stride).ok_or_else(|| {
            ServerErrorExt::reason("display frame", "captured frame has zero stride")
        })?;
        Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
            x: 0,
            y: 0,
            width,
            height,
            format: PixelFormat::BgrX32,
            data: frame.bgra.into(),
            stride,
        })))
    }
}

/// Cheap to clone: every connection binder call hands the client a fresh
/// handler sharing the same frame slot, pointer and EGFX wiring.
#[derive(Clone)]
pub struct Display {
    pub size: DesktopSize,
    pub pointer: RGBAPointer,
    pub frames: Arc<FrameSlot>,
    pub gfx_sender: EventSender,
    pub pump: Arc<Mutex<Option<JoinHandle<()>>>>,
}

#[async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        self.size
    }

    async fn request_initial_size(&mut self, _client_size: DesktopSize) -> DesktopSize {
        // Clients may ask repeatedly; always answer with the physical desktop
        // size and stay quiet (no per-request logging).
        self.size
    }

    async fn updates(
        &mut self,
        ctx: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let egfx = ctx.gfx_handle.map(|handle| {
            // A new connection must replace the old pump, otherwise two
            // encoding tasks would race for the same frame queue.
            if let Some(old) = self.pump.lock().expect("pump lock poisoned").take() {
                old.abort();
            }
            let task = spawn_egfx_pump(
                Arc::clone(&handle),
                Arc::clone(&self.gfx_sender),
                Arc::clone(&self.frames),
            );
            *self.pump.lock().expect("pump lock poisoned") = Some(task);
            (handle, Arc::clone(&self.gfx_sender))
        });
        Ok(Box::new(DisplayUpdates {
            frames: Arc::clone(&self.frames),
            pointer: self.pointer.clone(),
            sent_pointer: false,
            egfx,
        }))
    }
}
