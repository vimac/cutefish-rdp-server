//! Input domain: RDP input → [`InputEvent`] → `cutefish_computer_control_v1`.
//!
//! The key/mouse mapping lives solely in the RDP layer; grant/revocation is
//! decided by the compositor. A `revoked` event must propagate upward and
//! disconnect the session — silent retries are not allowed.

use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::wayland::protocol::cutefish_computer_control_v1::{Rejection, State as KeyState};
use crate::wayland::{Desktop, Grant};

const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);
/// The compositor pauses injection for 2 seconds after real input; wait and
/// retry only when an explicit Paused rejection arrives.
const PAUSE_RETRY: Duration = Duration::from_millis(2200);
const MAX_PAUSE_ATTEMPTS: usize = 4;
const AGENT_NAME: &str = "Cutefish RDP Server";

/// Protocol-independent domain events. Coordinates are global logical
/// coordinates.
#[derive(Debug, Clone, Copy)]
pub enum InputEvent {
    Motion { x: f64, y: f64 },
    Button { code: u32, pressed: bool },
    Axis { horizontal: i32, vertical: i32 },
    Key { code: u32, pressed: bool },
    Keysym { keysym: u32, pressed: bool },
    Synchronize,
}

fn revoked(reason: String) -> Error {
    Error::Control {
        reason: format!("the compositor revoked computer control: {reason}"),
    }
}

fn key_state(pressed: bool) -> KeyState {
    if pressed {
        KeyState::Pressed
    } else {
        KeyState::Released
    }
}

impl Desktop {
    fn drop_control(&mut self) {
        if let Some(control) = self.state.control.take() {
            control.destroy();
            if let Err(err) = self.connection.flush() {
                tracing::debug!(error = %err, "flush after destroying control failed");
            }
        }
    }

    /// Acquire (or confirm still holding) seat control; the first call makes
    /// the compositor show its authorization dialog.
    pub fn ensure_control(&mut self) -> Result<()> {
        self.pump()?;
        match self.state.grant.clone() {
            Grant::Granted => return Ok(()),
            Grant::Revoked(reason) => {
                self.drop_control();
                tracing::warn!(%reason, "computer control was revoked before input");
                return Err(revoked(reason));
            }
            _ => {}
        }

        let control = self
            .control_manager
            .request_control(AGENT_NAME.to_string(), &self.qh, ());
        self.state.control = Some(control);
        self.state.grant = Grant::Pending;
        let deadline = Instant::now() + CONSENT_TIMEOUT;
        if !self.dispatch_until(deadline, |state| !matches!(state.grant, Grant::Pending))? {
            self.drop_control();
            self.state.grant = Grant::None;
            tracing::warn!(
                seconds = CONSENT_TIMEOUT.as_secs(),
                "permission prompt timed out"
            );
            return Err(Error::Control {
                reason: format!(
                    "no answer to the permission prompt within {}s",
                    CONSENT_TIMEOUT.as_secs()
                ),
            });
        }
        match self.state.grant.clone() {
            Grant::Granted => Ok(()),
            Grant::Revoked(reason) => {
                self.drop_control();
                tracing::warn!(%reason, "permission prompt was revoked");
                Err(revoked(reason))
            }
            Grant::Pending | Grant::None => Err(Error::Control {
                reason: "the compositor left the control request in an unknown state".into(),
            }),
        }
    }

    /// Send one domain input event and handle explicit compositor rejections.
    pub fn send_input(&mut self, event: InputEvent) -> Result<()> {
        self.ensure_control()?;
        let control = self.state.control.clone().ok_or(Error::Control {
            reason: "a granted control is missing from the session state".into(),
        })?;
        for attempt in 0..MAX_PAUSE_ATTEMPTS {
            self.state.rejections.clear();
            match event {
                InputEvent::Motion { x, y } => control.motion(x, y),
                InputEvent::Button { code, pressed } => control.button(code, key_state(pressed)),
                InputEvent::Axis {
                    horizontal,
                    vertical,
                } => control.axis(horizontal, vertical),
                InputEvent::Key { code, pressed } => control.key(code, key_state(pressed)),
                InputEvent::Keysym { keysym, pressed } => {
                    control.keysym(keysym, key_state(pressed))
                }
                InputEvent::Synchronize => {
                    tracing::debug!("synchronize event has no cutefish protocol equivalent");
                    return Ok(());
                }
            }
            self.queue
                .roundtrip(&mut self.state)
                .map_err(|err| Error::Protocol {
                    component: "input roundtrip",
                    detail: err.to_string(),
                })?;
            if let Grant::Revoked(reason) = self.state.grant.clone() {
                self.drop_control();
                tracing::warn!(%reason, "computer control was revoked during input");
                return Err(revoked(reason));
            }
            match self.state.rejections.first() {
                None => return Ok(()),
                Some(Rejection::Paused) if attempt + 1 < MAX_PAUSE_ATTEMPTS => {
                    tracing::warn!(attempt, "input paused by recent real input; retrying");
                    std::thread::sleep(PAUSE_RETRY);
                }
                Some(reason) => {
                    return Err(Error::Control {
                        reason: format!("the compositor rejected {event:?} (reason {reason:?})"),
                    });
                }
            }
        }
        Err(Error::Control {
            reason: format!("the compositor kept input paused after {MAX_PAUSE_ATTEMPTS} attempts"),
        })
    }

    /// Self-check entry used by `--probe-input`.
    pub fn motion(&mut self, x: f64, y: f64) -> Result<()> {
        self.send_input(InputEvent::Motion { x, y })
    }
}
