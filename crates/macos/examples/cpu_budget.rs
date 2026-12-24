//! Measures the CPU share of one callback at its real cadence. No device is opened.
//!
//! Usage: `cpu_budget <capture|output|resampled-output|driver|wake> <seconds>`. Prints the share of one core in
//! percent. The thread has the time-constraint policy of a HAL I/O thread and sleeps between
//! periods, because a loop without pauses keeps the caches warm and understates the cost.
#[cfg(target_os = "macos")]
mod budget {
    use channelbridge_audio::capture_processor::CaptureProcessor;
    use channelbridge_audio::fifo;
    use channelbridge_audio::meters;
    use channelbridge_audio::output_processor::{OutputProcessor, OutputTime, SteerableClock};
    use channelbridge_audio::routing::AtomicRouting;
    use channelbridge_audio::routing::Mode;
    use channelbridge_audio::routing::Selection;
    use channelbridge_contract::ZERO_TIMESTAMP_PERIOD;
    use channelbridge_driver as _;
    use channelbridge_hal_abi as hal_abi;
    use channelbridge_hal_abi::AudioBuffer;
    use channelbridge_hal_abi::AudioBufferList;
    use channelbridge_hal_abi::AudioTimestamp;
    use channelbridge_hal_abi::ClientInfo;
    use channelbridge_hal_abi::DriverRef;
    use channelbridge_hal_abi::IoCycleInfo;
    use channelbridge_hal_abi::StreamFormat;
    use channelbridge_hal_abi::interface::CfRef;
    use channelbridge_hal_abi::interface::DriverInterface;
    use channelbridge_hal_abi::interface::HostInterface;
    use channelbridge_hal_abi::interface::PLUGIN_TYPE_UUID;
    use channelbridge_macos::buffers::CaptureLayout;
    use channelbridge_macos::capture::CaptureCallback;
    use channelbridge_macos::output::OutputCallback;
    use std::error::Error;
    use std::ffi::c_void;
    use std::hint::black_box;
    use std::sync::Arc;

    const RATE: u32 = 48_000;
    const FRAMES: usize = 512;
    const CHANNELS: usize = 32;
    const TICKS_PER_SECOND: f64 = 24_000_000.0;
    const DEVICE: u32 = 2;
    const INPUT: u32 = 3;
    const OUTPUT: u32 = 4;

    #[repr(C)]
    #[derive(Default)]
    struct TimeSpec {
        seconds: i64,
        nanoseconds: i64,
    }
    // SAFETY: These declarations match <mach/mach_time.h>, <mach/thread_policy.h>, <time.h> and
    // <CoreFoundation/CFUUID.h>.
    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_wait_until(deadline: u64) -> i32;
        fn mach_thread_self() -> u32;
        fn thread_policy_set(thread: u32, flavor: i32, info: *const u32, count: u32) -> i32;
        fn clock_gettime(clock: i32, time: *mut TimeSpec) -> i32;
        fn CFUUIDCreateFromUUIDBytes(allocator: CfRef, bytes: hal_abi::UuidBytes) -> CfRef;
        /// The driver crate exports this for the plug-in loader.
        fn ChannelBridge_Create(allocator: CfRef, kind: CfRef) -> *mut c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {}

    fn now() -> u64 {
        // SAFETY: The function has no preconditions.
        unsafe { mach_absolute_time() }
    }

    fn thread_cpu_seconds() -> f64 {
        const CLOCK_THREAD_CPUTIME_ID: i32 = 16;
        let mut time = TimeSpec::default();
        // SAFETY: `time` is writable for the whole call.
        unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &raw mut time) };
        time.seconds as f64 + time.nanoseconds as f64 * 1e-9
    }

    /// Asks for the same scheduling class that the HAL gives its I/O threads.
    fn join_realtime_class(period_ticks: f64) -> Result<(), Box<dyn Error>> {
        const THREAD_TIME_CONSTRAINT_POLICY: i32 = 2;
        let period = period_ticks as u32;
        let policy = [period, period / 4, period / 2, 1];
        // SAFETY: The policy has the four 32-bit fields of thread_time_constraint_policy.
        let status = unsafe {
            thread_policy_set(
                mach_thread_self(),
                THREAD_TIME_CONSTRAINT_POLICY,
                policy.as_ptr(),
                policy.len() as u32,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(format!("thread_policy_set returned {status}").into())
        }
    }

    /// Calls `work` once per period with the period's index and nominal start, and returns the
    /// thread's CPU share in percent. The share includes the wake-up itself.
    fn paced(
        seconds: f64,
        wakes_per_period: u32,
        mut work: impl FnMut(u64, u64),
    ) -> Result<f64, Box<dyn Error>> {
        let period =
            FRAMES as f64 / f64::from(RATE) * TICKS_PER_SECOND / f64::from(wakes_per_period);
        join_realtime_class(period)?;
        let periods = (seconds * TICKS_PER_SECOND / period) as u64;
        let start = now() + period as u64;
        let mut before = 0.0;
        // The first 100 periods fill the queues and are not counted.
        for index in 0..periods + 100 {
            if index == 100 {
                before = thread_cpu_seconds();
            }
            let due = start + (index as f64 * period) as u64;
            // SAFETY: The function has no preconditions.
            unsafe { mach_wait_until(due) };
            work(index, due);
        }
        let used = thread_cpu_seconds() - before;
        Ok(used / (periods as f64 * period / TICKS_PER_SECOND) * 100.0)
    }

    struct Session {
        capture: CaptureCallback,
        output: OutputCallback,
    }

    fn session(steers: bool) -> Result<Session, Box<dyn Error>> {
        let selection = Selection::new(1, 2, Mode::Stereo).ok_or("invalid selection")?;
        let routing = Arc::new(AtomicRouting::new(selection));
        let (writer, _) = meters::meter_bank(CHANNELS, TICKS_PER_SECOND as u64)
            .ok_or("cannot allocate meters")?;
        let (producer, consumer) = fifo::stereo_queue(16_384).ok_or("cannot allocate a queue")?;
        let bytes = (CHANNELS * 4) as u32;
        let layout = CaptureLayout::try_new(&[StreamFormat {
            sample_rate: f64::from(RATE),
            format_id: hal_abi::fourcc(b"lpcm"),
            format_flags: 9,
            bytes_per_packet: bytes,
            frames_per_packet: 1,
            bytes_per_frame: bytes,
            channels_per_frame: CHANNELS as u32,
            bits_per_channel: 32,
            reserved: 0,
        }])?;
        let processor = CaptureProcessor::new(
            Arc::clone(&routing),
            writer,
            producer,
            RATE,
            TICKS_PER_SECOND as u64,
        )
        .ok_or("cannot prepare capture")?;
        let capture = CaptureCallback::new(layout, processor);
        let clock = SteerableClock {
            ticks_per_second: TICKS_PER_SECOND as u64,
            period_frames: ZERO_TIMESTAMP_PERIOD,
            offset_ppb: 0,
        };
        let mut processor =
            OutputProcessor::new(consumer, RATE, RATE, 768).ok_or("cannot prepare output")?;
        if steers {
            processor = processor.steering(RATE, clock).ok_or("cannot steer")?;
        }
        let output = OutputCallback::new(processor, Arc::clone(&routing))
            .ok_or("cannot allocate output storage")?
            .with_source_clock(capture.source_clock());
        routing
            .configure(
                selection, /* sending */ true, /* overview */ false,
            )
            .ok_or("cannot start sending")?;
        Ok(Session { capture, output })
    }

    /// Runs both callbacks, and counts only the one asked for: the other runs on a second thread.
    fn callback(part: &str, seconds: f64) -> Result<f64, Box<dyn Error>> {
        let Session { capture, output } = session(part != "resampled-output")?;
        let capture_side = |seconds: f64| {
            // The HAL writes each packet to memory before the callback, so its cost is not counted
            // here. Many packets keep them out of the nearest cache, as after a transfer.
            let mut packets = vec![vec![0.0_f32; FRAMES * CHANNELS]; 32];
            for (at, sample) in packets.iter_mut().flatten().enumerate() {
                *sample = (at as f32 * 0.013).sin() * 0.5;
            }
            paced(seconds, 1, |index, due| {
                let packet = index as usize % packets.len();
                let samples = &mut packets[packet];
                let input = AudioBufferList {
                    count: 1,
                    buffers: [AudioBuffer {
                        channels: CHANNELS as u32,
                        byte_size: (FRAMES * CHANNELS * 4) as u32,
                        data: samples.as_mut_ptr().cast(),
                    }],
                };
                let time = AudioTimestamp {
                    sample_time: (index as usize * FRAMES) as f64,
                    host_time: due,
                    flags: 3,
                    ..Default::default()
                };
                let current = AudioTimestamp {
                    host_time: now(),
                    ..time
                };
                // SAFETY: The descriptors name live storage that matches the prepared layout.
                unsafe { capture.process(&raw const input, &raw const current, &raw const time) };
            })
        };
        let output_side = |seconds: f64| {
            let mut samples = [[0.0_f32; 2]; FRAMES];
            paced(seconds, 1, |index, due| {
                let time = OutputTime {
                    now_tick: now(),
                    device: Some((index * FRAMES as u64, due)),
                };
                let mut list = AudioBufferList {
                    count: 1,
                    buffers: [AudioBuffer {
                        channels: 2,
                        byte_size: (FRAMES * 8) as u32,
                        data: samples.as_mut_ptr().cast(),
                    }],
                };
                // SAFETY: The descriptor names exclusively owned stereo storage.
                unsafe { output.process(&raw mut list, Some(time)) };
                black_box(&samples);
            })
        };
        let share = std::thread::scope(|scope| {
            let (measured, other) = if part == "capture" {
                (
                    scope.spawn(|| capture_side(seconds).map_err(|error| error.to_string())),
                    scope.spawn(|| output_side(seconds).map_err(|error| error.to_string())),
                )
            } else {
                (
                    scope.spawn(|| output_side(seconds).map_err(|error| error.to_string())),
                    scope.spawn(|| capture_side(seconds).map_err(|error| error.to_string())),
                )
            };
            let share = measured
                .join()
                .map_err(|_| "a callback thread panicked")??;
            other.join().map_err(|_| "a callback thread panicked")??;
            Ok::<f64, String>(share)
        })?;
        let (capture, output) = (capture.stats(), output.stats());
        if capture.written == 0 || output.rendered_frames == 0 {
            return Err("the callbacks moved no audio".into());
        }
        eprintln!(
            "written {}, rendered {}, missing {}, correction {:?} ppm",
            capture.written, output.rendered_frames, output.missing, output.correction_ppm
        );
        Ok(share)
    }

    unsafe extern "C" fn no_change(_: *const HostInterface, _: u32, _: u64, _: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn no_notice(
        _: *const HostInterface,
        _: u32,
        _: u32,
        _: *const hal_abi::PropertyAddress,
    ) -> i32 {
        0
    }
    unsafe extern "C" fn no_copy(_: *const HostInterface, _: CfRef, _: *mut CfRef) -> i32 {
        -1
    }
    unsafe extern "C" fn no_write(_: *const HostInterface, _: CfRef, _: CfRef) -> i32 {
        -1
    }
    unsafe extern "C" fn no_delete(_: *const HostInterface, _: CfRef) -> i32 {
        -1
    }

    /// One writer and one reader per period, each with the calls that a HAL cycle makes.
    fn driver(seconds: f64) -> Result<f64, Box<dyn Error>> {
        // SAFETY: A null allocator selects the default one. The object lives until exit.
        let kind = unsafe { CFUUIDCreateFromUUIDBytes(std::ptr::null(), PLUGIN_TYPE_UUID) };
        // SAFETY: `kind` is a live CFUUID.
        let driver = unsafe { ChannelBridge_Create(std::ptr::null(), kind) };
        if driver.is_null() {
            return Err("the driver factory refused its plug-in type".into());
        }
        let driver: DriverRef = driver.cast();
        // SAFETY: A COM reference points to its function table, which is static here.
        let table = unsafe { &**driver.cast::<*const DriverInterface>() };
        let host: &'static HostInterface = Box::leak(Box::new(HostInterface {
            properties_changed: no_notice,
            copy_from_storage: no_copy,
            write_to_storage: no_write,
            delete_from_storage: no_delete,
            request_configuration_change: no_change,
        }));
        let check = |status: i32| match status {
            0 => Ok(()),
            status => Err(format!("the driver returned {status}")),
        };
        // SAFETY: The host table is static, and the client descriptors are live for each call.
        unsafe {
            check((table.initialize)(driver, host))?;
            for client in [1, 2] {
                let info = ClientInfo {
                    client_id: client,
                    process_id: 0,
                    is_native_endian: 1,
                    bundle_id: std::ptr::null(),
                };
                check((table.add_device_client)(driver, DEVICE, &raw const info))?;
                check((table.start_io)(driver, DEVICE, client))?;
            }
        }
        let mut samples = [[0.25_f32; 2]; FRAMES];
        let mut failures = 0;
        let share = paced(seconds, 2, |index, _| {
            let writes = index % 2 == 0;
            let (client, stream, operation) = if writes {
                (1, OUTPUT, hal_abi::fourcc(b"rite"))
            } else {
                (2, INPUT, hal_abi::fourcc(b"read"))
            };
            let frame = (index / 2) as f64 * FRAMES as f64;
            let time = AudioTimestamp {
                sample_time: frame,
                flags: 3,
                ..Default::default()
            };
            let cycle = IoCycleInfo {
                input_time: time,
                output_time: time,
                ..Default::default()
            };
            let (mut sample, mut host_time, mut seed) = (0.0, 0, 0);
            // SAFETY: The cycle, the clock slots and the sample storage are live and exclusive.
            unsafe {
                failures += (table.get_zero_timestamp)(
                    driver,
                    DEVICE,
                    client,
                    &raw mut sample,
                    &raw mut host_time,
                    &raw mut seed,
                );
                failures += (table.begin_io)(
                    driver,
                    DEVICE,
                    client,
                    operation,
                    FRAMES as u32,
                    &raw const cycle,
                );
                failures += (table.do_io)(
                    driver,
                    DEVICE,
                    stream,
                    client,
                    operation,
                    FRAMES as u32,
                    &raw const cycle,
                    samples.as_mut_ptr().cast(),
                    std::ptr::null_mut(),
                );
                failures += (table.end_io)(
                    driver,
                    DEVICE,
                    client,
                    operation,
                    FRAMES as u32,
                    &raw const cycle,
                );
            }
        })?;
        if failures != 0 {
            return Err("a driver call failed".into());
        }
        if samples.iter().any(|frame| *frame != [0.25; 2]) {
            return Err("the driver changed the audio".into());
        }
        Ok(share)
    }

    pub fn run() -> Result<(), Box<dyn Error>> {
        let mut arguments = std::env::args().skip(1);
        let part = arguments.next().ok_or("name a part")?;
        let seconds: f64 = arguments.next().ok_or("give the seconds")?.parse()?;
        let share = match part.as_str() {
            "capture" | "output" | "resampled-output" => callback(&part, seconds)?,
            "driver" => driver(seconds)?,
            "wake" => paced(seconds, 1, |_, _| {})?,
            _ => return Err("unknown part".into()),
        };
        println!("{share:.3}");
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    budget::run()
}
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("the CPU budget needs macOS");
}
