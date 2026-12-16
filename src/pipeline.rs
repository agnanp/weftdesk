use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc::{self, error::TrySendError};
use tracing::warn;

use crate::capture::CaptureBackend;
use crate::encoder::{EncodedFrame, VideoEncoder};

pub const FPS: u32 = 30;

/// Capture -> encode, with the "screen did not change" shortcut.
pub struct Pipeline {
    capture: Box<dyn CaptureBackend>,
    encoder: Box<dyn VideoEncoder>,
    /// Pixels of the last frame the encoder actually accepted.
    last_encoded: Option<Vec<u8>>,
}

impl Pipeline {
    pub fn new(capture: Box<dyn CaptureBackend>, encoder: Box<dyn VideoEncoder>) -> Self {
        Self {
            capture,
            encoder,
            last_encoded: None,
        }
    }

    /// `None` when the screen is unchanged and no keyframe is wanted, so an idle
    /// desktop costs a capture and a memcmp instead of a full encode. The result
    /// may be empty if the encoder itself skipped the frame.
    pub fn next(&mut self, force_keyframe: bool) -> Result<Option<Vec<u8>>> {
        let raw = self.capture.capture_frame()?;
        if !force_keyframe && self.last_encoded.as_deref() == Some(raw.bgra.as_slice()) {
            return Ok(None);
        }
        let out = self.encoder.encode(&raw, force_keyframe)?;
        // An encoder-skipped frame was never sent; keep the old pixels so the
        // same screen is offered again instead of leaving the viewer stale.
        if !out.is_empty() {
            self.last_encoded = Some(raw.bgra);
        }
        Ok(Some(out))
    }
}

/// Runs the pipeline on its own thread (blocking, CPU-bound). The thread ends
/// when the receiver is dropped or capture/encode fails (closing the channel).
pub fn spawn(
    mut pipeline: Pipeline,
    keyframe_req: Arc<AtomicBool>,
    tx: mpsc::Sender<EncodedFrame>,
) {
    std::thread::spawn(move || {
        let start = Instant::now();
        let frame_interval = Duration::from_secs(1) / FPS;

        while !tx.is_closed() {
            let tick = Instant::now();
            let force_keyframe = keyframe_req.swap(false, Ordering::AcqRel);
            match pipeline.next(force_keyframe) {
                Ok(Some(annex_b)) if !annex_b.is_empty() => {
                    let ticks = start.elapsed().as_micros() * 90_000 / 1_000_000;
                    let frame = EncodedFrame {
                        annex_b,
                        timestamp_90k: u64::try_from(ticks).unwrap_or(u64::MAX),
                    };
                    if !publish(&tx, frame, &keyframe_req) {
                        return;
                    }
                }
                // The encoder skipped the keyframe we asked for: ask again.
                Ok(Some(_)) if force_keyframe => keyframe_req.store(true, Ordering::Release),
                Ok(_) => {}
                Err(e) => {
                    warn!("capture/encode failed, stopping: {e:#}");
                    return;
                }
            }

            if let Some(rem) = frame_interval.checked_sub(tick.elapsed()) {
                std::thread::sleep(rem);
            }
        }
    });
}

/// Stale frames are dropped to bound latency, but a dropped P-frame corrupts the
/// stream until the next keyframe, so a drop requests one. `false` = receiver gone.
fn publish(
    tx: &mpsc::Sender<EncodedFrame>,
    frame: EncodedFrame,
    keyframe_req: &AtomicBool,
) -> bool {
    match tx.try_send(frame) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            keyframe_req.store(true, Ordering::Release);
            true
        }
        Err(TrySendError::Closed(_)) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU8, AtomicUsize};

    use super::*;
    use crate::capture::RawFrame;

    struct FakeCapture(Arc<AtomicU8>);
    impl CaptureBackend for FakeCapture {
        fn capture_frame(&mut self) -> Result<RawFrame> {
            Ok(RawFrame {
                width: 2,
                height: 2,
                bgra: vec![self.0.load(Ordering::Relaxed); 16],
            })
        }
    }

    struct FakeEncoder {
        calls: Arc<AtomicUsize>,
        skip: Arc<AtomicBool>,
    }
    impl VideoEncoder for FakeEncoder {
        fn encode(&mut self, _: &RawFrame, _: bool) -> Result<Vec<u8>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(if self.skip.load(Ordering::Relaxed) {
                vec![]
            } else {
                vec![1]
            })
        }
    }

    struct Rig {
        pipeline: Pipeline,
        screen: Arc<AtomicU8>,
        calls: Arc<AtomicUsize>,
        skip: Arc<AtomicBool>,
    }

    fn rig() -> Rig {
        let screen = Arc::new(AtomicU8::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let skip = Arc::new(AtomicBool::new(false));
        let pipeline = Pipeline::new(
            Box::new(FakeCapture(Arc::clone(&screen))),
            Box::new(FakeEncoder {
                calls: Arc::clone(&calls),
                skip: Arc::clone(&skip),
            }),
        );
        Rig {
            pipeline,
            screen,
            calls,
            skip,
        }
    }

    fn calls(r: &Rig) -> usize {
        r.calls.load(Ordering::Relaxed)
    }

    #[test]
    fn static_screen_is_encoded_once_until_a_keyframe_is_requested() {
        let mut r = rig();
        assert!(r.pipeline.next(false).unwrap().is_some());
        assert!(r.pipeline.next(false).unwrap().is_none());
        assert!(r.pipeline.next(false).unwrap().is_none());
        assert_eq!(calls(&r), 1);

        assert!(r.pipeline.next(true).unwrap().is_some());
        assert_eq!(calls(&r), 2);
    }

    #[test]
    fn changed_screen_is_encoded() {
        let mut r = rig();
        r.pipeline.next(false).unwrap();
        r.screen.store(7, Ordering::Relaxed);
        assert!(r.pipeline.next(false).unwrap().is_some());
        assert_eq!(calls(&r), 2);
    }

    #[test]
    fn frame_the_encoder_skipped_is_offered_again() {
        let mut r = rig();
        r.skip.store(true, Ordering::Relaxed);
        assert_eq!(r.pipeline.next(false).unwrap(), Some(vec![]));
        r.skip.store(false, Ordering::Relaxed);
        assert_eq!(
            r.pipeline.next(false).unwrap(),
            Some(vec![1]),
            "same pixels, still unsent"
        );
    }

    fn frame() -> EncodedFrame {
        EncodedFrame {
            annex_b: vec![1],
            timestamp_90k: 0,
        }
    }

    #[test]
    fn dropping_a_frame_requests_a_keyframe() {
        let (tx, _rx) = mpsc::channel(1);
        let kf = AtomicBool::new(false);
        assert!(publish(&tx, frame(), &kf));
        assert!(!kf.load(Ordering::Relaxed));
        assert!(
            publish(&tx, frame(), &kf),
            "channel full: dropped, but keep going"
        );
        assert!(kf.load(Ordering::Relaxed));
    }

    #[test]
    fn closed_receiver_stops_the_thread() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        assert!(!publish(&tx, frame(), &AtomicBool::new(false)));
    }
}
