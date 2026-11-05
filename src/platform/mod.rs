//! 平台相关细节。系统托盘已由 Slint 的 `SystemTrayIcon` 组件统一提供，
//! 这里只剩 Windows 特有的窗口图标设置。
#[cfg(windows)]
mod windows_icon;

#[cfg(windows)]
pub use windows_icon::set_window_icon;
