//! Tray icon: expose service controls through a StatusNotifierItem.
//!
//! The Cutefish compositor implements `org.kde.StatusNotifierWatcher`, so a
//! standard SNI interface is used to register the icon. The menu offers
//! start/stop, display switching, about and exit; the icon pixels are
//! generated in-process with no third-party artwork.

use ksni::menu::{CheckmarkItem, MenuItem, StandardItem, SubMenu};
use ksni::{Handle, Icon, Status, Tray, TrayMethods};

use crate::confirm::{ConfirmMode, PendingConnection};
use crate::error::{Error, Result};
use crate::i18n;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone)]
pub enum TrayCommand {
    StartService,
    StopService,
    Exit,
    /// Switch the capture target monitor; the main loop stops the RDP
    /// listener, rebuilds the capture and updates the desktop size.
    SelectOutput(String),
    /// Local decision on a pending connection, from the tray menu.
    ConfirmConnection {
        id: u64,
        allow: bool,
    },
    /// Switch how incoming connections are approved.
    SetConfirmMode(ConfirmMode),
}

/// One monitor entry in the tray menu: `name` identifies the command,
/// `label` is the display text.
#[derive(Debug, Clone)]
pub struct MonitorEntry {
    pub name: String,
    pub label: String,
}

pub struct RdpTray {
    pub running: bool,
    pub active_monitor: String,
    pub monitors: Vec<MonitorEntry>,
    /// How incoming connections are approved (menu checkmarks).
    pub confirm_mode: ConfirmMode,
    /// Connections waiting for a local decision, shown at the top of the
    /// menu.
    pub pending: Vec<PendingConnection>,
    pub text: i18n::Text,
    pub cmd_tx: UnboundedSender<TrayCommand>,
}

pub type TrayHandle = Handle<RdpTray>;

pub async fn spawn_tray(
    cmd_tx: UnboundedSender<TrayCommand>,
    monitors: Vec<MonitorEntry>,
    active_monitor: String,
    confirm_mode: ConfirmMode,
) -> Result<TrayHandle> {
    RdpTray {
        running: true,
        active_monitor,
        monitors,
        confirm_mode,
        pending: Vec::new(),
        text: i18n::Text::from_system(),
        cmd_tx,
    }
    .spawn()
    .await
    .map_err(|err| Error::System {
        operation: "start tray icon via StatusNotifierItem",
        detail: err.to_string(),
    })
}

impl Tray for RdpTray {
    /// The left button also opens the menu (instead of calling our empty
    /// activate handler), matching the right button. ksni advertises
    /// ItemIsMenu=true accordingly, and Cutefish opens the menu on left
    /// click.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        env!("CARGO_PKG_NAME").to_string()
    }

    fn title(&self) -> String {
        self.text.app_title(self.running)
    }

    fn status(&self) -> Status {
        Status::Active
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![tray_icon(self.running)]
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut menu = Vec::new();
        if self.running {
            menu.push(
                StandardItem {
                    label: self.text.stop_service(),
                    activate: Box::new(|tray: &mut Self| {
                        let _ = tray.cmd_tx.send(TrayCommand::StopService);
                    }),
                    ..Default::default()
                }
                .into(),
            );
        } else {
            menu.push(
                StandardItem {
                    label: self.text.start_service(),
                    activate: Box::new(|tray: &mut Self| {
                        let _ = tray.cmd_tx.send(TrayCommand::StartService);
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        menu.push(MenuItem::Separator);
        // Pending connections first: the user must see and decide on them.
        for pending in &self.pending {
            let label = pending.label.clone();
            let id = pending.id;
            menu.push(
                StandardItem {
                    label: self.text.allow_connection(&label),
                    activate: Box::new(move |tray: &mut Self| {
                        let _ = tray
                            .cmd_tx
                            .send(TrayCommand::ConfirmConnection { id, allow: true });
                    }),
                    ..Default::default()
                }
                .into(),
            );
            menu.push(
                StandardItem {
                    label: self.text.deny_connection(&label),
                    activate: Box::new(move |tray: &mut Self| {
                        let _ = tray
                            .cmd_tx
                            .send(TrayCommand::ConfirmConnection { id, allow: false });
                    }),
                    ..Default::default()
                }
                .into(),
            );
            menu.push(MenuItem::Separator);
        }
        if !self.monitors.is_empty() {
            menu.push(
                SubMenu {
                    label: self.text.displays(),
                    submenu: self
                        .monitors
                        .iter()
                        .map(|monitor| {
                            let name = monitor.name.clone();
                            MenuItem::Checkmark(CheckmarkItem {
                                label: monitor.label.clone(),
                                checked: name == self.active_monitor,
                                activate: Box::new(move |tray: &mut Self| {
                                    let _ =
                                        tray.cmd_tx.send(TrayCommand::SelectOutput(name.clone()));
                                }),
                                ..Default::default()
                            })
                        })
                        .collect(),
                    ..Default::default()
                }
                .into(),
            );
        }
        menu.push(
            SubMenu {
                label: self.text.connection_approval(),
                submenu: vec![
                    MenuItem::Checkmark(CheckmarkItem {
                        label: self.text.confirm_ask(),
                        checked: self.confirm_mode == ConfirmMode::Ask,
                        activate: Box::new(|tray: &mut Self| {
                            let _ = tray
                                .cmd_tx
                                .send(TrayCommand::SetConfirmMode(ConfirmMode::Ask));
                        }),
                        ..Default::default()
                    }),
                    MenuItem::Checkmark(CheckmarkItem {
                        label: self.text.confirm_auto(),
                        checked: self.confirm_mode == ConfirmMode::Auto,
                        activate: Box::new(|tray: &mut Self| {
                            let _ = tray
                                .cmd_tx
                                .send(TrayCommand::SetConfirmMode(ConfirmMode::Auto));
                        }),
                        ..Default::default()
                    }),
                ],
                ..Default::default()
            }
            .into(),
        );
        menu.push(
            SubMenu {
                label: self.text.about(),
                submenu: vec![
                    StandardItem {
                        label: self.text.about_version(env!("CARGO_PKG_VERSION")),
                        enabled: false,
                        ..Default::default()
                    }
                    .into(),
                    StandardItem {
                        label: self.text.about_description(),
                        enabled: false,
                        ..Default::default()
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
        );
        menu.push(MenuItem::Separator);
        menu.push(
            StandardItem {
                label: self.text.exit(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.cmd_tx.send(TrayCommand::Exit);
                }),
                ..Default::default()
            }
            .into(),
        );
        menu
    }
}

/// Hollow white monitor outline in macOS template style: white and
/// transparent pixels only, matching the native icons in the Cutefish
/// menu bar. While the service runs, a solid status dot is drawn in the
/// lower-right of the screen area. The SNI Passive status must NOT be used
/// to express "stopped": Cutefish hides Passive icons from the menu bar
/// entirely (system_tray_view.cpp rebuild), which would make the tray
/// unreachable.
fn tray_icon(running: bool) -> Icon {
    const SIZE: usize = 32;
    const WHITE: u32 = 0xFFFF_FFFF;
    let mut data = vec![0u8; SIZE * SIZE * 4];
    let mut set = |x: usize, y: usize, argb: u32| {
        let index = (y * SIZE + x) * 4;
        let bytes = argb.to_be_bytes();
        data[index..index + 4].copy_from_slice(&bytes);
    };
    // Rounded-rectangle inside test; coordinates are pixel centers.
    fn inside(x: f64, y: f64, cx: f64, cy: f64, hw: f64, hh: f64, r: f64) -> bool {
        let dx = ((x - cx).abs() - (hw - r)).max(0.0);
        let dy = ((y - cy).abs() - (hh - r)).max(0.0);
        dx * dx + dy * dy <= r * r
    }
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (px, py) = (f64::from(x as i32) + 0.5, f64::from(y as i32) + 0.5);
            // Outer frame: outside edge 3.5..28.5 x 4.5..20.5, inner hole
            // 6.5..25.5 x 7.5..18.5.
            let frame = inside(px, py, 16.0, 12.5, 12.5, 8.0, 3.0)
                && !inside(px, py, 16.0, 13.0, 9.5, 5.5, 1.0);
            // Stand and base.
            let stem = (15..=16).contains(&x) && (21..=23).contains(&y);
            let base = (11..=20).contains(&x) && (24..=25).contains(&y);
            // Running status dot: solid circle in the lower-right of the
            // screen area.
            let dot =
                running && ((px - 23.5) * (px - 23.5) + (py - 16.0) * (py - 16.0) <= 2.5 * 2.5);
            if frame || stem || base || dot {
                set(x, y, WHITE);
            }
        }
    }
    Icon {
        width: SIZE as i32,
        height: SIZE as i32,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argb_at(icon: &Icon, x: usize, y: usize) -> u32 {
        let index = (y * usize::try_from(icon.width).unwrap() + x) * 4;
        u32::from_be_bytes(icon.data[index..index + 4].try_into().expect("4 bytes"))
    }

    #[test]
    fn icon_is_hollow_white_monochrome() {
        let icon = tray_icon(true);
        assert_eq!(icon.width, 32);
        assert_eq!(icon.height, 32);
        assert_eq!(icon.data.len(), 32 * 32 * 4);
        // Opaque white frame, hollow screen center, stand and base present.
        assert_eq!(argb_at(&icon, 5, 5), 0xFFFF_FFFF);
        assert_eq!(argb_at(&icon, 27, 12), 0xFFFF_FFFF);
        assert_eq!(argb_at(&icon, 16, 12), 0);
        assert_eq!(argb_at(&icon, 16, 12 + 10), 0xFFFF_FFFF, "base");
        // The running status dot is solid.
        assert_eq!(argb_at(&icon, 23, 16), 0xFFFF_FFFF);
        let stopped = tray_icon(false);
        assert_eq!(argb_at(&stopped, 23, 16), 0, "no status dot when stopped");
        assert_eq!(argb_at(&stopped, 5, 5), 0xFFFF_FFFF);
    }
}
