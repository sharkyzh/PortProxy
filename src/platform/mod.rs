#[derive(Clone, Debug)]
pub enum TrayEvent {
    Show,
    StartAll,
    StopAll,
    OpenConfig,
    Exit,
}

#[cfg(windows)]
mod windows_tray;

#[cfg(windows)]
pub use windows_tray::{set_window_icon, TrayHandle};

#[cfg(not(windows))]
mod non_windows {
    use super::TrayEvent;
    use std::sync::mpsc::Receiver;

    pub struct TrayHandle;

    impl TrayHandle {
        pub fn start() -> Result<(Self, Receiver<TrayEvent>), String> {
            Err("系统托盘适配仅支持 Windows".to_owned())
        }

        pub fn notify(&self, _title: &str, _message: &str) -> Result<(), String> {
            Ok(())
        }

        pub fn shutdown(&self) {}
    }
}

#[cfg(not(windows))]
pub use non_windows::TrayHandle;
