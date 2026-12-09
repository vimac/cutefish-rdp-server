//! Wayland session layer: connect to the Cutefish compositor, enumerate
//! globals and drive the event queue.

pub mod capture;
pub mod clipboard;
pub mod input;
pub mod protocol;

use std::env;
use std::io;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use wayland_client::backend::{ReadEventsGuard, WaylandError};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
    ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};

use crate::error::{Error, Result};
use protocol::cutefish_computer_control_manager_v1::CutefishComputerControlManagerV1 as ControlManager;
use protocol::cutefish_computer_control_v1::{
    self as control_v1, CutefishComputerControlV1 as Control, Rejection,
};

const PROTOCOL_TIMEOUT: Duration = Duration::from_secs(10);

/// A monitor's position in the global desktop layout.
/// `name`/`description` come from the wl_output v4 events; the Cutefish
/// compositor sends both.
#[derive(Debug, Clone, Default)]
pub struct Output {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: i32,
    pub name: String,
    pub description: String,
}

/// Monitor snapshot for users and the tray menu.
#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub name: String,
    pub description: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: i32,
}

#[derive(Debug, Default)]
pub struct CaptureState {
    pub width: u32,
    pub height: u32,
    pub formats: Vec<wl_shm::Format>,
    pub constraints_done: bool,
    pub stopped: bool,
    pub transform: Option<wl_output::Transform>,
    pub ready: bool,
    pub failure: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Grant {
    None,
    Pending,
    Granted,
    Revoked(String),
}

pub struct State {
    pub outputs: Vec<(wl_output::WlOutput, Option<Output>)>,
    pub capture: CaptureState,
    pub control: Option<Control>,
    pub grant: Grant,
    pub rejections: Vec<Rejection>,
}

pub struct Desktop {
    pub connection: Connection,
    pub queue: EventQueue<State>,
    pub qh: QueueHandle<State>,
    pub state: State,
    pub shm: wl_shm::WlShm,
    pub control_manager: ControlManager,
    pub sources: ExtOutputImageCaptureSourceManagerV1,
    pub copy: ExtImageCopyCaptureManagerV1,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub display: String,
    pub runtime_dir: PathBuf,
}

impl Session {
    pub fn from_environment() -> Result<Self> {
        let display = env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or(Error::MissingEnvironment {
                name: "WAYLAND_DISPLAY",
                hint: "cutefish-0",
            })?;
        // The session normally sets XDG_RUNTIME_DIR itself; a launcher that
        // does not (a systemd user unit, say) still points at the same place
        // for its own uid, which is what the variable's definition says.
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| {
                PathBuf::from("/run/user").join(unsafe { libc::getuid() }.to_string())
            });
        let socket = if PathBuf::from(&display).is_absolute() {
            PathBuf::from(&display)
        } else {
            runtime_dir.join(&display)
        };
        if !socket.exists() {
            return Err(Error::DisplayUnavailable {
                display: display.clone(),
                runtime: socket,
            });
        }
        Ok(Self {
            display,
            runtime_dir,
        })
    }
}

fn protocol(component: &'static str, err: impl std::fmt::Display) -> Error {
    Error::Protocol {
        component,
        detail: err.to_string(),
    }
}

fn read_events(guard: ReadEventsGuard) -> Result<()> {
    match guard.read() {
        Ok(_) => Ok(()),
        Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(err) => Err(protocol("event queue", err)),
    }
}

/// Selections match a monitor by name or by 1-based index; `0` and negative
/// indices never match.
fn matches_selection(preferred: &str, index: usize, name: &str) -> bool {
    if preferred == name {
        return true;
    }
    preferred
        .parse::<usize>()
        .map(|one_based| one_based == index + 1)
        .unwrap_or(false)
}

impl Desktop {
    /// Bind every privileged global in one call. The compositor verifies the
    /// executable identity only while the process is still dumpable, so no
    /// privileged work may happen before this point.
    pub fn connect(session: &Session) -> Result<Self> {
        let connection = Connection::connect_to_env().map_err(|err| {
            tracing::debug!(error = %err, "wayland connect failed");
            Error::DisplayUnavailable {
                display: session.display.clone(),
                runtime: session.runtime_dir.join(&session.display),
            }
        })?;
        let (globals, queue) =
            registry_queue_init::<State>(&connection).map_err(|err| protocol("registry", err))?;
        let qh = queue.handle();
        let missing = |name: &'static str| Error::MissingGlobal {
            global: name,
            display: session.display.clone(),
        };

        let control_manager = globals
            .bind::<ControlManager, _, _>(&qh, 1..=1, ())
            .map_err(|_| missing("cutefish_computer_control_manager_v1"))?;
        let shm = globals
            .bind::<wl_shm::WlShm, _, _>(&qh, 1..=1, ())
            .map_err(|_| missing("wl_shm"))?;
        let sources = globals
            .bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(&qh, 1..=1, ())
            .map_err(|_| missing("ext_output_image_capture_source_manager_v1"))?;
        let copy = globals
            .bind::<ExtImageCopyCaptureManagerV1, _, _>(&qh, 1..=1, ())
            .map_err(|_| missing("ext_image_copy_capture_manager_v1"))?;

        let mut state = State {
            outputs: Vec::new(),
            capture: CaptureState::default(),
            control: None,
            grant: Grant::None,
            rejections: Vec::new(),
        };
        let registry = globals.registry().clone();
        globals.contents().with_list(|list| {
            for global in list.iter().filter(|entry| entry.interface == "wl_output") {
                let proxy = registry.bind::<wl_output::WlOutput, _, _>(
                    global.name,
                    global.version.min(4),
                    &qh,
                    (),
                );
                state.outputs.push((proxy, None));
            }
        });

        let mut desktop = Self {
            connection,
            queue,
            qh,
            state,
            shm,
            control_manager,
            sources,
            copy,
        };
        desktop
            .queue
            .roundtrip(&mut desktop.state)
            .map_err(|err| protocol("initial roundtrip", err))?;
        Ok(desktop)
    }

    /// Enumerate all monitors with valid geometry, in registry binding order.
    pub fn enumerate_outputs(&self) -> Vec<MonitorInfo> {
        self.state
            .outputs
            .iter()
            .filter_map(|(_, rect)| {
                let output = rect.as_ref()?;
                (output.width > 0 && output.height > 0).then(|| MonitorInfo {
                    name: output.name.clone(),
                    description: output.description.clone(),
                    x: output.x,
                    y: output.y,
                    width: output.width,
                    height: output.height,
                    scale: output.scale,
                })
            })
            .collect()
    }

    /// Select the monitor to capture. `None` takes the first one; `Some`
    /// matches by name or 1-based index. On failure list the available names
    /// instead of silently falling back to the first monitor.
    pub fn select_output(&self, preferred: Option<&str>) -> Result<(wl_output::WlOutput, Output)> {
        let entries: Vec<(&wl_output::WlOutput, &Output)> = self
            .state
            .outputs
            .iter()
            .filter_map(|(proxy, rect)| {
                rect.as_ref()
                    .filter(|output| output.width > 0 && output.height > 0)
                    .map(|output| (proxy, output))
            })
            .collect();
        if entries.is_empty() {
            return Err(Error::Protocol {
                component: "wl_output",
                detail: "the compositor published no output with geometry".into(),
            });
        }
        let Some(preferred) = preferred else {
            let (proxy, output) = entries[0];
            return Ok((proxy.clone(), output.clone()));
        };
        for (index, (proxy, output)) in entries.iter().enumerate() {
            if matches_selection(preferred, index, &output.name) {
                return Ok(((*proxy).clone(), (*output).clone()));
            }
        }
        let available = entries
            .iter()
            .enumerate()
            .map(|(index, (_, output))| {
                if output.name.is_empty() {
                    format!("#{}", index + 1)
                } else {
                    output.name.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        Err(Error::Protocol {
            component: "wl_output",
            detail: format!(
                "no output matches CUTEFISH_RDP_OUTPUT={preferred}; available: {available}"
            ),
        })
    }

    /// Returns true when the condition is satisfied, false on timeout; the
    /// caller is responsible for producing the specific error.
    pub fn dispatch_until(
        &mut self,
        deadline: Instant,
        done: impl Fn(&State) -> bool,
    ) -> Result<bool> {
        loop {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|err| protocol("dispatch", err))?;
            if done(&self.state) {
                return Ok(true);
            }
            self.queue.flush().map_err(|err| protocol("flush", err))?;
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };
            let mut poll = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
            // SAFETY: the pollfd is valid for the duration of the call; the fd
            // belongs to the compositor connection.
            if unsafe { libc::poll(&mut poll, 1, timeout) } > 0 {
                read_events(guard)?;
            }
        }
    }

    pub fn pump(&mut self) -> Result<()> {
        if let Some(guard) = self.queue.prepare_read() {
            read_events(guard)?;
        }
        self.dispatch_until(Instant::now(), |_| false).map(|_| ())
    }

    pub fn wait_for_constraints(&mut self) -> Result<()> {
        let deadline = Instant::now() + PROTOCOL_TIMEOUT;
        if !self.dispatch_until(deadline, |state| {
            state.capture.constraints_done || state.capture.stopped
        })? {
            return Err(Error::Capture {
                reason: "timed out waiting for buffer constraints from the compositor".into(),
            });
        }
        if self.state.capture.stopped {
            return Err(Error::Capture {
                reason: "the capture session stopped before sending buffer constraints".into(),
            });
        }
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, rect)) = state.outputs.iter_mut().find(|(output, _)| output == proxy) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                let entry = rect.get_or_insert_with(Output::default);
                entry.x = x;
                entry.y = y;
            }
            wl_output::Event::Mode {
                width,
                height,
                flags: WEnum::Value(flags),
                ..
            } => {
                let entry = rect.get_or_insert_with(Output::default);
                // Only the "current" mode counts as the desktop size; if the
                // compositor does not flag any mode as current, keep the last
                // one to preserve the previous behavior.
                if flags.contains(wl_output::Mode::Current) || entry.width == 0 {
                    entry.width = width;
                    entry.height = height;
                }
            }
            wl_output::Event::Scale { factor } => {
                let entry = rect.get_or_insert_with(Output::default);
                entry.scale = factor;
            }
            wl_output::Event::Name { name } => {
                let entry = rect.get_or_insert_with(Output::default);
                entry.name = name;
            }
            wl_output::Event::Description { description } => {
                let entry = rect.get_or_insert_with(Output::default);
                entry.description = description;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // ext-image-copy-capture frames never go through the surface
        // attach/release flow; the ready event already means the compositor
        // finished its synchronous write into the SHM, so there is nothing to
        // wait for on wl_buffer.release.
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtOutputImageCaptureSourceManagerV1,
        _: <ExtOutputImageCaptureSourceManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCaptureSourceV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtImageCaptureSourceV1,
        _: <ExtImageCaptureSourceV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtImageCopyCaptureManagerV1,
        _: <ExtImageCopyCaptureManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        match event {
            Event::BufferSize { width, height } => {
                state.capture.width = width;
                state.capture.height = height;
            }
            Event::ShmFormat {
                format: WEnum::Value(format),
            } => state.capture.formats.push(format),
            Event::Done => state.capture.constraints_done = true,
            Event::Stopped => state.capture.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        match event {
            Event::Transform {
                transform: WEnum::Value(value),
            } => {
                state.capture.transform = Some(value);
            }
            Event::Ready => state.capture.ready = true,
            Event::Failed { reason } => {
                let detail = match reason.into_result() {
                    Ok(FailureReason::BufferConstraints) => {
                        "the submitted buffer does not match the session constraints".to_string()
                    }
                    Ok(FailureReason::Stopped) => "the capture session stopped".to_string(),
                    Ok(other) => format!("the compositor reported failure {other:?}"),
                    Err(value) => {
                        format!("the compositor reported an unknown failure code {value}")
                    }
                };
                state.capture.failure = Some(detail);
            }
            _ => {}
        }
    }
}

impl Dispatch<ControlManager, ()> for State {
    fn event(
        _: &mut Self,
        _: &ControlManager,
        _: <ControlManager as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<Control, ()> for State {
    fn event(
        state: &mut Self,
        control: &Control,
        event: control_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.control.as_ref() != Some(control) {
            return;
        }
        match event {
            control_v1::Event::Granted => state.grant = Grant::Granted,
            control_v1::Event::Revoked { reason } => {
                state.grant = Grant::Revoked(format!("{:?}", reason.into_result()));
            }
            control_v1::Event::Rejected {
                reason: WEnum::Value(value),
            } => {
                state.rejections.push(value);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_matches_name_or_one_based_index() {
        assert!(matches_selection("HDMI-A-1", 0, "HDMI-A-1"));
        assert!(matches_selection("1", 0, "eDP-1"));
        assert!(matches_selection("2", 1, "HDMI-A-1"));
        assert!(!matches_selection("0", 0, "eDP-1"), "indices are 1-based");
        assert!(
            !matches_selection("3", 1, "HDMI-A-1"),
            "out-of-range index must not match"
        );
        assert!(!matches_selection("eDP-1", 0, "HDMI-A-1"));
        assert!(!matches_selection("not-a-number", 0, "eDP-1"));
    }
}
