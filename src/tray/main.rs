#![deny(unsafe_code)]
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod activity_log;
#[cfg(any(windows, test))]
mod guide;
#[cfg(windows)]
#[allow(unsafe_code)]
mod instance;
#[cfg(windows)]
#[allow(unsafe_code)]
mod live;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod models_window;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod planner;
#[cfg(any(windows, test))]
mod push_to_talk;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod reply_speech;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod safety_controls;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod shell;
#[cfg(windows)]
#[allow(unsafe_code)]
mod skills;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod skills_confirm;
#[cfg(windows)]
mod speaker;
#[cfg(any(windows, test))]
mod target_filter;
#[cfg(windows)]
#[allow(unsafe_code)]
mod voice;
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod wizard;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod wolf;

#[cfg(windows)]
fn main() {
    windows::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Howl's tray app requires Windows.");
}
