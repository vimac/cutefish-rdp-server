//! The clipboard worker's Wayland event loop. One OS thread, one wl_display.
//!
//! The loop polls the Wayland connection together with every clipboard pipe in
//! flight, so commands stay responsive and no transfer can block the queue
//! that delivers the other end's progress. Event handling itself lives in the
//! trackers of [`super::selection`] and the pumps of [`super::transfer`].

use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, mpsc, oneshot};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_registry::WlRegistry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::{self, ZwlrDataControlManagerV1},
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use crate::clipboard::bridge::{Command, Event};
use crate::clipboard::mime;
use crate::clipboard::{Content, ReadData};
use crate::error::{Error, Result};
use crate::wayland::Session;

use super::selection::{LoopbackGuard, SelectionTracker};
use super::transfer::{self, PipeRead, PipeWrite, ReadOutcome, TRANSFER_TIMEOUT};

/// How long the loop waits for events when nothing is in flight.
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Cap on one clipboard read, in bytes: the configured clipboard maximum.
type TransferLimit = usize;
/// An offer read in progress.
struct PendingRead {
    pipe: PipeRead,
    mime_type: String,
    reply: oneshot::Sender<Result<ReadData>>,
}

/// A `send` request being answered.
struct PendingWrite {
    pipe: PipeWrite,
}

/// Wayland protocol state owned entirely by the worker thread.
pub struct State {
    device: ZwlrDataControlDeviceV1,
    tracker: SelectionTracker<ZwlrDataControlOfferV1>,
    loopback: LoopbackGuard,
    /// The source we published; kept alive until the compositor cancels it.
    published: Option<(ZwlrDataControlSourceV1, Content)>,
    events: broadcast::Sender<Event>,
    /// Largest selection accepted from a local clipboard owner: the configured
    /// clipboard maximum.
    transfer_limit: TransferLimit,
    reads: Vec<PendingRead>,
    writes: Vec<PendingWrite>,
    /// Set when the compositor withdrew the data device.
    finished: bool,
}

fn clipboard(operation: &'static str, reason: impl std::fmt::Display) -> Error {
    Error::Clipboard {
        operation,
        reason: reason.to_string(),
    }
}

fn protocol(component: &'static str, err: impl std::fmt::Display) -> Error {
    Error::Protocol {
        component,
        detail: err.to_string(),
    }
}

/// MIME types put on the wire for `content`. Besides its own representations
/// comes the marker that stops cutefish-services from taking the selection
/// over: it would republish the same content a moment later, which looks like
/// a new local copy and would be advertised back to the RDP client.
fn offered_mimes(content: &Content) -> Vec<String> {
    content
        .mimes()
        .into_iter()
        .chain([mime::SERVICES_MARKER.to_string()])
        .collect()
}

/// The bytes served for one of [`offered_mimes`].
fn served(content: &Content, mime_type: &str) -> Option<Vec<u8>> {
    if mime_type == mime::SERVICES_MARKER {
        return Some(b"1".to_vec());
    }
    content.data_for(mime_type)
}

/// Run the worker until the command channel closes.
pub fn run(
    session: Session,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: broadcast::Sender<Event>,
    transfer_limit: TransferLimit,
) -> Result<()> {
    let connection = Connection::connect_to_env().map_err(|_| Error::DisplayUnavailable {
        display: session.display.clone(),
        runtime: session.runtime_dir.join(&session.display),
    })?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)
        .map_err(|err| protocol("clipboard registry", err))?;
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
        device: manager.get_data_device(&seat, &qh, ()),
        tracker: SelectionTracker::default(),
        loopback: LoopbackGuard::default(),
        published: None,
        events,
        transfer_limit,
        reads: Vec::new(),
        writes: Vec::new(),
        finished: false,
    };
    // The device reports the current selection before this round trip completes.
    queue
        .roundtrip(&mut state)
        .map_err(|err| protocol("clipboard initial roundtrip", err))?;

    loop {
        let mut stopping = false;
        while let Ok(command) = commands.try_recv() {
            stopping |= matches!(command, Command::Stop);
            state.handle(command, &qh, &manager);
        }
        if stopping {
            return Ok(());
        }

        queue
            .dispatch_pending(&mut state)
            .map_err(|err| protocol("clipboard dispatch", err))?;
        if state.finished {
            return Err(clipboard(
                "keep the clipboard data device",
                "the compositor withdrew it; the session is ending",
            ));
        }
        queue
            .flush()
            .map_err(|err| protocol("clipboard flush", err))?;
        state.expire();
        state.poll(&mut queue)?;
        if commands.is_closed() {
            return Ok(());
        }
    }
}

impl State {
    fn handle(
        &mut self,
        command: Command,
        qh: &QueueHandle<Self>,
        manager: &ZwlrDataControlManagerV1,
    ) {
        match command {
            Command::Stop => {}
            Command::Current { reply } => {
                let _ = reply.send(Ok(self.tracker.formats().to_vec()));
            }
            Command::Read { mime_type, reply } => match self.start_read(&mime_type) {
                Ok(pipe) => self.reads.push(PendingRead {
                    pipe,
                    mime_type,
                    reply,
                }),
                Err(err) => {
                    // An expected outcome when the selection changed since it was advertised.
                    tracing::debug!(error = %err, "cannot start a clipboard read");
                    let _ = reply.send(Err(err));
                }
            },
            Command::Publish { content, reply } => {
                let result = self.publish(content, qh, manager);
                if let Err(err) = &result {
                    tracing::warn!(error = %err, "cannot publish the RDP clipboard content locally");
                }
                let _ = reply.send(result);
            }
        }
    }

    /// Ask the clipboard selection for one MIME type and return the pipe that
    /// carries the answer.
    fn start_read(&mut self, wanted: &str) -> Result<PipeRead> {
        let rejected = |reason: String| clipboard("read local clipboard data", reason);
        let (offer, formats) = self
            .tracker
            .clipboard()
            .ok_or_else(|| rejected("the clipboard has no current selection".into()))?;
        let mime_type = mime::resolve_local(formats, wanted)
            .ok_or_else(|| rejected(format!("the current selection does not offer {wanted}")))?;
        let (read, write) = transfer::pipe().map_err(|err| Error::System {
            operation: "create a clipboard transfer pipe",
            detail: err.to_string(),
        })?;
        // Passing the descriptor by reference makes wayland-client duplicate it
        // for the wire message, so the owner's side holds the only write end
        // once `write` is dropped here.
        offer.receive(mime_type.to_string(), write.as_fd());
        drop(write);
        Ok(PipeRead::new(
            read,
            Instant::now() + TRANSFER_TIMEOUT,
            self.transfer_limit,
        ))
    }

    /// Make `content` the local clipboard selection.
    fn publish(
        &mut self,
        content: Content,
        qh: &QueueHandle<Self>,
        manager: &ZwlrDataControlManagerV1,
    ) -> Result<()> {
        let mimes = offered_mimes(&content);
        if content.mimes().is_empty() {
            return Err(clipboard(
                "publish the RDP clipboard content locally",
                "the content has no representation to offer",
            ));
        }
        let source = manager.create_data_source(qh, ());
        // Every MIME type must be offered before `set_selection`.
        for mime_type in mimes {
            source.offer(mime_type);
        }
        self.device.set_selection(Some(&source));
        self.loopback.published(Instant::now());
        // The previous source is destroyed only after it has been replaced:
        // destroying the current selection first would clear the clipboard.
        if let Some((previous, _)) = self.published.replace((source, content)) {
            previous.destroy();
        }
        Ok(())
    }

    /// Fail the transfers whose peer stopped making progress, and report a
    /// publish the compositor never echoed.
    fn expire(&mut self) {
        let now = Instant::now();
        if self.loopback.rejected(now) {
            self.loopback.withdraw();
            tracing::warn!(
                "the compositor did not confirm the clipboard selection this server published; \
                 the local session may be locked, in which case its clipboard is isolated"
            );
        }
        let expired: Vec<usize> = self
            .reads
            .iter()
            .enumerate()
            .filter(|(_, read)| read.pipe.is_expired(now))
            .map(|(index, _)| index)
            .collect();
        for index in expired.into_iter().rev() {
            let read = self.reads.remove(index);
            tracing::warn!(
                mime = %read.mime_type,
                "clipboard read timed out; the clipboard owner did not finish writing"
            );
            let reason = format!(
                "timed out after {TRANSFER_TIMEOUT:?} waiting for {}",
                read.mime_type
            );
            let _ = read
                .reply
                .send(Err(clipboard("read local clipboard data", reason)));
        }
        let expired: Vec<usize> = self
            .writes
            .iter()
            .enumerate()
            .filter(|(_, write)| write.pipe.is_expired(now))
            .map(|(index, _)| index)
            .collect();
        for index in expired.into_iter().rev() {
            let write = self.writes.remove(index);
            tracing::warn!(
                bytes = write.pipe.bytes_written(),
                "serving clipboard data timed out; the reader did not take it"
            );
        }
    }

    /// Wait up to [`POLL_INTERVAL`] for the Wayland connection or any pipe in
    /// flight, then service whatever became ready.
    fn poll(&mut self, queue: &mut EventQueue<Self>) -> Result<()> {
        let guard = queue.prepare_read();
        let wayland = usize::from(guard.is_some());
        let mut fds: Vec<libc::pollfd> =
            Vec::with_capacity(wayland + self.reads.len() + self.writes.len());
        if let Some(guard) = &guard {
            fds.push(libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        fds.extend(self.reads.iter().map(|read| libc::pollfd {
            fd: read.pipe.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }));
        let writes = wayland + self.reads.len();
        fds.extend(self.writes.iter().map(|write| libc::pollfd {
            fd: write.pipe.as_fd().as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        }));
        if fds.is_empty() {
            // Events are already waiting in the queue; nothing to poll for.
            return Ok(());
        }
        // SAFETY: every entry refers to a descriptor owned by the connection or by a pipe in flight.
        let ready = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                fds.len() as libc::nfds_t,
                POLL_INTERVAL.as_millis() as libc::c_int,
            )
        };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(Error::System {
                    operation: "poll the clipboard connection and pipes",
                    detail: err.to_string(),
                });
            }
            return Ok(());
        }
        if wayland == 1 && fds[0].revents != 0 {
            if let Some(guard) = guard {
                if let Err(err) = guard.read() {
                    let would_block = matches!(
                        err,
                        WaylandError::Io(ref error) if error.kind() == io::ErrorKind::WouldBlock
                    );
                    if !would_block {
                        return Err(protocol("clipboard read", err));
                    }
                }
            }
        }
        self.pump_reads(&fds[wayland..writes]);
        self.pump_writes(&fds[writes..]);
        Ok(())
    }

    /// `None` marks a transfer that finished, `Some` one that failed, with the reason.
    fn pump_reads(&mut self, fds: &[libc::pollfd]) {
        let mut done: Vec<(usize, Option<String>)> = Vec::new();
        for (index, read) in self.reads.iter_mut().enumerate() {
            if fds[index].revents == 0 {
                continue;
            }
            match read.pipe.pump() {
                Ok(ReadOutcome::Pending) => {}
                Ok(ReadOutcome::Done) => done.push((index, None)),
                Ok(ReadOutcome::TooLarge) => done.push((
                    index,
                    Some(format!(
                        "{} data exceeds the {}-byte transfer limit",
                        read.mime_type, self.transfer_limit
                    )),
                )),
                Err(err) => done.push((index, Some(format!("the clipboard pipe failed: {err}")))),
            }
        }
        for (index, failure) in done.into_iter().rev() {
            let read = self.reads.remove(index);
            let mime_type = read.mime_type;
            let data = read.pipe.into_data();
            let result = match failure {
                Some(reason) => Err(clipboard("read local clipboard data", reason)),
                // The compositor closes the pipe without writing when the
                // offer is no longer valid; that must not pass for empty data.
                None if data.is_empty() => Err(clipboard(
                    "read local clipboard data",
                    format!("the clipboard owner supplied no {mime_type} data; the selection may have changed"),
                )),
                None => Ok(ReadData { mime_type, data }),
            };
            if let Err(err) = &result {
                tracing::warn!(error = %err, "clipboard read failed");
            }
            let _ = read.reply.send(result);
        }
    }

    fn pump_writes(&mut self, fds: &[libc::pollfd]) {
        let mut done: Vec<(usize, Option<io::Error>)> = Vec::new();
        for (index, write) in self.writes.iter_mut().enumerate() {
            if fds[index].revents == 0 {
                continue;
            }
            match write.pipe.pump() {
                Ok(false) => {}
                Ok(true) => done.push((index, None)),
                Err(err) => done.push((index, Some(err))),
            }
        }
        for (index, failure) in done.into_iter().rev() {
            let write = self.writes.remove(index);
            match failure {
                None => tracing::debug!(
                    bytes = write.pipe.bytes_written(),
                    "served clipboard data to a local paste"
                ),
                // A paste target that closed early is gone, not an error to act on.
                Some(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                    tracing::debug!("the reader of the clipboard data closed its end early")
                }
                Some(err) => {
                    tracing::warn!(error = %err, "cannot serve clipboard data to a local paste")
                }
            }
        }
    }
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
        use zwlr_data_control_device_v1::Event as DeviceEvent;
        match event {
            DeviceEvent::DataOffer { id } => {
                if let Some(stale) = state.tracker.data_offer(id) {
                    stale.destroy();
                }
            }
            DeviceEvent::Selection { id } => {
                let cleared = id.is_none();
                if let Some(previous) = state.tracker.selection(id) {
                    previous.destroy();
                }
                if cleared {
                    state.loopback.withdraw();
                }
                if state.loopback.is_echo() {
                    tracing::debug!(
                        "ignoring the echo of the clipboard selection this server published"
                    );
                    return;
                }
                if cleared {
                    tracing::debug!("the local clipboard was cleared");
                    let _ = state.events.send(Event::Cleared);
                } else {
                    let formats = state.tracker.formats().to_vec();
                    tracing::debug!(formats = ?formats, "local clipboard selection changed");
                    let _ = state.events.send(Event::LocalCopy(formats));
                }
            }
            // The offer belongs to the primary selection; it must not touch the clipboard state.
            DeviceEvent::PrimarySelection { .. } => {
                if let Some(offer) = state.tracker.primary_selection() {
                    offer.destroy();
                }
            }
            DeviceEvent::Finished => state.finished = true,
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
        offer: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.tracker.offer(offer, mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        from: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                // The event owns the descriptor; closing it unwritten tells the reader there is no data.
                let file = std::fs::File::from(fd);
                let data = state
                    .published
                    .as_ref()
                    .filter(|(owner, _)| owner == from)
                    .and_then(|(_, content)| served(content, &mime_type));
                let Some(data) = data else {
                    tracing::debug!(%mime_type, "asked for a MIME type the published selection does not offer");
                    return;
                };
                match PipeWrite::new(file, data, Instant::now() + TRANSFER_TIMEOUT) {
                    Ok(pipe) => state.writes.push(PendingWrite { pipe }),
                    Err(err) => tracing::warn!(
                        error = %err,
                        "cannot make a clipboard transfer pipe non-blocking; the paste gets no data"
                    ),
                }
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                if let Some((owner, _)) = state.published.take_if(|(owner, _)| owner == from) {
                    owner.destroy();
                    let _ = state.events.send(Event::Replaced);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn every_offered_mime_is_served() {
        for content in [
            Content::RichText {
                text: Some("hi".into()),
                html: Some("<b>hi</b>".into()),
            },
            Content::Image { png: vec![1, 2] },
            Content::Files {
                roots: vec![PathBuf::from("/tmp/x")],
            },
        ] {
            let mimes = offered_mimes(&content);
            assert!(mimes.contains(&mime::SERVICES_MARKER.to_string()));
            for mime_type in &mimes {
                assert!(
                    served(&content, mime_type).is_some(),
                    "{mime_type} is offered but never served"
                );
            }
        }
    }

    #[test]
    fn the_services_marker_is_served_as_its_own_signal() {
        let content = Content::Image { png: Vec::new() };
        assert_eq!(served(&content, mime::SERVICES_MARKER), Some(b"1".to_vec()));
        // The marker never leaks into the content's own MIME list.
        assert!(!content.mimes().contains(&mime::SERVICES_MARKER.to_string()));
        assert_eq!(served(&content, mime::TEXT_UTF8), None);
    }
}
