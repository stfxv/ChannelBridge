// Format with `{}` (Display). Clippy checks only the print and write macros, not `format!`.
#![cfg_attr(not(test), deny(clippy::use_debug))]
#[cfg(target_os = "macos")]
mod controls;
#[cfg(target_os = "macos")]
mod input_meters;
#[cfg(target_os = "macos")]
mod lamps;
#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
mod overview;
#[cfg(target_os = "macos")]
mod routing_controls;
mod settings;
#[cfg(target_os = "macos")]
mod status_menu;

fn main() {
    #[cfg(target_os = "macos")]
    native::run();
    #[cfg(not(target_os = "macos"))]
    eprintln!("ChannelBridge requires macOS");
}
