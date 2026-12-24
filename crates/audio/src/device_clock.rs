//! The virtual device's clock, derived from the monotonic host clock.
//!
//! The HAL knows a device's clock only by its zero timestamps, one per period. So the clock is a
//! chain of segments that meet at period boundaries, each with one speed. A new speed starts at
//! the next boundary. That boundary is the same in both segments, so a timestamp that the HAL has
//! already seen never changes. `verification/Clock.lean` proves this for a change that takes no
//! time. A thread that lost the CPU for a whole period between its look at the time and
//! `SharedClock::publish` would break it. A period lasts 341 ms at 48 kHz and 21 ms at 768 kHz.
#[cfg(feature = "model-check")]
use loom::sync::atomic::{AtomicU64, Ordering, fence};
#[cfg(not(feature = "model-check"))]
use std::sync::atomic::{AtomicU64, Ordering, fence};

const BILLION: i64 = 1_000_000_000;
/// The largest speed offset that a clock accepts, in parts per billion.
pub const MAXIMUM_OFFSET_PPB: i32 = 2_000_000;

/// A stretch of the clock with one speed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Segment {
    /// The boundary where the segment starts, as a frame index and a host time.
    frame: u64,
    ticks: u64,
    offset_ppb: i32,
}

/// No accumulated floating-point increments and no dependency on poll frequency.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceClock {
    ticks_per_second: u64,
    sample_rate: u32,
    period_frames: u32,
    seed: u64,
    current: Segment,
    /// Takes over at its start. Equal to `current` when no change is due.
    next: Segment,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ZeroTimestamp {
    pub sample_frame: u64,
    pub host_ticks: u64,
    pub seed: u64,
}

impl DeviceClock {
    /// Returns `None` if the tick frequency, sample rate, period, or seed is zero.
    /// `anchor_ticks` and subsequent timestamps use the same monotonic clock.
    #[must_use]
    pub fn new(
        anchor_ticks: u64,
        ticks_per_second: u64,
        sample_rate: u32,
        period_frames: u32,
        seed: u64,
    ) -> Option<Self> {
        if ticks_per_second == 0 || sample_rate == 0 || period_frames == 0 || seed == 0 {
            return None;
        }
        let segment = Segment {
            ticks: anchor_ticks,
            ..Segment::default()
        };
        Some(Self {
            ticks_per_second,
            sample_rate,
            period_frames,
            seed,
            current: segment,
            next: segment,
        })
    }

    #[must_use]
    fn segment_at(&self, now_ticks: u64) -> Segment {
        if now_ticks >= self.next.ticks {
            self.next
        } else {
            self.current
        }
    }

    /// The host time that `periods` whole periods last in a segment, rounded down.
    #[must_use]
    fn period_ticks(&self, segment: Segment, periods: u64) -> Option<u64> {
        let speed = u128::try_from(BILLION + i64::from(segment.offset_ppb)).ok()?;
        let ticks = (u128::from(periods) * u128::from(self.period_frames))
            .checked_mul(u128::from(self.ticks_per_second) * BILLION as u128)?
            / (u128::from(self.sample_rate) * speed);
        u64::try_from(ticks).ok()
    }

    /// How many whole periods of a segment have passed.
    #[must_use]
    fn periods(&self, segment: Segment, now_ticks: u64) -> Option<u64> {
        let speed = u128::try_from(BILLION + i64::from(segment.offset_ppb)).ok()?;
        let elapsed = u128::from(now_ticks.checked_sub(segment.ticks)?);
        let periods = elapsed.checked_mul(u128::from(self.sample_rate) * speed)?
            / (u128::from(self.ticks_per_second)
                * BILLION as u128
                * u128::from(self.period_frames));
        u64::try_from(periods).ok()
    }

    /// Returns the latest complete period at or before `now_ticks`.
    /// Returns `None` before the anchor or if the result overflows `u64`.
    #[must_use]
    pub fn timestamp(self, now_ticks: u64) -> Option<ZeroTimestamp> {
        let segment = self.segment_at(now_ticks);
        let periods = self.periods(segment, now_ticks)?;
        let (sample_frame, host_ticks) = self.boundary(segment, periods)?;
        Some(ZeroTimestamp {
            sample_frame,
            host_ticks,
            seed: self.seed,
        })
    }

    #[must_use]
    fn boundary(&self, segment: Segment, periods: u64) -> Option<(u64, u64)> {
        let frames = periods.checked_mul(u64::from(self.period_frames))?;
        Some((
            segment.frame.checked_add(frames)?,
            segment
                .ticks
                .checked_add(self.period_ticks(segment, periods)?)?,
        ))
    }

    /// Runs the clock at `1 + offset_ppb / 1e9` times its nominal rate from the next period
    /// boundary on. Returns `None` before the anchor, on an overflow, or if the offset is larger
    /// than `MAXIMUM_OFFSET_PPB`.
    #[must_use]
    pub fn steer(self, now_ticks: u64, offset_ppb: i32) -> Option<Self> {
        if offset_ppb.unsigned_abs() > MAXIMUM_OFFSET_PPB.unsigned_abs() {
            return None;
        }
        let current = self.segment_at(now_ticks);
        let periods = self.periods(current, now_ticks)?.checked_add(1)?;
        let (frame, ticks) = self.boundary(current, periods)?;
        Some(Self {
            current,
            next: Segment {
                frame,
                ticks,
                offset_ppb,
            },
            ..self
        })
    }

    /// The offset last asked for.
    #[must_use]
    pub fn offset_ppb(&self) -> i32 {
        self.next.offset_ppb
    }

    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

const WORDS: usize = 9;
const COPIES: u64 = 4;

/// Hands the clock from control calls to I/O threads. A reader never waits: a writer fills
/// another copy and then points to it. Writers must take turns.
pub struct SharedClock {
    copies: [[AtomicU64; WORDS]; COPIES as usize],
    /// Counts the clocks published. The latest one is in the copy with this index, modulo `COPIES`.
    published: AtomicU64,
}

impl SharedClock {
    #[must_use]
    pub fn new(clock: DeviceClock) -> Self {
        let words = Self::words(clock);
        Self {
            copies: std::array::from_fn(|_| {
                std::array::from_fn(|word| AtomicU64::new(words[word]))
            }),
            published: AtomicU64::new(0),
        }
    }

    #[must_use]
    fn words(clock: DeviceClock) -> [u64; WORDS] {
        let segment = |segment: Segment| {
            [
                segment.frame,
                segment.ticks,
                u64::from(segment.offset_ppb as u32),
            ]
        };
        let [current_frame, current_ticks, current_offset] = segment(clock.current);
        let [next_frame, next_ticks, next_offset] = segment(clock.next);
        [
            clock.ticks_per_second,
            u64::from(clock.sample_rate) << 32 | u64::from(clock.period_frames),
            clock.seed,
            current_frame,
            current_ticks,
            current_offset,
            next_frame,
            next_ticks,
            next_offset,
        ]
    }

    pub fn publish(&self, clock: DeviceClock) {
        let next = self.published.load(Ordering::Relaxed).wrapping_add(1);
        // A reader that sees a word written below also sees every earlier publication, and then
        // knows that its copy was reused.
        fence(Ordering::Release);
        for (slot, word) in self.copies[(next % COPIES) as usize]
            .iter()
            .zip(Self::words(clock))
        {
            slot.store(word, Ordering::Relaxed);
        }
        self.published.store(next, Ordering::Release);
    }

    /// Returns `None` only if `COPIES - 1` publications overtook the call.
    #[must_use]
    pub fn load(&self) -> Option<DeviceClock> {
        let published = self.published.load(Ordering::Acquire);
        let copy = &self.copies[(published % COPIES) as usize];
        let words: [u64; WORDS] = std::array::from_fn(|word| copy[word].load(Ordering::Relaxed));
        fence(Ordering::Acquire);
        if self
            .published
            .load(Ordering::Relaxed)
            .wrapping_sub(published)
            >= COPIES - 1
        {
            return None;
        }
        let [
            ticks_per_second,
            rates,
            seed,
            current_frame,
            current_ticks,
            current_offset,
            next_frame,
            next_ticks,
            next_offset,
        ] = words;
        let segment = |frame, ticks, offset| Segment {
            frame,
            ticks,
            offset_ppb: offset as i32,
        };
        Some(DeviceClock {
            ticks_per_second,
            sample_rate: (rates >> 32) as u32,
            period_frames: rates as u32,
            seed,
            current: segment(current_frame, current_ticks, current_offset),
            next: segment(next_frame, next_ticks, next_offset),
        })
    }
}

#[cfg(all(test, not(feature = "model-check")))]
mod tests {
    use super::*;

    #[test]
    fn delayed_poll_catches_up_in_one_call() {
        let clock = DeviceClock::new(100, 24_000_000, 48_000, 512, 7)
            .expect("fixture clock frequency, sample rate, period and seed are nonzero");
        let t = clock
            .timestamp(100 + 24_000_000 * 900)
            .expect("fixture time follows the anchor and fits the timestamp range");
        assert_eq!(t.sample_frame, 43_200_000 / 512 * 512);
        assert_eq!(t.seed, 7);
        assert!(clock.timestamp(99).is_none());
    }

    #[test]
    fn eight_hours_do_not_accumulate_drift() {
        for rate in [8_000, 32_000, 44_100, 48_000, 96_000, 192_000, 768_000] {
            let clock = DeviceClock::new(1234, 1_000_000_000, rate, 512, 1)
                .expect("fixture clock frequency, sample rate, period and seed are nonzero");
            let now = 1234 + 28_800 * 1_000_000_000;
            let t = clock
                .timestamp(now)
                .expect("fixture time follows the anchor and fits the timestamp range");
            let expected = u64::from(rate) * 28_800;
            assert!(t.sample_frame <= expected && expected - t.sample_frame < 512);
            assert!(t.host_ticks <= now);
            assert!(now - t.host_ticks <= 512 * 1_000_000_000 / u64::from(rate) + 1);
        }
    }

    #[test]
    fn invalid_clock_configuration_is_rejected() {
        assert!(DeviceClock::new(0, 0, 48_000, 512, 1).is_none());
        assert!(DeviceClock::new(0, 1, 0, 512, 1).is_none());
        assert!(DeviceClock::new(0, 1, 48_000, 0, 1).is_none());
        assert!(DeviceClock::new(0, 1, 48_000, 512, 0).is_none());
    }

    const RATE: u32 = 48_000;
    const PERIOD: u32 = 16_384;
    const TICKS: u64 = 24_000_000;

    fn clock() -> DeviceClock {
        DeviceClock::new(100, TICKS, RATE, PERIOD, 7).expect("fixture clock parameters are nonzero")
    }

    #[test]
    fn a_new_speed_never_moves_a_timestamp_that_the_hal_has_seen() {
        let offsets = [
            0,
            20_000,
            MAXIMUM_OFFSET_PPB,
            -MAXIMUM_OFFSET_PPB,
            -1,
            950_123,
        ];
        let mut clock = clock();
        let mut now = 100;
        let mut last = clock.timestamp(now).expect("the clock started");
        for step in 0..100_000_u64 {
            // From three calls per period to a pause of seven periods.
            now += [2_730_667, 77, 8_192_000, 60_000_000][step as usize % 4];
            let before = clock.timestamp(now).expect("the clock started");
            clock = clock
                .steer(now, offsets[(step / 3) as usize % offsets.len()])
                .expect("every fixture offset is within the limit");
            assert_eq!(clock.timestamp(now), Some(before), "step {step}");
            assert!(before.host_ticks <= now);
            assert_eq!(before.sample_frame % u64::from(PERIOD), 0);
            let frames = before.sample_frame - last.sample_frame;
            let ticks = before.host_ticks - last.host_ticks;
            let nominal = frames * TICKS / u64::from(RATE);
            assert!(ticks.abs_diff(nominal) <= nominal / 499 + frames / u64::from(PERIOD));
            last = before;
        }
    }

    #[test]
    fn the_speed_changes_at_the_next_boundary_and_is_exact_for_eight_hours() {
        let boundary = 100 + u64::from(PERIOD) * TICKS / u64::from(RATE);
        let steered = clock()
            .steer(5_000_000, 1_000_000)
            .expect("the offset is within the limit");
        assert_eq!(steered.offset_ppb(), 1_000_000);
        let at = steered.timestamp(boundary).expect("the clock started");
        assert_eq!(at.sample_frame, u64::from(PERIOD));
        assert_eq!(at.host_ticks, boundary);
        let later = steered
            .timestamp(boundary + 28_800 * TICKS)
            .expect("the clock started");
        let expected = u64::from(PERIOD) + 28_800 * 48_048;
        assert!(later.sample_frame <= expected);
        assert!(expected - later.sample_frame < u64::from(PERIOD));
    }

    #[test]
    fn an_offset_outside_the_limit_is_rejected() {
        for offset in [MAXIMUM_OFFSET_PPB + 1, i32::MIN, i32::MAX] {
            assert!(clock().steer(200, offset).is_none());
        }
        assert!(clock().steer(99, 0).is_none());
    }

    #[test]
    fn a_shared_clock_keeps_every_field() {
        let steered = clock()
            .steer(5_000_000, -1_234_567)
            .and_then(|clock| clock.steer(50_000_000, 7))
            .expect("both offsets are within the limit");
        let shared = SharedClock::new(clock());
        assert_eq!(shared.load(), Some(clock()));
        for _ in 0..9 {
            shared.publish(steered);
            assert_eq!(shared.load(), Some(steered));
            shared.publish(clock());
            assert_eq!(shared.load(), Some(clock()));
        }
    }
}

#[cfg(all(test, feature = "model-check"))]
mod model_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::thread;

    #[test]
    fn a_reader_never_sees_a_mix_of_two_clocks() {
        let mut model = loom::model::Builder::new();
        model.preemption_bound = Some(2);
        model.check(|| {
            let clock = |seed| {
                DeviceClock::new(seed, seed, 48_000, 16_384, seed)
                    .expect("fixture clock parameters are nonzero")
            };
            let shared = Arc::new(SharedClock::new(clock(1)));
            let writer = {
                let shared = Arc::clone(&shared);
                thread::spawn(move || {
                    // Enough to reuse the copy that the reader may be in.
                    for seed in 2..=5 {
                        shared.publish(clock(seed));
                    }
                })
            };
            if let Some(seen) = shared.load() {
                assert_eq!(seen, clock(seen.seed));
            }
            writer
                .join()
                .expect("fixture worker completes without panic");
        });
    }
}
