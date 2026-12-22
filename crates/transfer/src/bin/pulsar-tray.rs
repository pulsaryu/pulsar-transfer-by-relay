#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
#[path = "tray/windows.rs"]
mod tray;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    tray::run()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("pulsar-tray runs in a Windows desktop session.");
    std::process::ExitCode::FAILURE
}
