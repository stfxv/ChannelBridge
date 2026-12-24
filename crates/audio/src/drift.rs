//! Clock estimation and slow queue feedback, independent of macOS APIs.
//! Each instance belongs to one callback. `source_clock.rs` in the native crate publishes the
//! observations, rather than sharing mutable estimator state.
//!
//! Each constant says where its value comes from. "Chosen" means that nobody derived or measured
//! it. With these values, the simulations in `tests/steered_clock_matrix.rs` lose no frame up to
//! the clock error `LOSSLESS_PPM`.
use crate::MAX_BLOCK;
use crate::device_clock::MAXIMUM_OFFSET_PPB;
use std::ops::RangeInclusive;

/// Parts per million in one.
pub const PPM: f64 = 1e6;
/// Parts per billion in one.
pub(crate) const PPB: f64 = 1e9;
/// The largest correction, as a share of the nominal rate. It is the limit of the device's clock.
pub const MAXIMUM_OFFSET: f64 = MAXIMUM_OFFSET_PPB as f64 / PPB;
/// The source speeds that a correction can follow, relative to the nominal rate.
pub const FOLLOWED_SPEEDS: RangeInclusive<f64> = 1.0 - MAXIMUM_OFFSET..=1.0 + MAXIMUM_OFFSET;
/// The speeds that a clock can have. Another one means that the time line broke. Chosen.
pub const PLAUSIBLE_SPEEDS: RangeInclusive<f64> = 0.99..=1.01;
/// Seconds between two time stamps after which they say nothing about the speed. Chosen.
const LONGEST_WINDOW: f64 = 3.0;
/// The largest change of the correction per second. It keeps the pitch from jumping when a
/// callback is late. Chosen.
const MAXIMUM_SLEW: f64 = 0.0002;
/// Time constant in seconds of the source's measured speed. Chosen. How much noise it has to
/// remove depends on the input device, and `source_speed_range_ppm` in the diagnostics shows it.
/// A first estimate that settled in half the time saved no frame in the simulation.
const SPEED_SMOOTHING: f64 = 2.0;
/// Time constant in seconds of the measured queue level. Chosen.
const LEVEL_SMOOTHING: f64 = 0.5;
/// Correction per second of audio above the wanted level. Chosen. Two lower values lost frames.
const PROPORTIONAL: f64 = 0.1;
/// The largest correction that the level loop learns on top of the measured speed. Chosen.
const INTEGRATOR_LIMIT: f64 = 0.0015;

#[derive(Clone, Copy, Debug, PartialEq)]
#[must_use]
pub enum Observation {
    Accumulating,
    /// `measured` is the speed since the last update. `ClockEstimator::speed` smooths it.
    Updated {
        measured: f64,
    },
    Discontinuity,
}

pub struct ClockEstimator {
    nominal_rate: f64,
    ticks_per_second: u64,
    anchor: Option<(u64, u64)>,
    last: Option<(u64, u64)>,
    speed: f64,
}
impl ClockEstimator {
    /// Returns `None` if either clock rate is zero.
    #[must_use]
    pub fn new(nominal_rate: u32, ticks_per_second: u64) -> Option<Self> {
        if nominal_rate == 0 || ticks_per_second == 0 {
            return None;
        }
        Some(Self {
            nominal_rate: f64::from(nominal_rate),
            ticks_per_second,
            anchor: None,
            last: None,
            speed: 1.0,
        })
    }
    #[must_use]
    pub fn speed(&self) -> f64 {
        self.speed
    }
    pub fn reset(&mut self) {
        self.anchor = None;
        self.last = None;
        self.speed = 1.0;
    }

    fn reanchor(&mut self, frame: u64, tick: u64) {
        self.anchor = Some((frame, tick));
        self.last = Some((frame, tick));
        self.speed = 1.0;
    }

    /// frame and tick describe the same device sample, not callback arrival.
    /// Non-monotonic time, excessive gaps and gross rate changes are reported
    /// as discontinuities; they must not become a tiny drift correction.
    pub fn observe(&mut self, frame: u64, tick: u64) -> Observation {
        let Some((last_frame, last_tick)) = self.last else {
            self.reanchor(frame, tick);
            return Observation::Accumulating;
        };
        if frame == last_frame && tick == last_tick {
            return Observation::Accumulating;
        }
        if frame <= last_frame || tick <= last_tick {
            self.reanchor(frame, tick);
            return Observation::Discontinuity;
        }
        let (anchor_frame, anchor_tick) = self.anchor.unwrap_or((last_frame, last_tick));
        let ticks = tick - anchor_tick;
        if ticks < self.ticks_per_second {
            self.last = Some((frame, tick));
            return Observation::Accumulating;
        }
        let seconds = ticks as f64 / self.ticks_per_second as f64;
        let observed_speed = (frame - anchor_frame) as f64 / (seconds * self.nominal_rate);
        if seconds > LONGEST_WINDOW || !PLAUSIBLE_SPEEDS.contains(&observed_speed) {
            self.reanchor(frame, tick);
            return Observation::Discontinuity;
        }
        let alpha = seconds / (SPEED_SMOOTHING + seconds);
        self.speed += (observed_speed - self.speed) * alpha;
        self.anchor = Some((frame, tick));
        self.last = Some((frame, tick));
        Observation::Updated {
            measured: observed_speed,
        }
    }
}

pub struct DriftController {
    input_rate: f64,
    output_rate: f64,
    nominal_step: f64,
    target: f64,
    filtered_queue: f64,
    integrator: f64,
    correction: f64,
    measured_speed: f64,
    pending_limit: usize,
}

impl DriftController {
    /// Correction per second and per second of audio above the wanted level. Chosen.
    const INTEGRAL: f64 = 0.02;

    /// target is total pending input in FIFO + resampler working history.
    /// Caller sizes it for its block size, filter lookahead and arrival jitter.
    /// Returns `None` for zero rates, a zero target, or a target above prepared storage.
    #[must_use]
    pub fn new(
        input_rate: u32,
        output_rate: u32,
        target: usize,
        pending_limit: usize,
    ) -> Option<Self> {
        if input_rate == 0 || output_rate == 0 || target == 0 || target > pending_limit {
            return None;
        }
        Some(Self {
            input_rate: f64::from(input_rate),
            output_rate: f64::from(output_rate),
            nominal_step: f64::from(input_rate) / f64::from(output_rate),
            target: target as f64,
            filtered_queue: target as f64,
            integrator: 0.0,
            correction: 0.0,
            measured_speed: 1.0,
            pending_limit,
        })
    }

    #[must_use]
    pub(crate) fn nominal_step(&self) -> f64 {
        self.nominal_step
    }
    #[must_use]
    pub fn correction_ppm(&self) -> f64 {
        self.correction * PPM
    }
    pub fn reset(&mut self) {
        self.filtered_queue = self.target;
        self.integrator = 0.0;
        self.correction = 0.0;
        self.measured_speed = 1.0;
    }
    pub(crate) fn retarget(&mut self, target: usize) {
        self.target = target as f64;
        self.filtered_queue = self.target;
        self.integrator = 0.0;
    }
    #[must_use]
    pub fn step(&self) -> f64 {
        self.nominal_step * (1.0 + self.correction)
    }

    /// Call after output consumption, passing that block's frame count.
    /// Queue feedback is low-pass filtered; correction has both absolute and
    /// slew limits, so a scheduling fluctuation cannot jump the sample position.
    pub fn update(&mut self, queued_input: usize, output_frames: usize, speed: Option<f64>) -> f64 {
        if output_frames == 0 || output_frames > MAX_BLOCK || queued_input > self.pending_limit {
            return self.step();
        }
        if let Some(speed) = speed.filter(|speed| FOLLOWED_SPEEDS.contains(speed)) {
            self.measured_speed = speed;
        }
        let seconds = output_frames as f64 / self.output_rate;
        let alpha = seconds / (LEVEL_SMOOTHING + seconds);
        self.filtered_queue += (queued_input as f64 - self.filtered_queue) * alpha;
        let error_seconds = (self.filtered_queue - self.target) / self.input_rate;
        let proposed_integrator = (self.integrator + Self::INTEGRAL * error_seconds * seconds)
            .clamp(-INTEGRATOR_LIMIT, INTEGRATOR_LIMIT);
        let base = self.measured_speed - 1.0 + PROPORTIONAL * error_seconds;
        let requested = base + proposed_integrator;
        // Anti-windup: do not integrate further into the saturated direction.
        if requested.abs() <= MAXIMUM_OFFSET || requested * error_seconds <= 0.0 {
            self.integrator = proposed_integrator;
        }
        let requested = (base + self.integrator).clamp(-MAXIMUM_OFFSET, MAXIMUM_OFFSET);
        let maximum_change = MAXIMUM_SLEW * seconds;
        self.correction += (requested - self.correction).clamp(-maximum_change, maximum_change);
        self.step()
    }
}

/// Decides how fast the virtual device's clock must run to follow the source and to hold the
/// queue at its wanted level. The samples then need no rate conversion.
///
/// The queue drains at the speed of that clock, so this is the same loop as `DriftController`
/// with another actuator. Two things differ. The level comes from `Consumer::level`, which has
/// no steps at packet arrivals. And the damping is critical, so that the clock approaches its
/// speed without overshoot.
pub(crate) struct ClockFollower {
    offset: f64,
    source_offset: f64,
    integrator: f64,
    filtered_error: f64,
}

impl ClockFollower {
    /// The level falls by the correction, so its error e follows e'' + P e' + I e = 0. The two
    /// solutions meet, and nothing overshoots, if I is P squared over four.
    const INTEGRAL: f64 = PROPORTIONAL * PROPORTIONAL / 4.0;

    /// `offset` is the one that the device's clock has now.
    #[must_use]
    pub(crate) fn new(offset: f64) -> Self {
        Self {
            offset: offset.clamp(-MAXIMUM_OFFSET, MAXIMUM_OFFSET),
            source_offset: 0.0,
            integrator: 0.0,
            filtered_error: 0.0,
        }
    }

    /// The queue starts again at its wanted level. The clock and what is known about it stay.
    pub(crate) fn restart_level(&mut self) {
        self.filtered_error = 0.0;
    }

    /// Seconds of audio that a clock which is still too fast takes from the queue before it runs at
    /// the source's speed again.
    #[must_use]
    pub(crate) fn overrun(&self) -> f64 {
        let ahead = (self.offset - self.source_offset - self.integrator).max(0.0);
        ahead * ahead / (2.0 * MAXIMUM_SLEW)
    }

    /// `error` is the queue level above the wanted one, in seconds. Without a queue to hold, the
    /// clock only follows the source. `seconds` is the time since the last call.
    pub(crate) fn update(&mut self, error: Option<f64>, seconds: f64, speed: Option<f64>) {
        if let Some(speed) = speed.filter(|speed| FOLLOWED_SPEEDS.contains(speed)) {
            self.source_offset = speed - 1.0;
        }
        let base = self.source_offset + self.integrator;
        let requested = if let Some(error) = error {
            self.filtered_error +=
                (error - self.filtered_error) * seconds / (LEVEL_SMOOTHING + seconds);
            let requested = base + PROPORTIONAL * self.filtered_error;
            // Anti-windup: do not integrate further into the saturated direction.
            if requested.abs() <= MAXIMUM_OFFSET || requested * self.filtered_error <= 0.0 {
                self.integrator = (self.integrator
                    + Self::INTEGRAL * self.filtered_error * seconds)
                    .clamp(-INTEGRATOR_LIMIT, INTEGRATOR_LIMIT);
            }
            requested
        } else {
            base
        };
        let maximum_change = MAXIMUM_SLEW * seconds;
        self.offset += (requested.clamp(-MAXIMUM_OFFSET, MAXIMUM_OFFSET) - self.offset)
            .clamp(-maximum_change, maximum_change);
    }

    /// The offset from the nominal rate that the device's clock should have.
    #[must_use]
    pub(crate) fn offset(&self) -> f64 {
        self.offset
    }
}

/// Decides which wanted offsets are worth a request to the device. Each request crosses two
/// processes. The queue forgives a small error of the speed for a second, but not a large one.
#[derive(Debug, Default)]
pub struct OffsetRequests {
    /// The offset that the device took last, and when.
    sent: Option<(i32, u64)>,
}

impl OffsetRequests {
    /// A smaller change is not worth a request. In a second it moves the queue by a twentieth of a
    /// frame at 48 kHz.
    const SMALLEST_PPB: u32 = 1_000;
    /// In a second this moves the queue by one frame at 48 kHz.
    const URGENT_PPB: u32 = 20_000;

    /// Whether to send this offset now. The first one always goes out.
    #[must_use]
    pub fn due(&self, wanted_ppb: i32, now_tick: u64, ticks_per_second: u64) -> bool {
        self.sent.is_none_or(|(sent_ppb, sent_tick)| {
            let change = wanted_ppb.abs_diff(sent_ppb);
            change >= Self::URGENT_PPB
                || change >= Self::SMALLEST_PPB
                    && now_tick.saturating_sub(sent_tick) >= ticks_per_second
        })
    }

    /// Records that the device took this offset.
    pub fn sent(&mut self, offset_ppb: i32, now_tick: u64) {
        self.sent = Some((offset_ppb, now_tick));
    }
}

/// Notices a device whose clock does not run as asked, from the times that the HAL reports.
pub(crate) struct ClockCheck {
    sample_rate: f64,
    ticks_per_second: u64,
    anchor: Option<(u64, u64)>,
    /// The lowest and highest offsets asked for in this second and in the ones before it. The
    /// clock may still run at any of them, because a request takes effect after some time.
    asked: [(f64, f64); Self::HISTORY],
    history: usize,
    tolerance: f64,
    strikes: u32,
    /// The furthest that the clock ran outside the offsets asked for.
    deviation: f64,
}

impl ClockCheck {
    /// Covers the delay below for a period at 8 kHz, the lowest rate.
    const HISTORY: usize = 8;
    /// Seconds in a row that must disagree. Chosen.
    const STRIKES: u32 = 3;
    /// Seconds for the control thread to carry a request to the driver. Chosen.
    const CONTROL_DELAY: f64 = 0.5;
    /// The error of the HAL's times. Chosen, and `virtual_clock_deviation_ppm` in the diagnostics
    /// shows how much of it a Mac needs.
    const TIMING_ERROR: f64 = 0.0001;
    const NOTHING_ASKED: (f64, f64) = (f64::MAX, f64::MIN);

    /// `period_frames` is the time between two zero timestamps, and `block_frames` the longest
    /// time between two looks of the HAL at them.
    #[must_use]
    pub(crate) fn new(
        sample_rate: u32,
        ticks_per_second: u64,
        period_frames: u32,
        block_frames: usize,
    ) -> Self {
        let period = f64::from(period_frames) / f64::from(sample_rate);
        let block = block_frames as f64 / f64::from(sample_rate);
        // The request waits for the control thread and for the end of a period. The HAL then
        // needs another period to measure the new speed.
        let delay = 2.0 * (period + block) + Self::CONTROL_DELAY;
        Self {
            sample_rate: f64::from(sample_rate),
            ticks_per_second,
            anchor: None,
            asked: [Self::NOTHING_ASKED; Self::HISTORY],
            history: (delay.ceil() as usize + 1).clamp(2, Self::HISTORY),
            // Until the HAL knows a new speed, it reckons with the old one. At the next zero
            // timestamp it makes up for that, and the error of a period shows in one second.
            tolerance: Self::TIMING_ERROR + MAXIMUM_SLEW * period * period,
            strikes: 0,
            deviation: 0.0,
        }
    }

    #[must_use]
    pub(crate) fn deviation(&self) -> f64 {
        self.deviation
    }

    /// `frame` and `tick` describe the same device sample. Returns whether the clock is still
    /// believed to follow the requests.
    #[must_use]
    pub(crate) fn observe(&mut self, frame: u64, tick: u64, asked: f64) -> bool {
        self.asked[0].0 = self.asked[0].0.min(asked);
        self.asked[0].1 = self.asked[0].1.max(asked);
        let Some((anchor_frame, anchor_tick)) = self.anchor else {
            self.anchor = Some((frame, tick));
            return true;
        };
        let (Some(frames), Some(ticks)) = (
            frame.checked_sub(anchor_frame),
            tick.checked_sub(anchor_tick),
        ) else {
            self.restart();
            return true;
        };
        if ticks < self.ticks_per_second {
            return true;
        }
        let seconds = ticks as f64 / self.ticks_per_second as f64;
        let speed = frames as f64 / (seconds * self.sample_rate);
        let observed = speed - 1.0;
        if seconds > LONGEST_WINDOW || !PLAUSIBLE_SPEEDS.contains(&speed) {
            // A sleep or a new time line. It says nothing about the speed.
            self.restart();
            return true;
        }
        let known = &self.asked[..self.history];
        let low = known.iter().map(|range| range.0).fold(f64::MAX, f64::min);
        let high = known.iter().map(|range| range.1).fold(f64::MIN, f64::max);
        let deviation = (low - observed).max(observed - high).max(0.0);
        self.deviation = self.deviation.max(deviation);
        if deviation <= self.tolerance {
            self.strikes = 0;
        } else {
            self.strikes += 1;
        }
        self.anchor = Some((frame, tick));
        self.asked.rotate_right(1);
        self.asked[0] = Self::NOTHING_ASKED;
        self.strikes < Self::STRIKES
    }

    fn restart(&mut self) {
        self.anchor = None;
        self.asked = [Self::NOTHING_ASKED; Self::HISTORY];
        self.strikes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_estimate_speed_and_discontinuities_are_not_drift() {
        let mut estimator = ClockEstimator::new(48_000, 24_000_000)
            .expect("fixture sample rate and host clock frequency are positive");
        for second in 0..30 {
            let frame = (second as f64 * 48_000.0 * 1.001).round() as u64;
            let _ = estimator.observe(frame, second * 24_000_000);
        }
        assert!((estimator.speed() - 1.001).abs() < 0.00001);
        assert_eq!(estimator.observe(0, 0), Observation::Discontinuity);
        assert_eq!(estimator.speed(), 1.0);
        assert_eq!(estimator.observe(0, 0), Observation::Accumulating);
        assert_eq!(
            estimator.observe(96_000, 24_000_000),
            Observation::Discontinuity
        );
    }

    #[test]
    fn correction_is_bounded_and_invalid_observations_do_not_poison_it() {
        let mut controller = DriftController::new(48_000, 48_000, 704, 1_048_576)
            .expect("fixture rates and target buffer size are positive");
        let step = controller.update(4000, 512, Some(f64::NAN));
        assert!((step - 1.0).abs() <= 0.0002 * 512.0 / 48_000.0 + f64::EPSILON);
        for _ in 0..10_000 {
            controller.update(4000, 512, Some(1.001));
        }
        assert!(controller.correction_ppm() <= 2000.0);
        let previous = controller.step();
        assert_eq!(controller.update(usize::MAX, 512, Some(1.0)), previous);
        assert_eq!(controller.update(704, 0, Some(1.0)), previous);
    }

    #[test]
    fn retarget_preserves_speed_and_correction_with_combined_storage_limit() {
        let mut controller = DriftController::new(48_000, 48_000, 704, 4_194_304)
            .expect("fixture has sufficient prepared storage");
        for _ in 0..1000 {
            controller.update(704, 512, Some(1.001));
        }
        let correction = controller.correction_ppm();
        let speed = controller.measured_speed;
        let step = controller.step();
        controller.retarget(1_500_000);
        assert_eq!(controller.correction_ppm(), correction);
        assert_eq!(controller.measured_speed, speed);
        assert_eq!(controller.step(), step);
        assert_eq!(controller.integrator, 0.0);
        controller.update(1_500_000, 512, Some(0.999));
        assert_eq!(controller.measured_speed, 0.999);
        let step = controller.step();
        assert_eq!(controller.update(4_194_305, 512, Some(1.0)), step);
        assert_eq!(controller.measured_speed, 0.999);
        assert!(DriftController::new(48_000, 48_000, 705, 704).is_none());
    }

    #[test]
    fn eight_hour_clock_and_queue_model_stays_bounded() {
        // Controller-only virtual-time model: no HAL, PCM or real-time wait.
        // ±2 ms here perturbs the observed queue, not actual callback deadlines.
        for ppm in [-1000.0, -500.0, -100.0, 100.0, 500.0, 1000.0] {
            let target = 4608.0;
            let actual_speed = 1.0 + ppm / 1_000_000.0;
            let mut controller = DriftController::new(48_000, 48_000, target as usize, 1_048_576)
                .expect("fixture rates and target buffer size are positive");
            let mut queue = target;
            let mut elapsed = 0.0;
            let mut iteration = 0;
            let mut maximum_deviation = 0_f64;
            while elapsed < 8.0 * 3600.0 {
                let frames = [64, 128, 256, 512, 1024, 4096][iteration % 6];
                queue += frames as f64 * (actual_speed - controller.step());
                maximum_deviation = maximum_deviation.max((queue - target).abs());
                let jitter = if iteration % 2 == 0 { 96.0 } else { -96.0 };
                controller.update(
                    (queue + jitter).round().max(0.0) as usize,
                    frames,
                    (elapsed >= 1.0).then_some(actual_speed),
                );
                elapsed += frames as f64 / 48_000.0;
                iteration += 1;
            }
            assert!(
                maximum_deviation < 512.0,
                "ppm={ppm} deviation={maximum_deviation}"
            );
            assert!(
                (controller.correction_ppm() - ppm).abs() < 25.0,
                "ppm={ppm} correction={}",
                controller.correction_ppm()
            );
        }
    }
}
