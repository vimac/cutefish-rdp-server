//! System notifications through the standard
//! `org.freedesktop.Notifications` D-Bus interface.
//!
//! An approval prompt is shown as soon as a connection reaches `on_accept`,
//! with Allow/Deny action buttons. The daemon's `ActionInvoked` signal is
//! routed back into the confirm gate; `NotificationClosed` only cleans up
//! the mapping. The tray menu items remain as a fallback for daemons that
//! do not surface actions. If no notification daemon is reachable at all,
//! the bridge reports the failure and the server continues tray-only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use zbus::zvariant::Value;
use zbus::{Connection, Proxy};

use crate::confirm::ConfirmGate;
use crate::error::{Error, Result};
use crate::i18n;

const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const INTERFACE: &str = "org.freedesktop.Notifications";

/// Show the prompt for as long as the gate waits for a decision.
const PROMPT_TIMEOUT_MS: i32 = 30_000;

/// Notification bridge: shows approval prompts and routes button presses
/// back into the confirm gate.
pub struct NotifyBridge {
    conn: Connection,
    /// notification id -> pending connection id
    map: Mutex<HashMap<u32, u64>>,
}

impl NotifyBridge {
    /// Connect to the session bus and start the signal listener.
    pub async fn spawn(gate: Arc<ConfirmGate>) -> Result<Arc<Self>> {
        let conn = Connection::session().await.map_err(|err| Error::System {
            operation: "connect to the session D-Bus for notifications",
            detail: err.to_string(),
        })?;
        let bridge = Arc::new(Self {
            conn,
            map: Mutex::new(HashMap::new()),
        });
        bridge.listen(gate).await?;
        Ok(bridge)
    }

    async fn listen(self: &Arc<Self>, gate: Arc<ConfirmGate>) -> Result<()> {
        let proxy = self.proxy().await?;
        let mut actions =
            proxy
                .receive_signal("ActionInvoked")
                .await
                .map_err(|err| Error::System {
                    operation: "subscribe to the ActionInvoked signal",
                    detail: err.to_string(),
                })?;
        let mut closed = proxy
            .receive_signal("NotificationClosed")
            .await
            .map_err(|err| Error::System {
                operation: "subscribe to the NotificationClosed signal",
                detail: err.to_string(),
            })?;

        let bridge = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(message) = actions.next() => {
                        let Ok((notification_id, action)) =
                            message.body().deserialize::<(u32, String)>()
                        else {
                            continue;
                        };
                        let decision = match action.as_str() {
                            "allow" | "default" => Some(true),
                            "deny" => Some(false),
                            _ => None,
                        };
                        if let (Some(allow), Some(conn_id)) =
                            (decision, bridge.conn_id(notification_id))
                        {
                            gate.resolve(conn_id, allow);
                        }
                    }
                    Some(message) = closed.next() => {
                        let Ok((notification_id, _reason)) =
                            message.body().deserialize::<(u32, u32)>()
                        else {
                            continue;
                        };
                        bridge.forget(notification_id);
                    }
                    else => break,
                }
            }
        });
        Ok(())
    }

    /// Show an approval prompt for a pending connection. Repeated calls for
    /// the same connection replace the previous notification, so the daemon
    /// re-alerts instead of stacking identical prompts.
    pub async fn show(&self, conn_id: u64, label: &str, text: &i18n::Text) -> Result<()> {
        let proxy = self.proxy().await?;
        let replaces_id = self.notification_id(conn_id).unwrap_or(0);
        let actions: Vec<String> = vec![
            "allow".into(),
            text.notify_allow(),
            "deny".into(),
            text.notify_deny(),
        ];
        let hints: HashMap<String, Value> = HashMap::new();
        let notification_id: u32 = proxy
            .call(
                "Notify",
                &(
                    "cutefish-rdp-server",
                    replaces_id,
                    "",
                    text.notify_title(),
                    text.notify_body(label),
                    actions,
                    hints,
                    PROMPT_TIMEOUT_MS,
                ),
            )
            .await
            .map_err(|err| Error::System {
                operation: "show the connection approval notification",
                detail: err.to_string(),
            })?;
        tracing::info!(notification_id, conn_id, "approval notification shown");
        self.map
            .lock()
            .expect("notification map mutex")
            .insert(notification_id, conn_id);
        Ok(())
    }

    /// Close the prompt belonging to a connection, if it is still shown.
    pub async fn close_for(&self, conn_id: u64) {
        let notification_id = {
            let map = self.map.lock().expect("notification map mutex");
            map.iter()
                .find(|(_, id)| **id == conn_id)
                .map(|(&notification_id, _)| notification_id)
        };
        let Some(notification_id) = notification_id else {
            return;
        };
        self.forget(notification_id);
        let result: std::result::Result<(), Error> = async {
            let proxy = self.proxy().await?;
            proxy
                .call_noreply("CloseNotification", &(notification_id,))
                .await
                .map_err(|err| Error::System {
                    operation: "close the approval notification",
                    detail: err.to_string(),
                })
        }
        .await;
        if let Err(err) = result {
            tracing::debug!(error = %err, "cannot close the approval notification");
        }
    }

    fn conn_id(&self, notification_id: u32) -> Option<u64> {
        self.map
            .lock()
            .expect("notification map mutex")
            .get(&notification_id)
            .copied()
    }

    /// The notification currently shown for a connection, if any.
    fn notification_id(&self, conn_id: u64) -> Option<u32> {
        self.map
            .lock()
            .expect("notification map mutex")
            .iter()
            .find(|(_, id)| **id == conn_id)
            .map(|(&notification_id, _)| notification_id)
    }

    fn forget(&self, notification_id: u32) {
        self.map
            .lock()
            .expect("notification map mutex")
            .remove(&notification_id);
    }

    async fn proxy(&self) -> Result<Proxy<'_>> {
        Proxy::new(&self.conn, DEST, PATH, INTERFACE)
            .await
            .map_err(|err| Error::System {
                operation: "create the org.freedesktop.Notifications proxy",
                detail: err.to_string(),
            })
    }
}
