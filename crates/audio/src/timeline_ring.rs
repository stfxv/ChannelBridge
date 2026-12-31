//! Timestamp-addressed virtual-driver storage, independent of any reader cursor.
//! Every slot field is atomic: a sequence check alone would not make plain
//! floating-point loads/stores safe under concurrent HAL callbacks.
use crate::{FramePosition, StereoFrame};
#[cfg(feature = "model-check")]
use loom::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(not(feature = "model-check"))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Two words per frame, so that a period of audio stays small in the cache.
struct Slot {
    /// Names the frame and the generation of the samples. Zero while they change.
    tag: AtomicU64,
    stereo: AtomicU64,
}

impl Slot {
    #[must_use]
    fn new() -> Self {
        Self {
            tag: AtomicU64::new(0),
            stereo: AtomicU64::new(0),
        }
    }

    /// Writers take turns, and `tag` is not zero.
    fn write(&self, tag: u64, value: StereoFrame) {
        self.tag.store(0, Ordering::Relaxed);
        // If a reader observes these samples, its acquire load also observes the zero tag. The
        // second look at the tag cannot then accept the previous one with newly written data.
        self.stereo.store(
            StereoFrame::new(value.left, value.right).pack(),
            Ordering::Release,
        );
        self.tag.store(tag, Ordering::Release);
    }

    #[must_use]
    fn read(&self, tag: u64) -> Option<StereoFrame> {
        if self.tag.load(Ordering::Acquire) != tag {
            return None;
        }
        let stereo = self.stereo.load(Ordering::Acquire);
        (self.tag.load(Ordering::Relaxed) == tag).then(|| StereoFrame::unpack(stereo))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[must_use]
pub struct Transfer {
    pub valid: usize,
    pub missing: usize,
}

pub struct TimelineRing {
    slots: Vec<Slot>,
    /// Bits of a tag that count how often the time line went around the ring. The generation has
    /// the others. A ring of 65,536 frames leaves 27 bits for it.
    lap_bits: u32,
    writing: AtomicBool,
}

impl TimelineRing {
    /// Allocation belongs to initialization, never a HAL I/O callback.
    /// Returns `None` outside `1..=1_048_576` frames or if storage reservation fails.
    #[must_use]
    pub fn new(capacity_frames: usize) -> Option<Self> {
        if capacity_frames == 0 || capacity_frames > 1_048_576 {
            return None;
        }
        let mut slots = Vec::new();
        slots.try_reserve_exact(capacity_frames).ok()?;
        slots.extend((0..capacity_frames).map(|_| Slot::new()));
        let last_lap = FramePosition::MAX_EXACT / capacity_frames as u64;
        Some(Self {
            slots,
            lap_bits: u64::BITS - last_lap.leading_zeros(),
            writing: AtomicBool::new(false),
        })
    }

    /// The slots from `start` on with their tags, at most `count` and never past the last frame of
    /// the time line. Empty for a generation that no tag can hold.
    fn frames(
        &self,
        generation: u64,
        start: FramePosition,
        count: usize,
    ) -> impl Iterator<Item = (&Slot, u64)> {
        let capacity = self.slots.len() as u64;
        let representable = generation != 0 && generation >> (u64::BITS - self.lap_bits) == 0;
        let rest = FramePosition::MAX_EXACT - start.get() + 1;
        let count = if representable {
            rest.min(count as u64) as usize
        } else {
            0
        };
        let tag = (generation << self.lap_bits) | (start.get() / capacity);
        let index = (start.get() % capacity) as usize;
        let first = self.slots[index..].iter().map(move |slot| (slot, tag));
        let laps = (1_u64..).flat_map(move |lap| {
            self.slots
                .iter()
                .map(move |slot| (slot, tag.wrapping_add(lap)))
        });
        first.chain(laps).take(count)
    }

    /// Writes nothing if the audio is longer than the ring, or while another write runs.
    pub fn write(&self, generation: u64, start: FramePosition, audio: &[StereoFrame]) -> Transfer {
        let mut valid = 0;
        if audio.len() <= self.slots.len() && !self.writing.swap(true, Ordering::Acquire) {
            for ((slot, tag), value) in self.frames(generation, start, audio.len()).zip(audio) {
                slot.write(tag, *value);
                valid += 1;
            }
            self.writing.store(false, Ordering::Release);
        }
        Transfer {
            valid,
            missing: audio.len() - valid,
        }
    }

    pub fn read(
        &self,
        generation: u64,
        start: FramePosition,
        audio: &mut [StereoFrame],
    ) -> Transfer {
        audio.fill(StereoFrame::SILENCE);
        let mut valid = 0;
        let frames = self.frames(generation, start, audio.len());
        for ((slot, tag), out) in frames.zip(audio.iter_mut()) {
            if let Some(value) = slot.read(tag) {
                *out = value;
                valid += 1;
            }
        }
        Transfer {
            valid,
            missing: audio.len() - valid,
        }
    }
}

#[cfg(all(test, not(feature = "model-check")))]
mod tests {
    use super::*;

    fn at(frame: u64) -> FramePosition {
        FramePosition::from_integer(frame)
            .expect("fixture frame index is within the representable timeline range")
    }
    fn tone() -> StereoFrame {
        StereoFrame::new(0.25, -0.5)
    }

    #[test]
    fn shortage_preserves_available_frames_and_other_readers() {
        let ring =
            TimelineRing::new(512).expect("fixture timeline capacity is a nonzero power of two");
        assert_eq!(ring.write(1, at(128), &[tone(); 255]).valid, 255);
        let mut out = [StereoFrame::SILENCE; 256];
        assert_eq!(
            ring.read(1, at(128), &mut out),
            Transfer {
                valid: 255,
                missing: 1
            }
        );
        assert_eq!(out[0], tone());
        assert_eq!(out[254], tone());
        assert_eq!(out[255], StereoFrame::SILENCE);
        let _ = ring.read(1, at(400), &mut out);
        assert_eq!(ring.read(1, at(128), &mut out).valid, 255);
    }

    #[test]
    fn fractional_timestamps_do_not_spuriously_mute() {
        let ring =
            TimelineRing::new(512).expect("fixture timeline capacity is a nonzero power of two");
        let _ = ring.write(
            1,
            FramePosition::from_sample_time(128.25)
                .expect("fixture sample time is finite, nonnegative and within the timeline range"),
            &[tone(); 256],
        );
        let mut out = [StereoFrame::SILENCE; 256];
        assert_eq!(
            ring.read(
                1,
                FramePosition::from_sample_time(128.5).expect(
                    "fixture sample time is finite, nonnegative and within the timeline range"
                ),
                &mut out
            )
            .missing,
            0
        );
    }

    #[test]
    fn wrap_and_restart_do_not_read_stale_audio() {
        let pattern = [tone(), StereoFrame::SILENCE, StereoFrame::SILENCE, tone()];
        for capacity in [3, 4] {
            let ring = TimelineRing::new(capacity)
                .expect("both positive fixture capacities fit within the ring limit");
            let start = FramePosition::MAX_EXACT - (2 * capacity) as u64;
            let next = start + capacity as u64;
            let input = &pattern[..capacity];
            let mut output = vec![StereoFrame::SILENCE; capacity];
            assert_eq!(ring.write(1, at(start), input).valid, capacity);
            assert_eq!(ring.read(1, at(start), &mut output).valid, capacity);
            assert_eq!(output, input);
            assert_eq!(ring.read(2, at(start), &mut output).valid, 0);
            assert_eq!(ring.write(1, at(next), input).valid, capacity);
            assert_eq!(ring.read(1, at(start), &mut output).valid, 0);
            assert_eq!(ring.read(1, at(next), &mut output).valid, capacity);
        }
    }

    #[test]
    fn a_generation_without_a_tag_stores_nothing() {
        let ring = TimelineRing::new(65_536).expect("fixture capacity is within the ring limit");
        let mut out = [StereoFrame::SILENCE];
        for (generation, valid) in [
            (0, 0),
            (1, 1),
            ((1 << 27) - 1, 1),
            (1 << 27, 0),
            (u64::MAX, 0),
        ] {
            assert_eq!(ring.write(generation, at(7), &[tone()]).valid, valid);
            assert_eq!(ring.read(generation, at(7), &mut out).valid, valid);
        }
    }

    #[test]
    fn readers_cannot_observe_torn_stereo_frames() {
        use std::sync::Arc;
        let ring = Arc::new(
            TimelineRing::new(64).expect("fixture timeline capacity is a nonzero power of two"),
        );
        std::thread::scope(|scope| {
            for writer in 0..2 {
                let ring = ring.clone();
                scope.spawn(move || {
                    for n in 0..40_000 {
                        let v = (n + writer * 40_000 + 1) as f32;
                        let _ = ring.write(1, at(0), &[StereoFrame::new(v, -v)]);
                    }
                });
            }
            for _ in 0..2 {
                let ring = ring.clone();
                scope.spawn(move || {
                    for _ in 0..40_000 {
                        let mut out = [StereoFrame::SILENCE];
                        if ring.read(1, at(0), &mut out).valid == 1 {
                            assert_eq!(out[0].left, -out[0].right);
                        }
                    }
                });
            }
        });
    }
}

#[cfg(all(test, feature = "model-check"))]
mod model_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::thread;

    #[test]
    fn publication_never_mixes_old_tags_with_new_samples() {
        let mut model = loom::model::Builder::new();
        model.preemption_bound = Some(2);
        model.check(|| {
            let slot = Arc::new(Slot::new());
            slot.write(3, StereoFrame::new(1.0, -1.0));
            let writer_slot = slot.clone();
            let writer = thread::spawn(move || {
                writer_slot.write(7, StereoFrame::new(2.0, -2.0));
            });
            let reader_slot = slot.clone();
            let reader = thread::spawn(move || {
                if let Some(frame) = reader_slot.read(3) {
                    assert_eq!(frame, StereoFrame::new(1.0, -1.0));
                }
            });
            writer
                .join()
                .expect("fixture worker completes without panic");
            reader
                .join()
                .expect("fixture worker completes without panic");
        });
    }
}
