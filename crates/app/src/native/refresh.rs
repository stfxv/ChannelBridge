//! Lets every thread ask for one refresh of what the app shows. The main thread sleeps otherwise.
use super::application::AppDelegate;
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use objc2_core_foundation::CFRetained;
use objc2_core_foundation::CFRunLoop;
use objc2_core_foundation::CFRunLoopSource;
use objc2_core_foundation::CFRunLoopSourceContext;
use objc2_core_foundation::kCFRunLoopCommonModes;
use std::ffi::c_void;

/// Requests that come before the main thread is ready count as one.
#[derive(Clone)]
pub(super) struct Refresh {
    run_loop: CFRetained<CFRunLoop>,
    source: CFRetained<CFRunLoopSource>,
}
// SAFETY: `request` only signals the source and wakes the run loop. Apple documents both for use
// from other threads. CoreFoundation reference counts are atomic.
unsafe impl Send for Refresh {}
// SAFETY: As above.
unsafe impl Sync for Refresh {}

impl Refresh {
    pub(super) fn new(_main: MainThreadMarker) -> Self {
        let mut context = CFRunLoopSourceContext {
            version: 0,
            info: std::ptr::null_mut(),
            retain: None,
            release: None,
            copyDescription: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform: Some(perform),
        };
        // SAFETY: The context is complete, and CoreFoundation copies it.
        let source = unsafe { CFRunLoopSource::new(None, 0, &raw mut context) }
            .expect("a run loop source needs only memory");
        let run_loop = CFRunLoop::main().expect("every process has a main run loop");
        // SAFETY: The mode is an immutable framework constant.
        run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
        Self { run_loop, source }
    }

    pub(super) fn request(&self) {
        self.source.signal();
        self.run_loop.wake_up();
    }
}

unsafe extern "C-unwind" fn perform(_info: *mut c_void) {
    let main = MainThreadMarker::new().expect("the main run loop runs on the main thread");
    let delegate = NSApplication::sharedApplication(main).delegate();
    let delegate = delegate
        .as_deref()
        .map(AsRef::<objc2::runtime::AnyObject>::as_ref);
    if let Some(delegate) = delegate.and_then(|object| object.downcast_ref::<AppDelegate>()) {
        delegate.refresh_now();
    }
}
