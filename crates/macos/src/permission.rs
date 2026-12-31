//! Microphone permission boundary. Querying status never requests access.
use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::runtime::Bool;
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
use objc2_foundation::{NSBundle, ns_string};
use std::ffi::c_char;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn notify_register_check(name: *const c_char, token: *mut i32) -> u32;
    fn notify_check(token: i32, changed: *mut i32) -> u32;
    fn notify_cancel(token: i32) -> u32;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    NotDetermined,
    Restricted,
    Denied,
    Authorized,
    Unavailable,
}
impl Permission {
    #[must_use]
    pub fn allowed(self) -> bool {
        self == Self::Authorized
    }
}
#[must_use]
fn translate(status: AVAuthorizationStatus) -> Permission {
    match status {
        AVAuthorizationStatus::NotDetermined => Permission::NotDetermined,
        AVAuthorizationStatus::Restricted => Permission::Restricted,
        AVAuthorizationStatus::Denied => Permission::Denied,
        AVAuthorizationStatus::Authorized => Permission::Authorized,
        _ => Permission::Unavailable,
    }
}
#[must_use]
pub fn status() -> Permission {
    // SAFETY: framework's immutable constant is audio, the supported media type.
    let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
        return Permission::Unavailable;
    };
    // SAFETY: audio is the framework-provided live media-type constant; this class method
    // only reads authorization.
    translate(unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) })
}
/// Knows the permission without asking for it each time.
///
/// A question costs a quarter of a millisecond, because another process answers it. The system
/// posts a notification when a permission changes, and a look at that is a memory read. If a
/// notification is lost, two things still lead to a question: an input that just fell silent,
/// which is how a missing permission sounds, and the age of the last answer.
pub struct PermissionWatch {
    notification: Option<i32>,
    last: Mutex<Option<(Permission, Instant)>>,
}
impl Default for PermissionWatch {
    fn default() -> Self {
        let mut token = 0;
        // SAFETY: The name is a C string literal, and the token is writable.
        let status = unsafe {
            notify_register_check(c"com.apple.tcc.access.changed".as_ptr(), &raw mut token)
        };
        Self {
            notification: (status == 0).then_some(token),
            last: Mutex::new(None),
        }
    }
}
impl PermissionWatch {
    /// Less than a second, so that a caller which looks once a second asks each time.
    const LONGEST_AGE: Duration = Duration::from_millis(750);

    #[must_use]
    pub fn current(&self) -> Permission {
        self.check(Instant::now(), /* input_fell_silent */ false, status)
    }

    /// Calls `ask` only if the last answer may be out of date.
    #[must_use]
    pub(crate) fn check(
        &self,
        now: Instant,
        input_fell_silent: bool,
        ask: impl FnOnce() -> Permission,
    ) -> Permission {
        let Ok(mut last) = self.last.lock() else {
            return Permission::Unavailable;
        };
        // Looked at in any case, because the look clears it.
        let notified = self.notified();
        match *last {
            Some((known, asked_at))
                if !notified
                    && !input_fell_silent
                    && now.saturating_duration_since(asked_at) < Self::LONGEST_AGE =>
            {
                known
            }
            _ => {
                let answer = ask();
                *last = Some((answer, now));
                answer
            }
        }
    }

    /// Makes the next check ask again.
    fn forget(&self) {
        if let Ok(mut last) = self.last.lock() {
            *last = None;
        }
    }

    #[must_use]
    fn notified(&self) -> bool {
        self.notification.is_some_and(|token| {
            let mut changed = 0;
            // SAFETY: The token is registered until drop, and the flag is writable.
            let status = unsafe { notify_check(token, &raw mut changed) };
            status != 0 || changed != 0
        })
    }
}
impl Drop for PermissionWatch {
    fn drop(&mut self) {
        if let Some(token) = self.notification {
            // SAFETY: This is the only owner of the registered token.
            unsafe { notify_cancel(token) };
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Pending,
    AlreadyDetermined(Permission),
}
#[derive(Default)]
pub struct MicrophonePermission {
    pending: Arc<AtomicBool>,
    watch: Arc<PermissionWatch>,
}
impl MicrophonePermission {
    /// The control thread shares this, so that both threads ask once.
    #[must_use]
    pub fn watch(&self) -> &Arc<PermissionWatch> {
        &self.watch
    }
    /// Invoke from an explicit UI action with the built application's main-thread
    /// marker. Completion only updates shared state and calls `answered` on another thread.
    pub fn request(
        &self,
        _main: MainThreadMarker,
        answered: impl Fn() + Send + 'static,
    ) -> Result<Request, &'static str> {
        let current = status();
        if current != Permission::NotDetermined {
            return Ok(Request::AlreadyDetermined(current));
        }
        // Missing usage description causes OS termination. Require a nonempty
        // NSString in the running bundle before calling the request API.
        let value = NSBundle::mainBundle()
            .objectForInfoDictionaryKey(ns_string!("NSMicrophoneUsageDescription"));
        let description = value
            .as_ref()
            .and_then(|value| value.downcast_ref::<objc2_foundation::NSString>());
        if description.is_none_or(|value| value.is_empty()) {
            return Err("application bundle has no microphone usage description");
        }
        if self
            .pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(Request::Pending);
        }
        // SAFETY: AVMediaTypeAudio is an immutable framework constant borrowed for the request.
        let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
            self.pending.store(false, Ordering::Release);
            return Err("audio permission API is unavailable");
        };
        let pending = Arc::clone(&self.pending);
        let watch = Arc::clone(&self.watch);
        let completion = RcBlock::new(move |_allowed: Bool| {
            watch.forget();
            pending.store(false, Ordering::Release);
            answered();
        });
        // SAFETY: supported audio constant, valid retained block; AVFoundation
        // copies the escaping block. No UI or worker-owned data enters it.
        unsafe {
            AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &completion);
        }
        Ok(Request::Pending)
    }
    #[must_use]
    pub fn pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_authorized_status_can_enable_capture() {
        for state in [
            AVAuthorizationStatus::NotDetermined,
            AVAuthorizationStatus::Restricted,
            AVAuthorizationStatus::Denied,
            AVAuthorizationStatus(-1),
        ] {
            assert!(!super::translate(state).allowed());
        }
        assert!(super::translate(AVAuthorizationStatus::Authorized).allowed());
    }

    #[test]
    fn an_answer_is_reused_until_something_may_have_changed() {
        let watch = PermissionWatch::default();
        let start = Instant::now();
        let asked = std::cell::Cell::new(0);
        let check = |seconds: f32, silent, answer| {
            watch.check(start + Duration::from_secs_f32(seconds), silent, || {
                asked.set(asked.get() + 1);
                answer
            })
        };
        // Registration counts as a first notification.
        assert_eq!(check(0.0, false, Permission::Denied), Permission::Denied);
        let first = asked.get();
        for seconds in [0.1, 0.5, 0.7] {
            assert_eq!(
                check(seconds, false, Permission::Authorized),
                Permission::Denied
            );
        }
        assert_eq!(asked.get(), first);
        assert_eq!(
            check(0.8, false, Permission::Authorized),
            Permission::Authorized
        );
        assert_eq!(check(0.9, true, Permission::Denied), Permission::Denied);
        assert_eq!(asked.get(), first + 2);
    }
}
