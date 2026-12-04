//! Capture domain: ext-image-copy-capture-v1 → `Frame`.
//!
//! SHM is the only supported buffer type for now; if DMA-BUF is unavailable
//! the error must be explicit instead of silently switching to another pixel
//! path. `CaptureSession` owns long-lived source/session/buffer objects and
//! consecutive frames reuse the same shared memory.

use std::fs::File;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// End-to-end clock base from capture to send; used to quantify pipeline
/// latency.
pub type FrameClock = Instant;

use memmap2::MmapMut;
use wayland_client::protocol::{wl_buffer::WlBuffer, wl_output, wl_shm, wl_shm_pool::WlShmPool};
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_manager_v1::Options,
    ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
};

use crate::error::{Error, Result};
use crate::wayland::Desktop;

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
/// While an animation runs, the compositor repaints at its refresh rate and
/// a pending frame on the persistent session rides along; 80 ms covers a few
/// refresh cycles without idling too long on a static desktop.
const NATURAL_REPAINT_TIMEOUT: Duration = Duration::from_millis(80);
/// Sample one pixel every 4 KiB for change detection: a full-screen fade
/// always hits a sample and the cost is negligible.
const CHANGE_SAMPLE_STRIDE: usize = 4096;

/// One BgrA32 desktop frame. The 4th byte of Xrgb8888 is an undefined X and
/// is treated as opaque.
#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub stride: usize,
    pub bgra: Vec<u8>,
    pub captured_at: FrameClock,
}

pub struct CaptureSession {
    source: ExtImageCaptureSourceV1,
    /// Persistent session: reused while the content changes so the pending
    /// frame rides the compositor's natural repaint.
    session: Option<ExtImageCopyCaptureSessionV1>,
    pool: WlShmPool,
    buffer: WlBuffer,
    memory: MmapMut,
    width: u32,
    height: u32,
    stride: usize,
    /// Try to reuse the session only after a changed frame; a static desktop
    /// keeps using forced repaints to avoid a 5-second stall.
    fast_path: bool,
    last_hash: Option<u64>,
}

impl CaptureSession {
    /// `output` must come from `Desktop::select_output` so coordinate
    /// translation stays consistent.
    pub fn new(desktop: &mut Desktop, output: &wl_output::WlOutput) -> Result<Self> {
        let source = desktop.sources.create_source(output, &desktop.qh, ());
        let session = desktop
            .copy
            .create_session(&source, Options::empty(), &desktop.qh, ());
        desktop.state.capture = Default::default();
        let allocated = Self::allocate(desktop);
        if allocated.is_err() {
            session.destroy();
            source.destroy();
            let _ = desktop.connection.flush();
        }
        let (pool, buffer, memory, width, height, stride) = allocated?;
        // A freshly created buffer is not in use by any previous frame and can
        // be used right away.
        Ok(Self {
            source,
            session: Some(session),
            pool,
            buffer,
            memory,
            width,
            height,
            stride,
            fast_path: false,
            last_hash: None,
        })
    }

    /// Size of the current capture buffer; after a monitor switch the caller
    /// rebuilds the RDP desktop size from it.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn allocate(desktop: &mut Desktop) -> Result<(WlShmPool, WlBuffer, MmapMut, u32, u32, usize)> {
        desktop.wait_for_constraints()?;
        let (width, height) = (desktop.state.capture.width, desktop.state.capture.height);
        if width == 0 || height == 0 {
            return Err(Error::Capture {
                reason: "the compositor reported a zero-sized output".into(),
            });
        }
        let format = [wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888]
            .into_iter()
            .find(|candidate| desktop.state.capture.formats.contains(candidate))
            .ok_or_else(|| Error::Capture {
                reason: "the compositor offered neither Xrgb8888 nor Argb8888 for SHM capture"
                    .into(),
            })?;
        let stride = width as usize * 4;
        let size = stride * height as usize;
        let file = create_shm_file(size)?;
        // SAFETY: the memfd is owned exclusively by this process; the
        // compositor writes to it only between capture and ready.
        let memory = unsafe { memmap2::MmapMut::map_mut(&file) }.map_err(|err| Error::System {
            operation: "mmap shared memory for capture",
            detail: err.to_string(),
        })?;
        let pool = desktop
            .shm
            .create_pool(file.as_fd(), size as i32, &desktop.qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            &desktop.qh,
            (),
        );
        Ok((pool, buffer, memory, width, height, stride))
    }

    pub fn next_frame(&mut self, desktop: &mut Desktop) -> Result<Frame> {
        if self.fast_path {
            if let Some(session) = self.session.clone() {
                let started = Instant::now();
                if let Some(frame) = self.attempt(desktop, session, NATURAL_REPAINT_TIMEOUT)? {
                    tracing::debug!(
                        wait_ms = started.elapsed().as_millis(),
                        "reused capture session on natural repaint"
                    );
                    return Ok(self.track_change(frame));
                }
                // No natural repaint: the content is static, so fall through
                // to the forced-repaint path.
                tracing::debug!("no natural repaint; forcing a fresh capture session");
            }
        }

        if let Some(session) = self.session.take() {
            session.destroy();
        }
        // The first capture of a new session makes the compositor repaint
        // immediately, avoiding a 5-second wait on a static desktop.
        let session = desktop
            .copy
            .create_session(&self.source, Options::empty(), &desktop.qh, ());
        self.session = Some(session.clone());
        let frame = self
            .attempt(desktop, session, CAPTURE_TIMEOUT)?
            .ok_or_else(|| Error::Capture {
                reason: "the compositor timed out while capturing a forced frame".into(),
            })?;
        Ok(self.track_change(frame))
    }

    /// Submit one frame on a session; `None` means the natural repaint timed
    /// out, which is not a protocol error.
    fn attempt(
        &mut self,
        desktop: &mut Desktop,
        session: ExtImageCopyCaptureSessionV1,
        timeout: Duration,
    ) -> Result<Option<Frame>> {
        desktop.state.capture = Default::default();
        let deadline = Instant::now() + timeout;
        let frame = session.create_frame(&desktop.qh, ());
        frame.attach_buffer(&self.buffer);
        frame.damage_buffer(0, 0, self.width as i32, self.height as i32);
        frame.capture();
        let completed = desktop.dispatch_until(deadline, |state| {
            state.capture.ready || state.capture.failure.is_some() || state.capture.stopped
        })?;
        let state = &desktop.state.capture;
        let failure = state.failure.clone();
        let stopped = state.stopped;
        let transform = state.transform;
        frame.destroy();

        if let Some(reason) = failure {
            return Err(Error::Capture {
                reason: format!("the compositor rejected the frame: {reason}"),
            });
        }
        if stopped {
            return Err(Error::Capture {
                reason: "the capture session stopped before the frame was ready".into(),
            });
        }
        if let Some(transform) = transform {
            if transform != wl_output::Transform::Normal {
                return Err(Error::Capture {
                    reason: format!("rotated output transform {transform:?} is not supported yet"),
                });
            }
        }
        if !completed {
            return Ok(None);
        }
        Ok(Some(Frame {
            width: self.width as u16,
            height: self.height as u16,
            stride: self.stride,
            bgra: self.memory.to_vec(),
            captured_at: Instant::now(),
        }))
    }

    /// Only try the persistent session again after the frame content changed;
    /// a static frame keeps using forced repaints.
    fn track_change(&mut self, frame: Frame) -> Frame {
        let mut hash = 0xcbf29ce484222325u64;
        for offset in (0..self.memory.len()).step_by(CHANGE_SAMPLE_STRIDE) {
            let end = (offset + 4).min(self.memory.len());
            let bytes = &self.memory[offset..end];
            for byte in bytes {
                hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
            }
        }
        let changed = self.last_hash.is_some_and(|previous| previous != hash);
        tracing::debug!(changed, "capture frame change sampled");
        self.fast_path = changed;
        self.last_hash = Some(hash);
        frame
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        if let Some(session) = self.session.take() {
            session.destroy();
        }
        self.source.destroy();
    }
}

impl Desktop {
    /// Probe helper: create one session on the given output and grab a frame.
    pub fn capture_first(&mut self, output: &wl_output::WlOutput) -> Result<Frame> {
        let mut session = CaptureSession::new(self, output)?;
        let frame = session.next_frame(self);
        let _ = self.connection.flush();
        frame
    }
}

fn create_shm_file(size: usize) -> Result<File> {
    let name = std::ffi::CString::new("cutefish-rdp-server").expect("literal has no NUL byte");
    // SAFETY: memfd_create takes a NUL-terminated name and returns a negative
    // value on failure.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(Error::System {
            operation: "memfd_create for capture buffer",
            detail: std::io::Error::last_os_error().to_string(),
        });
    }
    // SAFETY: the fd was just created and is owned exclusively by this
    // process.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.set_len(size as u64).map_err(|err| Error::System {
        operation: "resize capture buffer",
        detail: err.to_string(),
    })?;
    Ok(file)
}
