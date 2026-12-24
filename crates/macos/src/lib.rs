//! HAL client operations. This crate must never be linked into the HAL driver.
// Format with `{}` (Display). Clippy checks only the print and write macros, not `format!`.
#![cfg_attr(not(test), deny(clippy::use_debug))]
#[cfg(target_os = "macos")]
pub mod buffers;
#[cfg(target_os = "macos")]
mod callback_gate;
#[cfg(target_os = "macos")]
pub mod devices;
#[cfg(target_os = "macos")]
pub mod loopback;

#[cfg(target_os = "macos")]
pub mod monitor;

#[cfg(target_os = "macos")]
pub mod diagnostics;

#[cfg(target_os = "macos")]
pub mod capture;

#[cfg(target_os = "macos")]
pub mod output;

#[cfg(target_os = "macos")]
pub mod io;

#[cfg(target_os = "macos")]
pub mod source_clock;

#[cfg(target_os = "macos")]
pub mod session;

#[cfg(target_os = "macos")]
pub mod session_monitor;

#[cfg(target_os = "macos")]
pub mod rate_follow;

#[cfg(target_os = "macos")]
pub mod native_backend;

#[cfg(target_os = "macos")]
pub(crate) mod stream_health;

#[cfg(target_os = "macos")]
pub mod permission;
