//! The state that the windows show for one input. Nobody sets a gain with it, because the mixer of the
//! audio interface shows levels.
use crate::view::AudioView;
use crate::view::InputLevel;

/// Ordered from nothing to too much. Every state but `NoData` looks back over the last three
/// seconds, so a short sound stays readable and a pause in speech does not flicker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lamp {
    /// No callback brought this input lately, or no session is open.
    NoData,
    /// Data arrives, but nothing in it is as loud as a voice.
    Quiet,
    Voice,
    /// Too loud for the converter. A lower level is never too loud, because samples pass unchanged.
    Clipped,
}

/// The quietest peak that counts as a voice. A choice, not measured: speech with a usable gain peaks
/// well above it, and the noise of a quiet room below it.
const VOICE_DBFS: f32 = -40.0;
/// Just below full scale. The largest positive sample of a converter is one step below 0 dBFS, which
/// is less than 0.001 dB at 16 bits. The rest is a choice, for converters that saturate earlier.
const CLIPPED_DBFS: f32 = -0.1;

impl Lamp {
    /// Every state, in ascending order.
    pub const ALL: [Self; 4] = [Self::NoData, Self::Quiet, Self::Voice, Self::Clipped];

    /// The lamp of a channel, counted from one. A channel without a level has no data.
    #[must_use]
    pub fn of_channel(audio: Option<&AudioView>, channel: u32) -> Self {
        audio
            .and_then(|audio| audio.levels.iter().find(|level| level.channel == channel))
            .map_or(Self::NoData, Self::of)
    }

    /// The held peak alone decides. The current one jumps from callback to callback.
    #[must_use]
    pub fn of(level: &InputLevel) -> Self {
        let reaches = |limit| level.held_dbfs.is_some_and(|peak| peak >= limit);
        if !level.fresh {
            Self::NoData
        } else if reaches(CLIPPED_DBFS) {
            Self::Clipped
        } else if reaches(VOICE_DBFS) {
            Self::Voice
        } else {
            Self::Quiet
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view;

    fn level(held_dbfs: Option<f32>) -> InputLevel {
        InputLevel {
            channel: 9,
            fresh: true,
            current_dbfs: None,
            held_dbfs,
        }
    }

    #[test]
    fn each_limit_belongs_to_the_louder_state() {
        for (held, lamp) in [
            (None, Lamp::Quiet),
            (Some(VOICE_DBFS - 0.1), Lamp::Quiet),
            (Some(VOICE_DBFS), Lamp::Voice),
            (Some(CLIPPED_DBFS - 0.1), Lamp::Voice),
            (Some(CLIPPED_DBFS), Lamp::Clipped),
            // A device with float samples can exceed full scale.
            (Some(3.0), Lamp::Clipped),
        ] {
            assert_eq!(Lamp::of(&level(held)), lamp, "{held:?}");
        }
    }

    #[test]
    fn the_largest_sample_of_every_converter_counts_as_clipped() {
        for bits in [16, 20, 24, 32] {
            let steps = 2_f64.powi(bits - 1);
            let largest = view::dbfs(((steps - 1.0) / steps) as f32);
            assert_eq!(Lamp::of(&level(largest)), Lamp::Clipped, "{bits} bits");
        }
    }

    #[test]
    fn the_current_peak_does_not_move_the_lamp() {
        let mut speech = level(Some(-20.0));
        for current in [None, Some(-60.0), Some(-20.0)] {
            speech.current_dbfs = current;
            assert_eq!(Lamp::of(&speech), Lamp::Voice);
        }
    }

    #[test]
    fn stale_and_missing_levels_show_no_data_and_never_an_old_peak() {
        let mut audio = AudioView {
            physical_inputs: vec![],
            virtual_rate: 48000,
            virtual_bits: 32,
            levels: vec![level(Some(0.0))],
        };
        assert_eq!(Lamp::of_channel(Some(&audio), 9), Lamp::Clipped);
        assert_eq!(Lamp::of_channel(Some(&audio), 16), Lamp::NoData);
        assert_eq!(Lamp::of_channel(None, 9), Lamp::NoData);
        audio.levels[0].fresh = false;
        assert_eq!(Lamp::of_channel(Some(&audio), 9), Lamp::NoData);
    }

    #[test]
    fn all_states_are_listed_in_ascending_order() {
        assert!(Lamp::ALL.is_sorted());
        for (index, lamp) in Lamp::ALL.into_iter().enumerate() {
            assert_eq!(lamp as usize, index);
        }
    }
}
