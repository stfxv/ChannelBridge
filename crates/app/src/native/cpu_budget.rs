//! Measures the main thread with made-up levels. No audio, settings or permission request.
use super::application;
use super::application::AppDelegate;
use super::application::Runtime;
use super::screen::Screen;
use channelbridge_core::CaptureState;
use channelbridge_core::Command;
use channelbridge_core::Config;
use channelbridge_core::Mode;
use channelbridge_core::controller::Backend;
use channelbridge_core::view::AudioView;
use channelbridge_core::view::DeviceChoice;
use channelbridge_core::view::DeviceInventory;
use channelbridge_core::view::InputFormat;
use channelbridge_core::view::InputLevel;
use channelbridge_core::worker::Worker;
use objc2::DefinedClass;
use objc2::MainThreadMarker;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventMask};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode};
use std::cell::Cell;
use std::time::Duration;
use std::time::Instant;

const CHANNELS: u32 = 32;
/// Of the control thread at the levels, while a window is open.
const LOOKS_PER_SECOND: u32 = 5;

#[repr(C)]
#[derive(Default)]
struct TimeSpec {
    seconds: i64,
    nanoseconds: i64,
}
unsafe extern "C" {
    fn clock_gettime(clock: i32, time: *mut TimeSpec) -> i32;
}
fn main_thread_cpu() -> Duration {
    const CLOCK_THREAD_CPUTIME_ID: i32 = 16;
    let mut time = TimeSpec::default();
    // SAFETY: The struct matches the timespec of <time.h> and is writable for the whole call.
    unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &raw mut time) };
    Duration::new(time.seconds as u64, time.nanoseconds as u32)
}

/// Sends audio from one device whose levels change with every look, as those of a microphone do. Its
/// inputs clip every five seconds, and each clip is held for three. So the lamps change more often
/// than those of a voice.
struct Levels(Cell<u32>);
impl Levels {
    fn formats() -> Vec<InputFormat> {
        vec![InputFormat {
            channels: CHANNELS,
            rate: 48_000.0,
            bits: 24,
            float: false,
        }]
    }
}
impl Backend for Levels {
    type Pending = ();
    type Session = ();
    fn devices_changed(&mut self) -> bool {
        false
    }
    fn devices(&mut self) -> Result<DeviceInventory, String> {
        Ok(DeviceInventory {
            choices: vec![DeviceChoice {
                uid: "budget-source".into(),
                name: "Budget source".into(),
                channels: CHANNELS,
                rate: 48_000.0,
                physical_inputs: Self::formats(),
                format_error: None,
            }],
            ..DeviceInventory::default()
        })
    }
    fn audio_view(&self, _: &(), config: &Config, _: bool) -> Option<AudioView> {
        self.0.set(self.0.get() + 1);
        let level = |channel| {
            let look = self.0.get();
            let current = -20.0 - (look * 7 % 40) as f32 / 10.0 - channel as f32;
            let clipped = look % (5 * LOOKS_PER_SECOND) < 3 * LOOKS_PER_SECOND;
            InputLevel {
                channel,
                fresh: true,
                current_dbfs: Some(current),
                held_dbfs: Some(if clipped { 0.0 } else { -20.0 - channel as f32 }),
            }
        };
        Some(AudioView {
            physical_inputs: Self::formats(),
            virtual_rate: 48_000,
            virtual_bits: 32,
            levels: vec![level(config.left), level(config.right)],
        })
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
        Ok(())
    }
    fn healthy(&mut self, _: &(), _: &Config) -> Result<bool, String> {
        Ok(true)
    }
    fn route(&mut self, _: &(), _: &Config, _: bool, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn close(&mut self, _: ()) -> Result<(), String> {
        Ok(())
    }
}

/// Prints the main thread's share of one core in percent, with the window `open` or closed, and the
/// refreshes per second.
pub(super) fn run(main: MainThreadMarker, open: bool, seconds: f64) {
    let app = NSApplication::sharedApplication(main);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    let config = Config {
        device_uid: "budget-source".into(),
        left: 1,
        right: 2,
        mode: Mode::Stereo,
        ..Config::default()
    };
    let worker = Worker::spawn(config, || Ok(Levels(Cell::new(0)))).expect("budget worker");
    let delegate = AppDelegate::new(
        main,
        Runtime {
            menu: None,
            screen: Screen::new(main, None),
            worker,
            // A session needs no real permission here. The watch still asks for the status.
            permission_monitor: false,
        },
    );
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    let timer = application::start_timer(main, &delegate);
    // Handles events as `NSApplication::run` does. The window server tells with one that a window shows.
    let wait = |seconds: f64| {
        let end = NSDate::dateWithTimeIntervalSinceNow(seconds);
        // SAFETY: The mode is an immutable framework constant.
        let mode = unsafe { NSDefaultRunLoopMode };
        while let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&end),
            mode,
            true,
        ) {
            app.sendEvent(&event);
        }
    };
    {
        let state = delegate.ivars().runtime.borrow();
        let runtime = state.as_ref().expect("budget runtime");
        for command in [Command::PermissionChanged(true), Command::Start] {
            runtime.worker.send(command).expect("budget command");
        }
        let window = &runtime.screen.window;
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        if open {
            // Drawn like any other window, but nobody sees it or clicks it by accident.
            window.setAlphaValue(0.02);
            window.setIgnoresMouseEvents(true);
            window.orderFrontRegardless();
        }
    }
    wait(1.0);
    let (started, used, refreshes) = (
        Instant::now(),
        main_thread_cpu(),
        delegate.ivars().ticks.get(),
    );
    wait(seconds);
    let used = main_thread_cpu() - used;
    let elapsed = started.elapsed().as_secs_f64();
    let refreshes = delegate.ivars().ticks.get() - refreshes;
    timer.invalidate();
    app.setDelegate(None);
    let runtime = delegate.ivars().runtime.borrow_mut().take();
    let runtime = runtime.expect("budget runtime");
    let snapshot = runtime.worker.snapshot();
    assert!(snapshot.state == CaptureState::Sending);
    assert_eq!(
        (runtime.screen.seen(), snapshot.watched),
        (open, open),
        "The window is covered or the screen is locked, so nothing was drawn"
    );
    runtime.screen.window.close();
    runtime.worker.join().expect("budget worker shutdown");
    println!(
        "{:.3}\t{:.1}",
        used.as_secs_f64() / elapsed * 100.0,
        refreshes as f64 / elapsed
    );
}
