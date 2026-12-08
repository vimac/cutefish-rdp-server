//! The clipboard worker's Wayland event loop. One OS thread, one wl_display.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::{self, ZwlrDataControlManagerV1},
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use crate::clipboard::bridge::{Command, Event};
use crate::clipboard::{DataResponse, Selection};
use crate::error::{Error, Result};
use crate::wayland::Session;

use super::selection::{
    bind_device, selection_from_formats, start_receive, RemoteSelection, MAX_TRANSFER_BYTES,
};

const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// A hung clipboard owner must not keep the worker's fd and reply slot forever.
/// Slightly longer than the RDP side's REPLY_TIMEOUT so a normal slow owner
/// still wins the race.
const READ_DEADLINE: Duration = Duration::from_secs(8);

/// An in-flight offer read, driven by the event loop (never synchronously).
struct PendingRead {
    fd: i32,
    data: Vec<u8>,
    /// The MIME actually read (may differ from requested for image aliases).
    mime_type: String,
    /// Wall-clock deadline; expired reads are failed and their fd closed.
    deadline: Instant,
    /// Set on overflow/read error so we reply None instead of empty data.
    failed: bool,
    reply: tokio::sync::oneshot::Sender<Option<DataResponse>>,
}

/// Wayland protocol state owned entirely by the worker thread.
pub struct State {
    /// Data device used to publish our own selection to the compositor.
    device: Option<ZwlrDataControlDeviceV1>,
    remote: RemoteSelection,
    /// A source we published; kept alive until the compositor cancels it.
    published: Option<PublishedSource>,
    /// Notifies the RDP side when the local selection changes.
    events: mpsc::UnboundedSender<Event>,
    /// Set when we publish a selection; the resulting Selection event (incl.
    /// the clipboard service adding its marker) is our own loopback and must
    /// not trigger a fresh advertisement.
    loopback_pending: bool,
    /// Reads in progress; polled alongside the Wayland connection.
    pending_reads: Vec<PendingRead>,
}

struct PublishedSource {
    source: ZwlrDataControlSourceV1,
    selection: Selection,
}

/// Run the worker until the command channel closes.
pub fn run(
    session: Session,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<Event>,
) -> Result<()> {
    let connection = Connection::connect_to_env().map_err(|_| Error::DisplayUnavailable {
        display: session.display.clone(),
        runtime: session.runtime_dir.join(&session.display),
    })?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&connection).map_err(|err| Error::Protocol {
            component: "clipboard registry",
            detail: err.to_string(),
        })?;
    let qh = queue.handle();

    let manager = globals
        .bind::<ZwlrDataControlManagerV1, _, _>(&qh, 1..=2, ())
        .map_err(|_| Error::MissingGlobal {
            global: "zwlr_data_control_manager_v1",
            display: session.display.clone(),
        })?;
    let seat = globals
        .bind::<WlSeat, _, _>(&qh, 1..=8, ())
        .map_err(|_| Error::MissingGlobal {
            global: "wl_seat",
            display: session.display.clone(),
        })?;

    let mut state = State {
        device: None,
        remote: RemoteSelection::default(),
        published: None,
        events: events.clone(),
        loopback_pending: false,
        pending_reads: Vec::new(),
    };
    state.device = Some(bind_device(&manager, &seat, &qh)?);
    // Initial roundtrip delivers the current selection offer.
    queue.roundtrip(&mut state).map_err(|err| Error::Protocol {
        component: "clipboard initial roundtrip",
        detail: err.to_string(),
    })?;
    publish_snapshot(&state, &events);

    loop {
        // Handle all pending commands first (non-blocking).
        let mut stopping = false;
        while let Ok(command) = commands.try_recv() {
            if matches!(command, Command::Stop) {
                stopping = true;
            }
            handle_command(command, &mut state, &qh, &manager, &events);
        }
        if stopping {
            break;
        }

        // Pump Wayland events with a short timeout so commands stay responsive.
        queue
            .dispatch_pending(&mut state)
            .map_err(|err| Error::Protocol {
                component: "clipboard dispatch",
                detail: err.to_string(),
            })?;
        queue.flush().map_err(|err| Error::Protocol {
            component: "clipboard flush",
            detail: err.to_string(),
        })?;

        // Fail and reclaim reads whose owner never finished. Without this a
        // hung source leaks its pipe fd and reply slot forever.
        let now = Instant::now();
        let mut expired = Vec::new();
        for (i, read) in state.pending_reads.iter().enumerate() {
            if now >= read.deadline {
                expired.push(i);
            }
        }
        for i in expired.into_iter().rev() {
            let read = state.pending_reads.remove(i);
            unsafe { libc::close(read.fd) };
            tracing::warn!(mime = %read.mime_type, "clipboard read timed out");
            let _ = read.reply.send(None);
        }

        // Poll the Wayland connection AND every in-flight clipboard read in
        // one pass. Reading a pipe synchronously would block the Wayland
        // event queue that delivers the source's `send` event.
        let guard = queue.prepare_read();
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(1 + state.pending_reads.len());
        if let Some(ref g) = guard {
            fds.push(libc::pollfd {
                fd: g.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        for read in &state.pending_reads {
            fds.push(libc::pollfd {
                fd: read.fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if fds.is_empty() {
            std::thread::sleep(POLL_INTERVAL);
            if commands.is_closed() {
                break;
            }
            continue;
        }
        // SAFETY: pollfd array is valid for the call; every fd is owned by us.
        let ready = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                fds.len() as libc::nfds_t,
                POLL_INTERVAL.as_millis() as i32,
            )
        };
        if ready > 0 {
            // Wayland fd is index 0 when a guard exists.
            let wayland_idx = usize::from(guard.is_some());
            if guard.is_some() && fds[0].revents != 0 {
                if let Some(g) = guard {
                    if let Err(err) = g.read() {
                        match err {
                            wayland_client::backend::WaylandError::Io(ref e)
                                if e.kind() == std::io::ErrorKind::WouldBlock => {}
                            other => {
                                return Err(Error::Protocol {
                                    component: "clipboard read",
                                    detail: other.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            // Drain completed reads (EOF or error) without blocking.
            let mut done = Vec::new();
            for (i, read) in state.pending_reads.iter_mut().enumerate() {
                let pfd = &fds[wayland_idx + i];
                if pfd.revents == 0 {
                    continue;
                }
                let mut buf = [0u8; 64 * 1024];
                loop {
                    // SAFETY: read.fd is an owned non-blocking pipe read end;
                    // the buffer is valid for n bytes.
                    let n = unsafe { libc::read(read.fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n == 0 {
                        done.push(i);
                        break;
                    }
                    if n > 0 {
                        read.data.extend_from_slice(&buf[..n as usize]);
                        if read.data.len() > MAX_TRANSFER_BYTES {
                            tracing::warn!("clipboard transfer exceeded the size limit");
                            read.data.clear();
                            read.failed = true;
                            done.push(i);
                            break;
                        }
                        continue;
                    }
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::WouldBlock {
                        break;
                    }
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    tracing::warn!(error = %err, "clipboard pipe read failed");
                    read.data.clear();
                    read.failed = true;
                    done.push(i);
                    break;
                }
            }
            // Complete reads in reverse order so indices stay valid.
            for i in done.into_iter().rev() {
                let read = state.pending_reads.remove(i);
                // SAFETY: fd is no longer used; close it now.
                unsafe { libc::close(read.fd) };
                if read.failed {
                    let _ = read.reply.send(None);
                    continue;
                }
                let data = if read.mime_type != crate::clipboard::mime::PNG
                    && crate::clipboard::mime::IMAGE_MIMES.contains(&read.mime_type.as_str())
                {
                    // Normalize JPEG/GIF/TIFF/BMP to PNG so the RDP side can
                    // use one DIB conversion path. GIF takes its first frame.
                    match crate::clipboard::adapter::any_image_to_png(&read.data) {
                        Ok(png) => Some(png),
                        Err(err) => {
                            tracing::warn!(error = %err, "cannot convert clipboard image to PNG");
                            None
                        }
                    }
                } else {
                    Some(read.data)
                };
                let _ = read.reply.send(data.map(|data| DataResponse { data }));
            }
        }
        if commands.is_closed() {
            break;
        }
    }
    Ok(())
}

fn publish_snapshot(state: &State, events: &mpsc::UnboundedSender<Event>) {
    if state.remote.formats.is_empty() {
        let _ = events.send(Event::Cleared);
    } else {
        let _ = events.send(Event::LocalCopy(selection_from_formats(
            state.remote.formats.clone(),
        )));
    }
}

fn handle_command(
    command: Command,
    state: &mut State,
    qh: &QueueHandle<State>,
    manager: &ZwlrDataControlManagerV1,
    events: &mpsc::UnboundedSender<Event>,
) {
    match command {
        Command::Stop => {}
        Command::Current { reply } => {
            let snapshot = if state.remote.formats.is_empty() {
                None
            } else {
                Some(selection_from_formats(state.remote.formats.clone()))
            };
            let _ = reply.send(snapshot);
        }
        Command::Read { request, reply } => match start_receive(&state.remote, &request) {
            Ok((fd, mime_type)) => {
                state.pending_reads.push(PendingRead {
                    fd,
                    data: Vec::new(),
                    mime_type,
                    deadline: Instant::now() + READ_DEADLINE,
                    failed: false,
                    reply,
                });
            }
            Err(err) => {
                tracing::warn!(mime = %request.mime_type, error = %err, "clipboard read failed to start");
                let _ = reply.send(None);
            }
        },
        Command::Publish { selection, reply } => {
            match publish(selection, manager, qh, state) {
                Ok(()) => {
                    let _ = reply.send(true);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "cannot publish clipboard selection");
                    let _ = reply.send(false);
                }
            }
            let _ = events; // events are produced by Dispatch callbacks
        }
    }
}

fn publish(
    selection: Selection,
    manager: &ZwlrDataControlManagerV1,
    qh: &QueueHandle<State>,
    state: &mut State,
) -> Result<()> {
    if selection.formats.is_empty() {
        return Err(Error::Clipboard {
            operation: "publish local clipboard",
            reason: "a selection must advertise at least one MIME type".into(),
        });
    }
    let source = manager.create_data_source(qh, ());
    // Advertise every MIME before set_selection (Cutefish rejects later offers).
    for mime in &selection.formats {
        if crate::clipboard::mime::is_internal(mime) {
            continue;
        }
        source.offer(mime.clone());
    }
    let device = state.device.as_ref().ok_or_else(|| Error::Clipboard {
        operation: "publish local clipboard",
        reason: "the data device is not bound".into(),
    })?;
    device.set_selection(Some(&source));
    state.loopback_pending = true;
    // Cutefish's clipboard service takes over the selection right away; we
    // keep the source until `cancelled` so pending `send` callbacks are served.
    state.published = Some(PublishedSource { source, selection });
    Ok(())
}

// --- Wayland Dispatch implementations -------------------------------------

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wayland_client::protocol::wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlManagerV1,
        _: zwlr_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                state.remote.generation += 1;
                state.remote.offer = Some(id);
                state.remote.formats.clear();
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                match id {
                    Some(offer) => {
                        state.remote.generation += 1;
                        state.remote.offer = Some(offer);
                        // `offer` events for this selection arrive before
                        // `selection`, so formats are complete here.
                        let is_loopback = state.loopback_pending;
                        state.loopback_pending = false;
                        if is_loopback {
                            tracing::debug!("ignoring our own clipboard selection loopback");
                            return;
                        }
                        let selection = selection_from_formats(state.remote.formats.clone());
                        tracing::debug!(formats = ?selection.formats, "local clipboard selection changed");
                        let _ = state.events.send(Event::LocalCopy(selection));
                    }
                    None => {
                        state.remote.offer = None;
                        state.remote.formats.clear();
                        let _ = state.events.send(Event::Cleared);
                    }
                }
            }
            zwlr_data_control_device_v1::Event::Finished => {
                state.remote.offer = None;
                state.remote.formats.clear();
            }
            _ => {}
        }
    }

    // `data_offer` (opcode 0) creates a new offer proxy. wayland-client
    // requires the child's user data type to be declared, otherwise it
    // panics while dispatching the event.
    wayland_client::event_created_child!(State, ZwlrDataControlDeviceV1, [
        0 => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.remote.formats.push(mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        source: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                let data = state.published.as_ref().and_then(|p| {
                    if p.source != *source {
                        return None;
                    }
                    if !p.selection.formats.contains(&mime_type) {
                        return None;
                    }
                    // Pre-serialized payloads (e.g. downloaded file uri-lists)
                    // take priority; otherwise derive from the domain kind.
                    if let Some(bytes) = p.selection.payloads.get(&mime_type) {
                        return Some(crate::clipboard::DataResponse {
                            data: bytes.clone(),
                        });
                    }
                    crate::clipboard::adapter::local_data(&p.selection.kind, &mime_type).ok()
                });
                // SAFETY: fd is a fresh write end supplied by the compositor;
                // writing then dropping closes it, which signals completion.
                use std::io::Write;
                use std::os::fd::FromRawFd;
                let mut file = unsafe { std::fs::File::from_raw_fd(fd.as_raw_fd()) };
                if let Some(response) = data {
                    let _ = file.write_all(&response.data);
                }
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                // Cutefish's clipboard service takes over immediately after a
                // selection is set; cancellation is expected, not an error.
                if state
                    .published
                    .as_ref()
                    .map(|p| p.source == *source)
                    .unwrap_or(false)
                {
                    state.published = None;
                }
            }
            _ => {}
        }
    }
}
