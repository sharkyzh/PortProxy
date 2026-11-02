#![cfg_attr(windows, windows_subsystem = "windows")]
mod app;
mod platform;

fn main() {
    if let Err(error) = app::run() {
        eprintln!("TCP Forwarder failed to start: {error}");
    }
}
