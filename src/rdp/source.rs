//! TCP connection source with local approval before any RDP protocol bytes.
//!
//! IronRDP's `ConnectionSource::accept` must be cancel safe: the server drops
//! that future whenever a session ends or an event arrives. Therefore this
//! source never awaits approval inside `accept()`. Instead it accepts a socket
//! immediately and hands it to an owned task that awaits the confirmation gate;
//! approved sockets are pushed into a queue owned by the source, which
//! `accept()` drains.
//!
//! The client sees a plain TCP connection with no X.224 response until the
//! local user approves, so it simply waits at the "connecting" stage. Waiting
//! inside the RDP handshake (for example in the connection binder) instead
//! hits client-side timeouts.

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ironrdp::server::{ConnectionSource, IncomingConnection, TransportTls};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use crate::confirm::{ConfirmGate, ConfirmMode};

/// HYBRID (0x2) | HYBRID_EX (0x8): the security flags a real NLA client offers.
/// A client that offers only SSL (0x1) is a liveness probe: Windows App opens
/// such a socket first to test the port, then opens a second HYBRID socket for
/// the actual session. Prompting for the probe caused two approval popups and
/// a guaranteed "security protocol mismatch" on allow.
const NLA_FLAGS: u32 = 0x2 | 0x8;
/// How long to wait for the first X.224 Connection Request after TCP accept.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A TCP listener whose connections are gated by local approval.
pub struct ApprovalSource {
    listener: TcpListener,
    gate: Arc<ConfirmGate>,
    /// Approved sockets waiting to be served, owned by the source (not by the
    /// `accept()` future), so dropping that future never loses a connection.
    ready: Arc<Mutex<VecDeque<IncomingConnection<TcpStream>>>>,
    ready_signal: Arc<Notify>,
}

impl ApprovalSource {
    /// Bind the listener and create the approval source.
    pub async fn bind(addr: SocketAddr, gate: Arc<ConfirmGate>) -> io::Result<Self> {
        Ok(Self {
            listener: TcpListener::bind(addr).await?,
            gate,
            ready: Arc::new(Mutex::new(VecDeque::new())),
            ready_signal: Arc::new(Notify::new()),
        })
    }

    /// Parse a captured X.224 Connection Request frame. `Ok(true)` means the
    /// client offers NLA (HYBRID/HYBRID_EX); `Ok(false)` is a TLS-only probe;
    /// `Err` means the frame could not be parsed.
    fn parse_security_flags(buf: &[u8], n: usize) -> std::result::Result<bool, String> {
        if n < 11 || buf[0] != 3 {
            return Err(format!("bad TPKT header: n={n}, version={}", buf[0]));
        }
        // X.224 CR = length(1), type(1)=0xe0, dst-ref(2), src-ref(2), class(1).
        if buf[5] != 0xe0 {
            return Err(format!("not an X.224 CR: type={:#x}", buf[5]));
        }
        let tpkt_len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
        if tpkt_len < 19 || n < tpkt_len {
            return Err(format!("short frame: tpkt={tpkt_len}, n={n}"));
        }
        // The RDP_NEG_REQ PDU is the last 8 bytes of the TPKT frame, after
        // any Cookie/routing-token nego_data whose length varies by client:
        //   type(1)=0x01, flags(1), length(2 LE)=8, protocol(4 LE)
        let neg = tpkt_len - 8;
        if buf[neg] != 0x01 {
            return Err(format!("no NEG REQ at {neg}: type={:#x}", buf[neg]));
        }
        let neg_len = u16::from_le_bytes([buf[neg + 2], buf[neg + 3]]);
        if neg_len != 8 {
            return Err(format!("bad NEG REQ length: {neg_len}"));
        }
        let protocol = u32::from_le_bytes([buf[neg + 4], buf[neg + 5], buf[neg + 6], buf[neg + 7]]);
        tracing::debug!(protocol = format_args!("{protocol:#x}"), "NEG REQ protocol");
        Ok(protocol & NLA_FLAGS != 0)
    }

    /// Peek at the first X.224 Connection Request without consuming it.
    /// Returns `Ok(true)` for a real NLA client (offers HYBRID/HYBRID_EX),
    /// `Ok(false)` for a TLS-only probe, `Err` for an unparsable frame.
    async fn offers_nla(stream: &TcpStream) -> std::result::Result<bool, String> {
        // Wait until the whole X.224 frame is buffered; peek must not consume.
        let mut buf = [0u8; 512];
        let mut n = 0usize;
        for _ in 0..50 {
            if tokio::time::timeout(PROBE_TIMEOUT, stream.readable())
                .await
                .is_err()
            {
                return Err("timeout waiting for X.224".into());
            }
            n = stream.peek(&mut buf).await.map_err(|e| e.to_string())?;
            if n >= 4 {
                let tpkt_len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
                if tpkt_len > buf.len() || n >= tpkt_len {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Self::parse_security_flags(&buf, n)
    }

    /// Move an approved connection into the queue and wake the server.
    fn approve(
        stream: TcpStream,
        peer: SocketAddr,
        gate: Arc<ConfirmGate>,
        ready: Arc<Mutex<VecDeque<IncomingConnection<TcpStream>>>>,
        ready_signal: Arc<Notify>,
    ) {
        tokio::spawn(async move {
            // Windows App sends a TLS-only liveness probe before the real NLA
            // connection. Only prompt for (and admit) a real NLA client; drop
            // probes so they never produce a confirmation or a failed session.
            match Self::offers_nla(&stream).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::debug!(%peer, "dropping a non-NLA connection (probe)");
                    return;
                }
                Err(reason) => {
                    tracing::warn!(%peer, reason, "cannot probe connection; dropping");
                    return;
                }
            }
            let label = peer.ip().to_string();
            match gate.mode() {
                ConfirmMode::Auto => {}
                ConfirmMode::Ask => {
                    tracing::info!(%peer, "connection approval requested");
                    if !gate.request(label).await {
                        tracing::warn!(%peer, "connection not approved locally; rejecting");
                        return;
                    }
                }
            }
            let mut incoming = IncomingConnection::new(stream, TransportTls::Managed, Some(peer));
            if let Ok(local_addr) = incoming.stream.local_addr() {
                incoming = incoming.with_local_addr(local_addr);
            }
            tracing::info!(%peer, "connection approved; queued for the RDP server");
            ready
                .lock()
                .expect("approval queue mutex")
                .push_back(incoming);
            ready_signal.notify_one();
        });
    }
}

#[async_trait]
impl ConnectionSource for ApprovalSource {
    type Stream = TcpStream;

    async fn accept(&mut self) -> io::Result<Option<IncomingConnection<TcpStream>>> {
        loop {
            // Approved state is owned by the source, so this is cancel safe.
            if let Some(incoming) = self.ready.lock().expect("approval queue mutex").pop_front() {
                return Ok(Some(incoming));
            }
            tokio::select! {
                result = self.listener.accept() => {
                    let (stream, peer) = result?;
                    if let Err(error) = stream.set_nodelay(true) {
                        tracing::warn!(%peer, %error, "cannot set TCP_NODELAY");
                    }
                    Self::approve(
                        stream,
                        peer,
                        Arc::clone(&self.gate),
                        Arc::clone(&self.ready),
                        Arc::clone(&self.ready_signal),
                    );
                }
                // A notification may arrive between the queue check and the
                // accept wait; consume it and re-check the queue.
                _ = self.ready_signal.notified() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_real_windows_app_nla_request() {
        // Captured from the probe client: TPKT + X.224 CR + Cookie + NEG REQ
        // with protocol 0xb (SSL | HYBRID | HYBRID_EX).
        let frame = [
            0x03, 0x00, 0x00, 0x29, 0x24, 0xe0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x43, 0x6f, 0x6f,
            0x6b, 0x69, 0x65, 0x3a, 0x20, 0x6d, 0x73, 0x74, 0x73, 0x68, 0x61, 0x73, 0x68, 0x3d,
            0x6d, 0x61, 0x63, 0x0d, 0x0a, 0x01, 0x00, 0x08, 0x00, 0x0b, 0x00, 0x00, 0x00,
        ];
        assert_eq!(
            ApprovalSource::parse_security_flags(&frame, frame.len()),
            Ok(true)
        );
    }

    #[test]
    fn rejects_tls_only_probe() {
        // Same frame but protocol 0x1 (SSL only) - the liveness probe.
        let mut frame = [0u8; 41];
        frame[..4].copy_from_slice(&[0x03, 0x00, 0x00, 0x29]);
        frame[4] = 0x24;
        frame[5] = 0xe0;
        frame[33..41].copy_from_slice(&[0x01, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00]);
        assert_eq!(
            ApprovalSource::parse_security_flags(&frame, frame.len()),
            Ok(false)
        );
    }

    #[test]
    fn rejects_truncated_frame() {
        let frame = [0x03, 0x00, 0x00, 0x29, 0x24, 0xe0];
        assert!(ApprovalSource::parse_security_flags(&frame, frame.len()).is_err());
    }
}
