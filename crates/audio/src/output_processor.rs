//! Virtual-output callback's owned DSP state. No OS APIs or shared mutable state.
//!
//! There are two ways to absorb the difference between the source's clock and the device's. If
//! the device's clock can be steered, it follows the source, and samples pass unchanged. If not,
//! as with an older driver, a resampler follows the source instead.
use crate::MAX_BLOCK;
use crate::StereoFrame;
use crate::drift::{ClockCheck, ClockFollower, DriftController, FOLLOWED_SPEEDS, PPB, PPM};
use crate::fifo::Consumer;
use crate::resample::StreamingResampler;

/// Frames that a gain needs from silence to full level.
pub const FADE_FRAMES: usize = 64;
/// Frames that stay queued beyond one capture packet, for a packet that arrives late.
const RESERVE_FRAMES: usize = 98;
/// Seconds without a packet after which the capture counts as stopped. Chosen, and longer than any
/// time between two packets.
const LONGEST_WAIT: f64 = 0.25;

#[derive(Clone, Copy, Debug, Default)]
#[must_use]
pub struct RenderReport {
    pub produced: usize,
    /// Produced frames that did not pass through the resampler.
    pub copied: usize,
    pub missing: usize,
    pub dropped_lookahead: usize,
    pub queued_input: usize,
    pub priming: bool,
}

/// The host time of an output callback.
#[derive(Clone, Copy, Debug)]
pub struct OutputTime {
    pub now_tick: u64,
    /// A sample of the device's time line and its host time, if the HAL reported both.
    pub device: Option<(u64, u64)>,
}

/// What a device needs for its clock to be steered.
#[derive(Clone, Copy, Debug)]
pub struct SteerableClock {
    pub ticks_per_second: u64,
    /// A new speed starts after at most this many frames.
    pub period_frames: u32,
    /// The offset that the clock has now.
    pub offset_ppb: i32,
}

struct Following {
    clock: ClockFollower,
    check: ClockCheck,
    sample_rate: f64,
    frames_per_tick: f64,
}

pub struct OutputProcessor {
    input: Consumer,
    /// Empty once the device's clock turned out not to follow.
    following: Option<Following>,
    steers_clock: bool,
    resampler: StreamingResampler,
    controller: DriftController,
    scratch: Box<[StereoFrame]>,
    requested_target: usize,
    target: usize,
    publication_frames: usize,
    maximum_step: f64,
    active: bool,
    /// The queue ran empty in this generation.
    ran_short: bool,
    fade_position: usize,
    generation: u64,
    stale_discarded: u64,
}
impl OutputProcessor {
    /// Takes ownership of the queue consumer and preallocates callback storage.
    /// Returns `None` for zero rates, an invalid resampler step, a target
    /// no larger than filter lookahead or above queue capacity, or a failed
    /// storage reservation. The target counts queue and filter history together.
    /// Each push is treated as one capture packet. Observed packet lengths raise
    /// the steady target for this generation. Startup additionally reserves one
    /// output block. History is allocated for that reserve and a whole packet
    /// of threshold overshoot before either callback starts.
    #[must_use]
    pub fn new(input: Consumer, input_rate: u32, output_rate: u32, target: usize) -> Option<Self> {
        let maximum_step = f64::from(input_rate) / f64::from(output_rate) * FOLLOWED_SPEEDS.end();
        let maximum_consumption = (MAX_BLOCK as f64 * maximum_step).ceil() as usize;
        let future_capacity = input
            .capacity()
            .checked_mul(2)?
            .checked_add(maximum_consumption + RESERVE_FRAMES)?;
        let resampler = StreamingResampler::with_future_capacity(maximum_step, future_capacity)?;
        if target <= resampler.lookahead_frames() || target > input.capacity() {
            return None;
        }
        let pending_limit = input.capacity().checked_add(resampler.pending_capacity())?;
        let controller = DriftController::new(input_rate, output_rate, target, pending_limit)?;
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(MAX_BLOCK).ok()?;
        scratch.resize(MAX_BLOCK, StereoFrame::SILENCE);
        Some(Self {
            input,
            following: None,
            steers_clock: false,
            resampler,
            controller,
            scratch: scratch.into_boxed_slice(),
            requested_target: target,
            target,
            publication_frames: 0,
            maximum_step,
            active: false,
            ran_short: false,
            fade_position: 0,
            generation: 1,
            stale_discarded: 0,
        })
    }

    /// Passes samples unchanged and asks for `clock` to follow the source instead. The caller
    /// carries `wanted_offset_ppb` to the device. Returns `None` for a zero tick frequency, or if
    /// the two nominal rates differ.
    #[must_use]
    pub fn steering(mut self, sample_rate: u32, clock: SteerableClock) -> Option<Self> {
        if clock.ticks_per_second == 0 || self.controller.nominal_step() != 1.0 {
            return None;
        }
        let sample_rate_f = f64::from(sample_rate);
        self.following = Some(Following {
            clock: ClockFollower::new(f64::from(clock.offset_ppb) / PPB),
            check: ClockCheck::new(
                sample_rate,
                clock.ticks_per_second,
                clock.period_frames,
                MAX_BLOCK,
            ),
            sample_rate: sample_rate_f,
            frames_per_tick: sample_rate_f / clock.ticks_per_second as f64,
        });
        self.steers_clock = true;
        Some(self)
    }

    /// The offset that the device's clock should have, or `None` if it is not to be steered.
    #[must_use]
    pub fn wanted_offset_ppb(&self) -> Option<i32> {
        self.steers_clock.then(|| {
            self.following
                .as_ref()
                .map_or(0, |following| (following.clock.offset() * PPB) as i32)
        })
    }

    #[must_use]
    pub fn correction_ppm(&self) -> f64 {
        self.following.as_ref().map_or_else(
            || self.controller.correction_ppm(),
            |following| following.clock.offset() * PPM,
        )
    }
    /// The furthest that a steered clock ran outside the offsets asked for.
    #[must_use]
    pub fn clock_deviation_ppm(&self) -> Option<f64> {
        self.following
            .as_ref()
            .map(|following| following.check.deviation() * PPM)
    }
    #[must_use]
    pub fn fifo_frames(&self) -> usize {
        self.input.available()
    }
    /// Effective steady target includes FIFO and interpolation history together.
    #[must_use]
    pub fn target_frames(&self) -> usize {
        self.target
    }
    #[must_use]
    pub fn stale_discarded(&self) -> u64 {
        self.stale_discarded
    }
    /// Called by the output callback after reading the atomic route generation.
    /// Old FIFO samples and interpolation history cannot cross Stop/Start or a
    /// source-clock discontinuity. Mode/mute edits do not change this generation.
    pub fn set_generation(&mut self, generation: u64) -> usize {
        if generation <= self.generation {
            return 0;
        }
        self.generation = generation;
        self.resampler.reset();
        self.publication_frames = 0;
        self.target = self.requested_target;
        self.controller.retarget(self.target);
        self.controller.reset();
        self.active = false;
        self.ran_short = false;
        self.fade_position = 0;
        self.retire_old_frames()
    }

    fn retire_old_frames(&mut self) -> usize {
        let discarded = self
            .input
            .pop_generation(&mut [], self.generation)
            .discarded;
        self.stale_discarded = self.stale_discarded.saturating_add(discarded as u64);
        discarded
    }

    #[must_use]
    fn reserve(&self) -> usize {
        RESERVE_FRAMES.max(self.resampler.lookahead_frames() + 1)
    }

    /// Queued frames that let blocks of `consumption` frames start.
    #[must_use]
    fn startup(&self, consumption: usize) -> usize {
        let packet = self.publication_frames.min(self.input.capacity());
        self.requested_target
            .max(packet + consumption + self.reserve())
    }

    fn observe_publication(&mut self, publication_frames: usize) {
        self.publication_frames = self.publication_frames.max(publication_frames);
        let target = self
            .requested_target
            .max(self.publication_frames.min(self.input.capacity()) + self.reserve());
        if target != self.target {
            self.target = target;
            self.controller.retarget(target);
        }
    }

    fn queued(&mut self) -> usize {
        let view = self.input.generation_view(self.generation);
        self.observe_publication(view.publication_frames);
        view.pending + self.resampler.queued_input_frames()
    }

    fn fill_history(&mut self, budget: &mut usize) -> usize {
        let mut total = 0;
        while *budget != 0 {
            let count = self
                .resampler
                .writable_frames()
                .min(self.scratch.len())
                .min(*budget);
            if count == 0 {
                break;
            }
            let transferred = self
                .input
                .pop_generation(&mut self.scratch[..count], self.generation);
            *budget = budget.saturating_sub(transferred.received + transferred.discarded);
            self.stale_discarded = self
                .stale_discarded
                .saturating_add(transferred.discarded as u64);
            self.observe_publication(transferred.publication_frames);
            let received = transferred.received;
            if received == 0 {
                break;
            }
            let accepted = self.resampler.push(&self.scratch[..received]);
            total += accepted;
            if accepted != received {
                break;
            }
        }
        total
    }

    /// Startup waits for the safety margin and enough input for a complete block.
    /// A real shortage zeroes only missing output, fades the valid boundary and
    /// re-primes DSP history; it does not restart CoreAudio or mutate the producer's queue.
    pub fn render(
        &mut self,
        output: &mut [StereoFrame],
        source_speed: Option<f64>,
    ) -> RenderReport {
        self.render_at(output, source_speed, None)
    }

    /// As `render`. The time of the callback lets a steered clock hold the queue level exactly.
    pub fn render_at(
        &mut self,
        output: &mut [StereoFrame],
        source_speed: Option<f64>,
        time: Option<OutputTime>,
    ) -> RenderReport {
        output.fill(StereoFrame::SILENCE);
        if output.is_empty() || output.len() > MAX_BLOCK {
            return RenderReport {
                missing: output.len(),
                ..Default::default()
            };
        }
        if let Some(following) = self.following.take() {
            self.pass_through(following, output, source_speed, time)
        } else {
            self.resample(output, source_speed)
        }
    }

    /// Keeps the device's clock on the source's while nothing is sent, so that it is already
    /// right when sending starts.
    pub fn idle(&mut self, frames: usize, source_speed: Option<f64>) {
        if let Some(following) = &mut self.following {
            let seconds = frames as f64 / following.sample_rate;
            following.clock.update(None, seconds, source_speed);
        }
    }

    fn pass_through(
        &mut self,
        mut following: Following,
        output: &mut [StereoFrame],
        source_speed: Option<f64>,
        time: Option<OutputTime>,
    ) -> RenderReport {
        if !self.active {
            // A late packet of an old generation must not count as part of the level.
            self.retire_old_frames();
        }
        let history = self.resampler.queued_input_frames();
        let queued = self.queued();
        let packet = self.publication_frames as f64;
        // A packet is on its way for half its length on average.
        let wanted = self.target as f64 + packet / 2.0;
        let level = time
            .and_then(|time| {
                let limit = (following.sample_rate * LONGEST_WAIT).max(2.0 * MAX_BLOCK as f64);
                self.input
                    .level(time.now_tick, following.frames_per_tick, limit)
            })
            .map_or(queued as f64 + packet / 2.0, |level| level + history as f64);
        let mut excess = level - output.len() as f64 - wanted;
        let mut report = RenderReport::default();
        if !self.active {
            // The clock can still be fast, because it drained a late burst before a restart. The
            // queue then starts with what this will take from it, as far as that fits.
            let room = self.input.capacity() as f64 - output.len() as f64 - packet - wanted;
            let overrun = (following.clock.overrun() * following.sample_rate).min(room.max(0.0));
            let ready = if self.ran_short {
                queued >= self.startup(output.len())
            } else {
                // The level counts on a packet that is overdue. A start does not.
                let surely = level.min(queued as f64 + packet) - output.len() as f64;
                queued >= output.len() && surely >= wanted + overrun
            };
            if !ready {
                let seconds = output.len() as f64 / following.sample_rate;
                following.clock.update(None, seconds, source_speed);
                self.following = Some(following);
                report.queued_input = queued;
                report.priming = queued <= self.input.capacity() - output.len();
                if !report.priming {
                    report.missing = output.len();
                }
                return report;
            }
            // The first start is at exactly that level. After a shortage, what a late burst
            // brought stays queued, so that the next delay of this length passes unheard. The
            // clock drains it slowly.
            if !self.ran_short {
                let skipped = ((excess - overrun) as usize).min(queued - output.len());
                self.input.skip(skipped);
                excess -= skipped as f64;
            }
            following.clock.restart_level();
            self.active = true;
            self.fade_position = 0;
        }
        // An empty queue leaves room for all that arrives while this thread is late. The history
        // is also where the resampler continues if the device does not follow.
        let mut budget = self.input.capacity() + output.len();
        self.fill_history(&mut budget);
        report.produced = self.resampler.pass(output);
        report.copied = report.produced;
        report.missing = output.len() - report.produced;
        report.queued_input = self.queued();
        self.fade_in(&mut output[..report.produced]);
        let seconds = output.len() as f64 / following.sample_rate;
        let error = (report.missing == 0).then_some(excess / following.sample_rate);
        following.clock.update(error, seconds, source_speed);
        let follows = time
            .and_then(|time| time.device)
            .is_none_or(|(frame, tick)| {
                following
                    .check
                    .observe(frame, tick, following.clock.offset())
            });
        if report.missing != 0 {
            fade_out(&mut output[..report.produced]);
            self.active = false;
            self.ran_short = true;
        }
        if follows {
            self.following = Some(following);
        }
        report
    }

    fn fade_in(&mut self, output: &mut [StereoFrame]) {
        for frame in output.iter_mut().take(FADE_FRAMES - self.fade_position) {
            self.fade_position += 1;
            let gain = self.fade_position as f32 / FADE_FRAMES as f32;
            frame.left *= gain;
            frame.right *= gain;
        }
    }

    fn resample(&mut self, output: &mut [StereoFrame], source_speed: Option<f64>) -> RenderReport {
        let consumption = (output.len() as f64 * self.maximum_step).ceil() as usize;
        let required = consumption + self.resampler.lookahead_frames() + 1;
        if required > self.input.capacity() {
            return RenderReport {
                missing: output.len(),
                queued_input: self.queued(),
                ..Default::default()
            };
        }
        let mut budget =
            self.input.capacity() + consumption + 2 * self.resampler.lookahead_frames();
        if !self.active {
            self.fill_history(&mut budget);
            let queued = self.queued();
            if queued < self.startup(consumption) {
                return RenderReport {
                    queued_input: queued,
                    priming: true,
                    ..Default::default()
                };
            }
            self.active = true;
            self.fade_position = 0;
        }
        let step = self.controller.step();
        let mut produced = 0;
        while produced < output.len() {
            self.fill_history(&mut budget);
            let count = self.resampler.render(&mut output[produced..], step);
            produced += count;
            if count == 0 || budget == 0 {
                break;
            }
        }
        self.fade_in(&mut output[..produced]);
        let missing = output.len() - produced;
        let queued = self.queued();
        let mut dropped = 0;
        if missing != 0 {
            fade_out(&mut output[..produced]);
            dropped = self.resampler.queued_input_frames();
            self.resampler.reset();
            self.active = false;
        } else {
            self.controller.update(queued, output.len(), source_speed);
        }
        RenderReport {
            produced,
            copied: 0,
            missing,
            dropped_lookahead: dropped,
            queued_input: queued,
            priming: false,
        }
    }
}

/// Fades the last frames before a gap down to silence.
fn fade_out(output: &mut [StereoFrame]) {
    let fade = output.len().min(FADE_FRAMES);
    let start = output.len() - fade;
    for (index, frame) in output[start..].iter_mut().enumerate() {
        let gain = (fade - index - 1) as f32 / fade as f32;
        frame.left *= gain;
        frame.right *= gain;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drift::ClockEstimator;
    use crate::fifo;
    #[test]
    fn short_starvation_fades_from_the_previous_level() {
        let (mut producer, consumer) = fifo::stereo_queue(16384).expect("valid queue");
        let mut processor =
            OutputProcessor::new(consumer, 48_000, 48_000, 768).expect("valid rates");
        let pcm = [StereoFrame::new(0.8, 0.8); 512];
        for len in [512, 512, 512, 107] {
            assert_eq!(producer.push(&pcm[..len]), len);
        }
        let mut output = [StereoFrame::SILENCE; 512];
        let mut previous = 0.0;
        let mut checked = false;
        for _ in 0..5 {
            let report = processor.render(&mut output, Some(1.0));
            if report.missing > 0 && report.produced > 1 && report.produced < 64 {
                assert!((output[0].left - previous).abs() < 0.1);
                assert_eq!(output[report.produced - 1].left, 0.0);
                checked = true;
                break;
            }
            previous = output[511].left;
        }
        assert!(checked);
    }
    #[test]
    fn capacity_sized_packets_prime_small_fifo_and_survive_threshold_overshoot() {
        let (mut producer, consumer) =
            fifo::stereo_queue(1024).expect("fixture capacity is supported");
        let mut processor = OutputProcessor::new(consumer, 44_100, 44_100, 768)
            .expect("fixture rates and target are supported");
        let pcm = [StereoFrame::new(0.25, -0.25); 1024];
        let mut output = [StereoFrame::SILENCE; 128];
        let mut audible = 0;
        for callback in 0..256 {
            if callback % 8 == 0 {
                assert_eq!(producer.push(&pcm), pcm.len());
            }
            let report = processor.render(&mut output, Some(1.0));
            assert_eq!(report.missing, 0);
            assert_eq!(report.dropped_lookahead, 0);
            assert!(
                report.queued_input
                    <= processor.input.capacity() + processor.resampler.pending_capacity()
            );
            if callback >= 8 {
                assert!(!report.priming);
                assert_eq!(report.produced, output.len());
                assert!(output[127].left > 0.24 && output[127].right < -0.24);
                audible += report.produced;
            }
        }
        assert_eq!(audible, 248 * output.len());
        assert_eq!(processor.target_frames(), 1122);
    }

    #[test]
    fn packet_growth_preserves_running_pcm_and_generation_reset_lowers_target() {
        let (mut producer, consumer) =
            fifo::stereo_queue(8192).expect("fixture capacity is supported");
        let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, 704)
            .expect("fixture rates and target are supported");
        let pcm = [StereoFrame::new(0.25, -0.25); 4096];
        for packet in pcm[..2048].chunks(256) {
            assert_eq!(producer.push(packet), packet.len());
        }
        let mut output = [StereoFrame::SILENCE; 128];
        assert_eq!(processor.render(&mut output, Some(1.001)).produced, 128);
        let correction = processor.correction_ppm();
        let cursor = processor.resampler.queued_input_frames();
        assert_eq!(producer.push(&pcm), pcm.len());
        let report = processor.render(&mut output, None);
        assert_eq!(report.produced, output.len());
        assert!(!report.priming);
        assert_eq!(report.missing, 0);
        assert!(
            output
                .iter()
                .all(|frame| frame.left > 0.24 && frame.right < -0.24)
        );
        assert!(report.queued_input >= cursor + pcm.len() - output.len() - 1);
        assert!((processor.correction_ppm() - correction).abs() < 1.0);
        assert_eq!(processor.target_frames(), 4194);
        processor.set_generation(u64::MAX - 1);
        assert_eq!(processor.target_frames(), 704);
        assert_eq!(producer.push_generation(&pcm, 1), pcm.len());
        assert_eq!(producer.push_generation(&pcm[..256], u64::MAX), 256);
        let report = processor.render(&mut output, None);
        assert!(report.priming);
        assert_eq!(report.queued_input, 0);
        assert_eq!(processor.target_frames(), 704);
        assert_eq!(processor.fifo_frames(), 256);
        processor.set_generation(u64::MAX);
        assert_eq!(producer.push_generation(&pcm[..512], u64::MAX), 512);
        assert_eq!(processor.render(&mut output, None).produced, output.len());
        assert_eq!(processor.target_frames(), 704);
    }

    #[test]
    fn partial_packet_reserve_is_bounded_and_source_stop_reports_real_shortage() {
        let (mut producer, consumer) =
            fifo::stereo_queue(1024).expect("fixture capacity is supported");
        let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, 768)
            .expect("fixture rates and target are supported");
        let pcm = [StereoFrame::new(0.25, -0.25); 4096];
        let mut output = [StereoFrame::SILENCE; 128];
        assert_eq!(producer.push(&pcm), 1024);
        assert_eq!(producer.push(&pcm), 0);
        assert!(processor.render(&mut output, None).priming);
        assert_eq!(processor.publication_frames, pcm.len());
        assert_eq!(processor.target_frames(), 1122);
        assert_eq!(producer.push(&pcm[..1024]), 1024);
        assert_eq!(processor.render(&mut output, None).produced, output.len());
        let mut shortage = false;
        for _ in 0..20 {
            let report = processor.render(&mut output, None);
            if report.missing != 0 {
                assert!(!report.priming);
                assert!(report.dropped_lookahead > 0);
                assert!(
                    output[report.produced..]
                        .iter()
                        .all(|frame| *frame == StereoFrame::SILENCE)
                );
                shortage = true;
                break;
            }
        }
        assert!(shortage);
        assert!(processor.render(&mut output, None).priming);
        assert_eq!(processor.target_frames(), 1122);
        assert_eq!(producer.push(&pcm[..1024]), 1024);
        assert!(processor.render(&mut output, None).priming);
        assert_eq!(producer.push(&pcm[..1024]), 1024);
        assert_eq!(processor.render(&mut output, None).produced, output.len());
    }

    #[test]
    fn session_target_primes_complete_large_callbacks() {
        for frames in [1024, 4096] {
            let target = 48_000 * 16 / 1000;
            let (mut producer, consumer) = fifo::stereo_queue(16384)
                .expect("fixture queue capacity is a nonzero power of two");
            let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, target).expect(
                "fixture rates are supported and the target lies above lookahead within queue capacity",
            );
            let incoming = vec![StereoFrame::new(0.25, -0.25); frames];
            let mut output = vec![StereoFrame::SILENCE; frames];
            let mut audible_blocks = 0;
            for cycle in 0..16 {
                assert_eq!(producer.push(&incoming), frames);
                let report = processor.render(&mut output, Some(1.0));
                assert_eq!(
                    report.missing, 0,
                    "frames={frames} cycle={cycle} {report:?}"
                );
                assert_eq!(report.dropped_lookahead, 0);
                if report.priming {
                    assert!(cycle < 2, "startup must finish by the third callback");
                    assert_eq!(report.queued_input, (cycle + 1) * frames);
                    assert!(output.iter().all(|frame| *frame == StereoFrame::SILENCE));
                } else {
                    assert_eq!(report.produced, frames);
                    assert!((output[frames - 1].left - 0.25).abs() < 0.0001);
                    assert!((output[frames - 1].right + 0.25).abs() < 0.0001);
                    audible_blocks += 1;
                }
            }
            assert!(audible_blocks >= 14);
            assert_eq!(
                processor.target_frames(),
                target.max(frames + RESERVE_FRAMES)
            );
        }
    }

    #[test]
    fn priming_tracks_callback_size_after_restart() {
        let (mut producer, consumer) =
            fifo::stereo_queue(16384).expect("fixture queue capacity is a nonzero power of two");
        let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, 768).expect(
            "fixture rates are supported and the target lies above lookahead within queue capacity",
        );
        let pcm = [StereoFrame::new(0.25, -0.25); 4096];
        let mut output = [StereoFrame::SILENCE; 4096];
        for packet in pcm[..768].chunks(128) {
            assert_eq!(producer.push(packet), packet.len());
        }
        assert_eq!(
            processor.render(&mut output[..128], Some(1.0)).produced,
            128
        );
        processor.set_generation(2);
        assert_eq!(producer.push_generation(&pcm, 2), 4096);
        let report = processor.render(&mut output, Some(1.0));
        assert!(report.priming);
        assert_eq!(report.queued_input, 4096);
        assert_eq!(producer.push_generation(&pcm, 2), 4096);
        assert!(processor.render(&mut output, Some(1.0)).priming);
        assert_eq!(producer.push_generation(&pcm, 2), 4096);
        let report = processor.render(&mut output, Some(1.0));
        assert_eq!(report.produced, 4096);
        assert_eq!(report.missing, 0);
        assert!((output[4095].left - 0.25).abs() < 0.0001);
    }

    #[test]
    fn callback_larger_than_queue_capacity_reports_shortage_without_consuming() {
        let (mut producer, consumer) =
            fifo::stereo_queue(1024).expect("fixture queue capacity is a nonzero power of two");
        let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, 768).expect(
            "fixture rates are supported and the target lies above lookahead within queue capacity",
        );
        let pcm = [StereoFrame::new(0.25, -0.25); 1024];
        assert_eq!(producer.push(&pcm), pcm.len());
        let mut output = [StereoFrame::SILENCE; 4096];
        for _ in 0..2 {
            let report = processor.render(&mut output, Some(1.0));
            assert!(!report.priming);
            assert_eq!(report.produced, 0);
            assert_eq!(report.missing, output.len());
            assert_eq!(report.queued_input, pcm.len());
            assert_eq!(report.dropped_lookahead, 0);
        }
        assert!(processor.render(&mut output[..128], Some(1.0)).priming);
        assert_eq!(producer.push(&pcm), pcm.len());
        assert_eq!(
            processor.render(&mut output[..128], Some(1.0)).produced,
            128
        );
    }

    #[test]
    fn history_fill_charges_late_retired_frames_to_its_work_allowance() {
        let (mut producer, consumer) =
            fifo::stereo_queue(8192).expect("fixture queue capacity is a nonzero power of two");
        let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, 1024).expect(
            "fixture rates are supported and the target lies above lookahead within queue capacity",
        );
        assert_eq!(processor.set_generation(2), 0);
        let old = [StereoFrame::new(0.8, 0.8); 64];
        let fresh: Vec<_> = (0..5000)
            .map(|index| {
                let sample = -0.25 - index as f32 / 20_000.0;
                StereoFrame::new(sample, -sample)
            })
            .collect();
        assert_eq!(producer.push_generation(&old, 1), old.len());
        assert_eq!(producer.push_generation(&fresh, 2), fresh.len());
        let before = processor.fifo_frames();
        let allowance = 4200;
        let mut budget = allowance;
        let received = processor.fill_history(&mut budget);
        let progressed = before - processor.fifo_frames();
        assert!(
            progressed <= allowance,
            "FIFO progressed {progressed} entries with allowance {allowance}"
        );
        assert_eq!(processor.stale_discarded(), 64);
        assert_eq!(received, 4136);
        assert_eq!(processor.resampler.queued_input_frames(), 4136);
        assert_eq!(processor.fill_history(&mut budget), 0);
        assert_eq!(before - processor.fifo_frames(), progressed);
        let mut output = [StereoFrame::SILENCE; 512];
        assert_eq!(processor.resampler.render(&mut output, 1.0), output.len());
        for (actual, expected) in output.iter().zip(&fresh).skip(64) {
            assert!((actual.left - expected.left).abs() < 0.0001);
            assert!((actual.right - expected.right).abs() < 0.0001);
        }
        assert_eq!(processor.resampler.render(&mut output, 1.0), output.len());
        for (actual, expected) in output.iter().zip(&fresh[512..]) {
            assert!((actual.left - expected.left).abs() < 0.0001);
            assert!((actual.right - expected.right).abs() < 0.0001);
        }
    }

    #[test]
    fn history_fill_exhausts_work_allowance_when_only_retired_frames_arrive() {
        let (mut producer, consumer) =
            fifo::stereo_queue(128).expect("fixture queue capacity is a nonzero power of two");
        let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, 128).expect(
            "fixture rates are supported and the target lies above lookahead within queue capacity",
        );
        assert_eq!(processor.set_generation(2), 0);
        let old = [StereoFrame::new(0.8, 0.8); 64];
        assert_eq!(producer.push_generation(&old, 1), old.len());
        let mut budget = 32;
        assert_eq!(processor.fill_history(&mut budget), 0);
        assert_eq!(processor.fifo_frames(), 0);
        assert_eq!(processor.stale_discarded(), 64);
        assert_eq!(budget, 0);
        let fresh = [StereoFrame::new(-0.25, -0.25); 64];
        assert_eq!(producer.push_generation(&fresh, 2), fresh.len());
        assert_eq!(processor.fill_history(&mut budget), 0);
        assert_eq!(processor.fifo_frames(), fresh.len());
        assert_eq!(processor.resampler.queued_input_frames(), 0);
    }

    #[test]
    fn restart_retires_interpolation_history_and_late_old_packets() {
        let (mut producer, consumer) =
            fifo::stereo_queue(8192).expect("fixture queue capacity is a nonzero power of two");
        let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, 1024).expect(
            "fixture rates are supported and the target lies above lookahead within queue capacity",
        );
        let old = [StereoFrame::new(0.8, 0.8); 2048];
        for packet in old.chunks(256) {
            assert_eq!(producer.push_generation(packet, 1), packet.len());
        }
        let mut output = [StereoFrame::SILENCE; 512];
        assert_eq!(processor.render(&mut output, None).missing, 0);
        assert!(output[511].left > 0.79);
        processor.set_generation(2);
        let _ = producer.push_generation(&old[..64], 1);
        let fresh = [StereoFrame::new(-0.25, -0.25); 2048];
        for packet in fresh.chunks(256) {
            assert_eq!(producer.push_generation(packet, 2), packet.len());
        }
        assert_eq!(processor.render(&mut output, None).missing, 0);
        assert!(
            output
                .iter()
                .all(|frame| frame.left <= 0.0 && frame.right <= 0.0)
        );
        assert!((output[511].left + 0.25).abs() < 0.0001);
        assert!(processor.stale_discarded() >= 64);
        assert_eq!(processor.set_generation(1), 0);
        assert_eq!(processor.render(&mut output, None).missing, 0);
        assert!((output[511].left + 0.25).abs() < 0.0001);
    }
    #[test]
    fn pcm_pipeline_survives_clock_drift_variable_blocks_and_arrival_jitter() {
        // Four seconds of actual PCM per case, advanced without real-time waits.
        // The separate eight-hour test covers only the control/queue model.
        for ppm in [-1000.0, -500.0, -100.0, 100.0, 500.0, 1000.0] {
            let (mut producer, consumer) = fifo::stereo_queue(16384)
                .expect("fixture queue capacity is a nonzero power of two");
            let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, 4608).expect(
                "fixture rates are supported and the target lies above lookahead within queue capacity",
            );
            let mut estimator = ClockEstimator::new(48_000, 1_000_000_000)
                .expect("fixture sample rate and host clock frequency are positive");
            let mut incoming = [StereoFrame::SILENCE; 8192];
            let mut output = [StereoFrame::SILENCE; 4096];
            let physical_rate = 48_000.0 * (1.0 + ppm / 1_000_000.0);
            let prefix = 4608;
            let mut supplied = 0;
            let mut elapsed = 0.0;
            let mut iteration = 0;
            let mut output_frames = 0;
            let _ = estimator.observe(prefix, 1_000_000_000);
            while elapsed < 4.0 {
                let frames = [64, 128, 256, 512, 1024, 4096][iteration % 6];
                elapsed += frames as f64 / 48_000.0;
                let jitter = [0.002, -0.002, 0.0][iteration % 3];
                let arrived = prefix + ((elapsed + jitter).max(0.0) * physical_rate).floor() as u64;
                let next = arrived.max(supplied);
                let count = (next - supplied) as usize;
                assert!(count <= incoming.len());
                let indexed_input_frames = incoming.iter_mut().take(count).enumerate();
                for (index, frame) in indexed_input_frames {
                    let phase = (supplied + index as u64) as f64 * 997.0 * std::f64::consts::TAU
                        / physical_rate;
                    *frame = StereoFrame::new(phase.sin() as f32, phase.cos() as f32);
                }
                for packet in incoming[..count].chunks(512) {
                    assert_eq!(producer.push(packet), packet.len(), "ppm={ppm} overflow");
                }
                supplied = next;
                let host_tick = 1_000_000_000
                    + ((supplied - prefix) as f64 / physical_rate * 1_000_000_000.0).round() as u64;
                let _ = estimator.observe(supplied, host_tick);
                let report = processor.render(&mut output[..frames], Some(estimator.speed()));
                assert_eq!(report.produced, frames, "ppm={ppm} report={report:?}");
                assert_eq!(report.missing, 0);
                assert_eq!(report.dropped_lookahead, 0);
                assert!((3000..6500).contains(&report.queued_input));
                let rendered_frames = output.iter().take(frames);
                for frame in rendered_frames {
                    assert!(frame.left.is_finite() && frame.right.is_finite());
                    if output_frames > 256 {
                        let amplitude = frame.left.hypot(frame.right);
                        assert!(
                            (amplitude - 1.0).abs() < 0.0001,
                            "ppm={ppm} amplitude={amplitude}"
                        );
                    }
                    output_frames += 1;
                }
                iteration += 1;
            }
            assert!(output_frames >= 192_000);
        }
    }
    #[test]
    fn startup_shortage_and_recovery_never_replay_old_samples() {
        let (_, undersized) =
            fifo::stereo_queue(128).expect("fixture queue capacity is a nonzero power of two");
        assert!(OutputProcessor::new(undersized, 48_000, 48_000, 704).is_none());
        let (mut producer, consumer) =
            fifo::stereo_queue(4096).expect("fixture queue capacity is a nonzero power of two");
        let mut processor = OutputProcessor::new(consumer, 48_000, 48_000, 704).expect(
            "fixture rates are supported and the target lies above lookahead within queue capacity",
        );
        let mut output = [StereoFrame::new(9.0, 9.0); 512];
        assert!(processor.render(&mut output, None).priming);
        assert!(output.iter().all(|f| *f == StereoFrame::SILENCE));
        let first = [StereoFrame::new(0.5, -0.5); 1024];
        for packet in first.chunks(256) {
            assert_eq!(producer.push(packet), packet.len());
        }
        assert_eq!(processor.render(&mut output, Some(1.0)).produced, 512);
        assert!(output[256].left > 0.49 && output[256].right < -0.49);
        let shortage = processor.render(&mut output, None);
        assert!(shortage.produced > 0 && shortage.missing > 0 && shortage.dropped_lookahead > 0);
        assert!(
            output
                .iter()
                .skip(shortage.produced)
                .all(|f| *f == StereoFrame::SILENCE)
        );
        assert!(processor.render(&mut output, None).priming);
        assert!(output.iter().all(|f| *f == StereoFrame::SILENCE));
        let second = [StereoFrame::new(-0.25, 0.25); 1024];
        for packet in second.chunks(256) {
            assert_eq!(producer.push(packet), packet.len());
        }
        assert_eq!(processor.render(&mut output, Some(1.0)).produced, 512);
        assert!(output[256].left < -0.24 && output[256].right > 0.24);
    }
}
