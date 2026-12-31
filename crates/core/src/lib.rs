//! Routing policy and configuration. No AppKit, HAL or audio callback ownership.
// Format with `{}` (Display). Clippy checks only the print and write macros, not `format!`.
#![cfg_attr(not(test), deny(clippy::use_debug))]
#![forbid(unsafe_code)]

mod config;
mod control;
pub mod controller;
pub mod diagnostics;
mod file_publication;
pub mod lamp;
pub mod storage;
pub mod view;
pub mod worker;

pub use config::{Config, Mode, SelectionError};
pub use control::{CaptureState, Command, SystemEvent};
