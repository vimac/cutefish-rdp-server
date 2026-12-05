//! cutefish-rdp-server: share the current physical Cutefish desktop over RDP.

mod config;
mod confirm;
mod cursor;
mod error;
mod frame;
mod i18n;
mod logging;
mod notify;
mod rdp;
mod tray;
mod wayland;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ironrdp::pdu::rdp::server_error_info::RdpSpecificCode;
use ironrdp::server::ErrorInfo;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::frame::FrameSlot;
use crate::wayland::capture::CaptureSession;
use crate::wayland::input::InputEvent;
use crate::wayland::{Desktop, Session};

/// Worker → main loop: a monitor switch result, or a fatal capture failure.
enum WorkerReport {
    Size(SizeReport),
    /// The capture worker gave up (the compositor rejected or timed out a
    /// frame). The main loop must stop serving clients until capture is back.
    Failed(String),
    /// Capture was rebuilt after a failure; serving may resume.
    Recovered,
}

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
    mut output: wayland_client::protocol::wl_output::WlOutput,
    mut input_rx: UnboundedReceiver<InputEvent>,
    mut control_rx: UnboundedReceiver<WorkerCommand>,
    report_tx: UnboundedSender<WorkerReport>,
    frames: Arc<FrameSlot>,
    max_fps: u8,
) {
    let interval = Duration::from_millis(1000 / u64::from(max_fps));
    let mut capture = match CaptureSession::new(&mut desktop, &output) {
        Ok(capture) => capture,
        Err(err) => {
            tracing::error!(error = %err, "cannot start capture session");
            let _ = report_tx.send(WorkerReport::Failed(err.to_string()));
            return;
        }
    };
    // Backoff for rebuilding a failed capture session. A transient compositor
    // timeout must not permanently kill capture: GRD tears down the RDP
    // session on a graphics failure, but a local session can simply rebuild
    // the capture source and let the client reconnect.
    let mut retry_backoff = Duration::from_millis(200);
    loop {
        while let Ok(command) = control_rx.try_recv() {
            match command {
                WorkerCommand::RecreateCapture(name) => match recreate_capture(&mut desktop, &name)
                {
                    Ok((session, (width, height))) => {
                        capture = session;
                        tracing::info!(
                            name = %name,
                            width,
                            height,
                            "capture switched to the selected output"
                        );
                        if report_tx
                            .send(WorkerReport::Size(Ok((width as u16, height as u16))))
                            .is_err()
                        {
                            tracing::error!("main loop is gone; stopping Wayland worker");
                            return;
                        }
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "cannot switch the captured output");
                        let _ = report_tx.send(WorkerReport::Size(Err(err.to_string())));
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
                frames.publish(frame);
                retry_backoff = Duration::from_millis(200);
            }
            Err(err) => {
                // Report the failure so the main loop stops serving clients
                // (and tells the active client, like GRD's
                // GRAPHICS_SUBSYSTEM_FAILED), then rebuild the capture source
                // instead of leaving the server serving stale frames forever.
                tracing::warn!(error = %err, "screen capture failed; rebuilding");
                let _ = report_tx.send(WorkerReport::Failed(err.to_string()));
                loop {
                    thread::sleep(retry_backoff);
                    // Keep honoring tray commands while capture is down.
                    while let Ok(WorkerCommand::RecreateCapture(name)) = control_rx.try_recv() {
                        match desktop.select_output(Some(&name)) {
                            Ok((proxy, _)) => output = proxy,
                            Err(err) => {
                                let _ = report_tx.send(WorkerReport::Size(Err(err.to_string())));
                            }
                        }
                    }
                    match CaptureSession::new(&mut desktop, &output) {
                        Ok(session) => {
                            tracing::info!("capture session rebuilt after a failure");
                            capture = session;
                            retry_backoff = Duration::from_millis(200);
                            let _ = report_tx.send(WorkerReport::Recovered);
                            break;
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "cannot rebuild capture; retrying");
                            retry_backoff = (retry_backoff * 2).min(Duration::from_secs(5));
                        }
                    }
                }
                continue;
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
    report_rx: &mut UnboundedReceiver<WorkerReport>,
    name: &str,
) -> Result<(u16, u16)> {
    control_tx
        .send(WorkerCommand::RecreateCapture(name.to_string()))
        .map_err(|_| Error::System {
            operation: "send capture switch to the Wayland worker",
            detail: "the worker is gone".to_string(),
        })?;
    match tokio::time::timeout(Duration::from_secs(20), report_rx.recv()).await {
        Ok(Some(WorkerReport::Size(Ok(size)))) => Ok(size),
        Ok(Some(WorkerReport::Size(Err(reason)))) => Err(Error::Capture { reason }),
        Ok(Some(WorkerReport::Failed(reason))) => Err(Error::Capture { reason }),
        Ok(Some(WorkerReport::Recovered)) => Err(Error::Capture {
            reason: "capture recovered while switching the monitor; retry".into(),
        }),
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
    logging::init()?;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let probe = args.iter().any(|arg| arg == "--probe");
    let probe_input = args.iter().any(|arg| arg == "--probe-input");
    if let Some(_other) = args
        .iter()
        .find(|arg| *arg != "--probe" && *arg != "--probe-input")
    {
        return Err(Error::InvalidConfig {
            reason: "unknown argument; supported: --probe and --probe-input",
        });
    }

    let config = if probe || probe_input {
        Config::for_probe()
    } else {
        Config::from_environment()?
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

    tracing::info!("requesting computer control before accepting RDP connections");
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

    let (input_tx, input_rx) = unbounded_channel::<InputEvent>();
    let (control_tx, control_rx) = unbounded_channel::<WorkerCommand>();
    let (report_tx, mut report_rx) = unbounded_channel::<WorkerReport>();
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
                report_tx,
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
    // Connection confirmation: the accept handler waits on this gate in Ask
    // mode; the notification and the tray resolve requests and can switch
    // the mode at runtime.
    let (gate, mut confirm_rx) = confirm::ConfirmGate::new(config.confirm);
    // System notification for approval prompts; the tray is the fallback
    // when no notification daemon is reachable.
    let notifier = match notify::NotifyBridge::spawn(Arc::clone(&gate)).await {
        Ok(bridge) => Some(bridge),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "no system notification support; approve connections from the tray menu"
            );
            None
        }
    };
    let notify_text = i18n::Text::from_system();
    let tray = tray::spawn_tray(cmd_tx, tray_monitors, active_monitor, config.confirm).await?;
    let mut running = true;
    let mut exiting = false;
    let mut pending_output: Option<String> = None;
    // Set while capture is rebuilding; the listener stays stopped until
    // `WorkerReport::Recovered` arrives.
    let mut capture_down = false;
    loop {
        if !running {
            if exiting {
                break;
            }
            // While capture is down the listener must stay stopped: serving
            // clients with no frames is exactly what made Windows App hang at
            // "Configuring remote PC". Wait for the worker to recover, but
            // keep the tray responsive (especially Exit).
            if capture_down {
                tokio::select! {
                    Some(report) = report_rx.recv() => match report {
                        WorkerReport::Recovered => {
                            tracing::info!("capture recovered; restarting the RDP listener");
                            capture_down = false;
                            running = true;
                        }
                        WorkerReport::Failed(reason) => {
                            tracing::warn!(reason = %reason, "capture still failing");
                        }
                        WorkerReport::Size(_) => {}
                    },
                    Some(command) = cmd_rx.recv() => match command {
                        tray::TrayCommand::Exit => break,
                        tray::TrayCommand::StopService => capture_down = false,
                        tray::TrayCommand::StartService => {
                            tracing::warn!("cannot start the service while capture is down");
                        }
                        _ => {}
                    },
                }
                continue;
            }
            if let Some(name) = pending_output.take() {
                match wait_capture_rebuild(&control_tx, &mut report_rx, &name).await {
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
                Some(tray::TrayCommand::ConfirmConnection { id, allow }) => {
                    gate.resolve(id, allow);
                }
                Some(tray::TrayCommand::SetConfirmMode(mode)) => {
                    gate.set_mode(mode);
                    tray.update(|tray: &mut tray::RdpTray| tray.confirm_mode = mode)
                        .await;
                    tracing::info!(mode = mode.as_str(), "connection approval mode changed");
                }
                None => break,
            }
            continue;
        }
        let (mut server, mut source) = rdp::build(
            &config,
            size,
            pointer.clone(),
            input_tx.clone(),
            Arc::clone(&frames),
            Arc::clone(&gate),
        )
        .await?;
        let handle = server.handle().clone();
        let error_handle = server.error_info_disconnect_handle();
        tray.update(|tray: &mut tray::RdpTray| tray.running = true)
            .await;
        tracing::info!(listen = %config.listen, "RDP server listening");
        let run_result = loop {
            tokio::select! {
                result = server.serve(&mut source) => break result,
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
                        pending_output = Some(name);
                        if let Err(err) = handle.quit("switching the captured monitor from tray") {
                            tracing::warn!(error = %err, "cannot stop the RDP listener for the monitor switch");
                        }
                    }
                    tray::TrayCommand::ConfirmConnection { id, allow } => {
                        gate.resolve(id, allow);
                    }
                    tray::TrayCommand::SetConfirmMode(mode) => {
                        gate.set_mode(mode);
                        tray
                            .update(|tray: &mut tray::RdpTray| tray.confirm_mode = mode)
                            .await;
                        tracing::info!(mode = mode.as_str(), "connection approval mode changed");
                    }
                    tray::TrayCommand::StartService => {}
                },
                Some(event) = confirm_rx.recv() => match event {
                    confirm::ConfirmEvent::Requested(pending) => {
                        tracing::info!(
                            label = %pending.label,
                            "connection waiting for local approval"
                        );
                        tray.update(|tray: &mut tray::RdpTray| {
                            if !tray.pending.iter().any(|p| p.id == pending.id) {
                                tray.pending.push(pending.clone());
                            }
                        })
                        .await;
                        if let Some(notifier) = &notifier {
                            if let Err(err) = notifier
                                .show(pending.id, &pending.label, &notify_text)
                                .await
                            {
                                tracing::warn!(
                                    error = %err,
                                    "cannot show the approval notification; use the tray menu"
                                );
                            }
                        }
                    }
                    confirm::ConfirmEvent::Finished(id) => {
                        tray.update(|tray: &mut tray::RdpTray| {
                            tray.pending.retain(|pending| pending.id != id)
                        })
                        .await;
                        if let Some(notifier) = &notifier {
                            notifier.close_for(id).await;
                        }
                    }
                },
                Some(report) = report_rx.recv() => match report {
                    // A capture failure must not leave clients staring at a
                    // session with no frames. Tell the active client why
                    // (GRD sends GRAPHICS_SUBSYSTEM_FAILED here) and stop the
                    // listener until capture is rebuilt.
                    WorkerReport::Failed(reason) => {
                        tracing::warn!(reason = %reason, "capture failed; stopping the RDP listener");
                        capture_down = true;
                        if let Err(err) = error_handle.disconnect(ErrorInfo::RdpSpecificCode(
                            RdpSpecificCode::GraphicsSubsystemFailed,
                        )) {
                            tracing::debug!(error = %err, "no active client to notify");
                        }
                        if let Err(err) = handle.quit("capture failed") {
                            tracing::warn!(error = %err, "cannot stop the RDP listener");
                        }
                    }
                    // The worker rebuilt capture while we were stopping; the
                    // next loop iteration will re-bind with fresh frames.
                    WorkerReport::Recovered => {
                        capture_down = false;
                    }
                    WorkerReport::Size(_) => {
                        tracing::warn!("unexpected capture size report while serving");
                    }
                },
            }
        };
        tray.update(|tray: &mut tray::RdpTray| tray.running = false)
            .await;
        // The service is gone; any pending approval was dropped with its
        // connection, so clear the tray and drain the gate events.
        tray.update(|tray: &mut tray::RdpTray| tray.pending.clear())
            .await;
        while confirm_rx.try_recv().is_ok() {}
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
