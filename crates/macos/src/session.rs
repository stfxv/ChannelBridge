//! Prepare all audio ownership before HAL registration. No I/O starts here.
use crate::buffers::CaptureLayout;
use crate::capture::CaptureCallback;
use crate::devices;
use crate::devices::Stream;
use crate::output::OutputCallback;
use channelbridge_audio::MAX_BLOCK;
use channelbridge_audio::capture_processor::CaptureProcessor;
use channelbridge_audio::fifo;
use channelbridge_audio::meters;
use channelbridge_audio::meters::MeterReader;
use channelbridge_audio::output_processor::{OutputProcessor, SteerableClock};
use channelbridge_audio::routing::AtomicRouting;
use channelbridge_audio::routing::Selection;
use channelbridge_contract::ClockOffset;
use channelbridge_contract::ZERO_TIMESTAMP_PERIOD;
use channelbridge_hal_abi as hal_abi;
use channelbridge_hal_abi::ObjectId;
use channelbridge_hal_abi::StreamFormat;
use std::error::Error;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;

/// Audio that waits before the output, for packets that arrive late. Provisional: the margin that a
/// real device needs has to be measured.
const QUEUE_MILLISECONDS: usize = 16;
/// Its least length in frames, for low rates.
const SMALLEST_QUEUE: usize = 256;

pub struct PreparedSession {
    pub capture: CaptureCallback,
    pub output: OutputCallback,
    pub routing: Arc<AtomicRouting>,
    pub meters: MeterReader,
    pub source_streams: Vec<Stream>,
    pub input_rate: u32,
    pub output_rate: u32,
    /// Whether the output wants to steer the virtual device's clock.
    steers_clock: bool,
}
impl PreparedSession {
    /// Caller chooses device IDs by explicit UID and checks they remain valid.
    /// Rate-follow negotiation and per-IOProc stream disabling precede Start.
    pub fn prepare(
        source: ObjectId,
        target: ObjectId,
        selection: Selection,
        ticks_per_second: u64,
    ) -> Result<Self, Box<dyn Error>> {
        if source == target {
            return Err("input and virtual output must be different devices".into());
        }
        // On variable-size devices fsiz gives the minimum and vfsz gives the maximum.
        for selector in [hal_abi::fourcc(b"fsiz"), hal_abi::fourcc(b"vfsz")] {
            validate_input_buffer_size(devices::property(
                source,
                selector,
                hal_abi::fourcc(b"glob"),
            ))?;
        }
        let source_streams = devices::streams(source, hal_abi::fourcc(b"inpt"))?;
        let target_streams = devices::streams(target, hal_abi::fourcc(b"outp"))?;
        let input = source_streams
            .iter()
            .map(|stream| stream.virtual_format)
            .collect::<Vec<_>>();
        let output = target_streams
            .iter()
            .map(|stream| stream.virtual_format)
            .collect::<Vec<_>>();
        // A driver without this property keeps its nominal speed, and the app resamples.
        let clock = devices::clock_offset(target).ok();
        let mut session = Self::from_formats(&input, &output, selection, ticks_per_second, clock)?;
        session.source_streams = source_streams;
        Ok(session)
    }
    fn from_formats(
        input: &[StreamFormat],
        output: &[StreamFormat],
        selection: Selection,
        ticks_per_second: u64,
        clock: Option<ClockOffset>,
    ) -> Result<Self, Box<dyn Error>> {
        let layout = CaptureLayout::try_new(input)?;
        if !selection.available(layout.channels()) {
            return Err("selected input channel is unavailable".into());
        }
        let [format] = output else {
            return Err("virtual output must have one stereo stream".into());
        };
        if format.format_id != hal_abi::fourcc(b"lpcm")
            || format.format_flags != 9
            || format.bits_per_channel != 32
            || format.channels_per_frame != 2
            || format.bytes_per_frame != 8
            || format.bytes_per_packet != 8
            || format.frames_per_packet != 1
        {
            return Err("virtual output must be native interleaved float32 stereo".into());
        }
        let rate = |value: f64| -> Result<u32, Box<dyn Error>> {
            if !value.is_finite() || value.fract() != 0.0 || !(8000.0..=768000.0).contains(&value) {
                return Err("unsupported audio rate".into());
            }
            Ok(value as u32)
        };
        let input_rate = rate(layout.sample_rate())?;
        let output_rate = rate(format.sample_rate)?;
        let routing = Arc::new(AtomicRouting::new(selection));
        let (writer, meters) = meters::meter_bank(layout.channels(), ticks_per_second)
            .ok_or("cannot allocate input meters")?;
        let target = (input_rate as usize * QUEUE_MILLISECONDS / 1000).max(SMALLEST_QUEUE);
        let capacity = (target + 2 * MAX_BLOCK).next_power_of_two();
        let (producer, consumer) =
            fifo::stereo_queue(capacity).ok_or("cannot allocate input queue")?;
        let processor = CaptureProcessor::new(
            Arc::clone(&routing),
            writer,
            producer,
            input_rate,
            ticks_per_second,
        )
        .ok_or("cannot prepare capture")?;
        let capture = CaptureCallback::new(layout, processor);
        let mut processor = OutputProcessor::new(consumer, input_rate, output_rate, target)
            .ok_or("cannot prepare rate conversion")?;
        // Two different nominal rates always need the resampler.
        let clock = clock.filter(|_| input_rate == output_rate);
        if let Some(offset) = clock {
            processor = processor
                .steering(
                    output_rate,
                    SteerableClock {
                        ticks_per_second,
                        period_frames: ZERO_TIMESTAMP_PERIOD,
                        offset_ppb: offset.ppb,
                    },
                )
                .ok_or("cannot prepare the virtual device's clock")?;
        }
        let output = OutputCallback::new(processor, Arc::clone(&routing))
            .ok_or("cannot allocate output storage")?
            .with_source_clock(capture.source_clock());
        Ok(Self {
            capture,
            output,
            routing,
            meters,
            source_streams: Vec::new(),
            input_rate,
            output_rate,
            steers_clock: clock.is_some(),
        })
    }
}
fn validate_input_buffer_size(
    property: Result<Vec<u8>, devices::Error>,
) -> Result<(), Box<dyn Error>> {
    let bytes = match property {
        Ok(bytes) => bytes,
        Err(devices::Error::Hal(status))
            if [hal_abi::fourcc(b"who?"), hal_abi::fourcc(b"unop")].contains(&(status as u32)) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let frames = u32::from_ne_bytes(
        bytes
            .try_into()
            .map_err(|_| devices::Error::MalformedProperty)?,
    );
    if frames > crate::buffers::MAX_CALLBACK_FRAMES {
        return Err(format!(
            "入力機器が要求するバッファサイズは {frames} フレームです。機器の設定で {} フレーム以下に変更してください。",
            crate::buffers::MAX_CALLBACK_FRAMES
        ).into());
    }
    Ok(())
}
/// One input device and the virtual device of this build, `contract::DEPLOYMENT`.
/// Both IOProcs keep running for preview/stop; sending is controlled atomically.
pub struct TestSession {
    pub(crate) source_id: ObjectId,
    pub(crate) target_id: ObjectId,
    pub(crate) rate: u32,
    pub(crate) steers_clock: bool,
    pub(crate) virtual_streams: Vec<Stream>,
    capture: crate::io::Registration<CaptureCallback>,
    output: crate::io::Registration<OutputCallback>,
    pub routing: Arc<AtomicRouting>,
    pub meters: MeterReader,
    pub source_streams: Vec<Stream>,
}
impl TestSession {
    pub fn preview(
        source_uid: &str,
        selection: Selection,
        ticks_per_second: u64,
        output_gate: channelbridge_core::worker::OutputGate,
    ) -> Result<Self, Box<dyn Error>> {
        let devices = devices::list()?;
        let (source, target) = devices::route_devices(&devices, source_uid)?;
        let (source, target) = (source.id, target.id);
        let mut prepared = PreparedSession::prepare(source, target, selection, ticks_per_second)?;
        prepared.output = prepared.output.with_output_gate(output_gate);
        if prepared.input_rate != prepared.output_rate {
            return Err("virtual rate must follow source before starting preview".into());
        }
        let mut virtual_streams = devices::streams(target, hal_abi::fourcc(b"inpt"))?;
        virtual_streams.extend(devices::streams(target, hal_abi::fourcc(b"outp"))?);
        let mut capture = crate::io::Registration::try_new(source, prepared.capture)?;
        if let Err(error) = capture.disable_streams(crate::io::Direction::Output) {
            return Err(failed_start(error, Some(capture), None));
        }
        let mut output = match crate::io::Registration::try_new(target, prepared.output) {
            Ok(output) => output,
            Err(error) => return Err(failed_start(error.into(), Some(capture), None)),
        };
        if let Err(error) = output.disable_streams(crate::io::Direction::Input) {
            return Err(failed_start(error, Some(capture), Some(output)));
        }
        // Output starts silent; source first fills dry preview meters. No sending
        // is enabled until the caller explicitly changes the routing snapshot.
        if let Err(error) = output.start() {
            return Err(failed_start(error.into(), Some(capture), Some(output)));
        }
        if let Err(error) = capture.start() {
            return Err(failed_start(error.into(), Some(capture), Some(output)));
        }
        Ok(Self {
            virtual_streams,
            source_id: source,
            target_id: target,
            rate: prepared.input_rate,
            steers_clock: prepared.steers_clock,
            capture,
            output,
            routing: prepared.routing,
            meters: prepared.meters,
            source_streams: prepared.source_streams,
        })
    }
    #[must_use]
    pub fn stats(&self) -> (crate::capture::CaptureStats, crate::output::OutputStats) {
        (
            self.capture.handler().stats(),
            self.output.handler().stats(),
        )
    }
    #[must_use]
    pub(crate) fn wanted_offset_ppb(&self) -> Option<i32> {
        self.output.handler().wanted_offset_ppb()
    }
    pub fn close(self) -> Result<(), ShutdownError> {
        let route = self.routing.load();
        let route_stopped = self
            .routing
            .configure(route.selection, /* sending */ false, route.overview)
            .is_some();
        // Attempt both cleanups even if one reports an error. Each owner retains
        // its own callback storage whenever successful teardown is unconfirmed.
        let output = self.output.close();
        let capture = self.capture.close();
        shutdown_result(output, capture, route_stopped)
    }
}

/// Preserve both directions' teardown outcomes instead of returning the first.
#[derive(Debug, Clone, Copy)]
pub struct ShutdownError {
    pub output: Option<crate::io::IoError>,
    pub input: Option<crate::io::IoError>,
    pub route_stopped: bool,
}
impl ShutdownError {
    #[must_use]
    pub fn retained_io_contexts(&self) -> u64 {
        self.output
            .iter()
            .chain(self.input.iter())
            .filter(|error| error.context_retained)
            .count() as u64
    }
    #[must_use]
    pub fn requires_stop(&self) -> bool {
        !self.route_stopped
            || self
                .output
                .iter()
                .chain(self.input.iter())
                .any(|error| error.disposition == crate::io::IoDisposition::Fatal)
    }
    #[must_use]
    pub fn context_retained(&self) -> bool {
        self.output
            .iter()
            .chain(self.input.iter())
            .any(|error| error.context_retained)
    }
}
impl Display for ShutdownError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let text = |error: Option<crate::io::IoError>| {
            error.map_or_else(|| "closed".into(), |error| error.to_string())
        };
        write!(
            f,
            "session shutdown failed; route stopped: {}; output: {}; input: {}; context retained: {}",
            self.route_stopped,
            text(self.output),
            text(self.input),
            self.context_retained()
        )
    }
}
impl Error for ShutdownError {}
fn shutdown_result<O, I>(
    output: Result<O, crate::io::IoError>,
    input: Result<I, crate::io::IoError>,
    route_stopped: bool,
) -> Result<(), ShutdownError> {
    let output = output.err();
    let input = input.err();
    if output.is_none() && input.is_none() && route_stopped {
        Ok(())
    } else {
        Err(ShutdownError {
            output,
            input,
            route_stopped,
        })
    }
}

/// Startup cause and all cleanup errors, preserving whether callbacks may remain.
#[derive(Debug)]
pub struct StartupError {
    pub cause: String,
    pub cleanup_errors: Vec<String>,
    pub context_retained: bool,
    pub requires_stop: bool,
    pub retained_io_contexts: u64,
}
impl Display for StartupError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}; cleanup: {}; callback context retained: {}",
            self.cause,
            self.cleanup_errors.join(", "),
            self.context_retained
        )
    }
}
impl Error for StartupError {}
#[must_use]
fn failed_start(
    cause: Box<dyn Error>,
    capture: Option<crate::io::Registration<CaptureCallback>>,
    output: Option<crate::io::Registration<OutputCallback>>,
) -> Box<dyn Error> {
    let retained = cause
        .downcast_ref::<crate::io::IoError>()
        .is_some_and(|error| error.context_retained);
    let mut outcomes = Vec::new();
    if let Some(output) = output {
        if let Err(error) = output.close() {
            outcomes.push(error);
        }
    }
    if let Some(capture) = capture {
        if let Err(error) = capture.close() {
            outcomes.push(error);
        }
    }
    Box::new(startup_error(cause.to_string(), retained, outcomes))
}
#[must_use]
fn startup_error(cause: String, retained: bool, outcomes: Vec<crate::io::IoError>) -> StartupError {
    StartupError {
        cause,
        context_retained: retained || outcomes.iter().any(|error| error.context_retained),
        requires_stop: retained
            || outcomes
                .iter()
                .any(|error| error.disposition == crate::io::IoDisposition::Fatal),
        retained_io_contexts: u64::from(retained)
            + outcomes
                .iter()
                .filter(|error| error.context_retained)
                .count() as u64,
        cleanup_errors: outcomes
            .into_iter()
            .map(|error| error.to_string())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use channelbridge_audio::output_processor::OutputTime;
    use channelbridge_audio::routing::Mode;
    #[test]
    fn input_buffer_limit_is_checked_before_callback_registration() {
        for frames in [64_u32, 4096] {
            assert!(validate_input_buffer_size(Ok(frames.to_ne_bytes().to_vec())).is_ok());
        }
        let error = validate_input_buffer_size(Ok(8192_u32.to_ne_bytes().to_vec()))
            .expect_err("8192 frames exceed the capture scratch capacity");
        assert!(error.to_string().contains("8192"));
        assert!(error.to_string().contains("4096"));
        assert!(
            validate_input_buffer_size(Err(devices::Error::Hal(hal_abi::fourcc(b"who?") as i32)))
                .is_ok()
        );
        assert!(validate_input_buffer_size(Ok(vec![1, 2])).is_err());
    }
    #[test]
    fn removed_device_retention_permits_retry_and_is_counted_in_startup_and_shutdown() {
        let removed = || crate::io::IoError {
            operation: "destroy",
            status: channelbridge_hal_abi::fourcc(b"!dev") as i32,
            context_retained: true,
            disposition: crate::io::IoDisposition::RemovedDevice,
        };
        let shutdown = super::shutdown_result::<(), ()>(Err(removed()), Ok(()), true)
            .expect_err("injected output removal is preserved in the shutdown error");
        assert!(!shutdown.requires_stop());
        assert_eq!(shutdown.retained_io_contexts(), 1);
        let startup = super::startup_error("device disconnected".into(), false, vec![removed()]);
        assert!(!startup.requires_stop);
        assert!(startup.context_retained);
        assert_eq!(startup.retained_io_contexts, 1);
        let shutdown = super::shutdown_result::<(), ()>(Err(removed()), Ok(()), false)
            .expect_err("injected output removal and unstopped route produce a shutdown error");
        assert!(shutdown.requires_stop());
    }
    #[test]
    fn shutdown_preserves_both_failures_and_retained_context_information() {
        let error = super::shutdown_result::<(), ()>(
            Err(crate::io::IoError {
                operation: "callback panic",
                status: 0,
                context_retained: false,
                disposition: crate::io::IoDisposition::Fatal,
            }),
            Err(crate::io::IoError {
                operation: "input stop",
                status: -1,
                context_retained: true,
                disposition: crate::io::IoDisposition::Fatal,
            }),
            true,
        )
        .expect_err("injected input and output failures produce a combined shutdown error");
        assert!(error.output.is_some() && error.input.is_some());
        assert!(error.context_retained());
        assert!(error.route_stopped);
        assert!(super::shutdown_result(Ok(()), Ok(()), true).is_ok());
        let error = super::shutdown_result(Ok(()), Ok(()), false)
            .expect_err("an unstopped route makes shutdown fail even when I/O cleanup succeeds");
        assert!(!error.context_retained());
        assert!(!error.route_stopped);
    }
    #[test]
    fn startup_error_distinguishes_clean_failure_from_retained_callbacks() {
        let clean = super::startup_error("start failed".into(), false, Vec::new());
        assert!(!clean.context_retained);
        let retained = super::startup_error(
            "start failed".into(),
            false,
            vec![
                crate::io::IoError {
                    operation: "output stop",
                    status: -1,
                    context_retained: true,
                    disposition: crate::io::IoDisposition::Fatal,
                },
                crate::io::IoError {
                    operation: "input destroy",
                    status: -2,
                    context_retained: true,
                    disposition: crate::io::IoDisposition::Fatal,
                },
            ],
        );
        assert!(retained.context_retained);
        assert_eq!(retained.cleanup_errors.len(), 2);
        assert_eq!(retained.cause, "start failed");
        assert!(
            super::startup_error("registration failed".into(), true, Vec::new()).context_retained
        );
    }
    #[test]
    fn listener_hears_no_gap_when_a_capture_callback_is_late() {
        const LEVEL: [f32; 2] = [0.25, -0.5];
        const LATE_SECONDS: f64 = 0.006;
        const OUTPUT_FRAMES: usize = 64;
        let stereo_buffer = |samples: &mut [[f32; 2]]| hal_abi::AudioBufferList {
            count: 1,
            buffers: [hal_abi::AudioBuffer {
                channels: 2,
                byte_size: size_of_val(samples) as u32,
                data: samples.as_mut_ptr().cast(),
            }],
        };
        let selection =
            Selection::new(1, 2, Mode::Stereo).expect("channels one and two are encodable");
        let mut gaps = Vec::new();
        let packets = [
            (48_000, 64),
            (48_000, 128),
            (48_000, 256),
            (48_000, 512),
            (48_000, 1024),
            (48_000, 4096),
            (44_100, 512),
            (96_000, 512),
        ];
        // With an old driver, and with one whose clock can be steered.
        let clocks = [None, Some(ClockOffset::default())];
        for ((rate, packet), clock) in packets
            .into_iter()
            .flat_map(|packet| clocks.map(|clock| (packet, clock)))
        {
            let rate = f64::from(rate);
            let format = StreamFormat {
                sample_rate: rate,
                format_id: hal_abi::fourcc(b"lpcm"),
                format_flags: 9,
                bytes_per_packet: 8,
                frames_per_packet: 1,
                bytes_per_frame: 8,
                channels_per_frame: 2,
                bits_per_channel: 32,
                reserved: 0,
            };
            let session = PreparedSession::from_formats(
                &[format],
                &[format],
                selection,
                1_000_000_000,
                clock,
            )
            .expect("matching native stereo formats are supported");
            session
                .routing
                .configure(
                    selection, /* sending */ true, /* overview */ false,
                )
                .expect("a new route has generation space");
            let mut incoming = vec![LEVEL; packet];
            let input = stereo_buffer(&mut incoming);
            let mut heard = Vec::new();
            let mut packets = 0;
            // Playback has started by the late packet for every packet size.
            let late_packet = 4 + 2048 / packet;
            let blocks = (6 * packet + 4096).div_ceil(OUTPUT_FRAMES);
            for block in 0..blocks {
                let now = (block * OUTPUT_FRAMES) as f64 / rate;
                loop {
                    let captured = ((packets + 1) * packet) as f64 / rate;
                    let late = if packets == late_packet {
                        LATE_SECONDS
                    } else {
                        0.0
                    };
                    if captured + late > now {
                        break;
                    }
                    let time = hal_abi::AudioTimestamp {
                        sample_time: (packets * packet) as f64,
                        host_time: (captured * 1e9) as u64,
                        flags: 3,
                        ..Default::default()
                    };
                    let arrived = hal_abi::AudioTimestamp {
                        host_time: ((captured + late) * 1e9) as u64,
                        ..time
                    };
                    // SAFETY: The descriptor covers `incoming`, which outlives the session's use
                    // of it together with the timestamps.
                    unsafe { session.capture.process(&input, &arrived, &time) };
                    packets += 1;
                }
                let mut outgoing = [[0.0; 2]; OUTPUT_FRAMES];
                let mut output = stereo_buffer(&mut outgoing);
                let now_tick = (now * 1e9) as u64;
                let time = OutputTime {
                    now_tick,
                    device: Some(((block * OUTPUT_FRAMES) as u64, now_tick)),
                };
                // SAFETY: The descriptor covers `outgoing`, borrowed exclusively for this call.
                unsafe { session.output.process(&mut output, Some(time)) };
                heard.extend(outgoing);
            }
            let at_level = |frame: &[f32; 2]| {
                (frame[0] - LEVEL[0]).abs() < 0.001 && (frame[1] - LEVEL[1]).abs() < 0.001
            };
            let started = heard
                .iter()
                .position(|frame| *frame != [0.0; 2])
                .expect("the session starts playing");
            assert!(started + 256 < late_packet * packet && late_packet < packets);
            // The start fade and the filter's onset end well within 256 frames.
            let steady = &heard[started + 256..];
            if !steady.iter().all(at_level) {
                gaps.push((rate, packet, clock));
            }
            // The exported diagnostics tell the owner which of the two paths plays.
            let played = session.output.stats();
            let copied = clock.map_or(0, |_| played.rendered_frames);
            assert_eq!(played.copied_frames, copied, "{rate} {packet} {clock:?}");
        }
        assert!(gaps.is_empty(), "gaps at (rate, packet, clock): {gaps:?}");
    }
    #[test]
    fn preparation_preserves_rates_and_rejects_missing_channels() {
        let format = StreamFormat {
            sample_rate: 48000.0,
            format_id: hal_abi::fourcc(b"lpcm"),
            format_flags: 9,
            bytes_per_packet: 8,
            frames_per_packet: 1,
            bytes_per_frame: 8,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        };
        let selection = Selection::new(2, 1, Mode::Stereo)
            .expect("fixture channel numbers are nonzero and within the selection encoding");
        let output = StreamFormat {
            sample_rate: 96000.0,
            ..format
        };
        let prepared =
            PreparedSession::from_formats(&[format], &[output], selection, 24000000, None).expect(
                "stereo float32 formats cover the selection and use supported positive rates",
            );
        assert_eq!((prepared.input_rate, prepared.output_rate), (48000, 96000));
        assert!(!prepared.routing.load().sending);
        assert_eq!(prepared.routing.load().selection, selection);
        assert_eq!(prepared.capture.stats().callbacks, 0);
        let generation = prepared
            .routing
            .configure(
                selection, /* sending */ true, /* overview */ false,
            )
            .expect("fixture selection is encodable and generation space is not exhausted")
            .generation;
        let mut incoming = [[0.25_f32, -0.5]; 512];
        let input_buffer = channelbridge_hal_abi::AudioBufferList {
            count: 1,
            buffers: [channelbridge_hal_abi::AudioBuffer {
                channels: 2,
                byte_size: 4096,
                data: incoming.as_mut_ptr().cast(),
            }],
        };
        for block in 0..2 {
            let time = channelbridge_hal_abi::AudioTimestamp {
                sample_time: (block * 512) as f64,
                host_time: block * 512 * 500,
                flags: 3,
                ..Default::default()
            };
            // SAFETY: valid immutable input and timestamps matching prepared layout.
            unsafe {
                prepared.capture.process(&input_buffer, &time, &time);
            }
        }
        assert_eq!(prepared.capture.source_clock().speed(generation), Some(1.0));
        let mut outgoing = [[0_f32; 2]; 512];
        let mut output_buffer = channelbridge_hal_abi::AudioBufferList {
            count: 1,
            buffers: [channelbridge_hal_abi::AudioBuffer {
                channels: 2,
                byte_size: 4096,
                data: outgoing.as_mut_ptr().cast(),
            }],
        };
        // SAFETY: separate, uniquely writable native output with matching layout.
        unsafe {
            prepared.output.process(&mut output_buffer, None);
        }
        assert!((outgoing[511][0] + 0.5).abs() < 0.0001);
        assert!((outgoing[511][1] - 0.25).abs() < 0.0001);
        assert_eq!(prepared.output.stats().missing, 0);
        let missing = Selection::new(3, 1, Mode::Stereo)
            .expect("fixture channel numbers are nonzero and within the selection encoding");
        assert!(
            PreparedSession::from_formats(&[format], &[output], missing, 24000000, None).is_err()
        );
    }
}
