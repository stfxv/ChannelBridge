//! What a listener hears from the capture and output callbacks, on a simulated device clock.
//! Assertions read the rendered samples, so they hold for any internal arrangement.
#![cfg(target_os = "macos")]

use channelbridge_audio::StereoFrame;
use channelbridge_audio::capture_processor::CaptureProcessor;
use channelbridge_audio::fifo;
use channelbridge_audio::meters;
use channelbridge_audio::output_processor::{OutputProcessor, OutputTime, SteerableClock};
use channelbridge_audio::routing::AtomicRouting;
use channelbridge_audio::routing::Mode;
use channelbridge_audio::routing::Selection;
use channelbridge_contract::ZERO_TIMESTAMP_PERIOD;
use channelbridge_core::worker::OutputGate;
use channelbridge_driver::DriverAudio;
use channelbridge_hal_abi as hal_abi;
use channelbridge_hal_abi::AudioBuffer;
use channelbridge_hal_abi::AudioBufferList;
use channelbridge_hal_abi::AudioTimestamp;
use channelbridge_hal_abi::StreamFormat;
use channelbridge_macos::buffers::CaptureLayout;
use channelbridge_macos::capture::CaptureCallback;
use channelbridge_macos::native_backend::audio_diagnostics;
use channelbridge_macos::output::OutputCallback;
use std::f64::consts::TAU;
use std::sync::Arc;

type Frame = [f32; 2];

const TICKS_PER_SECOND: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug)]
struct Schedule {
    rate: u32,
    /// Buffered source frames that the output side aims for.
    target: usize,
    packet: usize,
    block: usize,
    /// Source clock speed relative to the output clock.
    offset_ppm: f64,
    /// Delay of the first packet behind an output callback, as a fraction of a packet.
    phase: f64,
    /// The device's clock follows the source, so that samples pass unchanged. It takes each speed
    /// at once here. `steered_clock_matrix.rs` has the delays of the driver and of the HAL.
    steered: bool,
}

/// Calls both callbacks in the order their devices would.
struct Player {
    schedule: Schedule,
    source: fn(u64) -> Frame,
    capture: CaptureCallback,
    output: OutputCallback,
    routing: Arc<AtomicRouting>,
    gate: OutputGate,
    /// Holds packets back. All overdue packets arrive together once this clears.
    capture_stalled: bool,
    packets: u64,
    blocks: u64,
    /// The time of the next output callback in seconds.
    now: f64,
    heard: Vec<Frame>,
}

impl Player {
    fn new(schedule: Schedule, source: fn(u64) -> Frame) -> Self {
        let format = StreamFormat {
            sample_rate: f64::from(schedule.rate),
            format_id: hal_abi::fourcc(b"lpcm"),
            format_flags: 9,
            bytes_per_packet: 8,
            frames_per_packet: 1,
            bytes_per_frame: 8,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        };
        let layout = CaptureLayout::try_new(&[format]).expect("native stereo float32 is supported");
        let routing = Arc::new(AtomicRouting::new(selection()));
        let (writer, _) =
            meters::meter_bank(2, TICKS_PER_SECOND).expect("two meters fit in memory");
        let (producer, consumer) =
            fifo::stereo_queue(16_384).expect("queue capacity is a power of two");
        let processor = CaptureProcessor::new(
            Arc::clone(&routing),
            writer,
            producer,
            schedule.rate,
            TICKS_PER_SECOND,
        )
        .expect("both clock rates are positive");
        let capture = CaptureCallback::new(layout, processor);
        let mut processor =
            OutputProcessor::new(consumer, schedule.rate, schedule.rate, schedule.target)
                .expect("the target fits the queue and exceeds the filter lookahead");
        if schedule.steered {
            let clock = SteerableClock {
                ticks_per_second: TICKS_PER_SECOND,
                period_frames: ZERO_TIMESTAMP_PERIOD,
                offset_ppb: 0,
            };
            processor = processor
                .steering(schedule.rate, clock)
                .expect("equal nominal rates can be steered");
        }
        let gate = OutputGate::default();
        let output = OutputCallback::new(processor, Arc::clone(&routing))
            .expect("callback storage fits in memory")
            .with_source_clock(capture.source_clock())
            .with_output_gate(gate.clone());
        let player = Self {
            schedule,
            source,
            capture,
            output,
            routing,
            gate,
            capture_stalled: false,
            packets: 0,
            blocks: 0,
            now: 0.0,
            heard: Vec::new(),
        };
        player.route(/* sending */ true);
        player
    }

    fn route(&self, sending: bool) {
        self.routing
            .configure(selection(), sending, /* overview */ false)
            .expect("a few route changes stay within the generation space");
    }

    fn play(&mut self, blocks: usize) {
        for _ in 0..blocks {
            self.next_block();
        }
    }

    /// Delivers every packet due by the next output callback, then renders that block.
    fn next_block(&mut self) -> &[Frame] {
        let rate = f64::from(self.schedule.rate);
        let source_rate = rate * (1.0 + self.schedule.offset_ppm * 1e-6);
        let packet = self.schedule.packet as f64;
        let delay = self.schedule.phase * packet / rate;
        let now = self.now;
        while !self.capture_stalled
            && self.delivered() as f64 + packet <= (now - delay) * source_rate
        {
            self.capture_packet(source_rate, delay);
        }
        let first = self.blocks * self.schedule.block as u64;
        self.blocks += 1;
        let speed = 1.0 + f64::from(self.output.wanted_offset_ppb().unwrap_or(0)) * 1e-9;
        self.now += self.schedule.block as f64 / (rate * speed);
        let now_tick = host_time(now);
        self.render_block(OutputTime {
            now_tick,
            device: Some((first, now_tick)),
        })
    }

    fn capture_packet(&mut self, source_rate: f64, delay: f64) {
        let first = self.delivered();
        self.packets += 1;
        let mut samples = (first..self.delivered())
            .map(self.source)
            .collect::<Vec<_>>();
        let input = stereo_buffer(&mut samples);
        let stamp = |seconds: f64| AudioTimestamp {
            sample_time: first as f64,
            host_time: host_time(seconds),
            flags: 3,
            ..Default::default()
        };
        let captured = stamp(first as f64 / source_rate);
        let arrived = stamp(self.delivered() as f64 / source_rate + delay);
        // SAFETY: The descriptor covers `samples`, which outlives this call with both timestamps.
        unsafe { self.capture.process(&input, &arrived, &captured) };
    }

    fn render_block(&mut self, time: OutputTime) -> &[Frame] {
        let start = self.heard.len();
        // The callback must overwrite whatever the device buffer held.
        self.heard
            .resize(start + self.schedule.block, [f32::NAN; 2]);
        let block = &mut self.heard[start..];
        let mut output = stereo_buffer(block);
        // SAFETY: The descriptor covers `block`, borrowed exclusively for this call.
        unsafe { self.output.process(&mut output, Some(time)) };
        assert!(
            block.iter().flatten().all(|sample| sample.is_finite()),
            "every callback fills its whole buffer"
        );
        block
    }

    fn delivered(&self) -> u64 {
        self.packets * self.schedule.packet as u64
    }
}

fn host_time(seconds: f64) -> u64 {
    // One second of headroom keeps it positive.
    ((seconds + 1.0) * TICKS_PER_SECOND as f64).round() as u64
}

fn selection() -> Selection {
    Selection::new(1, 2, Mode::Stereo).expect("channels one and two are encodable")
}

fn stereo_buffer(samples: &mut [Frame]) -> AudioBufferList {
    AudioBufferList {
        count: 1,
        buffers: [AudioBuffer {
            channels: 2,
            byte_size: size_of_val(samples) as u32,
            data: samples.as_mut_ptr().cast(),
        }],
    }
}

const LEVEL: Frame = [0.5, -0.25];

/// With a constant input, every change in the output is a gain change.
fn constant(_: u64) -> Frame {
    LEVEL
}

/// Every fade lasts this long, so a gain may move by at most its inverse per frame.
const RAMP_FRAMES: usize = 64;
/// A stream that begins mid-signal also rings in the interpolation filter.
const ONSET_RINGING: f32 = 1.5;

/// Largest gain change between neighbouring frames, as a multiple of the ramp's own slope.
fn steepest_ramp(heard: &[Frame]) -> f32 {
    let change =
        |pair: &[Frame], side: usize| ((pair[1][side] - pair[0][side]) / LEVEL[side]).abs();
    let steepest = heard
        .windows(2)
        .map(|pair| change(pair, 0).max(change(pair, 1)))
        .fold(0.0, f32::max);
    steepest * RAMP_FRAMES as f32
}

fn all_silent(heard: &[Frame]) -> bool {
    !heard.is_empty() && heard.iter().all(|frame| *frame == [0.0; 2])
}

fn all_at(heard: &[Frame], level: Frame) -> bool {
    let near = |frame: &Frame, side: usize| (frame[side] - level[side]).abs() < 0.0005;
    !heard.is_empty() && heard.iter().all(|frame| near(frame, 0) && near(frame, 1))
}

const VOICE: Schedule = Schedule {
    rate: 48_000,
    target: 768,
    packet: 512,
    block: 512,
    offset_ppm: 0.0,
    phase: 0.5,
    steered: false,
};

/// Through the resampler, and with a clock that follows the source.
const BOTH_WAYS: [Schedule; 2] = [
    VOICE,
    Schedule {
        steered: true,
        ..VOICE
    },
];

#[test]
fn listener_hears_a_ramp_when_muting_and_unmuting() {
    for voice in BOTH_WAYS {
        // Blocks shorter than the ramp let a mute change land in the middle of one.
        let mut player = Player::new(Schedule { block: 48, ..voice }, constant);
        player.play(60);
        let muted = player.heard.len();
        assert!(all_at(&player.heard[muted - 1..], LEVEL));

        player.gate.set_muted(true);
        player.play(20);
        assert!(all_silent(&player.heard[muted + RAMP_FRAMES..]));

        let unmuted = player.heard.len();
        player.gate.set_muted(false);
        player.play(20);
        assert!(all_at(&player.heard[unmuted + RAMP_FRAMES..], LEVEL));

        for muted in [true, false, true, false] {
            player.gate.set_muted(muted);
            player.play(1);
        }
        let steepest = steepest_ramp(&player.heard[muted - 1..]);
        assert!(steepest < 1.01, "gain moved {steepest} times the ramp");
    }
}

#[test]
fn listener_hears_a_ramp_on_start_and_silence_after_stop() {
    for voice in BOTH_WAYS {
        let mut player = Player::new(voice, constant);
        player.play(6);
        let stopped = player.heard.len();
        assert!(all_at(&player.heard[stopped - 1..], LEVEL));

        // Stop may cut the signal at once, so only the silence after a ramp's length is required.
        player.route(/* sending */ false);
        player.play(4);
        assert!(all_silent(&player.heard[stopped + RAMP_FRAMES..]));

        let restarted = player.heard.len();
        player.route(/* sending */ true);
        player.play(6);
        assert!(all_at(&player.heard[player.heard.len() - 1..], LEVEL));
        for started in [&player.heard[..stopped], &player.heard[restarted - 1..]] {
            let steepest = steepest_ramp(started);
            assert!(
                steepest < ONSET_RINGING,
                "gain moved {steepest} times the ramp"
            );
        }
    }
}

#[test]
fn listener_hears_a_ramp_into_and_out_of_a_shortage() {
    for voice in BOTH_WAYS {
        let mut player = Player::new(voice, constant);
        player.play(6);
        assert!(all_at(&player.heard[player.heard.len() - 1..], LEVEL));

        // This schedule leaves more than one ramp of audio in the last block before the shortage.
        player.capture_stalled = true;
        player.play(5);
        assert!(all_silent(
            &player.heard[player.heard.len() - voice.block..]
        ));

        player.capture_stalled = false;
        player.play(4);
        assert!(all_at(&player.heard[player.heard.len() - 1..], LEVEL));
        let steepest = steepest_ramp(&player.heard);
        assert!(
            steepest < ONSET_RINGING,
            "gain moved {steepest} times the ramp"
        );
    }
}

#[test]
fn listener_hears_each_input_on_its_own_side() {
    for voice in BOTH_WAYS {
        let left_only: fn(u64) -> Frame = |_| [0.5, 0.0];
        let right_only: fn(u64) -> Frame = |_| [0.0, 0.5];
        for source in [left_only, right_only] {
            let mut player = Player::new(voice, source);
            player.play(6);
            assert!(all_at(
                &player.heard[player.heard.len() - voice.block..],
                source(0)
            ));
        }
    }
}

/// Every pattern of bits that a finite sample can have, in an order that never repeats within a run.
fn any_bits(frame: u64) -> Frame {
    let mixed = (frame + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    [mixed as u32, (mixed >> 32) as u32].map(|bits| {
        let sample = f32::from_bits(bits);
        if sample.is_finite() { sample } else { -0.0 }
    })
}

/// Follows the samples from the input device to an application that records the virtual microphone.
#[test]
fn a_recording_has_the_bits_of_the_source() {
    const RECORDED: usize = 480;
    for rate in [44_100, 48_000, 192_000] {
        for (packet, block) in [(512, 512), (480, 128), (4096, 512)] {
            for offset_ppm in [-1000.0, 0.0, 1000.0] {
                let schedule = Schedule {
                    rate,
                    target: rate as usize * 16 / 1000,
                    packet,
                    block,
                    offset_ppm,
                    phase: 0.5,
                    steered: true,
                };
                let mut player = Player::new(schedule, any_bits);
                let driver = DriverAudio::new(65_536).expect("the capacity of the real driver");
                let mut recording = Vec::<StereoFrame>::new();
                for first in (0..5 * rate as usize).step_by(block) {
                    let mix: Vec<_> = player
                        .next_block()
                        .iter()
                        .map(|&[left, right]| StereoFrame::new(left, right))
                        .collect();
                    assert_eq!(driver.write(first as f64, &mix).valid, block);
                    while recording.len() + RECORDED <= first + block {
                        let mut frames = [StereoFrame::SILENCE; RECORDED];
                        let read = driver.read(recording.len() as f64, &mut frames);
                        assert_eq!(read.missing, 0);
                        recording.extend(frames);
                    }
                }
                let bits = |[left, right]: Frame| [left.to_bits(), right.to_bits()];
                let started = recording
                    .iter()
                    .position(|frame| *frame != StereoFrame::SILENCE)
                    .expect("sending is on");
                let heard = &recording[started + RAMP_FRAMES..];
                let frame = |frame: &StereoFrame| bits([frame.left, frame.right]);
                let source = (0..rate.into())
                    .find(|&source| bits(any_bits(source)) == frame(&heard[0]))
                    .unwrap_or_else(|| {
                        panic!("the first sample is not the source's: {schedule:?}")
                    });
                let changed = (source..)
                    .zip(heard)
                    .position(|(source, heard)| bits(any_bits(source)) != frame(heard));
                assert_eq!(changed, None, "{schedule:?}");
            }
        }
    }
}

/// The clock loop works in seconds. The lowest supported rate runs the same loop on the
/// fewest samples.
const LONG_RUN: Schedule = Schedule {
    rate: 8_000,
    target: 256,
    packet: 8,
    block: 8,
    offset_ppm: 0.0,
    phase: 0.5,
    steered: false,
};
const TONE_PERIOD: u64 = 16;
const TONE_LEVEL: f64 = 0.5;

/// The two sides are a quarter period apart, so one output frame identifies the source position.
fn tone(frame: u64) -> Frame {
    let angle = (frame % TONE_PERIOD) as f64 / TONE_PERIOD as f64 * TAU;
    [
        (TONE_LEVEL * angle.cos()) as f32,
        (TONE_LEVEL * angle.sin()) as f32,
    ]
}

const READING_FRAMES: usize = 480;
/// The correction may not exceed 2000 ppm or move by more than 200 ppm in a second.
const PITCH_LIMIT: f64 = 0.002;
const SLEW_LIMIT: f64 = 200.0;

struct Reading {
    seconds: f64,
    /// Playback speed over the last `READING_FRAMES`, relative to the source's nominal rate.
    pitch_ppm: f64,
    /// Source frames delivered to the capture callback and not yet heard.
    queued: f64,
}

/// Plays a tone and follows the source position through every output frame.
/// Panics on a gap, a skipped or repeated source frame, or a pitch change above the slew limit.
fn follow_tone(schedule: Schedule, seconds: usize) -> Vec<Reading> {
    let mut player = Player::new(schedule, tone);
    let mut readings = Vec::<Reading>::new();
    let mut frames = 0_u64;
    let mut position = 0.0;
    let mut previous = None;
    let rate = schedule.rate as usize;
    let reading_blocks = READING_FRAMES / schedule.block;
    assert_eq!(
        READING_FRAMES % schedule.block,
        0,
        "readings end on a block"
    );
    for block in 1..=seconds * rate / schedule.block {
        for frame in player.next_block() {
            let (left, right) = (f64::from(frame[0]), f64::from(frame[1]));
            if frames == 0 && *frame == [0.0; 2] {
                continue;
            }
            frames += 1;
            // Skip the fade-in and the filter's onset. Playback begins at source frame zero.
            if frames <= 256 {
                position = (frames - 1) as f64;
                continue;
            }
            assert!(
                (left.hypot(right) - TONE_LEVEL).abs() < 0.001,
                "tone interrupted at output frame {frames}: {frame:?}"
            );
            let period = TONE_PERIOD as f64;
            let heard = right.atan2(left) / TAU * period;
            let deviation =
                (heard - position - 1.0 + period / 2.0).rem_euclid(period) - period / 2.0;
            assert!(
                frames == 257 || deviation.abs() < PITCH_LIMIT * 1.05,
                "source position jumped by {deviation} at output frame {frames}"
            );
            position += 1.0 + deviation;
        }
        if frames <= 256 || block % reading_blocks != 0 {
            continue;
        }
        if let Some(previous) = previous.replace(position) {
            let reading = Reading {
                seconds: (block * schedule.block) as f64 / rate as f64,
                pitch_ppm: ((position - previous) / READING_FRAMES as f64 - 1.0) * 1e6,
                queued: player.delivered() as f64 - position - 1.0,
            };
            if let Some(last) = readings.last() {
                let slew =
                    (reading.pitch_ppm - last.pitch_ppm).abs() / (reading.seconds - last.seconds);
                assert!(
                    slew < SLEW_LIMIT * 1.05,
                    "pitch moved at {slew} ppm/s after {} s",
                    reading.seconds
                );
            }
            readings.push(reading);
        }
    }
    readings
}

/// Smallest and largest value of one property over a whole run.
fn range(readings: &[Reading], value: impl Fn(&Reading) -> f64) -> (f64, f64) {
    readings
        .iter()
        .map(value)
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), value| {
            (low.min(value), high.max(value))
        })
}

// The bounds below are limits on what may be heard, with room above the measured figure in each
// comment. A better controller also meets them.

#[test]
fn listener_hears_a_fast_source_followed_without_a_wide_swing_or_flutter() {
    let offset_ppm = 1000.0;
    let schedule = Schedule {
        offset_ppm,
        ..LONG_RUN
    };
    let readings = follow_tone(schedule, 14);

    // Measured: 25 frames. The slew limit alone costs 20 while the pitch moves to the new speed.
    let (_, longest_queue) = range(&readings, |reading| reading.queued);
    let excess = longest_queue - schedule.target as f64;
    assert!(excess < 32.0, "queue grew {excess} frames past its target");

    // Measured: 485 ppm above the source speed.
    let (_, highest_pitch) = range(&readings, |reading| reading.pitch_ppm);
    let overshoot = highest_pitch - offset_ppm;
    assert!(overshoot < 700.0, "pitch overshot by {overshoot} ppm");

    // Once a second here, a packet slides past the output callback and moves the queue by its
    // own length. Measured: 58 ppm/s. A controller that chases each packet reaches 130 ppm/s.
    let followed = readings
        .iter()
        .skip_while(|reading| reading.seconds < 8.0)
        .collect::<Vec<_>>();
    let motion = followed
        .windows(2)
        .map(|pair| (pair[1].pitch_ppm - pair[0].pitch_ppm).abs())
        .sum::<f64>()
        / (followed[followed.len() - 1].seconds - followed[0].seconds);
    assert!(motion < 100.0, "pitch kept moving at {motion} ppm/s");
}

#[test]
fn the_window_warns_only_of_a_source_that_the_correction_cannot_follow() {
    for (offset_ppm, warns) in [
        (-2300.0, true),
        (-1900.0, false),
        (1900.0, false),
        (2300.0, true),
    ] {
        let schedule = Schedule {
            offset_ppm,
            packet: 80,
            block: 80,
            steered: true,
            ..LONG_RUN
        };
        let mut player = Player::new(schedule, constant);
        player.play(20 * schedule.rate as usize / schedule.block);
        let (capture, output) = (player.capture.stats(), player.output.stats());
        let shown = audio_diagnostics(&capture, &output);
        assert_eq!(shown.source_beyond_correction, warns, "{offset_ppm} ppm");
        let [lowest, highest] = shown.source_speed_range_ppm.expect("many seconds passed");
        assert!((lowest - offset_ppm).abs() < 1.0 && (highest - offset_ppm).abs() < 1.0);
        let deviation = shown
            .virtual_clock_deviation_ppm
            .expect("the clock is steered");
        assert!(
            deviation < 1.0,
            "the clock runs as asked, but {deviation} ppm off"
        );
    }
}

#[test]
fn listener_hears_a_short_queue_refilled_without_a_wide_swing() {
    let schedule = Schedule {
        packet: 32,
        block: 32,
        ..LONG_RUN
    };
    let readings = follow_tone(schedule, 18);

    let (shortest_queue, longest_queue) = range(&readings, |reading| reading.queued);
    let deficit = schedule.target as f64 - shortest_queue;
    assert!(deficit > 30.0, "the run must start one packet short");
    // Measured: 15 frames. An undamped loop swings as far past the target as it started below it.
    let overshoot = longest_queue - schedule.target as f64;
    assert!(overshoot < 20.0, "queue overshot by {overshoot} frames");

    // Measured: 527 ppm.
    let (lowest_pitch, highest_pitch) = range(&readings, |reading| reading.pitch_ppm);
    let swing = highest_pitch.max(-lowest_pitch);
    assert!(swing < 700.0, "pitch swung by {swing} ppm");
}

#[test]
fn listener_hears_no_gap_when_a_slow_source_slips_by_a_packet() {
    let schedule = Schedule {
        packet: 80,
        block: 80,
        offset_ppm: -100.0,
        // The packet then misses its output callback for the first time after three seconds.
        phase: 0.97,
        ..LONG_RUN
    };
    let readings = follow_tone(schedule, 5);
    let (shortest_queue, _) = range(&readings, |reading| reading.queued);
    assert!(
        shortest_queue < (schedule.target - schedule.packet / 2) as f64,
        "the run must include the missed packet"
    );
}
