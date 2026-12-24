//! Capture-owned routing, dry input meters, clock observations and FIFO writes.
//! The HAL adapter supplies validated float samples, not OS pointers.
use crate::Channel;
use crate::FramePosition;
use crate::MAX_BLOCK;
use crate::StereoFrame;
use crate::drift::ClockEstimator;
use crate::drift::Observation;
use crate::fifo::Producer;
use crate::frame;
use crate::meters::MeterWriter;
use crate::routing::AtomicRouting;
use crate::routing::Mode;
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub struct CaptureTimestamp {
    pub frame: u64,
    pub host_tick: u64,
}
#[derive(Clone, Copy, Debug, Default)]
#[must_use]
pub struct CaptureReport {
    pub written: usize,
    pub overflow: usize,
    pub invalid_clock: bool,
    pub format_changed: bool,
    pub unavailable_channel: bool,
    /// Every sample of the selected channels is exactly zero.
    pub silent: bool,
    pub discontinuity: bool,
    pub generation: u64,
    pub speed: f64,
    /// The speed over the last second without smoothing, once a second.
    pub measured_speed: Option<f64>,
}
pub struct CaptureProcessor {
    routing: Arc<AtomicRouting>,
    meters: MeterWriter,
    producer: Producer,
    clock: ClockEstimator,
    scratch: Box<[StereoFrame]>,
    expected_frame: Option<u64>,
    had_clock: bool,
    pending_generation: bool,
}
impl CaptureProcessor {
    /// Takes ownership of the meter writer and queue producer for one callback.
    /// Returns `None` for a zero sample rate or tick frequency, or a failed
    /// reservation of the scratch buffer.
    #[must_use]
    pub fn new(
        routing: Arc<AtomicRouting>,
        meters: MeterWriter,
        producer: Producer,
        sample_rate: u32,
        ticks_per_second: u64,
    ) -> Option<Self> {
        let clock = ClockEstimator::new(sample_rate, ticks_per_second)?;
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(MAX_BLOCK).ok()?;
        scratch.resize(MAX_BLOCK, StereoFrame::SILENCE);
        Some(Self {
            routing,
            meters,
            producer,
            clock,
            scratch: scratch.into_boxed_slice(),
            expected_frame: None,
            had_clock: false,
            pending_generation: false,
        })
    }

    /// now_tick is callback host time for meters; timestamp describes the first
    /// input sample for clock estimation. Preview and mute still update meters.
    /// `channel` gives `frames` samples of each channel below `channels`.
    pub fn process<'buffer>(
        &mut self,
        frames: usize,
        channels: usize,
        now_tick: u64,
        timestamp: Option<CaptureTimestamp>,
        channel: impl Fn(usize) -> Option<Channel<'buffer>>,
    ) -> CaptureReport {
        let mut routing = self.routing.load();
        let mut report = CaptureReport {
            generation: routing.generation,
            speed: self.clock.speed(),
            ..Default::default()
        };
        if frames == 0 {
            return report;
        }
        if frames > self.scratch.len() || channels != self.meters.channels() {
            report.format_changed = true;
            return report;
        }
        let selection = routing.selection;
        report.silent = true;
        for index in 0..channels {
            let selected = index == selection.left() || index == selection.right();
            if routing.overview || selected {
                let Some(samples) = channel(index) else {
                    continue;
                };
                // Among finite values, the largest magnitude has the largest bits, and integers
                // compare faster.
                let peak = samples
                    .iter()
                    .map(|sample| frame::finite(sample).abs().to_bits())
                    .max()
                    .unwrap_or(0);
                report.silent &= !selected || peak == 0;
                self.meters.record(index, f32::from_bits(peak), now_tick);
            }
        }
        report.unavailable_channel = !selection.available(channels);
        let valid = timestamp.filter(|stamp| {
            stamp
                .frame
                .checked_add((frames - 1) as u64)
                .and_then(FramePosition::from_integer)
                .is_some()
        });
        if let Some(stamp) = valid {
            if self
                .expected_frame
                .is_some_and(|expected| expected != stamp.frame)
            {
                self.pending_generation = true;
            }
            match self.clock.observe(stamp.frame, stamp.host_tick) {
                Observation::Accumulating => {}
                Observation::Updated { measured } => report.measured_speed = Some(measured),
                Observation::Discontinuity => self.pending_generation = true,
            }
            self.expected_frame = stamp.frame.checked_add(frames as u64);
            self.had_clock = true;
        } else {
            report.invalid_clock = true;
            if self.had_clock {
                self.pending_generation = true;
                self.expected_frame = None;
                self.had_clock = false;
                self.clock.reset();
            }
        }
        report.speed = self.clock.speed();
        report.discontinuity = self.pending_generation;
        if self.pending_generation {
            if let Some(next) = self.routing.advance_generation(routing) {
                routing = next;
                self.pending_generation = false;
            }
        }
        report.generation = routing.generation;
        if !routing.sending
            || report.unavailable_channel
            || report.invalid_clock
            || self.pending_generation
        {
            return report;
        }
        // Mono has the left channel on both sides.
        let sides = (channel(selection.left()), channel(selection.right()));
        let (Some(left), Some(right)) = sides else {
            report.unavailable_channel = true;
            return report;
        };
        let output = &mut self.scratch[..frames];
        for ((out, left), right) in output.iter_mut().zip(left.iter()).zip(right.iter()) {
            *out = if selection.mode() == Mode::Mix {
                let mixed = frame::finite(left).midpoint(frame::finite(right));
                StereoFrame::new(mixed, mixed)
            } else {
                StereoFrame::new(left, right)
            };
        }
        report.written = self
            .producer
            .push_generation(&self.scratch[..frames], routing.generation);
        if report.written != 0 {
            self.producer.stamp(now_tick);
        }
        report.overflow = frames - report.written;
        if report.overflow != 0 {
            // A full queue contains late audio. Retire that generation rather
            // than playing its backlog after output recovers. The next callback
            // begins a fresh stream; all losses remain explicit in the report.
            report.discontinuity = true;
            self.pending_generation = true;
            if let Some(next) = self.routing.advance_generation(routing) {
                self.pending_generation = false;
                report.generation = next.generation;
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fifo;
    use crate::meters;
    use crate::routing::Selection;

    fn interleaved<const CHANNELS: usize>(
        frames: &[[f32; CHANNELS]],
        channel: usize,
    ) -> Option<Channel<'_>> {
        Channel::new(&frames.as_flattened()[channel..], CHANNELS)
    }

    #[test]
    fn capture_preserves_pcm_bits_and_rounds_mix_once() {
        let selection = Selection::new(1, 2, Mode::Stereo)
            .expect("both fixture channels fit the selection encoding");
        let routing = Arc::new(AtomicRouting::new(selection));
        let (meters, _) = meters::meter_bank(2, 48_000).expect("fixture has two channels");
        let (producer, mut consumer) = fifo::stereo_queue(16).expect("power-of-two capacity");
        let mut capture =
            CaptureProcessor::new(Arc::clone(&routing), meters, producer, 48_000, 48_000)
                .expect("fixture rates are nonzero");
        let smallest = f32::from_bits(1);
        let cases = [
            [smallest, smallest, smallest],
            [-smallest, -smallest, -smallest],
            [smallest, f32::from_bits(2), f32::from_bits(2)],
            [smallest, 0.0, 0.0],
            [smallest, -smallest, 0.0],
            [f32::MAX, f32::MAX, f32::MAX],
            [f32::MAX, -f32::MAX, 0.0],
            [0.25, -0.75, -0.25],
            [-0.0, 0.0, 0.0],
            [-0.0, -0.0, -0.0],
        ];
        for (block, mode) in [Mode::Stereo, Mode::Mono, Mode::Mix]
            .into_iter()
            .enumerate()
        {
            let selection = Selection::new(1, 2, mode).expect("valid fixture selection");
            let route = routing
                .configure(
                    selection, /* sending */ true, /* overview */ false,
                )
                .expect("fixture has generation space");
            let start = (block * cases.len()) as u64;
            let report = capture.process(
                cases.len(),
                2,
                start,
                Some(CaptureTimestamp {
                    frame: start,
                    host_tick: start,
                }),
                |channel| interleaved(&cases, channel),
            );
            assert_eq!(report.written, cases.len());
            let mut output = cases.map(|_| StereoFrame::SILENCE);
            assert_eq!(
                consumer
                    .pop_generation(&mut output, route.generation)
                    .received,
                cases.len()
            );
            for (frame, [left, right, mixed]) in output.into_iter().zip(cases) {
                let expected = match mode {
                    Mode::Stereo => [left, right],
                    Mode::Mono => [left, left],
                    Mode::Mix => [mixed, mixed],
                };
                assert_eq!(
                    [frame.left.to_bits(), frame.right.to_bits()],
                    expected.map(f32::to_bits),
                    "{mode:?} input bits {:08x}, {:08x}",
                    left.to_bits(),
                    right.to_bits()
                );
            }
        }
    }

    #[test]
    fn capture_accepts_the_last_frame_and_rejects_spans_beyond_it() {
        let selection = Selection::new(1, 1, Mode::Mono).expect("valid fixture selection");
        let routing = Arc::new(AtomicRouting::new(selection));
        let started = routing
            .configure(
                selection, /* sending */ true, /* overview */ false,
            )
            .expect("fixture has generation space");
        let (meters, _) = meters::meter_bank(1, 48_000).expect("fixture has one channel");
        let (producer, mut consumer) = fifo::stereo_queue(4).expect("power-of-two capacity");
        let mut capture = CaptureProcessor::new(routing, meters, producer, 48_000, 48_000)
            .expect("fixture rates are nonzero");
        let stamp = CaptureTimestamp {
            frame: FramePosition::MAX_EXACT,
            host_tick: 0,
        };
        let report = capture.process(1, 1, 0, Some(stamp), |channel| {
            interleaved(&[[-0.5; 1]; 2], channel)
        });
        assert!(!report.invalid_clock);
        assert_eq!(report.written, 1);
        let mut output = [StereoFrame::SILENCE];
        assert_eq!(
            consumer
                .pop_generation(&mut output, started.generation)
                .received,
            1
        );
        assert_eq!(output, [StereoFrame::new(-0.5, -0.5)]);

        let outside = capture.process(2, 1, 1, Some(stamp), |channel| {
            interleaved(&[[-0.5; 1]; 2], channel)
        });
        assert!(outside.invalid_clock);
        assert_eq!(outside.written, 0);
        assert_eq!(consumer.available(), 0);
    }

    #[test]
    fn preview_meters_remain_live_and_modes_keep_channels_coherent() {
        let selection = Selection::new(2, 3, Mode::Stereo)
            .expect("fixture channel numbers are nonzero and within the selection encoding");
        let routing = Arc::new(AtomicRouting::new(selection));
        let (meters, reader) = meters::meter_bank(3, 48_000)
            .expect("fixture has 1..=512 channels and a nonzero host clock frequency");
        let (producer, mut consumer) =
            fifo::stereo_queue(1024).expect("fixture queue capacity is a nonzero power of two");
        let mut capture = CaptureProcessor::new(
            Arc::clone(&routing),
            meters,
            producer,
            48_000,
            48_000,
        )
        .expect(
            "fixture rate and host frequency are nonzero; fixed callback scratch allocation fits",
        );
        let empty = capture.process(0, 3, 0, None, |_| panic!("empty callback read"));
        assert!(!empty.format_changed && !empty.invalid_clock);
        assert_eq!(empty.generation, routing.load().generation);
        let sample = |channel| interleaved(&[[0.1, 0.3, -0.6]; 64], channel);
        let report = capture.process(
            64,
            3,
            64,
            Some(CaptureTimestamp {
                frame: 0,
                host_tick: 0,
            }),
            sample,
        );
        assert_eq!(report.written, 0);
        assert_eq!(reader.level(1, 64).current, 0.3);
        assert_eq!(reader.level(2, 64).held_peak, 0.6);
        let started = routing
            .configure(
                selection, /* sending */ true, /* overview */ false,
            )
            .expect("fixture selection is encodable and generation space is not exhausted");
        let _ = capture.process(
            64,
            3,
            128,
            Some(CaptureTimestamp {
                frame: 64,
                host_tick: 64,
            }),
            sample,
        );
        let mut audio = [StereoFrame::SILENCE; 64];
        assert_eq!(
            consumer
                .pop_generation(&mut audio, started.generation)
                .received,
            64
        );
        assert!(audio.iter().all(|f| *f == StereoFrame::new(0.3, -0.6)));
        let mix = Selection::new(2, 3, Mode::Mix)
            .expect("fixture channel numbers are nonzero and within the selection encoding");
        let changed = routing
            .configure(mix, /* sending */ true, /* overview */ true)
            .expect("fixture selection is encodable and generation space is not exhausted");
        assert_eq!(changed.generation, started.generation);
        let _ = capture.process(
            64,
            3,
            192,
            Some(CaptureTimestamp {
                frame: 128,
                host_tick: 128,
            }),
            sample,
        );
        let _ = consumer.pop_generation(&mut audio, changed.generation);
        assert!(audio.iter().all(|f| *f == StereoFrame::new(-0.15, -0.15)));
        assert_eq!(reader.level(0, 192).current, 0.1);
        let _ = capture.process(
            2,
            3,
            194,
            Some(CaptureTimestamp {
                frame: 192,
                host_tick: 192,
            }),
            |channel| interleaved(&[[0.0, f32::NAN, -0.5], [0.0, 0.5, f32::INFINITY]], channel),
        );
        let mut mixed = [StereoFrame::SILENCE; 2];
        assert_eq!(
            consumer
                .pop_generation(&mut mixed, changed.generation)
                .received,
            2
        );
        assert_eq!(
            mixed,
            [StereoFrame::new(-0.25, -0.25), StereoFrame::new(0.25, 0.25)]
        );
    }
    #[test]
    fn missing_channels_do_not_fall_back_and_clock_gaps_retire_audio() {
        let valid = Selection::new(1, 2, Mode::Mono)
            .expect("fixture channel numbers are nonzero and within the selection encoding");
        let routing = Arc::new(AtomicRouting::new(valid));
        routing
            .configure(valid, /* sending */ true, /* overview */ false)
            .expect("fixture selection is encodable and generation space is not exhausted");
        let (meters, _) = meters::meter_bank(2, 48_000)
            .expect("fixture has 1..=512 channels and a nonzero host clock frequency");
        let (producer, mut consumer) =
            fifo::stereo_queue(1024).expect("fixture queue capacity is a nonzero power of two");
        let mut capture = CaptureProcessor::new(
            Arc::clone(&routing),
            meters,
            producer,
            48_000,
            48_000,
        )
        .expect(
            "fixture rate and host frequency are nonzero; fixed callback scratch allocation fits",
        );
        let _ = capture.process(
            64,
            2,
            64,
            Some(CaptureTimestamp {
                frame: 0,
                host_tick: 0,
            }),
            |channel| interleaved(&[[0.5; 2]; 64], channel),
        );
        let before = routing.load().generation;
        let gap = capture.process(
            64,
            2,
            256,
            Some(CaptureTimestamp {
                frame: 192,
                host_tick: 192,
            }),
            |channel| interleaved(&[[-0.2; 2]; 64], channel),
        );
        assert!(gap.discontinuity && gap.generation > before);
        let mut audio = [StereoFrame::SILENCE; 64];
        let transferred = consumer.pop_generation(&mut audio, gap.generation);
        assert_eq!(transferred.discarded, 64);
        assert!(audio.iter().all(|f| *f == StereoFrame::new(-0.2, -0.2)));
        let missing = Selection::new(3, 4, Mode::Stereo)
            .expect("fixture channel numbers are nonzero and within the selection encoding");
        routing
            .configure(missing, /* sending */ true, /* overview */ false)
            .expect("fixture selection is encodable and generation space is not exhausted");
        let unavailable = capture.process(
            64,
            2,
            320,
            Some(CaptureTimestamp {
                frame: 256,
                host_tick: 256,
            }),
            |channel| interleaved(&[[0.9; 2]; 64], channel),
        );
        assert!(unavailable.unavailable_channel && unavailable.written == 0);
        assert_eq!(consumer.available(), 0);
    }
}
