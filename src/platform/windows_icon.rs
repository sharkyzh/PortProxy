use std::ptr::null;
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ICON_BIG, ICON_SMALL, LoadIconW, SendMessageW, WM_SETICON,
};

/// 把 exe 内嵌图标（资源 id 1）应用到 Slint 主窗口，供任务栏与 Alt-Tab 使用。
/// 托盘图标由 Slint 的 `SystemTrayIcon` 组件负责，不经过这里。
pub fn set_window_icon(window: &slint::Window) -> Result<(), String> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let window_handle = window.window_handle();
    let raw_handle = window_handle
        .window_handle()
        .map_err(|error| format!("无法获取 Slint 窗口句柄: {error:?}"))?;
    let hwnd = match raw_handle.as_raw() {
        RawWindowHandle::Win32(handle) => handle.hwnd.get() as HWND,
        _ => return Err("Slint 未返回 Win32 窗口句柄".to_owned()),
    };
    let instance = unsafe { GetModuleHandleW(null()) as HINSTANCE };
    if instance.is_null() {
        return Err("无法获取程序实例".to_owned());
    }
    let icon = unsafe { LoadIconW(instance, resource_id(1)) };
    if icon.is_null() {
        return Err("无法加载嵌入式窗口图标".to_owned());
    }
    unsafe {
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, icon as LPARAM);
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icon as LPARAM);
    }
    Ok(())
}

/// `MAKEINTRESOURCEW(id)`：把资源 id 编码为指针的低位数值。
#[allow(clippy::manual_dangling_ptr)]
fn resource_id(id: u16) -> *const u16 {
    id as usize as *const u16
}
