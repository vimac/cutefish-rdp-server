//! RDP input translation: IronRDP events → domain [`InputEvent`]s.

use ironrdp::server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use tokio::sync::mpsc::UnboundedSender;

use crate::wayland::input::InputEvent;

const KEY_UP: u32 = 103;
const KEY_DOWN: u32 = 108;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// Set-1 main-block scancodes equal their evdev codes; extended keys need an
/// explicit mapping.
fn key_code(code: u8, extended: bool) -> Option<u32> {
    if !extended {
        return Some(u32::from(code));
    }
    match code {
        0x47 => Some(102), // Home
        0x48 => Some(KEY_UP),
        0x49 => Some(104), // PageUp
        0x4B => Some(KEY_LEFT),
        0x4D => Some(KEY_RIGHT),
        0x4F => Some(107), // End
        0x50 => Some(KEY_DOWN),
        0x51 => Some(109), // PageDown
        0x52 => Some(110), // Insert
        0x53 => Some(111), // Delete
        0x1D => Some(97),  // RightCtrl
        0x38 => Some(100), // RightAlt
        0x5B => Some(125), // LeftMeta
        0x5C => Some(126), // RightMeta
        other => {
            tracing::warn!(
                scancode = other,
                "unmapped extended RDP scancode; key ignored"
            );
            None
        }
    }
}

fn mouse_button(button: MouseButton) -> Option<u32> {
    match button {
        MouseButton::Left => Some(0x110),
        MouseButton::Right => Some(0x111),
        MouseButton::Middle => Some(0x112),
        MouseButton::X1 => Some(BTN_SIDE),
        MouseButton::X2 => Some(BTN_EXTRA),
        _ => {
            tracing::warn!(?button, "unmapped RDP mouse button; button ignored");
            None
        }
    }
}

pub struct InputHandler {
    pub tx: UnboundedSender<InputEvent>,
}

impl RdpServerInputHandler for InputHandler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        let translated = match event {
            KeyboardEvent::Pressed { code, extended } => {
                key_code(code, extended).map(|code| InputEvent::Key {
                    code,
                    pressed: true,
                })
            }
            KeyboardEvent::Released { code, extended } => {
                key_code(code, extended).map(|code| InputEvent::Key {
                    code,
                    pressed: false,
                })
            }
            KeyboardEvent::UnicodePressed(keysym) => Some(InputEvent::Keysym {
                keysym: u32::from(keysym),
                pressed: true,
            }),
            KeyboardEvent::UnicodeReleased(keysym) => Some(InputEvent::Keysym {
                keysym: u32::from(keysym),
                pressed: false,
            }),
            KeyboardEvent::Synchronize(_) => Some(InputEvent::Synchronize),
        };
        if let Some(event) = translated {
            if self.tx.send(event).is_err() {
                tracing::error!("wayland input worker is gone; cannot deliver keyboard event");
            }
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        let mut events = Vec::new();
        match event {
            MouseEvent::Move { x, y } => events.push(InputEvent::Motion {
                x: f64::from(x),
                y: f64::from(y),
            }),
            MouseEvent::Button {
                x,
                y,
                button,
                pressed,
            } => {
                events.push(InputEvent::Motion {
                    x: f64::from(x),
                    y: f64::from(y),
                });
                if let Some(code) = mouse_button(button) {
                    events.push(InputEvent::Button { code, pressed });
                }
            }
            MouseEvent::VerticalScroll { value } => events.push(InputEvent::Axis {
                horizontal: 0,
                vertical: i32::from(value) / 120,
            }),
            MouseEvent::HorizontalScroll { value } => events.push(InputEvent::Axis {
                horizontal: i32::from(value) / 120,
                vertical: 0,
            }),
            MouseEvent::Scroll { x, y } => events.push(InputEvent::Axis {
                horizontal: x / 120,
                vertical: y / 120,
            }),
            MouseEvent::RelMove { .. } | MouseEvent::ButtonRel { .. } => {
                tracing::debug!("relative mouse events need absolute mapping; ignored");
            }
            _ => tracing::debug!("unhandled mouse event variant"),
        }
        for event in events {
            if self.tx.send(event).is_err() {
                tracing::error!("wayland input worker is gone; cannot deliver mouse event");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_scancodes_are_mapped_explicitly() {
        assert_eq!(key_code(0x48, true), Some(KEY_UP));
        assert_eq!(key_code(0x4B, true), Some(KEY_LEFT));
        assert_eq!(key_code(0x1E, false), Some(30));
        assert_eq!(key_code(0xFF, true), None);
    }
}
