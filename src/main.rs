//! cutefish-rdp-server: share the current physical Cutefish desktop over RDP.

mod cli;
mod clipboard;
mod config;
mod credentials;
mod cursor;
mod error;
mod frame;
mod i18n;
mod logging;
mod rdp;
mod tray;
mod wayland;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::frame::FrameSlot;
use crate::wayland::capture::CaptureSession;
use crate::wayland::input::InputEvent;
use crate::wayland::{Desktop, Session};

/// Command received by the Wayland worker; capture switches are initiated
/// from the tray.
enum WorkerCommand {
    RecreateCapture(String),
}

/// Worker → main loop: the new desktop size after a monitor switch, or the
/// reason the switch failed.
type SizeReport = std::result::Result<(u16, u16), String>;

fn wayland_worker(
    mut desktop: Desktop,
    output: wayland_client::protocol::wl_output::WlOutput,
    mut input_rx: UnboundedReceiver<InputEvent>,
    mut control_rx: UnboundedReceiver<WorkerCommand>,
    size_tx: UnboundedSender<SizeReport>,
    frames: Arc<FrameSlot>,
    max_fps: u8,
) {
    let interval = Duration::from_millis(1000 / u64::from(max_fps));
    let mut rebuild_failures = 0u32;
    let mut capture = match CaptureSession::new(&mut desktop, &output) {
        Ok(capture) => capture,
        Err(err) => {
            tracing::error!(error = %err, "cannot start capture session");
            return;
        }
    };
    {
        let (width, height) = capture.size();
        frames.report_size(width as u16, height as u16);
    }
    loop {
        while let Ok(command) = control_rx.try_recv() {
            match command {
                WorkerCommand::RecreateCapture(name) => match recreate_capture(&mut desktop, &name)
                {
                    Ok((session, (width, height))) => {
                        frames.report_size(width as u16, height as u16);
                        capture = session;
                        tracing::info!(
                            name = %name,
                            width,
                            height,
                            "capture switched to the selected output"
                        );
                        if size_tx.send(Ok((width as u16, height as u16))).is_err() {
                            tracing::error!("main loop is gone; stopping Wayland worker");
                            return;
                        }
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "cannot switch the captured output");
                        let _ = size_tx.send(Err(err.to_string()));
                    }
                },
            }
        }
        while let Ok(event) = input_rx.try_recv() {
            if let Err(err) = desktop.send_input(event) {
                tracing::error!(error = %err, "input injection failed; continuing to capture");
            }
        }
        let started = std::time::Instant::now();
        match capture.next_frame(&mut desktop) {
            Ok(frame) => {
                rebuild_failures = 0;
                frames.publish(frame);
            }
            Err(err) => {
                // A display-mode change makes the compositor reject the
                // buffer we allocated at the old size ("compositor rejected
                // the frame"). Recreate the capture session so it allocates
                // a buffer at the new size; the new frames then carry a new
                // size, which the display handler turns into a Resize for
                // connected clients. Never exit the worker over a transient
                // rejection: that left the RDP session black with no frames.
                rebuild_failures += 1;
                tracing::warn!(
                    error = %err,
                    attempt = rebuild_failures,
                    "capture failed; rebuilding the capture session"
                );
                if rebuild_failures > 5 {
                    tracing::error!(
                        "capture kept failing after 5 rebuilds; stopping Wayland worker"
                    );
                    return;
                }
                match CaptureSession::new(&mut desktop, &output) {
                    Ok(session) => {
                        let (width, height) = session.size();
                        frames.report_size(width as u16, height as u16);
                        capture = session;
                        tracing::info!(
                            width,
                            height,
                            "capture session rebuilt after a capture failure"
                        );
                    }
                    Err(rebuild_err) => {
                        tracing::error!(
                            error = %rebuild_err,
                            "cannot rebuild the capture session"
                        );
                        return;
                    }
                }
            }
        }
        // Sleep only for the remainder of the target frame interval instead of
        // a full unconditionally: otherwise the real rate = capture time +
        // interval, and a 60 fps target would degrade to ~20 fps.
        let elapsed = started.elapsed();
        if elapsed < interval {
            thread::sleep(interval - elapsed);
        }
    }
}

/// Rebuild the capture session on the given monitor; returns the new session
/// and its buffer size.
fn recreate_capture(desktop: &mut Desktop, name: &str) -> Result<(CaptureSession, (u32, u32))> {
    let (proxy, _) = desktop.select_output(Some(name))?;
    let session = CaptureSession::new(desktop, &proxy)?;
    let size = session.size();
    Ok((session, size))
}

/// Ask the worker to rebuild the capture and wait for the new size; a timeout
/// is treated as a failure and the service stays stopped.
async fn wait_capture_rebuild(
    control_tx: &UnboundedSender<WorkerCommand>,
    size_rx: &mut UnboundedReceiver<SizeReport>,
    name: &str,
) -> Result<(u16, u16)> {
    control_tx
        .send(WorkerCommand::RecreateCapture(name.to_string()))
        .map_err(|_| Error::System {
            operation: "send capture switch to the Wayland worker",
            detail: "the worker is gone".to_string(),
        })?;
    match tokio::time::timeout(Duration::from_secs(20), size_rx.recv()).await {
        Ok(Some(Ok(size))) => Ok(size),
        Ok(Some(Err(reason))) => Err(Error::Capture { reason }),
        Ok(None) => Err(Error::System {
            operation: "wait for the capture rebuild",
            detail: "the Wayland worker is gone".to_string(),
        }),
        Err(_) => Err(Error::Capture {
            reason: "timed out rebuilding the capture after the monitor switch".into(),
        }),
    }
}

async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Credentials and benchmark work without a desktop or a configuration.
    if args.first().map(String::as_str) == Some("credentials") {
        let rest = args[1..].to_vec();
        let code = credentials::run_cli(rest.into_iter());
        std::process::exit(code);
    }
    let command = cli::parse(args)?;
    match &command {
        cli::Command::Benchmark { frames } => {
            cli::run_benchmark(*frames);
            return Ok(());
        }
        cli::Command::Help => {
            println!("{}", cli::usage());
            return Ok(());
        }
        cli::Command::Credentials => unreachable!("handled above"),
        cli::Command::Serve(_) | cli::Command::Probe { .. } => {}
    }

    logging::init()?;

    let (config, probe, probe_input) = match command {
        cli::Command::Serve(config) => (config, false, false),
        cli::Command::Probe { input } => (Config::for_probe(), true, input),
        _ => unreachable!("handled above"),
    };
    config.validate()?;

    let session = Session::from_environment()?;
    let mut desktop = Desktop::connect(&session)?;
    tracing::info!(
        display = %session.display,
        runtime = %session.runtime_dir.display(),
        listen = %config.listen,
        "connected to the Cutefish compositor"
    );

    // Monitor enumeration: log every output with name and geometry; a failed
    // selection reports all available names.
    for monitor in desktop.enumerate_outputs() {
        tracing::info!(
            name = %monitor.name,
            description = %monitor.description,
            x = monitor.x,
            y = monitor.y,
            width = monitor.width,
            height = monitor.height,
            scale = monitor.scale,
            "display output enumerated"
        );
    }
    let (selected_proxy, selected_output) = desktop.select_output(config.output.as_deref())?;
    tracing::info!(name = %selected_output.name, "capture target selected");

    if probe || probe_input {
        tracing::info!(
            x = selected_output.x,
            y = selected_output.y,
            width = selected_output.width,
            height = selected_output.height,
            "output geometry"
        );
        let frame = desktop.capture_first(&selected_proxy)?;
        tracing::info!(
            width = frame.width,
            height = frame.height,
            stride = frame.stride,
            "captured first frame"
        );
        if probe_input {
            let x = selected_output.x as f64 + selected_output.width as f64 / 2.0;
            let y = selected_output.y as f64 + selected_output.height as f64 / 2.0;
            desktop.motion(x, y)?;
            tracing::info!(x, y, "computer control granted and pointer motion accepted");
        }
        tracing::info!("probe complete");
        return Ok(());
    }

    tracing::info!(
        "requesting computer control before accepting RDP connections; \
         if the compositor shows an authorization dialog, approve it once on the desktop"
    );
    desktop.ensure_control()?;
    tracing::info!("computer control is ready for remote input");
    let first = desktop.capture_first(&selected_proxy)?;
    let mut size = rdp::desktop_size(first.width, first.height);
    let max_fps = config.max_fps;

    // Monitor entries for the tray menu. When wl_output does not send a name,
    // fall back to a 1-based index; select_output matches numeric selections
    // as such indices. Must run before `desktop` is moved into the worker.
    let tray_monitors: Vec<tray::MonitorEntry> = desktop
        .enumerate_outputs()
        .into_iter()
        .enumerate()
        .map(|(index, monitor)| {
            let name = if monitor.name.is_empty() {
                (index + 1).to_string()
            } else {
                monitor.name.clone()
            };
            let label = if monitor.name.is_empty() {
                format!("#{} ({}x{})", index + 1, monitor.width, monitor.height)
            } else {
                format!("{} ({}x{})", monitor.name, monitor.width, monitor.height)
            };
            tray::MonitorEntry { name, label }
        })
        .collect();
    let active_monitor = if selected_output.name.is_empty() {
        tray_monitors
            .first()
            .map(|entry| entry.name.clone())
            .unwrap_or_default()
    } else {
        selected_output.name.clone()
    };

    // Clipboard runs on its own Wayland connection/thread: wl_display is not
    // Send and the capture worker must keep its tight frame loop. Fails
    // explicitly if the compositor does not allow us to manage the clipboard.
    let (_clipboard_worker, clipboard_client) =
        wayland::clipboard::ClipboardWorker::start(&session, config.clipboard_max_bytes)?;

    // Files the RDP client copies are downloaded under the runtime dir. Drop
    // what an earlier run left behind before anything new lands there.
    let downloads = Arc::new(rdp::DownloadStore::new(&session.runtime_dir)?);
    tokio::task::spawn_blocking({
        let downloads = Arc::clone(&downloads);
        move || downloads.sweep()
    })
    .await
    .map_err(|err| Error::System {
        operation: "remove clipboard downloads left by an earlier run",
        detail: err.to_string(),
    })?;

    let (input_tx, input_rx) = unbounded_channel::<InputEvent>();
    let (control_tx, control_rx) = unbounded_channel::<WorkerCommand>();
    let (size_tx, mut size_rx) = unbounded_channel::<SizeReport>();
    let frames = Arc::new(FrameSlot::new());
    let worker_frames = Arc::clone(&frames);
    thread::Builder::new()
        .name("wayland".to_string())
        .spawn(move || {
            wayland_worker(
                desktop,
                selected_proxy,
                input_rx,
                control_rx,
                size_tx,
                worker_frames,
                max_fps,
            )
        })
        .map_err(|err| Error::System {
            operation: "spawn Wayland worker thread",
            detail: err.to_string(),
        })?;

    let pointer = cursor::system_arrow()?;

    // The tray controls the RDP listener through a command channel. The server
    // itself is !Send, so select between commands and run() in the current
    // task and rebuild the server from the same loop after a stop.
    let (cmd_tx, mut cmd_rx) = unbounded_channel::<tray::TrayCommand>();
    let tray = tray::spawn_tray(cmd_tx, tray_monitors, active_monitor).await?;
    let mut running = true;
    let mut exiting = false;
    let mut pending_output: Option<String> = None;
    loop {
        if !running {
            if exiting {
                break;
            }
            if let Some(name) = pending_output.take() {
                match wait_capture_rebuild(&control_tx, &mut size_rx, &name).await {
                    Ok((width, height)) => {
                        size = rdp::desktop_size(width, height);
                        tray.update(|tray: &mut tray::RdpTray| tray.active_monitor = name)
                            .await;
                        running = true;
                    }
                    Err(err) => {
                        tracing::error!(
                            error = %err,
                            "cannot switch the captured monitor; service stays stopped"
                        );
                    }
                }
                continue;
            }
            match cmd_rx.recv().await {
                Some(tray::TrayCommand::StartService) => running = true,
                Some(tray::TrayCommand::SelectOutput(name)) => pending_output = Some(name),
                Some(tray::TrayCommand::Exit) => break,
                Some(tray::TrayCommand::StopService) => {}
                None => break,
            }
            continue;
        }
        let mut server = rdp::build(
            &config,
            size,
            pointer.clone(),
            input_tx.clone(),
            Arc::clone(&frames),
            clipboard_client.clone(),
            Arc::clone(&downloads),
        )?;
        let handle = server.handle().clone();
        tray.update(|tray: &mut tray::RdpTray| tray.running = true)
            .await;
        tracing::info!(listen = %config.listen, "RDP server listening");
        let run_result = loop {
            tokio::select! {
                result = server.run() => break result,
                Some(command) = cmd_rx.recv() => match command {
                    tray::TrayCommand::StopService => {
                        if let Err(err) = handle.quit("service stopped from tray") {
                            tracing::warn!(error = %err, "cannot stop the RDP listener");
                        }
                    }
                    tray::TrayCommand::Exit => {
                        exiting = true;
                        if let Err(err) = handle.quit("service exited from tray") {
                            tracing::warn!(error = %err, "cannot stop the RDP listener for exit");
                        }
                    }
                    tray::TrayCommand::SelectOutput(name) => {
                        // Rebuild the capture in place. Clients stay connected:
                        // when the new frames have a different size, the
                        // display handler announces a Resize (activation
                        // sequence) and the EGFX pump rebuilds its surface.
                        match wait_capture_rebuild(&control_tx, &mut size_rx, &name).await {
                            Ok((width, height)) => {
                                size = rdp::desktop_size(width, height);
                                tray.update(|tray: &mut tray::RdpTray| {
                                    tray.active_monitor = name
                                })
                                .await;
                            }
                            Err(err) => {
                                tracing::error!(error = %err, "cannot switch the captured monitor");
                            }
                        }
                    }
                    tray::TrayCommand::StartService => {}
                },
            }
        };
        tray.update(|tray: &mut tray::RdpTray| tray.running = false)
            .await;
        running = false;
        match run_result {
            Ok(()) => tracing::info!("RDP server stopped by user"),
            Err(err) => tracing::error!(error = %err, "RDP server exited unexpectedly"),
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("cutefish-rdp-server: {err}");
        std::process::exit(1);
    }
}
