#[cfg(windows)]
use crate::platform::set_window_icon;
use if_addrs::get_if_addrs;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread;
use tcp_forwarder::config::{validate_rules, AppConfig, ConfigStore, ForwardRule};
use tcp_forwarder::core::{spawn_manager, ManagerEvent, ManagerHandle, RuleStatus};
use tcp_forwarder::logging::FileLogger;

slint::include_modules!();

const MAX_RECENT_LOGS: usize = 50;
const ALL_INTERFACES_LABEL: &str = "所有网卡";

#[derive(Clone)]
struct RuleStats {
    status: RuleStatus,
    active_connections: u64,
    bytes_to_target: u64,
    bytes_to_client: u64,
    last_error: String,
}

#[derive(Clone)]
struct RecentLog {
    time: String,
    level: String,
    message: String,
}

impl RecentLog {
    fn new(level: &str, message: impl Into<String>) -> Self {
        Self {
            time: local_time_hms(),
            level: level.to_owned(),
            message: message.into(),
        }
    }
}

impl Default for RuleStats {
    fn default() -> Self {
        Self {
            status: RuleStatus::Stopped,
            active_connections: 0,
            bytes_to_target: 0,
            bytes_to_client: 0,
            last_error: String::new(),
        }
    }
}

struct AppState {
    manager: ManagerHandle,
    config: AppConfig,
    store: Option<ConfigStore>,
    stats: HashMap<String, RuleStats>,
    editing_id: Option<String>,
    logger: Option<FileLogger>,
    notice: String,
    notice_warning: bool,
    recent_logs: Vec<RecentLog>,
    search_query: String,
    filter_mode: String,
    selected_ids: HashSet<String>,
    pending_delete_ids: Vec<String>,
    /// 托盘组件实例由 `run()` 通过 `Rc<RefCell<_>>` 持有（Slint 组件不是 `Send`，不能跨线程共享），
    /// 这里只记录托盘当前是否可用，供关闭窗口时判断是否隐藏到托盘。
    tray_available: bool,
    reported_failures: HashSet<String>,
    shutdown_started: bool,
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()?;

    let (manager, event_rx) = spawn_manager();
    let (store, mut config, mut notice) = load_configuration();
    let (logger, logger_error) = match store.as_ref() {
        Some(store) => match store.path().parent() {
            Some(directory) => match FileLogger::in_directory(directory.join("logs")) {
                Ok(logger) => (Some(logger), None),
                Err(error) => (None, Some(error.to_string())),
            },
            None => (None, Some("配置文件没有有效的日志目录".to_owned())),
        },
        None => (None, None),
    };
    if let Some(error) = logger_error {
        notice = append_notice(notice, format!("日志初始化失败：{error}"));
    }

    let window = MainWindow::new()?;
    // 托盘必须在主窗口创建之后实例化：此时 Slint 后端才完成初始化。
    // 组件实例留在 UI 线程上（Slint 组件不是 `Send`，不能放进跨线程共享的 `AppState`），
    // 用 `Rc<RefCell<_>>` 交给回调，使「关闭窗口后继续后台运行」开关能立即创建/移除托盘。
    let tray_slot: Rc<RefCell<Option<TrayMenu>>> = Rc::new(RefCell::new(None));
    if config.close_to_tray {
        match TrayMenu::new() {
            Ok(tray) => *tray_slot.borrow_mut() = Some(tray),
            Err(error) => {
                notice = append_notice(
                    notice,
                    format!("系统托盘初始化失败：{error}；托盘不可用，关闭窗口将退出"),
                );
            }
        }
    }

    let startup_message = format!("程序启动，共加载 {} 条规则", config.rules.len());
    if let Some(logger) = &logger {
        if let Err(error) = logger.write("INFO", &startup_message) {
            notice = append_notice(notice, format!("日志写入失败：{error}"));
        }
        if !notice.is_empty() {
            if let Err(error) = logger.write("ERROR", &notice) {
                notice = append_notice(notice, format!("日志写入失败：{error}"));
            }
        }
    }
    let mut recent_logs = vec![RecentLog::new("INFO", startup_message)];
    if !notice.is_empty() {
        recent_logs.push(RecentLog::new("ERROR", notice.clone()));
    }

    let config_path = store
        .as_ref()
        .map(|store| store.path().display().to_string())
        .unwrap_or_else(|| "无法确定（配置不可用）".to_owned());
    let stats = config
        .rules
        .iter()
        .map(|rule| (rule.id.clone(), RuleStats::default()))
        .collect();
    let state = Arc::new(Mutex::new(AppState {
        manager: manager.clone(),
        config: config.clone(),
        store,
        stats,
        editing_id: None,
        logger,
        notice_warning: notice_is_warning(&notice),
        notice: notice.clone(),
        recent_logs,
        search_query: String::new(),
        filter_mode: "all".to_owned(),
        selected_ids: HashSet::new(),
        pending_delete_ids: Vec::new(),
        tray_available: tray_slot.borrow().is_some(),
        reported_failures: HashSet::new(),
        shutdown_started: false,
    }));

    set_listen_address_options(&window, None);
    window.set_config_path(config_path.into());
    window.set_close_to_tray(config.close_to_tray);
    window.set_notice_warning(notice_is_warning(&notice));
    window.set_notice(notice.into());
    window.set_search_query("".into());
    window.set_filter_mode("all".into());
    window.set_advanced_expanded(false);
    window.set_menu_visible(false);
    window.set_menu_rule_id("".into());
    window.set_batch_mode(false);
    window.set_selected_count(0);
    window.set_all_visible_selected(false);
    window.set_partial_selection(false);
    window.set_delete_selected_label("删除选中".into());
    window.set_delete_confirm_visible(false);
    window.set_delete_confirm_title("".into());
    window.set_delete_confirm_message("".into());
    refresh_rules(&window, &state);
    install_callbacks(&window, &state, &tray_slot);
    install_close_behavior(&window, &state);
    install_window_restore_redraw(&window);

    spawn_manager_event_pump(window.as_weak(), state.clone(), event_rx);
    let startup_tray = tray_slot.borrow_mut().take();
    if let Some(tray) = startup_tray {
        install_tray_callbacks(&tray, &window, &state);
        if let Err(error) = tray.show() {
            set_notice(
                &window,
                &state,
                format!("系统托盘初始化失败：{error}；托盘不可用，关闭窗口将退出"),
            );
            if let Ok(mut state) = state.lock() {
                state.tray_available = false;
            }
        } else {
            *tray_slot.borrow_mut() = Some(tray);
        }
    }

    window.show()?;
    #[cfg(windows)]
    {
        let weak_window = window.as_weak();
        let icon_state = state.clone();
        if let Err(error) = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak_window.upgrade() {
                if let Err(error) = set_window_icon(window.window()) {
                    set_notice(&window, &icon_state, format!("窗口图标初始化失败：{error}"));
                }
            }
        }) {
            set_notice(
                &window,
                &state,
                format!("窗口图标初始化失败：无法安排图标初始化：{error}"),
            );
        }
    }
    let auto_start: Vec<ForwardRule> = config.rules.drain(..).filter(|rule| rule.enabled).collect();
    if !auto_start.is_empty() {
        let _ = manager.start_all(auto_start);
    }

    let result = window.run();
    // 先释放托盘组件移除通知区图标，再做退出收尾。
    drop(tray_slot.borrow_mut().take());
    request_shutdown(&state);
    result?;
    Ok(())
}

fn load_configuration() -> (Option<ConfigStore>, AppConfig, String) {
    match ConfigStore::beside_executable() {
        Ok(store) => match store.load() {
            Ok(config) => (Some(store), config, String::new()),
            Err(error) => (
                Some(store),
                AppConfig::default(),
                format!("配置加载失败：{error}"),
            ),
        },
        Err(error) => (None, AppConfig::default(), format!("配置加载失败：{error}")),
    }
}

fn install_callbacks(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    tray_slot: &Rc<RefCell<Option<TrayMenu>>>,
) {
    window.on_client_summary(|clients| {
        let count = clients
            .split(',')
            .filter(|ip| !ip.trim().is_empty())
            .count();
        if count == 0 {
            "来源不限".into()
        } else {
            format!("{count} 个允许 IP").into()
        }
    });
    window.on_compact_endpoint(|endpoint, capacity| {
        compact_endpoint(endpoint.as_str(), capacity.max(0) as usize).into()
    });
    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_log_filter_changed(move || {
        if let Some(window) = weak.upgrade() {
            if let Ok(state) = state_ref.lock() {
                refresh_logs(&window, &state.recent_logs);
            }
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_new_rule(move || {
        if let Some(window) = weak.upgrade() {
            begin_new_rule(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_edit_rule(move |id, duplicate| {
        if let Some(window) = weak.upgrade() {
            begin_edit_rule(&window, &state_ref, id.to_string(), duplicate);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_toggle_selected(move |start| {
        if let Some(window) = weak.upgrade() {
            apply_bulk(&window, &state_ref, start, true);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_request_delete_rule(move |id| {
        if let Some(window) = weak.upgrade() {
            request_delete_rule(&window, &state_ref, id.to_string());
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_request_delete_selected(move || {
        if let Some(window) = weak.upgrade() {
            request_delete_selected(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_confirm_delete(move || {
        if let Some(window) = weak.upgrade() {
            confirm_delete(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_cancel_delete(move || {
        if let Some(window) = weak.upgrade() {
            window.set_delete_confirm_visible(false);
            if let Ok(mut state) = state_ref.lock() {
                state.pending_delete_ids.clear();
            }
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_batch_mode_changed(move || {
        if let Some(window) = weak.upgrade() {
            if !window.get_batch_mode() {
                if let Ok(mut state) = state_ref.lock() {
                    state.selected_ids.clear();
                }
            }
            refresh_rules(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_toggle_rule_selection(move |id| {
        if let Some(window) = weak.upgrade() {
            toggle_rule_selection(&window, &state_ref, id.to_string());
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_toggle_select_all_visible(move || {
        if let Some(window) = weak.upgrade() {
            toggle_select_all_visible(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_toggle_rule(move |id| {
        if let Some(window) = weak.upgrade() {
            toggle_rule(&window, &state_ref, id.to_string());
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_start_all(move || {
        if let Some(window) = weak.upgrade() {
            start_all(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_stop_all(move || {
        if let Some(window) = weak.upgrade() {
            stop_all(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_open_config(move || {
        if let Some(window) = weak.upgrade() {
            open_config_directory(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_save_rule(move |start| {
        if let Some(window) = weak.upgrade() {
            save_rule(&window, &state_ref, start);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_cancel_rule(move || {
        if let Some(window) = weak.upgrade() {
            window.set_dialog_visible(false);
            window.set_advanced_expanded(false);
            window.set_form_error("".into());
            window.set_invalid_field("".into());
            if let Ok(mut state) = state_ref.lock() {
                state.editing_id = None;
            }
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_filters_changed(move || {
        if let Some(window) = weak.upgrade() {
            if let Ok(mut state) = state_ref.lock() {
                state.search_query = window.get_search_query().to_string();
                state.filter_mode = window.get_filter_mode().to_string();
                state.selected_ids.clear();
            }
            window.set_menu_visible(false);
            refresh_rules(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_clear_filters(move || {
        if let Some(window) = weak.upgrade() {
            window.set_search_query("".into());
            window.set_filter_mode("all".into());
            if let Ok(mut state) = state_ref.lock() {
                state.search_query.clear();
                state.filter_mode = "all".to_owned();
                state.selected_ids.clear();
            }
            refresh_rules(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_open_log_file(move || {
        if let Some(window) = weak.upgrade() {
            open_log_file(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    let tray_slot_ref = tray_slot.clone();
    window.on_save_close_to_tray(move || {
        if let Some(window) = weak.upgrade() {
            save_close_to_tray(&window, &state_ref, &tray_slot_ref);
        }
    });
}

fn save_close_to_tray(
    window: &MainWindow,
    state: &Arc<Mutex<AppState>>,
    tray_slot: &Rc<RefCell<Option<TrayMenu>>>,
) {
    let requested = window.get_close_to_tray();
    let (previous, store, mut candidate) = match state.lock() {
        Ok(state) => (
            state.config.close_to_tray,
            state.store.clone(),
            state.config.clone(),
        ),
        Err(_) => {
            window.set_close_to_tray(false);
            set_notice(
                window,
                state,
                "后台运行设置保存失败：程序状态暂时不可用".to_owned(),
            );
            return;
        }
    };
    if requested == previous {
        return;
    }
    let Some(store) = store else {
        window.set_close_to_tray(previous);
        set_notice(
            window,
            state,
            "后台运行设置保存失败：配置目录不可用".to_owned(),
        );
        return;
    };

    // 开启时先确保托盘可用，避免配置已保存却无法在后台运行。
    let new_tray = if requested && tray_slot.borrow().is_none() {
        match TrayMenu::new() {
            Ok(tray) => Some(tray),
            Err(error) => {
                window.set_close_to_tray(previous);
                set_notice(
                    window,
                    state,
                    format!("后台运行设置保存失败：系统托盘不可用（{error}）"),
                );
                return;
            }
        }
    } else {
        None
    };

    candidate.close_to_tray = requested;
    if let Err(error) = store.save(&candidate) {
        window.set_close_to_tray(previous);
        set_notice(window, state, format!("后台运行设置保存失败：{error}"));
        return;
    }

    // 保存成功后立即应用：开启时显示托盘图标，关闭时移除，无需重启。
    if let Some(tray) = new_tray {
        install_tray_callbacks(&tray, window, state);
        if let Err(error) = tray.show() {
            candidate.close_to_tray = previous;
            let _ = store.save(&candidate);
            window.set_close_to_tray(previous);
            set_notice(
                window,
                state,
                format!("后台运行设置保存失败：系统托盘不可用（{error}）"),
            );
            return;
        }
        *tray_slot.borrow_mut() = Some(tray);
    } else if !requested {
        drop(tray_slot.borrow_mut().take());
    }

    let tray_available = tray_slot.borrow().is_some();
    if let Ok(mut state) = state.lock() {
        state.config.close_to_tray = requested;
        state.tray_available = tray_available;
    }
}

fn install_close_behavior(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let state_ref = state.clone();
    window.on_confirm_exit(move || {
        request_shutdown(&state_ref);
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.window().on_close_requested(move || {
        let should_hide = state_ref
            .lock()
            .map(|state| should_hide_to_tray(state.config.close_to_tray, state.tray_available))
            .unwrap_or(false);
        if let Some(window) = weak.upgrade() {
            if should_hide {
                window.hide().ok();
            } else {
                request_exit(&window, &state_ref);
            }
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            request_shutdown(&state_ref);
            slint::CloseRequestResponse::HideWindow
        }
    });
}

fn should_hide_to_tray(close_to_tray: bool, tray_available: bool) -> bool {
    close_to_tray && tray_available
}

fn request_exit(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let needs_confirmation = state
        .lock()
        .map(|state| {
            state
                .stats
                .values()
                .any(|stats| is_active_status(&stats.status))
        })
        .unwrap_or(false);
    if needs_confirmation {
        window.set_exit_confirm_visible(true);
        show_main_window(window);
    } else {
        request_shutdown(state);
    }
}

fn request_shutdown(state: &Arc<Mutex<AppState>>) {
    let manager = match state.lock() {
        Ok(mut state) => {
            if state.shutdown_started {
                return;
            }
            state.shutdown_started = true;
            state.manager.clone()
        }
        Err(_) => {
            slint::quit_event_loop().ok();
            return;
        }
    };

    let _ = manager.shutdown();
    slint::quit_event_loop().ok();
}

fn begin_new_rule(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    if let Ok(mut state) = state.lock() {
        state.editing_id = None;
    }
    set_listen_address_options(window, None);
    window.set_advanced_expanded(false);
    window.set_form_error("".into());
    window.set_invalid_field("".into());
    window.set_editing_running(false);
    window.set_editing_busy(false);
    window.set_dialog_title("新增规则".into());
    window.set_form_name("".into());
    window.set_form_listen_address(ALL_INTERFACES_LABEL.into());
    window.set_form_listen_port("8080".into());
    window.set_form_target_host("127.0.0.1".into());
    window.set_form_target_port("80".into());
    window.set_form_enabled(false);
    window.set_form_max_connections("128".into());
    window.set_form_connect_timeout("5000".into());
    window.set_form_allowed_clients("".into());
    window.set_dialog_visible(true);
}

fn begin_edit_rule(window: &MainWindow, state: &Arc<Mutex<AppState>>, id: String, duplicate: bool) {
    let Some(rule) = state.lock().ok().and_then(|state| {
        state
            .config
            .rules
            .iter()
            .find(|rule| rule.id == id)
            .cloned()
    }) else {
        set_notice(window, state, "找不到要编辑的规则".to_owned());
        return;
    };

    if let Ok(mut state) = state.lock() {
        state.editing_id = (!duplicate).then(|| rule.id.clone());
        refresh_edit_status(window, &state);
    }
    set_listen_address_options(window, Some(&rule.listen_address));
    window.set_advanced_expanded(false);
    window.set_form_error("".into());
    window.set_invalid_field("".into());
    window.set_dialog_title(
        if duplicate {
            "复制为新规则"
        } else {
            "编辑规则"
        }
        .into(),
    );
    window.set_form_name(
        if duplicate {
            format!("{} - 副本", rule.name)
        } else {
            rule.name
        }
        .into(),
    );
    window.set_form_listen_address(display_listen_address(&rule.listen_address).into());
    window.set_form_listen_port(
        if duplicate {
            String::new()
        } else {
            rule.listen_port.to_string()
        }
        .into(),
    );
    window.set_form_target_host(rule.target_host.into());
    window.set_form_target_port(rule.target_port.to_string().into());
    window.set_form_enabled(!duplicate && rule.enabled);
    window.set_form_max_connections(rule.max_connections.to_string().into());
    window.set_form_connect_timeout(rule.connect_timeout_ms.to_string().into());
    window.set_form_allowed_clients(rule.allowed_clients.join(", ").into());
    window.set_dialog_visible(true);
}

fn refresh_edit_status(window: &MainWindow, state: &AppState) {
    let status = state
        .editing_id
        .as_ref()
        .and_then(|id| state.stats.get(id))
        .map(|s| &s.status);
    window.set_editing_running(matches!(status, Some(RuleStatus::Running)));
    window.set_editing_busy(matches!(
        status,
        Some(RuleStatus::Starting | RuleStatus::Stopping)
    ));
}

fn requires_restart(old: &ForwardRule, new: &ForwardRule) -> bool {
    old.listen_address != new.listen_address
        || old.listen_port != new.listen_port
        || old.target_host != new.target_host
        || old.target_port != new.target_port
        || old.max_connections != new.max_connections
        || old.connect_timeout_ms != new.connect_timeout_ms
        || old.allowed_clients != new.allowed_clients
}

fn invalid(window: &MainWindow, field: &str, message: impl Into<SharedString>) {
    window.set_invalid_field(field.into());
    window.set_form_error(message.into());
    if matches!(field, "max" | "timeout" | "clients") {
        window.set_advanced_expanded(true);
    }
    window.invoke_focus_invalid();
}

fn save_rule(window: &MainWindow, state: &Arc<Mutex<AppState>>, start: bool) {
    if window.get_editing_busy() {
        return;
    }
    let name = window.get_form_name().trim().to_owned();
    if name.is_empty() {
        return invalid(window, "name", "请输入规则名称");
    }
    if name.chars().count() > 100 {
        return invalid(window, "name", "规则名称不能超过 100 个字符");
    }
    let listen_address = actual_listen_address(window.get_form_listen_address().as_str());
    let listen_port = match parse_u16(window.get_form_listen_port().as_str(), "监听端口") {
        Ok(value) => value,
        Err(error) => return invalid(window, "listen", error),
    };
    let target_host = window.get_form_target_host().trim().to_owned();
    if target_host.is_empty()
        || target_host.contains(char::is_whitespace)
        || target_host.contains('/')
        || (target_host.contains(':') && target_host.parse::<std::net::IpAddr>().is_err())
    {
        return invalid(
            window,
            "host",
            "请输入目标主机名或 IP 地址，不含端口、空格或路径",
        );
    }
    let target_port = match parse_u16(window.get_form_target_port().as_str(), "目标端口") {
        Ok(value) => value,
        Err(error) => return invalid(window, "target", error),
    };
    let max_connections = match window.get_form_max_connections().parse::<u32>() {
        Ok(n @ 1..=100_000) => n,
        _ => return invalid(window, "max", "最大连接数应为 1～100000"),
    };
    let connect_timeout_ms = match window.get_form_connect_timeout().parse::<u64>() {
        Ok(n @ 1..=300_000) => n,
        _ => return invalid(window, "timeout", "连接超时应为 1～300000 毫秒"),
    };
    let allowed_clients = window
        .get_form_allowed_clients()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    let (id, was_running, mut candidate) = match state.lock() {
        Ok(state) => {
            let id = state.editing_id.clone().unwrap_or_else(new_rule_id);
            let was_running = state
                .stats
                .get(&id)
                .map(|stats| matches!(stats.status, RuleStatus::Running | RuleStatus::Starting))
                .unwrap_or(false);
            let candidate = state.config.clone();
            (id, was_running, candidate)
        }
        Err(_) => return set_form_error(window, state, "程序状态暂时不可用".to_owned()),
    };

    let rule = ForwardRule {
        id: id.clone(),
        name,
        enabled: window.get_form_enabled(),
        listen_address,
        listen_port,
        target_host,
        target_port,
        max_connections,
        connect_timeout_ms,
        allowed_clients,
    };
    if rule.allowed_client_addresses().is_err() {
        return invalid(
            window,
            "clients",
            "请输入有效的客户端 IP，多个地址用英文逗号分隔",
        );
    }
    let mut restart = false;
    if let Some(existing) = candidate
        .rules
        .iter_mut()
        .find(|existing| existing.id == id)
    {
        restart = was_running && requires_restart(existing, &rule);
        *existing = rule.clone();
    } else {
        candidate.rules.push(rule.clone());
    }
    if let Err(error) = validate_rules(&candidate.rules) {
        return invalid(window, "listen", error.to_string());
    }

    let store = match state.lock().ok().and_then(|state| state.store.clone()) {
        Some(store) => store,
        None => return set_form_error(window, state, "配置目录不可用，无法保存配置".to_owned()),
    };
    if let Err(error) = store.save(&candidate) {
        return set_form_error(window, state, error.to_string());
    }

    let result = {
        let Ok(mut app_state) = state.lock() else {
            return set_form_error(window, state, "程序状态暂时不可用".to_owned());
        };
        app_state.config = candidate;
        app_state.stats.entry(id.clone()).or_default();
        app_state.editing_id = None;
        if restart {
            app_state
                .manager
                .stop_rule(id)
                .and_then(|_| app_state.manager.start_rule(rule))
        } else if start && !was_running {
            app_state.manager.start_rule(rule)
        } else {
            Ok(())
        }
    };
    window.set_dialog_visible(false);
    window.set_advanced_expanded(false);
    window.set_invalid_field("".into());
    window.set_form_error("".into());
    refresh_rules(window, state);
    let message = match result {
        Err(error) => format!("规则已保存，发送启停命令失败：{error}"),
        Ok(()) if restart => "规则已保存，正在重启".to_owned(),
        Ok(()) if start && !was_running => "规则已保存，正在启动".to_owned(),
        Ok(()) => "规则已保存".to_owned(),
    };
    set_notice(window, state, message);
}

fn request_delete_rule(window: &MainWindow, state: &Arc<Mutex<AppState>>, id: String) {
    match state.lock() {
        Ok(mut app_state) => {
            if !app_state.config.rules.iter().any(|rule| rule.id == id) {
                drop(app_state);
                return set_notice(window, state, "找不到要删除的规则".to_owned());
            }
            app_state.pending_delete_ids = vec![id];
        }
        Err(_) => return set_notice(window, state, "程序状态暂时不可用".to_owned()),
    }
    window.set_delete_confirm_title("删除规则".into());
    window.set_delete_confirm_message("删除后将停止转发并移除配置，无法撤销。".into());
    window.set_delete_confirm_visible(true);
}

fn request_delete_selected(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let ids = match state.lock() {
        Ok(app_state) => {
            let visible = visible_rule_ids(&app_state);
            app_state
                .config
                .rules
                .iter()
                .filter(|rule| {
                    visible.contains(&rule.id) && app_state.selected_ids.contains(&rule.id)
                })
                .map(|rule| rule.id.clone())
                .collect::<Vec<_>>()
        }
        Err(_) => return set_notice(window, state, "程序状态暂时不可用".to_owned()),
    };
    if ids.is_empty() {
        return set_hint(window, state, "请先选择要删除的规则".to_owned());
    }
    let count = ids.len();
    if let Ok(mut app_state) = state.lock() {
        app_state.pending_delete_ids = ids;
    }
    window.set_delete_confirm_title(
        if count == 1 {
            "删除规则".to_owned()
        } else {
            format!("删除 {count} 条规则")
        }
        .into(),
    );
    window.set_delete_confirm_message("删除后将停止转发并移除配置，无法撤销。".into());
    window.set_delete_confirm_visible(true);
}

fn confirm_delete(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let ids = match state.lock() {
        Ok(mut app_state) => std::mem::take(&mut app_state.pending_delete_ids),
        Err(_) => return set_notice(window, state, "程序状态暂时不可用".to_owned()),
    };
    window.set_delete_confirm_visible(false);
    if ids.is_empty() {
        return;
    }
    delete_rules(window, state, ids);
}

fn toggle_rule_selection(window: &MainWindow, state: &Arc<Mutex<AppState>>, id: String) {
    if let Ok(mut app_state) = state.lock() {
        if !app_state.selected_ids.remove(&id) {
            app_state.selected_ids.insert(id);
        }
    }
    refresh_rules(window, state);
}

fn toggle_select_all_visible(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    if let Ok(mut app_state) = state.lock() {
        let visible = visible_rule_ids(&app_state);
        if !visible.is_empty() && visible.iter().all(|id| app_state.selected_ids.contains(id)) {
            for id in visible {
                app_state.selected_ids.remove(&id);
            }
        } else {
            app_state.selected_ids.extend(visible);
        }
    }
    refresh_rules(window, state);
}

fn delete_rules(window: &MainWindow, state: &Arc<Mutex<AppState>>, ids: Vec<String>) {
    let requested: HashSet<String> = ids.into_iter().collect();
    let (candidate, removed, store, manager) = match state.lock() {
        Ok(app_state) => {
            let mut removed = Vec::new();
            for rule in &app_state.config.rules {
                if requested.contains(&rule.id) {
                    let was_running = app_state
                        .stats
                        .get(&rule.id)
                        .map(|stats| {
                            matches!(stats.status, RuleStatus::Running | RuleStatus::Starting)
                        })
                        .unwrap_or(false);
                    removed.push((rule.clone(), was_running));
                }
            }
            if removed.is_empty() {
                drop(app_state);
                refresh_rules(window, state);
                return set_notice(window, state, "选中的规则已不存在".to_owned());
            }
            let mut candidate = app_state.config.clone();
            candidate.rules.retain(|rule| !requested.contains(&rule.id));
            (
                candidate,
                removed,
                app_state.store.clone(),
                app_state.manager.clone(),
            )
        }
        Err(_) => return set_notice(window, state, "程序状态暂时不可用".to_owned()),
    };
    if let Err(error) = validate_rules(&candidate.rules) {
        return set_notice(window, state, error.to_string());
    }
    let Some(store) = store else {
        return set_notice(window, state, "配置目录不可用，无法保存配置".to_owned());
    };

    let target_ids = removed
        .iter()
        .map(|(rule, _)| rule.id.clone())
        .collect::<Vec<_>>();
    if let Err(error) = manager.stop_rules_and_wait(target_ids) {
        return set_notice(window, state, format!("无法停止规则：{error}"));
    }
    if let Err(error) = store.save(&candidate) {
        let mut message = format!("删除规则失败：{error}");
        let mut restart_failures = Vec::new();
        for (rule, _) in removed.iter().filter(|(_, was_running)| *was_running) {
            if let Err(restart_error) = manager.start_rule(rule.clone()) {
                restart_failures.push(format!("{}（{restart_error}）", rule.name));
            }
        }
        if !restart_failures.is_empty() {
            message = format!("{message}；恢复运行失败：{}", restart_failures.join("，"));
        }
        return set_notice(window, state, message);
    }

    let count = removed.len();
    if let Ok(mut app_state) = state.lock() {
        app_state.config = candidate;
        for (rule, _) in &removed {
            app_state.stats.remove(&rule.id);
            app_state.selected_ids.remove(&rule.id);
            app_state.reported_failures.remove(&rule.id);
        }
        if app_state
            .editing_id
            .as_ref()
            .is_some_and(|id| requested.contains(id))
        {
            app_state.editing_id = None;
        }
        app_state.notice = format!("已删除 {count} 条规则");
    }
    refresh_rules(window, state);
    set_notice(window, state, format!("已删除 {count} 条规则"));
}

fn toggle_rule(window: &MainWindow, state: &Arc<Mutex<AppState>>, id: String) {
    let action = match state.lock() {
        Ok(state) => {
            let running = state
                .stats
                .get(&id)
                .map(|stats| {
                    matches!(
                        stats.status,
                        RuleStatus::Running | RuleStatus::Starting | RuleStatus::Stopping
                    )
                })
                .unwrap_or(false);
            if running {
                Some(Err(id))
            } else {
                state
                    .config
                    .rules
                    .iter()
                    .find(|rule| rule.id == id)
                    .cloned()
                    .map(Ok)
            }
        }
        Err(_) => None,
    };
    let Some(action) = action else {
        return set_notice(window, state, "找不到要操作的规则".to_owned());
    };
    let result = match action {
        Ok(rule) => state
            .lock()
            .ok()
            .and_then(|state| state.manager.start_rule(rule).ok()),
        Err(id) => state
            .lock()
            .ok()
            .and_then(|state| state.manager.stop_rule(id).ok()),
    };
    if result.is_none() {
        set_notice(window, state, "无法发送网络操作命令".to_owned());
    }
}

fn start_all(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    apply_bulk(window, state, true, false);
}

fn stop_all(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    apply_bulk(window, state, false, false);
}

fn apply_bulk(window: &MainWindow, state: &Arc<Mutex<AppState>>, start: bool, selected_only: bool) {
    let (manager, rules) = {
        let Ok(app) = state.lock() else {
            return set_notice(window, state, "程序状态暂时不可用".to_owned());
        };
        let visible = selected_only.then(|| visible_rule_ids(&app));
        let rules = app
            .config
            .rules
            .iter()
            .filter(|rule| {
                if let Some(ids) = &visible {
                    if !ids.contains(&rule.id) || !app.selected_ids.contains(&rule.id) {
                        return false;
                    }
                }
                let status = app
                    .stats
                    .get(&rule.id)
                    .map(|s| &s.status)
                    .unwrap_or(&RuleStatus::Stopped);
                if start {
                    !is_active_status(status)
                } else {
                    *status == RuleStatus::Running
                }
            })
            .cloned()
            .collect::<Vec<_>>();
        (app.manager.clone(), rules)
    };
    if rules.is_empty() {
        return set_hint(
            window,
            state,
            if start {
                "没有可启动的规则"
            } else {
                "没有可停止的规则"
            },
        );
    }
    let result = if start {
        manager.start_all(rules)
    } else {
        rules
            .into_iter()
            .try_for_each(|rule| manager.stop_rule(rule.id))
    };
    if let Err(error) = result {
        set_notice(window, state, format!("发送批量操作失败：{error}"));
    }
}

fn open_config_directory(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let directory = state.lock().ok().and_then(|state| {
        state
            .store
            .as_ref()
            .and_then(|store| store.path().parent().map(ToOwned::to_owned))
    });
    let Some(directory) = directory else {
        return set_notice(window, state, "配置目录不可用".to_owned());
    };
    if let Err(error) = std::process::Command::new("explorer")
        .arg(directory)
        .spawn()
    {
        set_notice(window, state, format!("无法打开配置目录：{error}"));
    }
}

fn open_log_file(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let path = state
        .lock()
        .ok()
        .and_then(|state| state.logger.as_ref().map(|logger| logger.path().to_owned()));
    let Some(path) = path else {
        return set_notice(window, state, "日志文件不可用".to_owned());
    };
    if let Err(error) = std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .spawn()
    {
        set_notice(window, state, format!("无法打开日志文件：{error}"));
    }
}

fn spawn_manager_event_pump(
    weak: Weak<MainWindow>,
    state: Arc<Mutex<AppState>>,
    mut event_rx: tokio::sync::mpsc::UnboundedReceiver<ManagerEvent>,
) {
    thread::Builder::new()
        .name("tcp-forwarder-events".to_owned())
        .spawn(move || {
            while let Some(event) = event_rx.blocking_recv() {
                let weak = weak.clone();
                let state = state.clone();
                if slint::invoke_from_event_loop(move || {
                    if let Some(window) = weak.upgrade() {
                        apply_manager_event(&window, &state, event);
                    }
                })
                .is_err()
                {
                    break;
                }
            }
        })
        .expect("failed to spawn event pump");
}

/// 托盘菜单/左键动作都跑在 UI 线程上，直接映射到既有业务函数即可。
fn install_tray_callbacks(tray: &TrayMenu, window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let weak = window.as_weak();
    tray.on_show_window(move || {
        if let Some(window) = weak.upgrade() {
            show_main_window(&window);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    tray.on_start_all(move || {
        if let Some(window) = weak.upgrade() {
            start_all(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    tray.on_stop_all(move || {
        if let Some(window) = weak.upgrade() {
            stop_all(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    tray.on_open_config(move || {
        if let Some(window) = weak.upgrade() {
            open_config_directory(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    tray.on_exit_requested(move || {
        if let Some(window) = weak.upgrade() {
            request_exit(&window, &state_ref);
        }
    });
}

fn install_window_restore_redraw(window: &MainWindow) {
    let weak = window.as_weak();
    window.on_window_restored(move || {
        let weak = weak.clone();
        // 等原生恢复事件完成，使用最终窗口尺寸标记重绘区域。
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            if let Some(window) = weak.upgrade() {
                if window.window().is_visible() && !window.window().is_minimized() {
                    request_full_window_redraw(window.window());
                }
            }
        });
    });
}

fn request_full_window_redraw(window: &slint::Window) {
    // Slint 1.18.1 的公开 request_redraw 不会使局部渲染缓存失效。
    // 将内部接口限制在此处；升级锁定的 Slint 版本时需验证像素回归测试。
    use slint::private_unstable_api::re_exports::{LogicalPoint, LogicalRect, WindowInner};

    let size = window.size().to_logical(window.scale_factor());
    if size.width <= 0.0 || size.height <= 0.0 {
        return;
    }
    let region = LogicalRect::from_points([
        LogicalPoint::zero(),
        LogicalPoint::new(size.width, size.height),
    ]);
    WindowInner::from_pub(window)
        .window_adapter()
        .renderer()
        .mark_dirty_region(region.into());
    window.request_redraw();
}

fn show_main_window(window: &MainWindow) {
    window.window().set_minimized(false);
    window.show().ok();
}

fn apply_manager_event(window: &MainWindow, state: &Arc<Mutex<AppState>>, event: ManagerEvent) {
    if let Ok(mut state) = state.lock() {
        match event {
            ManagerEvent::RuleStatus {
                id,
                status,
                message,
            } => {
                let should_report =
                    should_report_rule_failure(&mut state.reported_failures, &id, &status);
                let reported_rule_id = id.clone();
                if let Some(stats) = state.stats.get_mut(&id) {
                    stats.status = status.clone();
                    if matches!(status, RuleStatus::Stopped) {
                        stats.active_connections = 0;
                    }
                    if let Some(message) = &message {
                        stats.last_error = message.clone();
                    } else if !matches!(status, RuleStatus::Error) {
                        stats.last_error.clear();
                    }
                }
                if should_report {
                    let rule_name = state
                        .config
                        .rules
                        .iter()
                        .find(|rule| rule.id == reported_rule_id)
                        .map(|rule| rule.name.clone())
                        .unwrap_or(reported_rule_id);
                    let detail = message
                        .unwrap_or_else(|| "规则启动失败，请查看主窗口中的错误信息".to_owned());
                    let text = format!("规则启动失败：{rule_name}（{detail}）");
                    let log_error = state
                        .logger
                        .as_ref()
                        .and_then(|logger| logger.write("ERROR", &text).err())
                        .map(|error| error.to_string());
                    push_recent_log(&mut state, "ERROR", text.clone());
                    state.notice = append_notice(state.notice.clone(), text);
                    state.notice_warning = true;
                    if let Some(error) = log_error {
                        let logging_notice = format!("日志写入失败：{error}");
                        state.notice = append_notice(state.notice.clone(), logging_notice.clone());
                        push_recent_log(&mut state, "ERROR", logging_notice);
                    }
                }
            }
            ManagerEvent::ConnectionOpened { rule_id } => {
                if let Some(stats) = state.stats.get_mut(&rule_id) {
                    stats.active_connections += 1;
                }
            }
            ManagerEvent::TrafficUpdated {
                rule_id,
                bytes_to_target,
                bytes_to_client,
            } => {
                if let Some(stats) = state.stats.get_mut(&rule_id) {
                    stats.bytes_to_target = stats.bytes_to_target.saturating_add(bytes_to_target);
                    stats.bytes_to_client = stats.bytes_to_client.saturating_add(bytes_to_client);
                }
            }
            ManagerEvent::ConnectionClosed {
                rule_id,
                bytes_to_target,
                bytes_to_client,
            } => {
                if let Some(stats) = state.stats.get_mut(&rule_id) {
                    stats.active_connections = stats.active_connections.saturating_sub(1);
                    stats.bytes_to_target = stats.bytes_to_target.saturating_add(bytes_to_target);
                    stats.bytes_to_client = stats.bytes_to_client.saturating_add(bytes_to_client);
                }
            }
            ManagerEvent::Log {
                rule_id,
                level,
                message,
            } => {
                let file_display = match rule_id.as_ref() {
                    Some(id) => format!("[{id}] {message}"),
                    None => message.clone(),
                };
                let rule_name = rule_id.as_ref().and_then(|id| {
                    state
                        .config
                        .rules
                        .iter()
                        .find(|rule| &rule.id == id)
                        .map(|rule| rule.name.clone())
                });
                let display = match rule_name {
                    Some(name) => {
                        let detail = message.strip_prefix("规则").unwrap_or(&message);
                        format!("规则「{name}」{detail}")
                    }
                    None => message.clone(),
                };
                let is_warning = matches!(level.as_str(), "WARN" | "ERROR");
                if is_warning {
                    if let Some(id) = rule_id.as_ref() {
                        if let Some(stats) = state.stats.get_mut(id) {
                            stats.last_error = message.clone();
                        }
                    }
                }
                let log_error = state
                    .logger
                    .as_ref()
                    .and_then(|logger| logger.write(&level, &file_display).err())
                    .map(|error| error.to_string());
                push_recent_log(&mut state, &level, display.clone());
                if is_warning {
                    state.notice = display;
                    state.notice_warning = true;
                }
                if let Some(error) = log_error {
                    let logging_notice = format!("日志写入失败：{error}");
                    state.notice = append_notice(state.notice.clone(), logging_notice.clone());
                    state.notice_warning = true;
                    push_recent_log(&mut state, "ERROR", logging_notice);
                }
            }
        }
    }
    refresh_rules(window, state);
    if let Ok(state) = state.lock() {
        window.set_notice(state.notice.clone().into());
        window.set_notice_warning(state.notice_warning);
    }
}

/// 规则启动失败只上报一次（同一次启动尝试内去重），避免状态事件重复刷提示。
fn should_report_rule_failure(
    reported_failures: &mut HashSet<String>,
    id: &str,
    status: &RuleStatus,
) -> bool {
    match status {
        RuleStatus::Starting | RuleStatus::Running => {
            reported_failures.remove(id);
            false
        }
        RuleStatus::Error => reported_failures.insert(id.to_owned()),
        RuleStatus::Stopped | RuleStatus::Stopping => false,
    }
}

fn refresh_rules(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let Ok(mut state) = state.lock() else { return };
    let visible_ids = visible_rule_ids(&state);

    let total_rules = state.config.rules.len() as i32;
    let mut running_rules = 0i32;
    let mut stopped_rules = 0;
    let mut failed_rules = 0;
    let mut connections = 0u64;
    let mut startable_selected = 0;
    let mut stoppable_selected = 0;
    let mut hidden_running = 0;
    let mut hidden_startable = 0;
    let mut stoppable = 0;
    let mut traffic_up = 0u64;
    let mut traffic_down = 0u64;
    let mut rows = Vec::new();

    for rule in &state.config.rules {
        let stats = state.stats.get(&rule.id).cloned().unwrap_or_default();
        let active = is_active_status(&stats.status);
        let can_stop = stats.status == RuleStatus::Running;
        if active {
            running_rules += 1;
        } else if stats.status == RuleStatus::Error {
            failed_rules += 1;
        } else {
            stopped_rules += 1;
        }
        stoppable += i32::from(can_stop);
        connections += stats.active_connections;
        traffic_up = traffic_up.saturating_add(stats.bytes_to_target);
        traffic_down = traffic_down.saturating_add(stats.bytes_to_client);

        if !visible_ids.contains(&rule.id) {
            hidden_running += i32::from(can_stop);
            hidden_startable += i32::from(!active);
            continue;
        }

        if state.selected_ids.contains(&rule.id) {
            startable_selected += i32::from(!active);
            stoppable_selected += i32::from(can_stop);
        }
        rows.push(RuleRow {
            id: SharedString::from(rule.id.clone()),
            name: SharedString::from(rule.name.clone()),
            selected: state.selected_ids.contains(&rule.id),
            listen: endpoint(
                &display_listen_address(&rule.listen_address),
                rule.listen_port,
            )
            .into(),
            listen_raw: endpoint(&rule.listen_address, rule.listen_port).into(),
            target: endpoint(&rule.target_host, rule.target_port).into(),
            status: SharedString::from(stats.status.as_str()),
            status_kind: SharedString::from(status_kind(&stats.status)),
            active,
            connections: SharedString::from(if active || stats.active_connections > 0 {
                stats.active_connections.to_string()
            } else {
                "—".to_owned()
            }),
            up: SharedString::from(format_bytes(stats.bytes_to_target)),
            down: SharedString::from(format_bytes(stats.bytes_to_client)),
            error: SharedString::from(stats.last_error.clone()),
        });
    }

    state.selected_ids.retain(|id| visible_ids.contains(id));
    let selected_count = state.selected_ids.len();
    let all_selected = !visible_ids.is_empty() && selected_count == visible_ids.len();
    let partial_selection = selected_count > 0 && !all_selected;
    let delete_selected_label = if selected_count > 0 {
        format!("删除选中 ({selected_count})")
    } else {
        "删除选中".to_owned()
    };

    window.set_rules(ModelRc::new(VecModel::from(rows)));
    window.set_selected_count(selected_count as i32);
    window.set_all_visible_selected(all_selected);
    window.set_partial_selection(partial_selection);
    window.set_delete_selected_label(delete_selected_label.into());
    window.set_total_rules(total_rules);
    window.set_running_rules(running_rules);
    window.set_stopped_rules(stopped_rules);
    window.set_failed_rules(failed_rules);
    window.set_connections(connections.to_string().into());
    window.set_stoppable(stoppable);
    window.set_hidden_running(hidden_running);
    window.set_hidden_startable(hidden_startable);
    window.set_startable_selected(startable_selected);
    window.set_stoppable_selected(stoppable_selected);
    if window.get_dialog_visible() {
        refresh_edit_status(window, &state);
    }
    window.set_traffic_up(format_bytes(traffic_up).into());
    window.set_traffic_down(format_bytes(traffic_down).into());
    if total_rules == 0 {
        window.set_empty_title("还没有转发规则".into());
        window.set_empty_desc("点击「新增规则」创建第一条规则".into());
    } else {
        window.set_empty_title("没有找到规则".into());
        window.set_empty_desc("试试更换搜索词或筛选条件".into());
    }
    refresh_logs(window, &state.recent_logs);
}

fn visible_rule_ids(state: &AppState) -> HashSet<String> {
    let query = state.search_query.trim().to_lowercase();
    state
        .config
        .rules
        .iter()
        .filter(|rule| {
            let status = state
                .stats
                .get(&rule.id)
                .map(|stats| stats.status.clone())
                .unwrap_or(RuleStatus::Stopped);
            rule_matches_filter(rule, &status, &query, state.filter_mode.as_str())
        })
        .map(|rule| rule.id.clone())
        .collect()
}

fn rule_matches_filter(
    rule: &ForwardRule,
    status: &RuleStatus,
    query: &str,
    filter_mode: &str,
) -> bool {
    let active = is_active_status(status);
    match filter_mode {
        "running" if !active => return false,
        "stopped" if *status != RuleStatus::Stopped => return false,
        "error" if *status != RuleStatus::Error => return false,
        _ => {}
    }
    if query.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {}",
        rule.name,
        endpoint(
            &display_listen_address(&rule.listen_address),
            rule.listen_port
        ),
        endpoint(&rule.listen_address, rule.listen_port),
        endpoint(&rule.target_host, rule.target_port)
    )
    .to_lowercase();
    haystack.contains(query)
}

fn is_active_status(status: &RuleStatus) -> bool {
    matches!(
        status,
        RuleStatus::Running | RuleStatus::Starting | RuleStatus::Stopping
    )
}

fn status_kind(status: &RuleStatus) -> &'static str {
    match status {
        RuleStatus::Running => "running",
        RuleStatus::Starting => "starting",
        RuleStatus::Stopping => "stopping",
        RuleStatus::Error => "error",
        RuleStatus::Stopped => "stopped",
    }
}

fn endpoint(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn compact_endpoint(value: &str, capacity: usize) -> String {
    let len = value.chars().count();
    if len <= capacity {
        return value.into();
    }
    // 短列也要保留完整端口；不按字节切割主机名。
    let suffix = value.rsplit_once(':').map_or(0, |(_, port)| port.len() + 1);
    let keep = capacity.saturating_sub(1);
    let head = keep.saturating_sub(suffix).div_ceil(2);
    let tail = (keep - head).max(suffix);
    format!(
        "{}…{}",
        value.chars().take(head).collect::<String>(),
        value
            .chars()
            .skip(len.saturating_sub(tail))
            .collect::<String>()
    )
}

fn refresh_logs(window: &MainWindow, logs: &[RecentLog]) {
    let warnings_only = window.get_warnings_only();
    let mut warnings = 0;
    let rows = logs
        .iter()
        .rev()
        .filter(|log| {
            let warning = matches!(log.level.as_str(), "WARN" | "ERROR");
            warnings += i32::from(warning);
            !warnings_only || warning
        })
        .map(|log| LogRow {
            time: SharedString::from(log.time.clone()),
            level: SharedString::from(log.level.clone()),
            message: SharedString::from(log.message.clone()),
        })
        .collect::<Vec<_>>();
    window.set_warning_count(warnings);
    window.set_logs(ModelRc::new(VecModel::from(rows)));
}

fn push_recent_log(state: &mut AppState, level: &str, message: impl Into<String>) {
    state.recent_logs.push(RecentLog::new(level, message));
    if state.recent_logs.len() > MAX_RECENT_LOGS {
        let remove = state.recent_logs.len() - MAX_RECENT_LOGS;
        state.recent_logs.drain(..remove);
    }
}

fn local_time_hms() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;

        let mut system_time =
            std::mem::MaybeUninit::<windows_sys::Win32::Foundation::SYSTEMTIME>::uninit();
        unsafe {
            GetLocalTime(system_time.as_mut_ptr());
        }
        let system_time = unsafe { system_time.assume_init() };
        format!(
            "{:02}:{:02}:{:02}",
            system_time.wHour, system_time.wMinute, system_time.wSecond
        )
    }
    #[cfg(not(windows))]
    {
        use std::time::{SystemTime, UNIX_EPOCH};

        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default()
            % 86_400;
        format!(
            "{:02}:{:02}:{:02}",
            seconds / 3_600,
            (seconds % 3_600) / 60,
            seconds % 60
        )
    }
}

fn notice_is_warning(message: &str) -> bool {
    ["失败", "错误", "不可用", "无法", "冲突", "超时"]
        .iter()
        .any(|keyword| message.contains(keyword))
}

fn set_notice(window: &MainWindow, state: &Arc<Mutex<AppState>>, message: String) {
    let mut visible = message.clone();
    let warning = notice_is_warning(&message);
    let level = if warning { "WARN" } else { "INFO" };
    if let Ok(mut state) = state.lock() {
        let log_error = state
            .logger
            .as_ref()
            .and_then(|logger| logger.write(level, &message).err())
            .map(|error| error.to_string());
        if let Some(error) = log_error {
            visible = append_notice(message, format!("日志写入失败：{error}"));
        }
        state.notice = visible.clone();
        state.notice_warning = warning;
        push_recent_log(&mut state, level, visible.clone());
        refresh_logs(window, &state.recent_logs);
    }
    window.set_notice_warning(warning);
    window.set_notice(visible.into());
}

fn set_hint(window: &MainWindow, state: &Arc<Mutex<AppState>>, message: impl Into<String>) {
    let message = message.into();
    let warning = notice_is_warning(&message);
    if let Ok(mut state) = state.lock() {
        state.notice = message.clone();
        state.notice_warning = warning;
    }
    window.set_notice_warning(warning);
    window.set_notice(message.into());
}

fn set_form_error(window: &MainWindow, state: &Arc<Mutex<AppState>>, message: String) {
    window.set_invalid_field("".into());
    window.set_form_error(message.clone().into());
    set_notice(window, state, message);
}

fn set_listen_address_options(window: &MainWindow, preferred: Option<&str>) {
    let mut addresses = get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|interface| interface.ip().to_string())
        .filter(|address| address != "0.0.0.0")
        .collect::<Vec<_>>();
    if let Some(preferred) =
        preferred.filter(|address| !address.trim().is_empty() && *address != "0.0.0.0")
    {
        addresses.push(preferred.to_owned());
    }
    addresses.sort_unstable();
    addresses.dedup();

    let mut options = Vec::with_capacity(addresses.len() + 1);
    options.push(SharedString::from(ALL_INTERFACES_LABEL));
    options.extend(addresses.into_iter().map(SharedString::from));
    window.set_listen_addresses(ModelRc::new(VecModel::from(options)));
}

fn display_listen_address(address: &str) -> String {
    if address == "0.0.0.0" {
        ALL_INTERFACES_LABEL.to_owned()
    } else {
        address.to_owned()
    }
}

fn actual_listen_address(value: &str) -> String {
    if value == ALL_INTERFACES_LABEL {
        "0.0.0.0".to_owned()
    } else {
        value.to_owned()
    }
}

fn parse_u16(value: &str, field: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .ok()
        .filter(|value| *value != 0)
        .ok_or_else(|| format!("{field}必须是 1-65535 范围内的数字"))
}

fn new_rule_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("rule-{nanos:x}")
}

fn append_notice(current: String, addition: String) -> String {
    if current.is_empty() {
        addition
    } else {
        format!("{current}；{addition}")
    }
}

fn format_bytes(value: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = value as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", value as u64, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn close_request_hides_only_when_setting_enabled_and_tray_available() {
        assert!(!should_hide_to_tray(false, true));
        assert!(!should_hide_to_tray(true, false));
        assert!(should_hide_to_tray(true, true));
    }

    #[test]
    fn rule_failure_is_reported_once_per_start_attempt() {
        let mut reported = HashSet::new();
        assert!(!should_report_rule_failure(
            &mut reported,
            "rule",
            &RuleStatus::Starting
        ));
        assert!(should_report_rule_failure(
            &mut reported,
            "rule",
            &RuleStatus::Error
        ));
        assert!(!should_report_rule_failure(
            &mut reported,
            "rule",
            &RuleStatus::Error
        ));
        assert!(!should_report_rule_failure(
            &mut reported,
            "rule",
            &RuleStatus::Starting
        ));
        assert!(should_report_rule_failure(
            &mut reported,
            "rule",
            &RuleStatus::Error
        ));
    }

    use super::*;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{Platform, WindowAdapter};

    struct TestPlatform;
    impl Platform for TestPlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
        }
    }

    // 只模拟 UI 状态，不启动监听、不读取或写入用户配置。
    fn test_state() -> Arc<Mutex<AppState>> {
        let (manager, _events) = spawn_manager();
        Arc::new(Mutex::new(AppState {
            manager,
            config: AppConfig::default(),
            store: None,
            stats: HashMap::new(),
            editing_id: None,
            logger: None,
            notice: String::new(),
            notice_warning: false,
            recent_logs: Vec::new(),
            search_query: String::new(),
            filter_mode: "all".to_owned(),
            selected_ids: HashSet::new(),
            pending_delete_ids: Vec::new(),
            tray_available: false,
            reported_failures: HashSet::new(),
            shutdown_started: false,
        }))
    }

    #[test]
    fn endpoints_keep_the_port_and_support_raw_address_search() {
        let target = endpoint("reports-staging.internal.example.com", 18443);
        let compact = compact_endpoint(&target, 22);
        assert!(compact.starts_with("reports"));
        assert!(compact.ends_with(".com:18443"));
        assert_eq!(compact.chars().count(), 22);
        assert_eq!(endpoint("::1", 8080), "[::1]:8080");
        assert_eq!(
            compact_endpoint("192.0.2.100:18443", 20),
            "192.0.2.100:18443"
        );
        let rule = ForwardRule {
            listen_port: 8080,
            ..Default::default()
        };
        assert!(rule_matches_filter(
            &rule,
            &RuleStatus::Stopped,
            "0.0.0.0:8080",
            "all"
        ));
        assert!(rule_matches_filter(
            &rule,
            &RuleStatus::Error,
            "8080",
            "error"
        ));
        assert!(!rule_matches_filter(
            &rule,
            &RuleStatus::Error,
            "",
            "stopped"
        ));
        assert!(!rule_matches_filter(
            &rule,
            &RuleStatus::Stopped,
            "",
            "error"
        ));
    }

    #[test]
    fn validation_and_filtered_selection_stay_local_to_their_scope() {
        slint::platform::set_platform(Box::new(TestPlatform)).unwrap();
        let window = MainWindow::new().unwrap();
        let state = test_state();
        install_callbacks(&window, &state, &Rc::new(RefCell::new(None)));
        window.invoke_new_rule();
        window.invoke_save_rule(false);
        assert_eq!(window.get_invalid_field(), "name");
        window.set_form_name("test".into());
        window.set_form_listen_port("65536".into());
        window.invoke_save_rule(false);
        assert_eq!(window.get_invalid_field(), "listen");
        window.set_form_listen_port("65535".into());
        window.set_form_allowed_clients("bad-ip".into());
        window.invoke_save_rule(false);
        assert!(window.get_advanced_expanded());
        assert_eq!(window.get_invalid_field(), "clients");
        window.invoke_cancel_rule();
        assert!(window.get_notice().is_empty());
        let mut app = state.lock().unwrap();
        assert!(app.recent_logs.is_empty());
        for (id, status) in [
            ("a", RuleStatus::Running),
            ("b", RuleStatus::Error),
            ("c", RuleStatus::Stopped),
        ] {
            app.config.rules.push(ForwardRule {
                id: id.into(),
                name: id.into(),
                ..Default::default()
            });
            app.stats.insert(
                id.into(),
                RuleStats {
                    status,
                    ..Default::default()
                },
            );
            app.selected_ids.insert(id.into());
        }
        app.filter_mode = "error".into();
        push_recent_log(&mut app, "INFO", "info");
        push_recent_log(&mut app, "WARN", "warning");
        drop(app);
        window.set_warnings_only(true);
        refresh_rules(&window, &state);
        assert_eq!(window.get_warning_count(), 1);
        assert_eq!(slint::Model::row_count(&window.get_logs()), 1);
        assert_eq!(window.get_hidden_running(), 1);
        assert_eq!(window.get_hidden_startable(), 1);
        assert_eq!(window.get_failed_rules(), 1);
        assert_eq!(window.get_stopped_rules(), 1);
        assert_eq!(window.get_selected_count(), 1);
        assert_eq!(window.get_startable_selected(), 1);
        assert_eq!(window.get_stoppable_selected(), 0);
        assert_eq!(
            state.lock().unwrap().selected_ids,
            HashSet::from(["b".to_string()])
        );
    }

    #[test]
    fn manual_start_survives_edits_independently_of_auto_start() {
        slint::platform::set_platform(Box::new(TestPlatform)).unwrap();
        let window = MainWindow::new().unwrap();
        let state = test_state();
        let (manager, mut events) = spawn_manager();
        let path = std::env::temp_dir().join(format!("tcp-forwarder-{}.json", new_rule_id()));
        {
            let mut app = state.lock().unwrap();
            app.store = Some(ConfigStore::new(&path));
            app.manager = manager.clone();
        }
        // 仅在回环地址上使用临时端口；同步命令确保之前的启停事件均已发出。
        let port = || {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        };
        let drain = |events: &mut tokio::sync::mpsc::UnboundedReceiver<ManagerEvent>| {
            manager.stop_rule_and_wait("barrier").unwrap();
            let mut statuses = Vec::new();
            while let Ok(event) = events.try_recv() {
                if let ManagerEvent::RuleStatus { status, .. } = &event {
                    statuses.push(status.clone());
                }
                apply_manager_event(&window, &state, event);
            }
            statuses
        };
        begin_new_rule(&window, &state);
        window.set_form_name("Local".into());
        window.set_form_listen_address("127.0.0.1".into());
        window.set_form_listen_port(port().to_string().into());
        window.set_form_enabled(true);
        save_rule(&window, &state, false);
        assert!(drain(&mut events).is_empty());
        let id = state.lock().unwrap().config.rules[0].id.clone();
        begin_edit_rule(&window, &state, id.clone(), false);
        window.set_form_enabled(false);
        save_rule(&window, &state, true);
        assert_eq!(
            drain(&mut events),
            [RuleStatus::Starting, RuleStatus::Running]
        );
        begin_edit_rule(&window, &state, id.clone(), false);
        window.set_form_name("Renamed".into());
        save_rule(&window, &state, false);
        assert!(drain(&mut events).is_empty());
        begin_edit_rule(&window, &state, id.clone(), false);
        assert!(window.get_editing_running());
        window.set_form_listen_port(port().to_string().into());
        save_rule(&window, &state, false);
        assert_eq!(
            drain(&mut events),
            [
                RuleStatus::Stopping,
                RuleStatus::Stopped,
                RuleStatus::Starting,
                RuleStatus::Running
            ]
        );
        assert!(!ConfigStore::new(&path).load().unwrap().rules[0].enabled);
        begin_edit_rule(&window, &state, id.clone(), true);
        assert!(window.get_form_listen_port().is_empty());
        assert!(state.lock().unwrap().editing_id.is_none());
        state.lock().unwrap().selected_ids.insert(id);
        apply_bulk(&window, &state, false, true);
        assert_eq!(
            drain(&mut events),
            [RuleStatus::Stopping, RuleStatus::Stopped]
        );
        manager.shutdown().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn exit_confirmation_preserves_forwarding_until_confirmed() {
        slint::platform::set_platform(Box::new(TestPlatform)).unwrap();
        let window = MainWindow::new().unwrap();
        let state = test_state();
        install_close_behavior(&window, &state);
        for status in [
            RuleStatus::Starting,
            RuleStatus::Running,
            RuleStatus::Stopping,
        ] {
            state.lock().unwrap().stats.insert(
                "active".into(),
                RuleStats {
                    status,
                    ..RuleStats::default()
                },
            );
            window.hide().unwrap();
            request_exit(&window, &state);
            assert!(window.get_exit_confirm_visible());
            assert!(window.window().is_visible(), "托盘退出应恢复主窗口显示提示");
            assert!(!state.lock().unwrap().shutdown_started);
            window.invoke_cancel_exit();
            assert!(!window.get_exit_confirm_visible());
            assert!(
                !state.lock().unwrap().shutdown_started,
                "取消退出不得停止转发"
            );
        }
        request_exit(&window, &state);
        window.invoke_confirm_exit();
        assert!(state.lock().unwrap().shutdown_started, "确认后才执行退出");

        for status in [None, Some(RuleStatus::Stopped), Some(RuleStatus::Error)] {
            let state = test_state();
            if let Some(status) = status {
                state.lock().unwrap().stats.insert(
                    "inactive".into(),
                    RuleStats {
                        status,
                        ..RuleStats::default()
                    },
                );
            }
            window.set_exit_confirm_visible(false);
            request_exit(&window, &state);
            assert!(!window.get_exit_confirm_visible());
            assert!(
                state.lock().unwrap().shutdown_started,
                "没有已启动的转发时直接退出"
            );
        }
    }

    #[test]
    fn restoring_minimized_window_repaints_lost_surface_at_multiple_scales() {
        use slint::platform::software_renderer::{
            MinimalSoftwareWindow, RepaintBufferType, Rgb565Pixel,
        };
        use slint::platform::{Platform, WindowAdapter, WindowEvent};
        use slint::ComponentHandle;
        use std::rc::Rc;

        struct TestPlatform(Rc<MinimalSoftwareWindow>);
        impl Platform for TestPlatform {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
        }

        let surface = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        slint::platform::set_platform(Box::new(TestPlatform(surface.clone()))).unwrap();
        let ui = super::MainWindow::new().unwrap();
        super::install_window_restore_redraw(&ui);
        ui.set_traffic_up("53 B".into());
        ui.set_traffic_down("2.4 GB".into());
        ui.show().unwrap();

        for scale_factor in [1.0, 1.5, 2.0] {
            ui.window()
                .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
            surface.set_size(slint::LogicalSize::new(900.0, 630.0));
            let size = ui.window().size();
            let stride = size.width as usize;
            let mut pixels = vec![Rgb565Pixel(0); stride * size.height as usize];
            ui.window().request_redraw();
            surface.draw_if_needed(|renderer| {
                // 新尺寸使用全帧绘制建立独立基准，随后恢复局部渲染。
                renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
                renderer.render(&mut pixels, stride);
                renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
            });
            let expected = pixels.clone();

            for _ in 0..2 {
                ui.window().set_minimized(true);
                slint::platform::update_timers_and_animations();
                // 最小化期间仍可能绘制，先让渲染缓存保持有效，再模拟底层画布丢失。
                ui.window().request_redraw();
                surface.draw_if_needed(|renderer| {
                    renderer.render(&mut pixels, stride);
                });
                pixels.fill(Rgb565Pixel(0xf81f));

                // 对照：普通重绘请求不足以恢复已丢失的静态内容。
                ui.window().request_redraw();
                surface.draw_if_needed(|renderer| {
                    renderer.render(&mut pixels, stride);
                });
                assert!(pixels.iter().zip(&expected).any(|(a, b)| a.0 != b.0));

                ui.window().set_minimized(false);
                // 处理 Slint 的 changed 回调及其延迟的首帧重绘。
                slint::platform::update_timers_and_animations();
                slint::platform::update_timers_and_animations();
                let mut drawn = false;
                surface.draw_if_needed(|renderer| {
                    drawn = true;
                    renderer.render(&mut pixels, stride);
                });
                assert!(drawn, "恢复窗口后必须安排重绘");
                assert!(
                    pixels.iter().zip(&expected).all(|(a, b)| a.0 == b.0),
                    "恢复后的完整画面必须与原画面一致，缩放比例 {scale_factor}"
                );
            }
        }
    }
}
