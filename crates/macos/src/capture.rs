//! Native input callback adapter. Registration and device lifecycle are separate.
use crate::buffers::CaptureLayout;
use crate::buffers::InputBuffers;
use crate::callback_gate::CallbackGate;
use crate::source_clock::SourceClock;
use channelbridge_audio::FramePosition;
use channelbridge_audio::capture_processor::CaptureProcessor;
use channelbridge_audio::capture_processor::CaptureTimestamp;
use channelbridge_hal_abi::{AudioBufferList, AudioTimestamp};
use std::cell::UnsafeCell;
use std::panic;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

/// Ownership is transferred here before IO starts. Control code may read only
/// atomics; it cannot access the processor while callbacks can run.
pub struct CaptureCallback {
    source_clock: Arc<SourceClock>,
    layout: CaptureLayout,
    processor: UnsafeCell<CaptureProcessor>,
    gate: CallbackGate,
    callbacks: AtomicU64,
    accepted_frames: AtomicU64,
    rejected: AtomicU64,
    written: AtomicU64,
    overflow: AtomicU64,
    invalid_clock: AtomicU64,
    discontinuities: AtomicU64,
    unavailable_channel: AtomicU64,
    silent: AtomicBool,
    /// Bits of positive numbers, which have the order of the numbers.
    lowest_speed: AtomicU64,
    highest_speed: AtomicU64,
}
// SAFETY: CaptureProcessor is Send. The only access to its UnsafeCell requires
// the exclusive atomic gate. All other shared fields are immutable or atomic.
unsafe impl Sync for CaptureCallback {}

#[derive(Clone, Copy, Debug, Default)]
pub struct CaptureStats {
    pub callbacks: u64,
    /// Valid clocked input, including preview and silence. Local watchdog data.
    pub(crate) accepted_frames: u64,
    pub rejected: u64,
    pub written: u64,
    pub overflow: u64,
    pub invalid_clock: u64,
    pub discontinuities: u64,
    pub unavailable_channel: u64,
    /// The selected channels of the last packet had only zeros.
    pub silent: bool,
    pub clock_generation: Option<u64>,
    pub source_speed: Option<f64>,
    /// The lowest and the highest speed over one second, without smoothing.
    pub source_speed_range: Option<[f64; 2]>,
    pub failed: bool,
}
impl CaptureCallback {
    #[must_use]
    pub fn new(layout: CaptureLayout, processor: CaptureProcessor) -> Self {
        Self {
            source_clock: Arc::new(SourceClock::default()),
            layout,
            processor: UnsafeCell::new(processor),
            gate: CallbackGate::default(),
            callbacks: AtomicU64::new(0),
            accepted_frames: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            written: AtomicU64::new(0),
            overflow: AtomicU64::new(0),
            invalid_clock: AtomicU64::new(0),
            discontinuities: AtomicU64::new(0),
            unavailable_channel: AtomicU64::new(0),
            silent: AtomicBool::new(false),
            lowest_speed: AtomicU64::new(u64::MAX),
            highest_speed: AtomicU64::new(0),
        }
    }
    #[must_use]
    pub fn source_clock(&self) -> Arc<SourceClock> {
        Arc::clone(&self.source_clock)
    }
    #[must_use]
    pub fn stats(&self) -> CaptureStats {
        let clock = self.source_clock.snapshot();
        // The highest speed is written last.
        let highest = self.highest_speed.load(Ordering::Acquire);
        let lowest = self.lowest_speed.load(Ordering::Relaxed);
        CaptureStats {
            callbacks: self.callbacks.load(Ordering::Acquire),
            accepted_frames: self.accepted_frames.load(Ordering::Acquire),
            rejected: self.rejected.load(Ordering::Acquire),
            written: self.written.load(Ordering::Acquire),
            overflow: self.overflow.load(Ordering::Acquire),
            invalid_clock: self.invalid_clock.load(Ordering::Acquire),
            discontinuities: self.discontinuities.load(Ordering::Acquire),
            unavailable_channel: self.unavailable_channel.load(Ordering::Acquire),
            silent: self.silent.load(Ordering::Relaxed),
            clock_generation: clock.map(|(generation, _)| generation),
            source_speed: clock.and_then(|(_, speed)| speed),
            source_speed_range: (highest != 0).then(|| [lowest, highest].map(f64::from_bits)),
            failed: self.gate.failed(),
        }
    }
    /// # Safety
    /// All nonnull pointers reference complete live HAL descriptors/timestamps;
    /// input payloads are immutable native float32 storage for this invocation.
    /// The owner keeps this context alive until the IOProc is deregistered.
    pub unsafe fn process(
        &self,
        input: *const AudioBufferList,
        now: *const AudioTimestamp,
        input_time: *const AudioTimestamp,
    ) {
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        let Some(mut invocation) = self.gate.try_enter() else {
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // The invocation publishes permanent failure before releasing processor ownership.
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            if now.is_null() {
                return false;
            }
            // SAFETY: callback caller supplies live timestamps and buffers.
            let now = unsafe { now.read_unaligned() };
            if now.flags & 2 == 0 {
                return false;
            }
            // SAFETY: The process caller grants live immutable input payloads
            // matching the prepared layout for this invocation.
            let Ok(buffers) = (unsafe { InputBuffers::from_raw(input, &self.layout) }) else {
                return false;
            };
            if buffers.frames() == 0 {
                return true;
            }
            let timestamp = if input_time.is_null() {
                None
            } else {
                // SAFETY: The caller keeps the non-null timestamp readable for this invocation.
                let time = unsafe { input_time.read_unaligned() };
                if time.flags & 3 != 3 {
                    None
                } else {
                    FramePosition::from_sample_time(time.sample_time).map(|frame| {
                        CaptureTimestamp {
                            frame: frame.get(),
                            host_tick: time.host_time,
                        }
                    })
                }
            };
            // SAFETY: the gate grants this callback exclusive processor access;
            // control code never obtains a reference to processor.
            let processor = unsafe { &mut *self.processor.get() };
            let report = processor.process(
                buffers.frames(),
                buffers.channels(),
                now.host_time,
                timestamp,
                |channel| buffers.channel(channel),
            );
            self.silent.store(report.silent, Ordering::Relaxed);
            self.source_clock.publish(
                report.generation,
                (!report.invalid_clock && !report.format_changed).then_some(report.speed),
            );
            if let Some(speed) = report.measured_speed {
                self.lowest_speed
                    .fetch_min(speed.to_bits(), Ordering::Relaxed);
                self.highest_speed
                    .fetch_max(speed.to_bits(), Ordering::Release);
            }
            self.written
                .fetch_add(report.written as u64, Ordering::Relaxed);
            self.overflow
                .fetch_add(report.overflow as u64, Ordering::Relaxed);
            if report.invalid_clock {
                self.invalid_clock.fetch_add(1, Ordering::Relaxed);
            }
            if report.discontinuity {
                self.discontinuities.fetch_add(1, Ordering::Relaxed);
            }
            if report.unavailable_channel {
                self.unavailable_channel.fetch_add(1, Ordering::Relaxed);
            }
            let accepted =
                !report.format_changed && !report.invalid_clock && !report.unavailable_channel;
            if accepted {
                self.accepted_frames
                    .fetch_add(buffers.frames() as u64, Ordering::Relaxed);
            }
            accepted
        }));
        match result {
            Ok(true) => {}
            Ok(false) => {
                self.rejected.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                invocation.mark_failed();
                self.rejected.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use channelbridge_audio::StereoFrame;
    use channelbridge_audio::fifo;
    use channelbridge_audio::meters;
    use channelbridge_audio::routing::AtomicRouting;
    use channelbridge_audio::routing::Mode;
    use channelbridge_audio::routing::Selection;
    use channelbridge_hal_abi as hal_abi;
    use channelbridge_hal_abi::AudioBuffer;
    use channelbridge_hal_abi::StreamFormat;
    use std::sync::Arc;
    #[test]
    fn native_buffers_reach_preview_and_fifo_without_reentrant_state_access() {
        let selection = Selection::new(2, 1, Mode::Stereo)
            .expect("fixture channel numbers are nonzero and within the selection encoding");
        let routing = Arc::new(AtomicRouting::new(selection));
        let (meters, reader) = meters::meter_bank(2, 48_000)
            .expect("fixture has 1..=512 channels and a nonzero host clock frequency");
        let (producer, mut consumer) =
            fifo::stereo_queue(1024).expect("fixture queue capacity is a nonzero power of two");
        let processor = CaptureProcessor::new(
            Arc::clone(&routing),
            meters,
            producer,
            48_000,
            48_000,
        )
        .expect(
            "fixture rate and host frequency are nonzero; fixed callback scratch allocation fits",
        );
        let layout = CaptureLayout::try_new(&[StreamFormat {
            sample_rate: 48_000.0,
            format_id: hal_abi::fourcc(b"lpcm"),
            format_flags: 9,
            bytes_per_packet: 8,
            frames_per_packet: 1,
            bytes_per_frame: 8,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        }])
        .expect("fixture is interleaved stereo float32 PCM at 48 kHz");
        let callback = CaptureCallback::new(layout, processor);
        assert_eq!(callback.stats().clock_generation, None);
        assert_eq!(callback.stats().source_speed, None);
        let mut samples = [[0.25_f32, -0.5]; 64];
        let input = AudioBufferList {
            count: 1,
            buffers: [AudioBuffer {
                channels: 2,
                byte_size: 512,
                data: samples.as_mut_ptr().cast(),
            }],
        };
        let now = AudioTimestamp {
            host_time: 64,
            flags: 2,
            ..Default::default()
        };
        let mut stamp = AudioTimestamp {
            host_time: 0,
            sample_time: 0.0,
            flags: 3,
            ..Default::default()
        };
        // SAFETY: live immutable float32 payload, matching descriptors/timestamps.
        unsafe {
            callback.process(&input, &now, &stamp);
        }
        assert_eq!(reader.level(1, 64).current, 0.5);
        assert_eq!(consumer.available(), 0);
        let generation = routing
            .configure(
                selection, /* sending */ true, /* overview */ false,
            )
            .expect("fixture selection is encodable and generation space is not exhausted")
            .generation;
        stamp.sample_time = 64.75;
        stamp.host_time = 64;
        // SAFETY: The fixture owns the complete input descriptor, samples and timestamps
        // throughout this call.
        unsafe {
            callback.process(&input, &now, &stamp);
        }
        let mut received = [StereoFrame::SILENCE; 64];
        assert_eq!(
            consumer.pop_generation(&mut received, generation).received,
            64
        );
        assert!(
            received
                .iter()
                .all(|frame| *frame == StereoFrame::new(-0.5, 0.25))
        );
        // A nested/concurrent invocation returns immediately without touching DSP.
        let invocation = callback.gate.try_enter().expect("fixture gate is idle");
        // SAFETY: The fixture owns the complete input descriptor, samples and timestamps
        // throughout this call.
        unsafe {
            callback.process(&input, &now, &stamp);
        }
        drop(invocation);
        assert_eq!(callback.stats().rejected, 1);
        assert_eq!(callback.stats().written, 64);
        assert_eq!(callback.stats().accepted_frames, 128);
        assert_eq!(callback.stats().clock_generation, Some(generation));
        assert_eq!(callback.stats().source_speed, Some(1.0));
        // SAFETY: The fixture owns input and stamp; a null now is explicitly accepted
        // and rejected before dereference.
        unsafe {
            callback.process(&input, std::ptr::null(), &stamp);
        }
        assert_eq!(callback.stats().rejected, 2);
        assert!(!callback.stats().failed);
        assert!(callback.gate.try_enter().is_some());
        // An unavailable saved channel is distinct from malformed callbacks.
        routing
            .configure(
                Selection::new(3, 1, Mode::Stereo).expect(
                    "fixture channel numbers are nonzero and within the selection encoding",
                ),
                /* sending */ true,
                /* overview */ false,
            )
            .expect("fixture channel numbers are nonzero and within the selection encoding");
        stamp.sample_time = 128.0;
        stamp.host_time = 128;
        // SAFETY: The fixture owns the complete input descriptor, samples and timestamps
        // throughout this call.
        unsafe { callback.process(&input, &now, &stamp) };
        assert_eq!(callback.stats().unavailable_channel, 1);
        assert_eq!(callback.stats().discontinuities, 0);
        routing
            .configure(
                selection, /* sending */ true, /* overview */ false,
            )
            .expect("fixture selection is encodable and generation space is not exhausted");
        // A missing input timestamp reaches DSP clock validation, unlike a
        // null callback host-time descriptor rejected by the native adapter.
        // SAFETY: The fixture owns input and now; the API permits an absent input timestamp.
        unsafe { callback.process(&input, &now, std::ptr::null()) };
        assert_eq!(callback.stats().invalid_clock, 1);
        assert_eq!(callback.stats().discontinuities, 1);
        assert_eq!(callback.stats().source_speed, None);
        assert_eq!(callback.stats().accepted_frames, 128);
        assert!(
            callback.stats().clock_generation.expect(
                "valid capture timestamps established a clock generation before the discontinuity"
            ) > generation
        );
        let empty = AudioBufferList {
            count: 1,
            buffers: [AudioBuffer {
                channels: 2,
                byte_size: 0,
                data: std::ptr::null_mut(),
            }],
        };
        // SAFETY: The empty descriptor has no payload and now is readable.
        unsafe { callback.process(&empty, &now, std::ptr::null()) };
        assert_eq!(callback.stats().source_speed, None);
        assert_eq!(callback.stats().accepted_frames, 128);
        assert!(!callback.stats().failed);
    }
}
