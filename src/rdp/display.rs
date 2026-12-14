//! Display handler: turns captured frames into RDP display updates.

use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::{Arc, Mutex};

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
    /// Size already announced to this client. A change triggers a
    /// DisplayUpdate::Resize, which keeps the connection alive through
    /// IronRDP's Deactivation-Reactivation Sequence.
    current_size: DesktopSize,
    pointer: RGBAPointer,
    sent_pointer: bool,
    sent_resize: bool,
    /// A frame with a new size, held until the Resize announcement is sent.
    pending_frame: Option<crate::wayland::capture::Frame>,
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
            // Frames are pushed by the EGFX pump. The only update this stream
            // needs to emit is a resize when the captured desktop changes
            // size: IronRDP turns it into a Deactivation-Reactivation Sequence
            // on the *same* connection, after which updates() is called again
            // and a fresh pump creates a surface at the new size.
            let (width, height) = self
                .frames
                .wait_size_change((self.current_size.width, self.current_size.height))
                .await;
            self.current_size = DesktopSize { width, height };
            return Ok(Some(DisplayUpdate::Resize(self.current_size)));
        }
        // Windows App with dynamic resolution enabled expects a size
        // announcement before it accepts bitmap updates; FreeRDP does not
        // care either way.
        if !self.sent_resize {
            self.sent_resize = true;
            return Ok(Some(DisplayUpdate::Resize(self.current_size)));
        }
        let frame = match self.pending_frame.take() {
            Some(frame) => frame,
            None => match self.frames.take().await {
                Some(frame) => frame,
                None => return Ok(None),
            },
        };
        // Non-EGFX path: the desktop size can also change (monitor switch,
        // display-mode change). Announce a resize before sending a frame at
        // the new size, otherwise clients reject oversized bitmaps.
        if frame.width != self.current_size.width || frame.height != self.current_size.height {
            self.current_size = DesktopSize {
                width: frame.width,
                height: frame.height,
            };
            self.pending_frame = Some(frame);
            return Ok(Some(DisplayUpdate::Resize(self.current_size)));
        }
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
        self.frames
            .size()
            .map(|(width, height)| DesktopSize { width, height })
            .unwrap_or(self.size)
    }

    async fn request_initial_size(&mut self, _client_size: DesktopSize) -> DesktopSize {
        // Clients may ask repeatedly; always answer with the current physical
        // desktop size and stay quiet (no per-request logging).
        self.size().await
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
        // Start from the currently captured size, not the size at server
        // construction: a reconnect after a display-mode change must not
        // announce a stale size.
        let current_size = self
            .frames
            .size()
            .map(|(width, height)| DesktopSize { width, height })
            .unwrap_or(self.size);
        Ok(Box::new(DisplayUpdates {
            frames: Arc::clone(&self.frames),
            current_size,
            pointer: self.pointer.clone(),
            sent_pointer: false,
            sent_resize: false,
            pending_frame: None,
            egfx,
        }))
    }
}
