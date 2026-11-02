use super::TrayEvent;
use std::ffi::OsStr;
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::Mutex;
use std::thread;
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW, LoadIconW, PeekMessageW,
    PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassW, SendMessageW,
    SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu, TranslateMessage, UnregisterClassW,
    GWLP_USERDATA, HMENU, ICON_BIG, ICON_SMALL, MF_SEPARATOR, MF_STRING, PM_REMOVE,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL,
    WM_QUIT, WM_RBUTTONUP, WM_SETICON, WNDCLASSW, WS_EX_TOOLWINDOW,
};

const CLASS_NAME: &str = "TcpForwarderTrayWindow";
const WINDOW_TITLE: &str = "TCP Forwarder Tray";
const TRAY_ID: u32 = 1;
const SHOW_ID: u32 = 1001;
const START_ALL_ID: u32 = 1002;
const TRAY_NOTIFY: u32 = WM_APP + 2;
const STOP_ALL_ID: u32 = 1003;
const OPEN_CONFIG_ID: u32 = 1004;
const EXIT_ID: u32 = 1005;
const TRAY_CALLBACK: u32 = WM_APP + 1;

pub struct TrayHandle {
    thread_id: u32,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl TrayHandle {
    pub fn start() -> Result<(Self, Receiver<TrayEvent>), String> {
        let (event_tx, event_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let join = thread::Builder::new()
            .name("tcp-forwarder-tray".to_owned())
            .spawn(move || tray_thread(event_tx, ready_tx))
            .map_err(|error| format!("无法创建托盘线程: {error}"))?;
        let ready = ready_rx
            .recv()
            .map_err(|_| "托盘线程未返回初始化结果".to_owned());
        match ready {
            Ok(Ok(thread_id)) => Ok((
                Self {
                    thread_id,
                    join: Mutex::new(Some(join)),
                },
                event_rx,
            )),
            Ok(Err(error)) => {
                let _ = join.join();
                Err(error)
            }
            Err(error) => {
                let _ = join.join();
                Err(error)
            }
        }
    }
    pub fn notify(&self, title: &str, message: &str) -> Result<(), String> {
        let join = self
            .join
            .lock()
            .map_err(|_| "托盘线程状态锁已损坏".to_owned())?;
        if join.is_none() {
            return Err("托盘线程已关闭".to_owned());
        }
        let notification = Box::into_raw(Box::new(TrayNotification {
            title: title.to_owned(),
            message: message.to_owned(),
        }));
        let posted =
            unsafe { PostThreadMessageW(self.thread_id, TRAY_NOTIFY, notification as usize, 0) }
                != 0;
        if posted {
            Ok(())
        } else {
            unsafe {
                drop(Box::from_raw(notification));
            }
            Err(format!(
                "无法发送托盘通知: {}",
                std::io::Error::last_os_error()
            ))
        }
    }

    pub fn shutdown(&self) {
        let join = {
            let mut join = match self.join.lock() {
                Ok(join) => join,
                Err(_) => return,
            };
            if join.is_none() {
                return;
            }
            let posted = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) } != 0;
            if !posted {
                return;
            }
            join.take()
        };
        if let Some(join) = join {
            let _ = join.join();
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct TrayNotification {
    title: String,
    message: String,
}

struct TrayContext {
    event_tx: Sender<TrayEvent>,
    menu: HMENU,
}

fn tray_thread(event_tx: Sender<TrayEvent>, ready_tx: SyncSender<Result<u32, String>>) {
    let result = unsafe { initialize_tray(event_tx, ready_tx) };
    if let Err(error) = result {
        eprintln!("{error}");
    }
}

unsafe fn initialize_tray(
    event_tx: Sender<TrayEvent>,
    ready_tx: SyncSender<Result<u32, String>>,
) -> Result<(), String> {
    let instance = GetModuleHandleW(null()) as HINSTANCE;
    if instance.is_null() {
        let error = format!("无法获取程序实例: {}", std::io::Error::last_os_error());
        let _ = ready_tx.send(Err(error.clone()));
        return Err(error);
    }
    let class_name = wide(CLASS_NAME);
    let window_title = wide(WINDOW_TITLE);
    let window_proc = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: class_name.as_ptr(),
        ..mem::zeroed()
    };
    if RegisterClassW(&window_proc) == 0 {
        let error = format!("无法注册托盘窗口类: {}", std::io::Error::last_os_error());
        let _ = ready_tx.send(Err(error.clone()));
        return Err(error);
    }

    let menu = CreatePopupMenu();
    if menu.is_null() {
        let _ = UnregisterClassW(class_name.as_ptr(), instance);
        let error = format!("无法创建托盘菜单: {}", std::io::Error::last_os_error());
        let _ = ready_tx.send(Err(error.clone()));
        return Err(error);
    }
    append_menu(menu, SHOW_ID, "显示主窗口");
    append_menu(menu, START_ALL_ID, "启动全部规则");
    append_menu(menu, STOP_ALL_ID, "停止全部规则");
    append_menu(menu, OPEN_CONFIG_ID, "打开配置目录");
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    append_menu(menu, EXIT_ID, "退出");

    let context = Box::new(TrayContext { event_tx, menu });
    let context_ptr = Box::into_raw(context);
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        class_name.as_ptr(),
        window_title.as_ptr(),
        0,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        instance,
        null_mut(),
    );
    if hwnd.is_null() {
        let _ = Box::from_raw(context_ptr);
        DestroyMenu(menu);
        UnregisterClassW(class_name.as_ptr(), instance);
        let error = format!("无法创建托盘窗口: {}", std::io::Error::last_os_error());
        let _ = ready_tx.send(Err(error.clone()));
        return Err(error);
    }
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, context_ptr as isize);

    let icon = LoadIconW(instance, resource_id(1));
    if icon.is_null() {
        let _ = ready_tx.send(Err("无法加载嵌入式托盘图标".to_owned()));
        DestroyWindow(hwnd);
        DestroyMenu(menu);
        UnregisterClassW(class_name.as_ptr(), instance);
        return Err("无法加载嵌入式托盘图标".to_owned());
    }
    let mut notify: NOTIFYICONDATAW = mem::zeroed();
    notify.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
    notify.hWnd = hwnd;
    notify.uID = TRAY_ID;
    notify.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    notify.uCallbackMessage = TRAY_CALLBACK;
    notify.hIcon = icon;
    copy_wide(&mut notify.szTip, "TCP Forwarder");
    if Shell_NotifyIconW(NIM_ADD, &notify) == 0 {
        let _ = ready_tx.send(Err("无法添加系统托盘图标".to_owned()));
        DestroyWindow(hwnd);
        DestroyMenu(menu);
        UnregisterClassW(class_name.as_ptr(), instance);
        return Err("无法添加系统托盘图标".to_owned());
    }

    let thread_id = GetCurrentThreadId();
    if ready_tx.send(Ok(thread_id)).is_err() {
        Shell_NotifyIconW(NIM_DELETE, &notify);
        DestroyWindow(hwnd);
        DestroyMenu(menu);
        UnregisterClassW(class_name.as_ptr(), instance);
        return Ok(());
    }

    let mut message = mem::zeroed();
    while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
        if message.message == TRAY_NOTIFY {
            let notification = message.wParam as *mut TrayNotification;
            if !notification.is_null() {
                let notification = Box::from_raw(notification);
                show_notification(hwnd, &notification.title, &notification.message);
            }
            continue;
        }
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }

    drain_pending_notifications();
    Shell_NotifyIconW(NIM_DELETE, &notify);
    DestroyWindow(hwnd);
    DestroyMenu(menu);
    UnregisterClassW(class_name.as_ptr(), instance);
    Ok(())
}

unsafe fn drain_pending_notifications() {
    let mut message = mem::zeroed();
    while PeekMessageW(
        &mut message,
        null_mut(),
        TRAY_NOTIFY,
        TRAY_NOTIFY,
        PM_REMOVE,
    ) != 0
    {
        let notification = message.wParam as *mut TrayNotification;
        if !notification.is_null() {
            drop(Box::from_raw(notification));
        }
    }
}

unsafe fn append_menu(menu: HMENU, id: u32, label: &str) {
    let label = wide(label);
    AppendMenuW(menu, MF_STRING, id as usize, label.as_ptr());
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let context = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext;
    if message == TRAY_CALLBACK {
        if lparam as u32 == WM_LBUTTONDBLCLK {
            send_event(context, TrayEvent::Show);
        } else if lparam as u32 == WM_RBUTTONUP {
            let mut point = POINT { x: 0, y: 0 };
            GetCursorPos(&mut point);
            SetForegroundWindow(hwnd);
            if !context.is_null() {
                TrackPopupMenu(
                    (*context).menu,
                    TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                    point.x,
                    point.y,
                    0,
                    hwnd,
                    null(),
                );
                PostMessageW(hwnd, WM_NULL, 0, 0);
            }
        }
        return 0;
    }
    if message == WM_COMMAND {
        let command = (wparam & 0xffff) as u32;
        match command {
            SHOW_ID => send_event(context, TrayEvent::Show),
            START_ALL_ID => send_event(context, TrayEvent::StartAll),
            STOP_ALL_ID => send_event(context, TrayEvent::StopAll),
            OPEN_CONFIG_ID => send_event(context, TrayEvent::OpenConfig),
            EXIT_ID => {
                send_event(context, TrayEvent::Exit);
                PostQuitMessage(0);
            }
            _ => {}
        }
        return 0;
    }
    if message == WM_DESTROY {
        if !context.is_null() {
            let _ = Box::from_raw(context);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        PostQuitMessage(0);
        return 0;
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}

unsafe fn send_event(context: *mut TrayContext, event: TrayEvent) {
    if !context.is_null() {
        let _ = (*context).event_tx.send(event);
    }
}

fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value).encode_wide().chain(Some(0)).collect()
}

fn copy_wide(target: &mut [u16], value: &str) {
    let encoded = wide(value);
    let length = encoded
        .len()
        .saturating_sub(1)
        .min(target.len().saturating_sub(1));
    if length > 0 {
        target[..length].copy_from_slice(&encoded[..length]);
    }
    if !target.is_empty() {
        target[length] = 0;
    }
}

fn show_notification(hwnd: HWND, title: &str, message: &str) {
    let mut notify: NOTIFYICONDATAW = unsafe { mem::zeroed() };
    notify.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
    notify.hWnd = hwnd;
    notify.uID = TRAY_ID;
    notify.uFlags = NIF_INFO;
    notify.dwInfoFlags = NIIF_WARNING;
    copy_wide(&mut notify.szInfoTitle, title);
    copy_wide(&mut notify.szInfo, message);
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &notify);
    }
}
#[allow(clippy::manual_dangling_ptr)]
fn resource_id(id: u16) -> *const u16 {
    id as usize as *const u16
}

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
#[allow(dead_code)]
fn _unused(_: HWND, _: LPARAM) {}
