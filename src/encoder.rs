use anyhow::{Result, ensure};
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode};
use openh264::formats::{BgraSliceU8, YUVBuffer, YUVSource};

use crate::capture::RawFrame;

pub struct EncodedFrame {
    pub annex_b: Vec<u8>,
    /// 90 kHz RTP clock; `u64` so it never wraps within a session.
    pub timestamp_90k: u64,
}

pub trait VideoEncoder: Send {
    /// Returns an Annex-B bitstream; empty when the encoder skipped the frame.
    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<Vec<u8>>;
}

pub struct OpenH264Encoder {
    encoder: Encoder,
    /// Reused between frames; reallocated only when the resolution changes.
    yuv: Option<YUVBuffer>,
}

impl OpenH264Encoder {
    pub fn new(bitrate_bps: u32, fps: f32) -> Result<Self> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps))
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(true);

        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)?;
        Ok(Self { encoder, yuv: None })
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<Vec<u8>> {
        let dims = (
            usize::try_from(frame.width)?,
            usize::try_from(frame.height)?,
        );
        // The openh264 wrappers panic on bad sizes; reject them as errors instead.
        ensure!(
            dims.0 % 2 == 0 && dims.1 % 2 == 0,
            "frame size {dims:?} must be even"
        );
        ensure!(
            frame.bgra.len() == dims.0 * dims.1 * 4,
            "frame buffer does not match {dims:?}"
        );

        if force_keyframe {
            self.encoder.force_intra_frame();
        }

        if self.yuv.as_ref().map(YUVSource::dimensions) != Some(dims) {
            self.yuv = None;
        }
        let yuv = self
            .yuv
            .get_or_insert_with(|| YUVBuffer::new(dims.0, dims.1));
        yuv.read_bgra8(BgraSliceU8::new(&frame.bgra, dims));

        // The encoder re-initialises itself (new SPS/PPS + keyframe) on a resolution change.
        Ok(self.encoder.encode(yuv)?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gray(w: u32, h: u32) -> RawFrame {
        RawFrame {
            width: w,
            height: h,
            bgra: vec![128; (w * h * 4) as usize],
        }
    }

    const START_CODE: [u8; 4] = [0, 0, 0, 1];

    #[test]
    fn first_frame_is_annex_b_keyframe() {
        let mut enc = OpenH264Encoder::new(1_000_000, 30.0).unwrap();
        let out = enc.encode(&gray(64, 64), true).unwrap();
        assert_eq!(out[..4], START_CODE, "Annex-B start code");
    }

    #[test]
    fn survives_a_resolution_change() {
        let mut enc = OpenH264Encoder::new(1_000_000, 30.0).unwrap();
        enc.encode(&gray(64, 64), true).unwrap();
        let out = enc.encode(&gray(128, 64), false).unwrap();
        assert_eq!(out[..4], START_CODE);
    }

    #[test]
    fn odd_or_mismatched_frames_are_errors_not_panics() {
        let mut enc = OpenH264Encoder::new(1_000_000, 30.0).unwrap();
        assert!(enc.encode(&gray(63, 64), false).is_err());
        let short = RawFrame {
            width: 64,
            height: 64,
            bgra: vec![0; 10],
        };
        assert!(enc.encode(&short, false).is_err());
    }
}
