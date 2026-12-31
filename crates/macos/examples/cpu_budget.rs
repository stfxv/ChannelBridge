//! Measures the CPU share of one callback at its real cadence. No device is opened.
//!
//! Usage: `cpu_budget <capture|output|resampled-output|driver|control-closed|control-open|
//! permission|wake> <seconds>`. Prints the share of one core in percent. A callback's thread has the
//! time-constraint policy of a HAL I/O thread and sleeps between periods, because a loop without
//! pauses keeps the caches warm and understates the cost. The two control parts, for a closed and
//! an open window, also print four counts per second, separated by tabs: property reads, those
//! among them that the driver answers, clock requests and permission requests.
//! `permission` prints the CPU milliseconds of one permission request instead of a share.
#[cfg(target_os = "macos")]
mod budget {
    use channelbridge_audio::capture_processor::CaptureProcessor;
    use channelbridge_audio::fifo;
    use channelbridge_audio::meters;
    use channelbridge_audio::output_processor::{OutputProcessor, OutputTime, SteerableClock};
    use channelbridge_audio::routing::AtomicRouting;
    use channelbridge_audio::routing::Mode;
    use channelbridge_audio::routing::Selection;
    use channelbridge_contract::ClockOffset;
    use channelbridge_contract::ZERO_TIMESTAMP_PERIOD;
    use channelbridge_core::CaptureState;
    use channelbridge_core::Command;
    use channelbridge_core::Config;
    use channelbridge_core::controller::Backend;
    use channelbridge_core::view::DeviceInventory;
    use channelbridge_core::worker::Worker;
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
    use channelbridge_macos::devices;
    use channelbridge_macos::output::OutputCallback;
    use channelbridge_macos::permission::Permission;
    use channelbridge_macos::session_monitor::Hal;
    use channelbridge_macos::session_monitor::SessionDevices;
    use channelbridge_macos::session_monitor::SessionMonitor;
    use channelbridge_macos::session_monitor::Turn;
    use std::error::Error;
    use std::ffi::c_void;
    use std::hint::black_box;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use std::time::Instant;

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
    fn join_realtime_class(period_ticks: f64) -> Result<(), String> {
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
            Err(format!("thread_policy_set returned {status}"))
        }
    }

    /// Calls `work` once per period with the period's index and nominal start, and returns the
    /// thread's CPU share in percent. The share includes the wake-up itself.
    fn paced(
        seconds: f64,
        wakes_per_period: u32,
        mut work: impl FnMut(u64, u64),
    ) -> Result<f64, String> {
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

    fn capture_side(capture: &CaptureCallback, seconds: f64) -> Result<f64, String> {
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
    }

    fn output_side(output: &OutputCallback, seconds: f64) -> Result<f64, String> {
        let mut samples = [[0.0_f32; 2]; FRAMES];
        let mut ahead = 0.0;
        paced(seconds, 1, |index, due| {
            // The device does as it is asked. Its frames then come earlier than the nominal ones.
            let offset = f64::from(output.wanted_offset_ppb().unwrap_or(0)) * 1e-9;
            ahead += offset * FRAMES as f64 / f64::from(RATE) * TICKS_PER_SECOND;
            let time = OutputTime {
                now_tick: now(),
                device: Some((
                    index * FRAMES as u64,
                    due.saturating_add_signed(-ahead as i64),
                )),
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
    }

    /// Runs both callbacks on their own threads, and returns the share of each.
    fn callbacks(
        capture: &CaptureCallback,
        output: &OutputCallback,
        seconds: f64,
    ) -> Result<(f64, f64), Box<dyn Error>> {
        let (captured, rendered) = std::thread::scope(|scope| {
            let captured = scope.spawn(|| capture_side(capture, seconds));
            let rendered = scope.spawn(|| output_side(output, seconds));
            (captured.join(), rendered.join())
        });
        let captured = captured.map_err(|_| "the capture thread panicked")??;
        let rendered = rendered.map_err(|_| "the output thread panicked")??;
        let (capture, output) = (capture.stats(), output.stats());
        if capture.written == 0 || output.rendered_frames == 0 {
            return Err("the callbacks moved no audio".into());
        }
        eprintln!(
            "written {}, overflowed {}, rendered {}, missing {}, waited for {} callbacks, correction {:.0} ppm",
            capture.written,
            capture.overflow,
            output.rendered_frames,
            output.missing,
            output.priming_callbacks,
            output.correction_ppm.unwrap_or_default()
        );
        Ok((captured, rendered))
    }

    const SOURCE: u32 = 40;
    const TARGET: u32 = 50;
    const STREAM: u32 = 41;

    /// Counts the calls that would leave the process, and answers them at once.
    #[derive(Default)]
    struct Calls {
        reads: AtomicU64,
        target_reads: AtomicU64,
        offsets: AtomicU64,
        permissions: AtomicU64,
        turns: AtomicU64,
        cpu_nanoseconds: AtomicU64,
    }
    impl Calls {
        fn now(&self) -> [u64; 6] {
            [
                &self.cpu_nanoseconds,
                &self.reads,
                &self.target_reads,
                &self.offsets,
                &self.permissions,
                &self.turns,
            ]
            .map(|count| count.load(Ordering::Acquire))
        }
    }
    impl Hal for &Calls {
        fn read(
            &self,
            object: u32,
            _selector: u32,
            _scope: u32,
            output: &mut [u64],
        ) -> Result<usize, devices::Error> {
            self.reads.fetch_add(1, Ordering::AcqRel);
            if object == TARGET {
                self.target_reads.fetch_add(1, Ordering::AcqRel);
            }
            // As long as a stream format, the longest value but for the device list.
            output[..5].fill(u64::from(object));
            Ok(40)
        }
        fn set_clock_offset(&self, _: u32, _: ClockOffset) -> Result<(), devices::Error> {
            self.offsets.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn permission(&self) -> Permission {
            self.permissions.fetch_add(1, Ordering::AcqRel);
            Permission::Authorized
        }
    }

    /// Does what the app's backend does in each turn, without a device.
    struct Control {
        calls: &'static Calls,
        monitor: SessionMonitor<&'static Calls>,
        capture: Arc<CaptureCallback>,
        output: Arc<OutputCallback>,
    }
    impl Backend for Control {
        type Pending = ();
        type Session = ();
        fn devices(&mut self) -> Result<DeviceInventory, String> {
            self.monitor.inventory_begins();
            // About as many reads as the app needs for seven other devices and its own.
            for object in [TARGET, 1, 1, 1, 1, 1, 1, 1] {
                for _ in 0..12 {
                    let _ = self.calls.read(object, 0, 0, &mut [0; 5]);
                }
            }
            self.monitor.inventory_complete();
            Ok(DeviceInventory::default())
        }
        fn devices_changed(&mut self) -> bool {
            self.monitor.inventory_outdated()
        }
        fn save(&mut self, _: &Config) -> Result<(), String> {
            Ok(())
        }
        fn negotiate(&mut self, _: &Config) -> Result<(), String> {
            Ok(())
        }
        fn ready(&mut self, _: &()) -> Result<bool, String> {
            Ok(true)
        }
        fn open(&mut self, _: &Config) -> Result<(), String> {
            let devices = SessionDevices {
                source: SOURCE,
                target: TARGET,
                source_streams: &[STREAM],
                steerable: true,
            };
            self.monitor.opened(&devices, Instant::now());
            Ok(())
        }
        fn healthy(&mut self, _: &(), _: &Config) -> Result<bool, String> {
            let turns = self.calls.turns.fetch_add(1, Ordering::AcqRel);
            // Real clocks wander, so the wanted offset changes enough for one request per second.
            let wander = if turns / 10 % 2 == 0 { 0 } else { 2_000 };
            let turn = Turn {
                capture: self.capture.stats(),
                output: self.output.stats(),
                wanted_offset_ppb: self.output.wanted_offset_ppb().map(|ppb| ppb + wander),
                sending: true,
                now: Instant::now(),
                now_tick: now(),
            };
            self.monitor.turn(&turn, || Ok(true))?;
            let used = (thread_cpu_seconds() * 1e9) as u64;
            self.calls.cpu_nanoseconds.store(used, Ordering::Release);
            Ok(true)
        }
        fn route(&mut self, _: &(), _: &Config, _: bool, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn close(&mut self, _: ()) -> Result<(), String> {
            self.monitor.closed();
            Ok(())
        }
    }

    /// Returns the CPU milliseconds that this process spends on one question for the permission. The
    /// question shows no dialog and opens no device.
    fn permission(seconds: f64) -> f64 {
        let questions = (seconds * 10.0).max(1.0) as u32;
        let _ = channelbridge_macos::permission::status();
        let before = thread_cpu_seconds();
        for _ in 0..questions {
            std::thread::sleep(Duration::from_millis(100));
            black_box(channelbridge_macos::permission::status());
        }
        (thread_cpu_seconds() - before) * 1_000.0 / f64::from(questions)
    }

    /// Runs the app's control thread while audio flows. Prints its share without the calls that
    /// leave the process, and then these calls per second.
    fn control(seconds: f64, window_open: bool) -> Result<(), Box<dyn Error>> {
        let calls: &'static Calls = Box::leak(Box::default());
        let Session { capture, output } = session(/* steers */ true)?;
        let (capture, output) = (Arc::new(capture), Arc::new(output));
        let backend = Control {
            calls,
            monitor: SessionMonitor::new(calls, Arc::default(), TICKS_PER_SECOND as u64),
            capture: Arc::clone(&capture),
            output: Arc::clone(&output),
        };
        let config = Config {
            device_uid: "source".into(),
            ..Config::default()
        };
        let audio = std::thread::spawn(move || {
            callbacks(&capture, &output, seconds + 4.0).map_err(|error| error.to_string())
        });
        let worker = Worker::spawn(config, move || Ok(backend))?;
        worker.set_watched(window_open);
        for command in [Command::PermissionChanged(true), Command::Start] {
            worker.send(command).map_err(|error| error.to_string())?;
        }
        // A session that has just opened leads to one more inventory within a second.
        std::thread::sleep(Duration::from_millis(2_500));
        let (before, started) = (calls.now(), Instant::now());
        std::thread::sleep(Duration::from_secs_f64(seconds));
        let (after, elapsed) = (calls.now(), started.elapsed().as_secs_f64());
        let state = worker.snapshot().state;
        worker.request_shutdown();
        worker.join().map_err(|_| "the control thread panicked")?;
        audio.join().map_err(|_| "a callback thread panicked")??;
        if state != CaptureState::Sending {
            return Err(format!("the session ended early: {state:?}").into());
        }
        let mut per_second = [0.0; 6];
        for (rate, (after, before)) in per_second.iter_mut().zip(after.into_iter().zip(before)) {
            *rate = (after - before) as f64 / elapsed;
        }
        let [cpu, reads, target_reads, offsets, permissions, turns] = per_second;
        eprintln!("{turns:.1} turns per second");
        println!(
            "{:.3}\t{reads:.1}\t{target_reads:.1}\t{offsets:.1}\t{permissions:.1}",
            cpu * 1e-7
        );
        Ok(())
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
            "capture" | "output" | "resampled-output" => {
                let Session { capture, output } = session(part != "resampled-output")?;
                let (captured, rendered) = callbacks(&capture, &output, seconds)?;
                if part == "capture" {
                    captured
                } else {
                    rendered
                }
            }
            "control-closed" => return control(seconds, /* window_open */ false),
            "control-open" => return control(seconds, /* window_open */ true),
            "permission" => permission(seconds),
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
