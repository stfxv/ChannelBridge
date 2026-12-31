/// A complete stereo frame can be published using one atomic u64 operation.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StereoFrame {
    pub left: f32,
    pub right: f32,
}

const _: () = assert!(size_of::<StereoFrame>() == size_of::<[f32; 2]>());
const _: () = assert!(align_of::<StereoFrame>() == align_of::<f32>());

impl StereoFrame {
    pub const SILENCE: Self = Self {
        left: 0.0,
        right: 0.0,
    };

    #[must_use]
    pub fn new(left: f32, right: f32) -> Self {
        Self {
            left: finite(left),
            right: finite(right),
        }
    }

    pub(crate) fn pack(self) -> u64 {
        u64::from(self.left.to_bits()) | (u64::from(self.right.to_bits()) << 32)
    }

    pub(crate) fn unpack(bits: u64) -> Self {
        Self {
            left: f32::from_bits(bits as u32),
            right: f32::from_bits((bits >> 32) as u32),
        }
    }
}

#[must_use]
pub fn finite(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

/// One channel of a buffer whose frames hold `stride` samples each.
#[derive(Clone, Copy, Debug)]
pub struct Channel<'buffer> {
    samples: &'buffer [f32],
    stride: usize,
}

impl<'buffer> Channel<'buffer> {
    /// `samples` starts with the channel's first sample. Returns `None` for a zero stride.
    #[must_use]
    pub fn new(samples: &'buffer [f32], stride: usize) -> Option<Self> {
        (stride != 0).then_some(Self { samples, stride })
    }

    pub fn iter(self) -> impl Iterator<Item = f32> {
        self.samples.iter().step_by(self.stride).copied()
    }
}

/// A nonnegative frame index exactly representable by the HAL's `f64`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FramePosition(u64);

impl FramePosition {
    pub const MAX_EXACT: u64 = (1_u64 << 53) - 1;

    /// Floors a finite sample time in `0..=MAX_EXACT`.
    /// Returns `None` for negative, non-finite, or larger values.
    #[must_use]
    pub fn from_sample_time(time: f64) -> Option<Self> {
        if !time.is_finite() || time < 0.0 || time > Self::MAX_EXACT as f64 {
            return None;
        }
        Some(Self(time.floor() as u64))
    }

    /// Returns `None` above `MAX_EXACT`, even if a larger integer happens
    /// to be representable as an `f64`.
    #[must_use]
    pub fn from_integer(time: u64) -> Option<Self> {
        (time <= Self::MAX_EXACT).then_some(Self(time))
    }

    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_positions_use_the_same_integer_policy() {
        assert_eq!(
            FramePosition::from_sample_time(128.25),
            FramePosition::from_sample_time(128.5)
        );
        for invalid in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -0.1,
            (1_u64 << 53) as f64,
        ] {
            assert!(FramePosition::from_sample_time(invalid).is_none());
        }
    }

    #[test]
    fn stereo_pair_round_trips_without_loss() {
        let frame = StereoFrame::new(-0.5, 1.0 / 16_777_216.0);
        assert_eq!(StereoFrame::unpack(frame.pack()), frame);
        assert_eq!(
            StereoFrame::new(f32::NAN, f32::INFINITY),
            StereoFrame::SILENCE
        );
    }

    #[test]
    fn a_channel_reads_every_frame_of_an_interleaved_buffer() {
        let interleaved = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
        let channel = |index: usize| -> Vec<f32> {
            Channel::new(&interleaved[index..], 2)
                .expect("the stride is not zero")
                .iter()
                .collect()
        };
        assert_eq!(channel(0), [0.1, 0.3, 0.5]);
        assert_eq!(channel(1), [0.2, 0.4, 0.6]);
        assert!(Channel::new(&interleaved, 0).is_none());
    }
}
