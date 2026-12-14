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
use ironrdp_egfx::pdu::{Avc420Region, CapabilitiesAdvertisePdu, CapabilitySet};
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer};
use ironrdp_svc::ChannelFlags;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer};
use openh264::OpenH264API;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::frame::FrameSlot;
use crate::wayland::capture::Frame;

/// Target frame rate used to tune the encoder's rate control. Matches the
/// capture-side `CUTEFISH_RDP_MAX_FPS` in the common deployment.
const ENCODER_FPS: f32 = 30.0;
/// Screen content needs more than the camera default, but too high a bitrate
/// overflows the client's decode/Network queue and causes multi-second TCP
/// write stalls (observed at 8 Mbps). 2 Mbps is a balance for mostly-static
/// desktop content on a LAN.
const ENCODER_BITRATE_BPS: u32 = 2_000_000;

/// H.264 encoder tuned for screen sharing. IronRDP's `OpenH264Encoder` wrapper
/// hard-codes camera defaults (120 kbps, single thread, skip frames, Medium
/// complexity) which cap throughput around 10 fps; we construct the same
/// encoder with screen-appropriate settings instead.
struct ScreenEncoder {
    inner: Encoder,
}

impl ScreenEncoder {
    fn new() -> std::result::Result<Self, openh264::Error> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(ENCODER_BITRATE_BPS))
            .max_frame_rate(FrameRate::from_hz(ENCODER_FPS))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .complexity(Complexity::Low)
            .skip_frames(false)
            .num_threads(2);
        let inner = Encoder::with_api_config(OpenH264API::from_source(), config)?;
        Ok(Self { inner })
    }

    /// Encode an RGBA frame; returns the H.264 bitstream (empty means the
    /// codec emitted no frame).
    fn encode(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
    ) -> std::result::Result<Vec<u8>, openh264::Error> {
        let rgba_slice = RgbaSliceU8::new(rgba, (width as usize, height as usize));
        let yuv = YUVBuffer::from_rgb_source(rgba_slice);
        Ok(self.inner.encode(&yuv)?.to_vec())
    }
}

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
        // Keep the in-flight window modest: with a slow client a large window
        // lets frames pile up in the TCP writer until a multi-second stall
        // flushes them all. 3 matches a ~10 fps effective client rate.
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
        let mut encoder: Option<ScreenEncoder> = None;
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

            // Run CPU-heavy encoding on a blocking thread so the tokio worker
            // stays free to drain the TCP writer and process client acks.
            // Encoding also happens outside the EGFX mutex so frame-ack
            // processing (which needs that lock) is never blocked by it.
            enum Encoded {
                Avc(Vec<u8>),
                Clear(Vec<u8>),
            }
            if avc420 && encoder.is_none() {
                match ScreenEncoder::new() {
                    Ok(enc) => encoder = Some(enc),
                    Err(err) => {
                        tracing::error!(error = %err, "cannot create in-process H.264 encoder");
                        break;
                    }
                }
            }
            let frame_for_encode = frame.clone();
            let encoded_result = tokio::task::spawn_blocking(move || {
                let mut enc_opt = encoder;
                let mut cc_opt = Some(clearcodec);
                let result = if avc420 {
                    let enc = enc_opt.as_mut().expect("encoder initialized");
                    let rgba = rgba_from_bgrx(&frame_for_encode);
                    let encode_started = Instant::now();
                    let r = enc.encode(
                        &rgba,
                        u32::from(frame_for_encode.width),
                        u32::from(frame_for_encode.height),
                    );
                    (r.map(Encoded::Avc), encode_started.elapsed().as_millis())
                } else {
                    let cc = cc_opt.as_mut().expect("clearcodec available");
                    let bitmap = cc.encode(
                        &frame_for_encode.bgra,
                        frame_for_encode.width,
                        frame_for_encode.height,
                    );
                    (Ok(Encoded::Clear(bitmap)), 0)
                };
                (enc_opt, cc_opt.unwrap(), result.0, result.1)
            })
            .await;

            let (enc_back, cc_back, encoded, encode_ms) = match encoded_result {
                Ok((enc, cc, Ok(encoded), encode_ms)) => (enc, cc, encoded, encode_ms),
                Ok((_, _, Err(err), _)) => {
                    tracing::error!(error = %err, "in-process H.264 encode failed");
                    break;
                }
                Err(err) => {
                    tracing::error!(error = %err, "encoding task failed");
                    break;
                }
            };
            encoder = enc_back;
            clearcodec = cc_back;
            if encode_ms > 20 {
                tracing::debug!(encode_ms, "H.264 encode timing");
            }
            if matches!(&encoded, Encoded::Avc(b) if b.is_empty()) {
                tracing::debug!("encoder emitted no frame for this input");
                continue;
            }

            // Only the short send+drain path holds the lock.
            let messages = {
                let mut gfx = handle.lock().expect("EGFX server lock poisoned");
                match encoded {
                    Encoded::Avc(bitstream) => {
                        let regions = [Avc420Region::full_frame(frame.width, frame.height, 22)];
                        if gfx
                            .send_avc420_frame(_surface_id, &bitstream, &regions, timestamp)
                            .is_none()
                        {
                            tracing::warn!("EGFX rejected H.264 frame (in-flight window full)");
                            continue;
                        }
                    }
                    Encoded::Clear(bitmap) => {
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
