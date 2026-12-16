use std::net::{IpAddr, SocketAddr};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::Result;
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};

use crate::capture::{CaptureBackend, X11Backend};
use crate::encoder::{EncodedFrame, OpenH264Encoder, VideoEncoder};
use crate::input::{InputMsg, VirtualInput};
use crate::pipeline::{self, FPS, Pipeline};

const BITRATE_BPS: u32 = 4_000_000;
/// A peer that never completes the handshake must not hold the host forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Input messages are tiny JSON objects; anything bigger is not ours.
const MAX_INPUT_MSG_BYTES: usize = 256;

/// Builds every fallible resource up front so failures surface as an HTTP error
/// instead of a silent dead session. Aborting the returned handle drops the
/// session: the capture thread, the input device (releasing held keys) and the socket.
pub async fn start_session(
    tailscale_ip: IpAddr,
    offer_sdp: String,
) -> Result<(String, AbortHandle)> {
    let vinput = VirtualInput::new()?;
    let capture: Box<dyn CaptureBackend> = Box::new(X11Backend::connect()?);
    #[allow(
        clippy::cast_precision_loss,
        reason = "30 fps is exactly representable"
    )]
    let encoder: Box<dyn VideoEncoder> = Box::new(OpenH264Encoder::new(BITRATE_BPS, FPS as f32)?);
    let pipeline = Pipeline::new(capture, encoder);

    // Bind ephemeral UDP port strictly on the Tailscale interface IP
    let socket = UdpSocket::bind(SocketAddr::new(tailscale_ip, 0)).await?;
    let local_addr = socket.local_addr()?;

    let mut rtc = Rtc::builder()
        .clear_codecs()
        .enable_h264(true)
        .build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local_addr, "udp")?);

    let offer = SdpOffer::from_sdp_string(&offer_sdp)?;
    let answer_sdp = rtc.sdp_api().accept_offer(offer)?.to_sdp_string();

    let task = tokio::spawn(async move {
        if let Err(e) = Box::pin(run_session_loop(rtc, socket, local_addr, vinput, pipeline)).await
        {
            warn!("RTC session ended: {e:#}");
        }
    });

    Ok((answer_sdp, task.abort_handle()))
}

async fn run_session_loop(
    mut rtc: Rtc,
    socket: UdpSocket,
    local_addr: SocketAddr,
    mut vinput: VirtualInput,
    pipeline: Pipeline,
) -> Result<()> {
    let keyframe_req = Arc::new(AtomicBool::new(true));
    // Bounded channel (capacity 2) drops stale frames instead of building latency
    let (frame_tx, mut frame_rx) = mpsc::channel::<EncodedFrame>(2);
    pipeline::spawn(pipeline, Arc::clone(&keyframe_req), frame_tx);

    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut connected = false;
    let mut video_mid: Option<Mid> = None;
    let mut recv_buf = vec![0u8; 65536];

    while rtc.is_alive() {
        // 1. Drain all str0m outputs until it yields a Timeout
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(tx) => {
                    if let Err(e) = socket.send_to(&tx.contents, tx.destination).await {
                        debug!("UDP send failed: {e}");
                    }
                }
                Output::Event(ev) => match ev {
                    Event::IceConnectionStateChange(state) => info!("ICE state: {state:?}"),
                    // ICE and the DTLS handshake are both done: media can flow. The
                    // keyframe made before this moment was discarded, so ask for a new one.
                    Event::Connected => {
                        connected = true;
                        keyframe_req.store(true, Ordering::Release);
                    }
                    Event::MediaAdded(media) if media.kind == MediaKind::Video => {
                        video_mid = Some(media.mid);
                    }
                    Event::KeyframeRequest(_) => keyframe_req.store(true, Ordering::Release),
                    Event::ChannelData(cd) if cd.data.len() <= MAX_INPUT_MSG_BYTES => {
                        match serde_json::from_slice::<InputMsg>(&cd.data) {
                            Ok(msg) => {
                                if let Err(e) = vinput.handle(msg) {
                                    debug!("input injection failed: {e:#}");
                                }
                            }
                            Err(e) => debug!("bad input message: {e}"),
                        }
                    }
                    _ => {}
                },
            }
        };

        // 2. Wait for timeout, incoming UDP packet, or next encoded video frame
        let wake = if connected {
            timeout
        } else {
            timeout.min(deadline)
        };
        let sleep = tokio::time::sleep_until(wake.into());
        tokio::pin!(sleep);

        tokio::select! {
            () = &mut sleep => {
                if !connected && Instant::now() >= deadline {
                    warn!("peer did not connect within {CONNECT_TIMEOUT:?}");
                    break;
                }
                rtc.handle_input(Input::Timeout(Instant::now()))?;
            }
            res = socket.recv_from(&mut recv_buf) => {
                let (n, source) = res?;
                // Any tailnet peer can send us UDP; unparseable packets are ignored, not fatal.
                if let Ok(contents) = (&recv_buf[..n]).try_into() {
                    let recv = Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local_addr,
                        contents,
                    };
                    rtc.handle_input(Input::Receive(Instant::now(), recv))?;
                }
            }
            frame = frame_rx.recv() => {
                // Closed channel means the capture thread died.
                let Some(frame) = frame else { break };
                if !connected {
                    continue;
                }
                if let Some(writer) = video_mid.and_then(|mid| rtc.writer(mid)) {
                    let pt = writer
                        .payload_params()
                        .find(|p| p.spec().codec == Codec::H264)
                        .map(str0m::format::PayloadParams::pt);
                    if let Some(pt) = pt {
                        if let Err(e) = writer.write(
                            pt,
                            Instant::now(),
                            MediaTime::from_90khz(frame.timestamp_90k),
                            frame.annex_b,
                        ) {
                            debug!("video write failed: {e}");
                        }
                    }
                }
            }
        }
    }

    Ok(())
}
