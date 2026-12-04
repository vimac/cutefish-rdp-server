//! EGFX graphics pipeline: H.264/ClearCodec encoding and frame pump.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp::graphics::clearcodec::ClearCodecEncoder;
use ironrdp::pdu::gcc::{Monitor, MonitorFlags};
use ironrdp::pdu::geometry::ExclusiveRectangle;
use ironrdp::server::{
    EgfxServerMessage, GfxContext, GfxDvcBridge, GfxServerFactory, GfxServerHandle, ServerEvent,
    ServerEventSender,
};
use ironrdp_dvc::encode_dvc_messages;
use ironrdp_egfx::encode::{EncodeFrame, H264Encoder, OpenH264Encoder};
use ironrdp_egfx::pdu::{Avc420Region, CapabilitiesAdvertisePdu, CapabilitySet};
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer};
use ironrdp_svc::ChannelFlags;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::frame::FrameSlot;
use crate::wayland::capture::Frame;

/// Sender for server events (used to push encoded EGFX messages to the
/// connection once the dynamic channel is up).
pub type EventSender = Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>;

/// Windows App needs the EGFX dynamic virtual channel to finish codec
/// capability initialization; frames are still sent as plain bitmap updates,
/// so this handler only registers the channel and logs negotiation results.
pub struct GfxHandler;

impl GraphicsPipelineHandler for GfxHandler {
    fn capabilities_advertise(&mut self, pdu: &CapabilitiesAdvertisePdu) {
        tracing::info!(sets = pdu.0.len(), "EGFX capabilities advertised by client");
    }

    fn on_ready(&mut self, _: &CapabilitySet) {
        tracing::info!("EGFX channel ready");
    }
}

pub struct GfxFactory {
    pub sender: EventSender,
}

impl ServerEventSender for GfxFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.sender.lock().expect("event sender lock poisoned") = Some(sender);
    }
}

impl GfxServerFactory for GfxFactory {
    fn build_gfx_handler(&self, _: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(GfxHandler)
    }

    fn build_server_with_handle(&self, _: GfxContext) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        // Full-frame ZGFX compression costs about 600 ms per frame at
        // 1360x768 and collapses throughput to 1-2 fps; dirty rectangles
        // only ship changed regions and do not need ZGFX.
        let mut server = GraphicsPipelineServer::new(Box::new(GfxHandler));
        // GNOME Remote Desktop's frame controller limits frames in flight to
        // RTT x fps + 2; three frames is right for 10 fps on a LAN and keeps
        // the client decode queue from piling up into half a second of delay.
        server.set_max_frames_in_flight(3);
        let server = Arc::new(Mutex::new(server));
        Some((GfxDvcBridge::new(Arc::clone(&server)), server))
    }
}

/// Deliver encoded EGFX DVC messages back to the connection. All codecs share
/// this path.
fn dispatch_egfx(
    handle: &GfxServerHandle,
    sender: &EventSender,
    messages: Vec<ironrdp_dvc::DvcMessage>,
) {
    if messages.is_empty() {
        return;
    }
    let Some(channel_id) = handle
        .lock()
        .expect("EGFX server lock poisoned")
        .channel_id()
    else {
        return;
    };
    let Ok(messages) = encode_dvc_messages(channel_id, messages, ChannelFlags::empty()) else {
        tracing::error!("cannot encode EGFX DVC messages");
        return;
    };
    let sender = sender.lock().expect("event sender lock poisoned").clone();
    if let Some(sender) = sender {
        let _ = sender.send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
            messages,
        }));
    }
}

/// SHM Xrgb8888 stores pixels as B,G,R,X; OpenH264 expects RGBA input
/// (R,G,B,A). Swap R/B per pixel and turn the undefined X byte into opaque
/// alpha.
fn rgba_from_bgrx(frame: &Frame) -> Vec<u8> {
    let mut data = Vec::with_capacity(frame.width as usize * frame.height as usize * 4);
    for y in 0..frame.height as usize {
        let row = y * frame.stride;
        for x in 0..frame.width as usize {
            let source = row + x * 4;
            data.push(frame.bgra[source + 2]);
            data.push(frame.bgra[source + 1]);
            data.push(frame.bgra[source]);
            data.push(0xff);
        }
    }
    data
}

/// Following GNOME Remote Desktop: prefer AVC420 and fall back to ClearCodec
/// when the client did not negotiate it. Frames come from a latest-only slot
/// so stale images never enter the pipeline. Encoding is in-process H.264
/// with direct AVC420 submission: no ffmpeg subprocess, no AUD parsing, no
/// lookahead.
pub fn spawn_egfx_pump(
    handle: GfxServerHandle,
    sender: EventSender,
    frames: Arc<FrameSlot>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let started = Instant::now();
        let mut last_frame_at = started;
        let mut surface = None;
        let mut clearcodec = ClearCodecEncoder::new();
        let mut encoder: Option<OpenH264Encoder> = None;
        while let Some(frame) = frames.take().await {
            let now = Instant::now();
            tracing::debug!(
                age_ms = now.saturating_duration_since(frame.captured_at).as_millis(),
                interval_ms = now.duration_since(last_frame_at).as_millis(),
                stale_dropped = frames.dropped_frames(),
                "frame dequeued from latest-only slot"
            );
            last_frame_at = now;

            let (ready, avc420) = {
                let gfx = handle.lock().expect("EGFX server lock poisoned");
                (gfx.is_ready(), gfx.supports_avc420())
            };
            if !ready {
                // The EGFX channel finishes negotiation only after the
                // connection is established. While it is not ready yet, wait
                // instead of exiting (otherwise the session would have no
                // picture at all). Do not consume frames here: waiting would
                // otherwise drop every newest frame. Real shutdown is driven
                // by Display::updates aborting this JoinHandle on reconnect.
                loop {
                    let ready = handle.lock().expect("EGFX server lock poisoned").is_ready();
                    if ready {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }

            let _surface_id = match surface {
                Some(id) => id,
                None => {
                    let mut gfx = handle.lock().expect("EGFX server lock poisoned");
                    gfx.resize_with_monitors(
                        frame.width,
                        frame.height,
                        vec![Monitor {
                            left: 0,
                            top: 0,
                            right: i32::from(frame.width),
                            bottom: i32::from(frame.height),
                            flags: MonitorFlags::empty(),
                        }],
                    );
                    let Some(id) = gfx.create_surface_with_format(
                        frame.width,
                        frame.height,
                        ironrdp_egfx::pdu::PixelFormat::XRgb,
                    ) else {
                        continue;
                    };
                    gfx.map_surface_to_output(id, 0, 0);
                    surface = Some(id);
                    id
                }
            };

            let timestamp = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
            let messages = {
                let mut gfx = handle.lock().expect("EGFX server lock poisoned");
                if avc420 {
                    if encoder.is_none() {
                        match OpenH264Encoder::new() {
                            Ok(enc) => encoder = Some(enc),
                            Err(err) => {
                                tracing::error!(error = %err, "cannot create in-process H.264 encoder");
                                break;
                            }
                        }
                    }
                    // SHM Xrgb8888 stores B,G,R,X; OpenH264 needs RGBA, so
                    // swap R/B per pixel and make X opaque alpha.
                    let rgba = rgba_from_bgrx(&frame);
                    let encode_frame = EncodeFrame {
                        data: &rgba,
                        width: u32::from(frame.width),
                        height: u32::from(frame.height),
                    };
                    let bitstream = match encoder
                        .as_mut()
                        .expect("encoder initialized")
                        .encode(encode_frame)
                    {
                        Ok(data) => data,
                        Err(err) => {
                            tracing::error!(error = %err, "in-process H.264 encode failed");
                            break;
                        }
                    };
                    if bitstream.is_empty() {
                        tracing::debug!("encoder skipped unchanged frame");
                        continue;
                    }
                    let regions = [Avc420Region::full_frame(frame.width, frame.height, 22)];
                    if gfx
                        .send_avc420_frame(_surface_id, &bitstream, &regions, timestamp)
                        .is_none()
                    {
                        tracing::warn!("EGFX rejected H.264 frame");
                        continue;
                    }
                } else {
                    // Windows App may negotiate only base EGFX (no AVC).
                    // ClearCodec is mandatory in every EGFX version, encodes
                    // in-process and adds no pipeline latency.
                    let bitmap = clearcodec.encode(&frame.bgra, frame.width, frame.height);
                    let rect = ExclusiveRectangle {
                        left: 0,
                        top: 0,
                        right: frame.width,
                        bottom: frame.height,
                    };
                    if gfx
                        .send_clearcodec_frame(_surface_id, rect, bitmap, timestamp)
                        .is_none()
                    {
                        tracing::warn!("EGFX rejected ClearCodec frame");
                        continue;
                    }
                }
                gfx.drain_output()
            };
            dispatch_egfx(&handle, &sender, messages);
            tracing::debug!(
                submit_ms = now.elapsed().as_millis(),
                age_ms = now.saturating_duration_since(frame.captured_at).as_millis(),
                codec = if avc420 { "avc420" } else { "clearcodec" },
                "frame submitted"
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgrx_is_converted_to_rgba_for_encoder() {
        let frame = Frame {
            width: 1,
            height: 1,
            stride: 4,
            bgra: vec![0x11, 0x22, 0x33, 0x00],
            captured_at: Instant::now(),
        };
        let rgba = rgba_from_bgrx(&frame);
        assert_eq!(rgba, vec![0x33, 0x22, 0x11, 0xff]);
    }
}
