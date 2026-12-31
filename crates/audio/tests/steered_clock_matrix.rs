//! The whole path with a steered device clock: capture, queue, output, control thread, driver
//! and HAL, in virtual time. Losses count from the first sample.
use channelbridge_audio::StereoFrame;
use channelbridge_audio::device_clock::DeviceClock;
use channelbridge_audio::drift::{ClockEstimator, MAXIMUM_OFFSET, OffsetRequests, PPM};
use channelbridge_audio::fifo;
use channelbridge_audio::output_processor::{OutputProcessor, OutputTime, SteerableClock};

const TICKS_PER_SECOND: u64 = 24_000_000;
const TICKS: f64 = TICKS_PER_SECOND as f64;
const PERIOD: u32 = 16_384;
/// The control thread looks at the wanted speed this often.
const CONTROL_SECONDS: f64 = 0.1;
/// Up to this clock error nothing is lost.
const LOSSLESS_PPM: f64 = 0.85 * MAXIMUM_OFFSET * PPM;
/// The correction accepts this error too. But if sending starts before the speed is known, a slower
/// source can leave the queue empty once before the clock has caught up.
const EDGE_PPM: f64 = 0.95 * MAXIMUM_OFFSET * PPM;

#[derive(Clone, Copy, Debug)]
struct Case {
    rate: u32,
    packet: usize,
    block: usize,
    source_ppm: f64,
    /// The output starts this share of a packet after the capture.
    phase: f64,
    /// Callbacks start up to this much late.
    jitter: f64,
    seconds: f64,
    /// A driver that takes the request and ignores it.
    deaf: bool,
    /// Resamples as with an older driver, if false.
    steers: bool,
    /// At the start of each of these times, one side stands still for a while. Then it catches up.
    stall_every: f64,
    capture_stall: f64,
    output_stall: f64,
    /// Seconds at which the capture stands still once, and for how long.
    late: &'static [(f64, f64)],
    /// The second at which a new generation starts.
    restart_at: f64,
    /// The output sees the new generation while a packet of the old one is still on its way.
    overtaken: bool,
}
impl Case {
    /// When a callback that is due at `tick` really runs.
    fn after_stall(&self, tick: f64, start: u64, stall: f64) -> f64 {
        let every = self.stall_every * TICKS;
        let since = (tick - start as f64) % every;
        // The first one comes when the audio runs.
        if tick - (start as f64) < every || since >= stall * TICKS {
            tick
        } else {
            tick - since + stall * TICKS
        }
    }

    fn after_late(&self, tick: f64, start: u64) -> f64 {
        self.late.iter().fold(tick, |tick, &(at, length)| {
            let from = start as f64 + at * TICKS;
            let until = from + length * TICKS;
            if (from..until).contains(&tick) {
                until
            } else {
                tick
            }
        })
    }
}

#[derive(Debug, Default)]
struct Outcome {
    produced: usize,
    missing: usize,
    gaps: usize,
    gaps_after_restart: usize,
    primed_after: f64,
    /// Frames that were not the one after the frame before.
    jumps: usize,
    lowest_queue: usize,
    highest_queue: usize,
    /// Of the speed in the last quarter, in ppm.
    swing: f64,
    requests: usize,
    offset_ppm: f64,
}

/// The HAL's view of the device: the last zero timestamp, and the speed between the last two.
struct HalClock {
    frame: u64,
    tick: u64,
    ticks_per_frame: f64,
}
impl HalClock {
    fn poll(&mut self, clock: DeviceClock, now: u64) {
        let seen = clock.timestamp(now).expect("the clock started");
        if seen.sample_frame > self.frame {
            self.ticks_per_frame =
                (seen.host_ticks - self.tick) as f64 / (seen.sample_frame - self.frame) as f64;
            (self.frame, self.tick) = (seen.sample_frame, seen.host_ticks);
        }
    }
    fn tick_of(&self, frame: u64) -> f64 {
        self.tick as f64 + (frame as f64 - self.frame as f64) * self.ticks_per_frame
    }
}

fn run(case: Case) -> Outcome {
    let rate = f64::from(case.rate);
    let source_rate = rate * (1.0 + case.source_ppm * 1e-6);
    let target = (case.rate as usize * 16 / 1000).max(256);
    let (mut producer, consumer) =
        fifo::stereo_queue((target + 8192).next_power_of_two()).expect("valid queue capacity");
    let steerable = SteerableClock {
        ticks_per_second: TICKS_PER_SECOND,
        period_frames: PERIOD,
        offset_ppb: 0,
    };
    let mut processor = OutputProcessor::new(consumer, case.rate, case.rate, target)
        .and_then(|processor| {
            if case.steers {
                processor.steering(case.rate, steerable)
            } else {
                Some(processor)
            }
        })
        .expect("supported rates and production buffering target");
    let mut estimator = ClockEstimator::new(case.rate, TICKS_PER_SECOND).expect("nonzero rates");
    let start = 1_000_000_u64;
    let mut clock =
        DeviceClock::new(start, TICKS_PER_SECOND, case.rate, PERIOD, 1).expect("nonzero clock");
    let mut hal = HalClock {
        frame: 0,
        tick: start,
        ticks_per_frame: TICKS / rate,
    };
    let mut noise = 1_u32;
    let mut late = || {
        noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(noise >> 16) / 65_536.0 * case.jitter * TICKS
    };
    let end = start as f64 + case.seconds * TICKS;
    // The sample value names its frame, so that a jump is visible in the output.
    let value = |frame: u64| 0.25 + (frame % 4096) as f32 / 8192.0;
    let mut incoming = vec![StereoFrame::SILENCE; case.packet];
    let mut output = vec![StereoFrame::SILENCE; case.block];
    let mut captured = 0_u64;
    let mut played = 0_u64;
    let mut capture_late = late();
    let mut output_late = late();
    let mut next_control = start as f64;
    let mut requests = OffsetRequests::default();
    let mut speed = None;
    let mut last: Option<f32> = None;
    let mut settled = 0;
    let mut generation = 1;
    let mut old_packets = usize::from(case.overtaken);
    let mut outcome = Outcome {
        lowest_queue: usize::MAX,
        ..Outcome::default()
    };
    let (mut slowest, mut fastest) = (f64::MAX, f64::MIN);
    let first_output = case.phase * case.packet as f64 / rate * TICKS;
    loop {
        let captured_at =
            start as f64 + (captured + case.packet as u64) as f64 / source_rate * TICKS;
        let next_capture = case.after_stall(captured_at + capture_late, start, case.capture_stall);
        let next_capture = case.after_late(next_capture, start);
        let due = hal.tick_of(played) + first_output + output_late;
        let next_output = case.after_stall(due, start, case.output_stall);
        let now = next_capture.min(next_output).min(next_control);
        if now > end {
            break;
        }
        if generation == 1 && now >= start as f64 + case.restart_at * TICKS {
            generation = 2;
            processor.set_generation(generation);
            (last, settled) = (None, 0);
        }
        if now == next_control {
            let wanted = processor.wanted_offset_ppb().unwrap_or(0);
            if requests.due(wanted, now as u64, TICKS_PER_SECOND) {
                requests.sent(wanted, now as u64);
                outcome.requests += 1;
                if !case.deaf {
                    clock = clock
                        .steer(now as u64, wanted)
                        .expect("a processor asks for allowed offsets");
                }
            }
            next_control += CONTROL_SECONDS * TICKS;
        } else if now == next_capture {
            for (index, frame) in incoming.iter_mut().enumerate() {
                let value = value(captured + index as u64);
                *frame = StereoFrame::new(value, -value);
            }
            let first = captured_at - case.packet as f64 / source_rate * TICKS;
            let _ = estimator.observe(captured, first as u64);
            speed = Some(estimator.speed());
            let current = if generation == 2 && old_packets != 0 {
                old_packets -= 1;
                1
            } else {
                generation
            };
            let accepted = producer.push_generation(&incoming, current);
            assert_eq!(accepted, incoming.len(), "{case:?}");
            producer.stamp(now as u64);
            captured += case.packet as u64;
            capture_late = late();
        } else {
            hal.poll(clock, now as u64);
            let time = OutputTime {
                now_tick: now as u64,
                device: Some((played, hal.tick_of(played) as u64)),
            };
            let report = processor.render_at(&mut output, speed, Some(time));
            let at = (now - start as f64) / TICKS;
            outcome.produced += report.produced;
            outcome.missing += report.missing;
            outcome.gaps += usize::from(report.missing != 0);
            outcome.gaps_after_restart += usize::from(generation == 2 && report.missing != 0);
            if report.priming || report.missing != 0 {
                last = None;
                settled = 0;
            } else {
                if outcome.primed_after == 0.0 {
                    outcome.primed_after = at;
                }
                for frame in &output {
                    settled += 1;
                    // The first frames fade in.
                    if settled > 64 && !case.deaf && case.steers {
                        if let Some(last) = last {
                            let step = frame.left - last;
                            let wrapped = step + 0.5;
                            if (step - 1.0 / 8192.0).abs() > 1e-6
                                && (wrapped - 1.0 / 8192.0).abs() > 1e-6
                            {
                                outcome.jumps += 1;
                            }
                        }
                        last = Some(frame.left);
                    }
                }
                outcome.lowest_queue = outcome.lowest_queue.min(report.queued_input);
                outcome.highest_queue = outcome.highest_queue.max(report.queued_input);
            }
            if at > case.seconds * 0.75 {
                slowest = slowest.min(processor.correction_ppm());
                fastest = fastest.max(processor.correction_ppm());
            }
            played += case.block as u64;
            output_late = late();
        }
    }
    outcome.swing = fastest - slowest;
    outcome.offset_ppm = processor.correction_ppm();
    outcome
}

const TYPICAL: Case = Case {
    rate: 48_000,
    packet: 512,
    block: 512,
    source_ppm: 0.0,
    phase: 0.3,
    jitter: 0.0005,
    seconds: 60.0,
    deaf: false,
    steers: true,
    stall_every: 1.0e9,
    capture_stall: 0.0,
    output_stall: 0.0,
    late: &[],
    restart_at: f64::MAX,
    overtaken: false,
};

/// Runs every case, and returns one line for each that a listener could hear.
fn audible(cases: &[Case]) -> Vec<String> {
    let threads = 4;
    let check = |case: Case| {
        let outcome = run(case);
        let settled = (outcome.offset_ppm - case.source_ppm).abs() < 200.0;
        let clean = outcome.produced > 0
            && outcome.gaps <= usize::from(case.source_ppm.abs() > LOSSLESS_PPM)
            && outcome.jumps == 0
            && (settled || case.seconds < TYPICAL.seconds);
        let failure = (!clean).then(|| format!("{case:?} {outcome:?}"));
        (outcome.swing, failure)
    };
    let results: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|first| {
                scope.spawn(move || {
                    let mine = cases.iter().skip(first).step_by(threads);
                    mine.map(|case| check(*case)).collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("a case panicked"))
            .collect()
    });
    let worst = results.iter().map(|result| result.0).fold(0.0, f64::max);
    println!("the clock's speed moves by at most {worst:.0} ppm in the last quarter");
    results.into_iter().filter_map(|result| result.1).collect()
}

#[test]
fn steered_clock_passes_every_sample_once() {
    let mut cases = Vec::new();
    for rate in [8_000, 48_000, 768_000] {
        for (packet, block) in [(64, 4096), (512, 512), (4096, 128)] {
            for source_ppm in [-LOSSLESS_PPM, 0.0, LOSSLESS_PPM] {
                cases.push(Case {
                    rate,
                    packet,
                    block,
                    source_ppm,
                    seconds: 12.0,
                    ..TYPICAL
                });
            }
        }
    }
    let failures = audible(&cases);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "takes a minute; use release mode explicitly"]
fn steered_clock_grid_passes_every_sample_once() {
    let mut cases = Vec::new();
    for rate in [8_000, 44_100, 48_000, 192_000, 768_000] {
        for packet in [64, 480, 512, 1024, 4096] {
            for block in [64, 192, 512, 4096] {
                for source_ppm in [
                    -EDGE_PPM,
                    -LOSSLESS_PPM,
                    -30.0,
                    0.0,
                    400.0,
                    LOSSLESS_PPM,
                    EDGE_PPM,
                ] {
                    for (phase, jitter) in [(0.0, 0.0), (0.3, 0.0005), (0.99, 0.002)] {
                        cases.push(Case {
                            rate,
                            packet,
                            block,
                            source_ppm,
                            phase,
                            jitter,
                            ..TYPICAL
                        });
                    }
                }
            }
        }
    }
    println!("{} cases of {} seconds", cases.len(), TYPICAL.seconds);
    let failures = audible(&cases);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_device_that_ignores_requests_is_resampled_without_a_gap() {
    for source_ppm in [-1000.0, -60.0, 0.0, 60.0, 1000.0, EDGE_PPM] {
        for packet in [64, 512, 4096] {
            let case = Case {
                packet,
                source_ppm,
                deaf: true,
                seconds: 20.0,
                ..TYPICAL
            };
            let outcome = run(case);
            let priming = 48_000.0 * case.seconds - outcome.produced as f64;
            println!("{source_ppm} {packet} {outcome:?} silent frames {priming:.0}");
            assert_eq!(outcome.gaps, 0, "{case:?} {outcome:?}");
            // Only the first start.
            assert!(priming < 1_600.0 + 2.0 * packet as f64, "{case:?}");
        }
    }
}

/// A burst that arrives after a delay has to stay queued. One gap more is allowed, because the gaps
/// are shorter and so leave a smaller reserve. The steered clock once skipped it, and
/// then each further delay of the same length was heard again.
#[test]
fn late_callbacks_silence_no_more_than_with_the_resampler() {
    let mut heard = 0;
    for (packet, block) in [(64, 512), (512, 64), (4096, 512)] {
        for stall in [0.03, 0.08] {
            for (capture_stall, output_stall) in [(stall, 0.0), (stall, stall)] {
                for source_ppm in [-60.0, 60.0] {
                    let case = Case {
                        packet,
                        block,
                        source_ppm,
                        seconds: 20.0,
                        stall_every: 3.0,
                        capture_stall,
                        output_stall,
                        ..TYPICAL
                    };
                    let steered = run(case);
                    let resampled = run(Case {
                        steers: false,
                        ..case
                    });
                    heard += resampled.gaps;
                    assert!(
                        steered.gaps <= resampled.gaps + 1
                            // The first start can differ by a callback.
                            && steered.produced + packet.max(block) >= resampled.produced,
                        "{case:?}\n{steered:?}\n{resampled:?}"
                    );
                }
            }
        }
    }
    assert!(heard > 0, "some delays are longer than the reserve");
}

/// After a late burst, the clock runs fast to drain the backlog. A restart drops the backlog, but
/// the clock needs ten seconds to slow down. The queue once started without what this takes from
/// it. A late packet of the old generation once counted as part of the level.
#[test]
fn a_restart_leaves_a_full_reserve() {
    const LATE: (f64, f64) = (29.0, 0.006);
    for (packet, block) in [(480, 480), (512, 512), (512, 64), (1024, 128)] {
        for (late, overtaken) in [
            (&[(5.0, 0.1), LATE][..], false),
            (&[(5.0, 0.1), LATE], true),
            (&[LATE], true),
        ] {
            let case = Case {
                packet,
                block,
                seconds: 40.0,
                late,
                restart_at: 20.0,
                overtaken,
                ..TYPICAL
            };
            let outcome = run(case);
            assert_eq!(outcome.gaps_after_restart, 0, "{case:?}\n{outcome:?}");
            assert_eq!(outcome.jumps, 0, "{case:?}\n{outcome:?}");
        }
    }
}
