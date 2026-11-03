#[cfg(windows)]
use crate::platform::set_window_icon;
use crate::platform::{TrayEvent, TrayHandle};
use if_addrs::get_if_addrs;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};
use std::collections::{HashMap, HashSet};
use std::sync::{mpsc::Receiver, Arc, Mutex};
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
    close_to_tray_snapshot: bool,
    tray: Option<TrayHandle>,
    tray_notified_failures: HashSet<String>,
    shutdown_started: bool,
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let (manager, event_rx) = spawn_manager();
    let (store, mut config, mut notice) = load_configuration();
    let close_to_tray_snapshot = config.close_to_tray;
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

    let (tray, tray_rx) = if close_to_tray_snapshot {
        match TrayHandle::start() {
            Ok((tray, receiver)) => (Some(tray), Some(receiver)),
            Err(error) => {
                notice = append_notice(
                    notice,
                    format!("系统托盘初始化失败：{error}；托盘不可用，关闭窗口将退出"),
                );
                (None, None)
            }
        }
    } else {
        (None, None)
    };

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

    let window = MainWindow::new()?;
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
        close_to_tray_snapshot,
        tray,
        tray_notified_failures: HashSet::new(),
        shutdown_started: false,
    }));

    set_listen_address_options(&window, None);
    window.set_config_path(config_path.into());
    window.set_close_to_tray(config.close_to_tray);
    window.set_notice_warning(notice_is_warning(&notice));
    window.set_notice(notice.into());
    window.set_search_query("".into());
    window.set_filter_mode("all".into());
    window.set_logs_expanded(false);
    window.set_advanced_expanded(false);
    window.set_menu_visible(false);
    window.set_menu_index(0);
    window.set_menu_rule_id("".into());
    refresh_rules(&window, &state);
    install_callbacks(&window, &state);
    install_close_behavior(&window, &state);

    spawn_manager_event_pump(window.as_weak(), state.clone(), event_rx);
    if close_to_tray_snapshot {
        if let Some(tray_rx) = tray_rx {
            spawn_tray_event_pump(window.as_weak(), state.clone(), tray_rx);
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

fn install_callbacks(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_new_rule(move || {
        if let Some(window) = weak.upgrade() {
            begin_new_rule(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_edit_rule(move |id| {
        if let Some(window) = weak.upgrade() {
            begin_edit_rule(&window, &state_ref, id.to_string());
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_delete_rule(move |id| {
        if let Some(window) = weak.upgrade() {
            delete_rule(&window, &state_ref, id.to_string());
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
    window.on_save_rule(move || {
        if let Some(window) = weak.upgrade() {
            save_rule(&window, &state_ref);
        }
    });

    let weak = window.as_weak();
    window.on_cancel_rule(move || {
        if let Some(window) = weak.upgrade() {
            window.set_dialog_visible(false);
            window.set_advanced_expanded(false);
            window.set_form_error("".into());
        }
    });

    let weak = window.as_weak();
    let state_ref = state.clone();
    window.on_filters_changed(move || {
        if let Some(window) = weak.upgrade() {
            if let Ok(mut state) = state_ref.lock() {
                state.search_query = window.get_search_query().to_string();
                state.filter_mode = window.get_filter_mode().to_string();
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
    window.on_save_close_to_tray(move || {
        if let Some(window) = weak.upgrade() {
            save_close_to_tray(&window, &state_ref);
        }
    });
}

fn save_close_to_tray(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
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
    candidate.close_to_tray = requested;
    if let Err(error) = store.save(&candidate) {
        window.set_close_to_tray(previous);
        set_notice(window, state, format!("后台运行设置保存失败：{error}"));
        return;
    }
    if let Ok(mut state) = state.lock() {
        state.config.close_to_tray = requested;
    }
    set_notice(window, state, "后台运行设置已保存，重启后生效".to_owned());
}

fn install_close_behavior(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let weak = window.as_weak();
    let state_ref = state.clone();
    window.window().on_close_requested(move || {
        let should_hide = state_ref
            .lock()
            .map(|state| should_hide_to_tray(state.close_to_tray_snapshot, state.tray.is_some()))
            .unwrap_or(false);
        if should_hide {
            if let Some(window) = weak.upgrade() {
                window.hide().ok();
            }
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            request_shutdown(&state_ref);
            slint::CloseRequestResponse::HideWindow
        }
    });
}

fn should_hide_to_tray(close_to_tray_snapshot: bool, tray_exists: bool) -> bool {
    close_to_tray_snapshot && tray_exists
}

fn request_shutdown(state: &Arc<Mutex<AppState>>) {
    let (manager, tray) = match state.lock() {
        Ok(mut state) => {
            if state.shutdown_started {
                return;
            }
            state.shutdown_started = true;
            (state.manager.clone(), state.tray.take())
        }
        Err(_) => {
            slint::quit_event_loop().ok();
            return;
        }
    };

    let _ = manager.shutdown();
    if let Some(tray) = tray {
        tray.shutdown();
    }
    slint::quit_event_loop().ok();
}

fn begin_new_rule(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    if let Ok(mut state) = state.lock() {
        state.editing_id = None;
        state.notice.clear();
    }
    set_listen_address_options(window, None);
    window.set_advanced_expanded(false);
    window.set_form_error("".into());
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

fn begin_edit_rule(window: &MainWindow, state: &Arc<Mutex<AppState>>, id: String) {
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
        state.editing_id = Some(rule.id.clone());
        state.notice.clear();
    }
    set_listen_address_options(window, Some(&rule.listen_address));
    window.set_advanced_expanded(false);
    window.set_form_error("".into());
    window.set_dialog_title("编辑规则".into());
    window.set_form_name(rule.name.into());
    window.set_form_listen_address(display_listen_address(&rule.listen_address).into());
    window.set_form_listen_port(rule.listen_port.to_string().into());
    window.set_form_target_host(rule.target_host.into());
    window.set_form_target_port(rule.target_port.to_string().into());
    window.set_form_enabled(rule.enabled);
    window.set_form_max_connections(rule.max_connections.to_string().into());
    window.set_form_connect_timeout(rule.connect_timeout_ms.to_string().into());
    window.set_form_allowed_clients(rule.allowed_clients.join(", ").into());
    window.set_dialog_visible(true);
}

fn save_rule(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let name = window.get_form_name().to_string();
    let listen_address = actual_listen_address(window.get_form_listen_address().as_str());
    let listen_port = match parse_u16(window.get_form_listen_port().as_str(), "入口端口") {
        Ok(value) => value,
        Err(error) => return set_form_error(window, state, error),
    };
    let target_host = window.get_form_target_host().to_string();
    let target_port = match parse_u16(window.get_form_target_port().as_str(), "服务端口") {
        Ok(value) => value,
        Err(error) => return set_form_error(window, state, error),
    };
    let max_connections = match window.get_form_max_connections().parse::<u32>() {
        Ok(value) => value,
        Err(_) => return set_form_error(window, state, "最大连接数必须是数字".to_owned()),
    };
    let connect_timeout_ms = match window.get_form_connect_timeout().parse::<u64>() {
        Ok(value) => value,
        Err(_) => return set_form_error(window, state, "连接超时必须是数字".to_owned()),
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
    if let Some(existing) = candidate
        .rules
        .iter_mut()
        .find(|existing| existing.id == id)
    {
        *existing = rule.clone();
    } else {
        candidate.rules.push(rule.clone());
    }
    if let Err(error) = validate_rules(&candidate.rules) {
        return set_form_error(window, state, error.to_string());
    }

    let store = match state.lock().ok().and_then(|state| state.store.clone()) {
        Some(store) => store,
        None => return set_form_error(window, state, "配置目录不可用，无法保存配置".to_owned()),
    };
    if let Err(error) = store.save(&candidate) {
        return set_form_error(window, state, error.to_string());
    }

    window.set_form_error("".into());
    if let Ok(mut state) = state.lock() {
        state.config = candidate;
        state.stats.entry(id.clone()).or_default();
        state.editing_id = None;
        state.notice = "规则已保存".to_owned();
        if was_running {
            let _ = state.manager.stop_rule(id.clone());
            if rule.enabled {
                let _ = state.manager.start_rule(rule);
            }
        }
    }
    window.set_dialog_visible(false);
    window.set_advanced_expanded(false);
    refresh_rules(window, state);
    set_notice(window, state, "规则已保存".to_owned());
}

fn delete_rule(window: &MainWindow, state: &Arc<Mutex<AppState>>, id: String) {
    let (candidate, original_rule, store, manager) = match state.lock() {
        Ok(app_state) => {
            let Some(original_rule) = app_state
                .config
                .rules
                .iter()
                .find(|rule| rule.id == id)
                .cloned()
            else {
                return set_notice(window, state, "找不到要删除的规则".to_owned());
            };
            let mut candidate = app_state.config.clone();
            candidate.rules.retain(|rule| rule.id != id);
            (
                candidate,
                original_rule,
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

    let was_running = match manager.stop_rule_and_wait(id.clone()) {
        Ok(was_running) => was_running,
        Err(error) => return set_notice(window, state, format!("无法停止规则：{error}")),
    };
    if let Err(error) = store.save(&candidate) {
        let mut message = error.to_string();
        if was_running {
            if let Err(restart_error) = manager.start_rule(original_rule) {
                message = format!("{message}；恢复原规则失败：{restart_error}");
            }
        }
        return set_notice(window, state, message);
    }

    if let Ok(mut state) = state.lock() {
        state.config = candidate;
        state.stats.remove(&id);
        state.notice = "规则已删除".to_owned();
    }
    refresh_rules(window, state);
    set_notice(window, state, "规则已删除".to_owned());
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

enum BulkOutcome {
    NothingToDo(String),
    Failed(String),
    Done,
}

fn start_all(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let outcome = match state.lock() {
        Ok(state) => {
            if state.config.rules.is_empty() {
                BulkOutcome::NothingToDo("还没有规则，请先点击「新增规则」创建".to_owned())
            } else if state.config.rules.iter().all(|rule| {
                state
                    .stats
                    .get(&rule.id)
                    .map(|stats| is_active_status(&stats.status))
                    .unwrap_or(false)
            }) {
                BulkOutcome::NothingToDo("全部规则已在运行".to_owned())
            } else {
                match state.manager.start_all(state.config.rules.clone()) {
                    Ok(()) => BulkOutcome::Done,
                    Err(error) => BulkOutcome::Failed(format!("无法启动全部规则：{error}")),
                }
            }
        }
        Err(_) => BulkOutcome::Failed("程序状态暂时不可用".to_owned()),
    };

    match outcome {
        BulkOutcome::NothingToDo(message) => set_hint(window, state, message),
        BulkOutcome::Failed(message) => set_notice(window, state, message),
        BulkOutcome::Done => {}
    }
}

fn stop_all(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let outcome = match state.lock() {
        Ok(state) => {
            let any_running = state.config.rules.iter().any(|rule| {
                state
                    .stats
                    .get(&rule.id)
                    .map(|stats| is_active_status(&stats.status))
                    .unwrap_or(false)
            });
            if !any_running {
                BulkOutcome::NothingToDo("当前没有运行中的规则".to_owned())
            } else {
                match state.manager.stop_all() {
                    Ok(()) => BulkOutcome::Done,
                    Err(error) => BulkOutcome::Failed(format!("无法停止全部规则：{error}")),
                }
            }
        }
        Err(_) => BulkOutcome::Failed("程序状态暂时不可用".to_owned()),
    };

    match outcome {
        BulkOutcome::NothingToDo(message) => set_hint(window, state, message),
        BulkOutcome::Failed(message) => set_notice(window, state, message),
        BulkOutcome::Done => {}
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

fn spawn_tray_event_pump(
    weak: Weak<MainWindow>,
    state: Arc<Mutex<AppState>>,
    receiver: Receiver<TrayEvent>,
) {
    thread::Builder::new()
        .name("tcp-forwarder-tray-events".to_owned())
        .spawn(move || {
            while let Ok(event) = receiver.recv() {
                let weak = weak.clone();
                let state = state.clone();
                if slint::invoke_from_event_loop(move || {
                    if let Some(window) = weak.upgrade() {
                        apply_tray_event(&window, &state, event);
                    }
                })
                .is_err()
                {
                    break;
                }
            }
        })
        .expect("failed to spawn tray event pump");
}

fn apply_manager_event(window: &MainWindow, state: &Arc<Mutex<AppState>>, event: ManagerEvent) {
    let mut tray_notification = None;
    if let Ok(mut state) = state.lock() {
        match event {
            ManagerEvent::RuleStatus {
                id,
                status,
                message,
            } => {
                let should_notify =
                    should_notify_rule_failure(&mut state.tray_notified_failures, &id, &status);
                let notification_rule_id = id.clone();
                {
                    let stats = state.stats.entry(id).or_default();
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
                if should_notify {
                    let rule_name = state
                        .config
                        .rules
                        .iter()
                        .find(|rule| rule.id == notification_rule_id)
                        .map(|rule| rule.name.clone())
                        .unwrap_or(notification_rule_id);
                    tray_notification = Some((
                        format!("规则启动失败：{rule_name}"),
                        message
                            .unwrap_or_else(|| "规则启动失败，请查看主窗口中的错误信息".to_owned()),
                    ));
                }
            }
            ManagerEvent::ConnectionOpened { rule_id } => {
                state.stats.entry(rule_id).or_default().active_connections += 1;
            }
            ManagerEvent::TrafficUpdated {
                rule_id,
                bytes_to_target,
                bytes_to_client,
            } => {
                let stats = state.stats.entry(rule_id).or_default();
                stats.bytes_to_target = stats.bytes_to_target.saturating_add(bytes_to_target);
                stats.bytes_to_client = stats.bytes_to_client.saturating_add(bytes_to_client);
            }
            ManagerEvent::ConnectionClosed {
                rule_id,
                bytes_to_target,
                bytes_to_client,
            } => {
                let stats = state.stats.entry(rule_id).or_default();
                stats.active_connections = stats.active_connections.saturating_sub(1);
                stats.bytes_to_target = stats.bytes_to_target.saturating_add(bytes_to_target);
                stats.bytes_to_client = stats.bytes_to_client.saturating_add(bytes_to_client);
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
                        state.stats.entry(id.clone()).or_default().last_error = message.clone();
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
        let notification_error = tray_notification.as_ref().and_then(|(title, message)| {
            state
                .tray
                .as_ref()
                .and_then(|tray| tray.notify(title, message).err())
        });
        if let Some(error) = notification_error {
            state.notice = append_notice(state.notice.clone(), format!("托盘通知失败：{error}"));
        }
    }
    refresh_rules(window, state);
    if let Ok(state) = state.lock() {
        window.set_notice(state.notice.clone().into());
        window.set_notice_warning(state.notice_warning);
    }
}

fn should_notify_rule_failure(
    notified_failures: &mut HashSet<String>,
    id: &str,
    status: &RuleStatus,
) -> bool {
    match status {
        RuleStatus::Starting | RuleStatus::Running => {
            notified_failures.remove(id);
            false
        }
        RuleStatus::Error => notified_failures.insert(id.to_owned()),
        RuleStatus::Stopped | RuleStatus::Stopping => false,
    }
}
fn apply_tray_event(window: &MainWindow, state: &Arc<Mutex<AppState>>, event: TrayEvent) {
    match event {
        TrayEvent::Show => {
            window.show().ok();
        }
        TrayEvent::StartAll => start_all(window, state),
        TrayEvent::StopAll => stop_all(window, state),
        TrayEvent::OpenConfig => open_config_directory(window, state),
        TrayEvent::Exit => request_shutdown(state),
    }
}

fn refresh_rules(window: &MainWindow, state: &Arc<Mutex<AppState>>) {
    let Ok(state) = state.lock() else { return };
    let query = state.search_query.trim().to_lowercase();
    let filter_mode = state.filter_mode.as_str();

    let total_rules = state.config.rules.len() as i32;
    let mut running_rules = 0i32;
    let mut traffic_up = 0u64;
    let mut traffic_down = 0u64;
    let mut rows = Vec::new();

    for rule in &state.config.rules {
        let stats = state.stats.get(&rule.id).cloned().unwrap_or_default();
        let active = is_active_status(&stats.status);
        if active {
            running_rules += 1;
        }
        traffic_up = traffic_up.saturating_add(stats.bytes_to_target);
        traffic_down = traffic_down.saturating_add(stats.bytes_to_client);

        if !rule_matches_filter(rule, &stats.status, &query, filter_mode) {
            continue;
        }

        rows.push(RuleRow {
            id: SharedString::from(rule.id.clone()),
            name: SharedString::from(rule.name.clone()),
            listen: SharedString::from(format!(
                "{}:{}",
                display_listen_address(&rule.listen_address),
                rule.listen_port
            )),
            target: SharedString::from(format!("{}:{}", rule.target_host, rule.target_port)),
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

    window.set_rules(ModelRc::new(VecModel::from(rows)));
    window.set_total_rules(total_rules);
    window.set_running_rules(running_rules);
    window.set_traffic_up(format_bytes(traffic_up).into());
    window.set_traffic_down(format_bytes(traffic_down).into());
    if total_rules == 0 {
        window.set_empty_title("还没有转发规则".into());
        window.set_empty_desc("点击「新增规则」创建第一条规则".into());
    } else {
        window.set_empty_title("没有找到规则".into());
        window.set_empty_desc("试试更换搜索词或筛选条件".into());
    }
    window.set_logs(log_model(&state.recent_logs));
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
        "stopped" if active => return false,
        _ => {}
    }
    if query.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {}:{} {}:{}",
        rule.name,
        display_listen_address(&rule.listen_address),
        rule.listen_port,
        rule.target_host,
        rule.target_port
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

fn log_model(logs: &[RecentLog]) -> ModelRc<LogRow> {
    let rows = logs
        .iter()
        .rev()
        .map(|log| LogRow {
            time: SharedString::from(log.time.clone()),
            level: SharedString::from(log.level.clone()),
            message: SharedString::from(log.message.clone()),
        })
        .collect::<Vec<_>>();
    ModelRc::new(VecModel::from(rows))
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
        window.set_logs(log_model(&state.recent_logs));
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
    use super::{should_hide_to_tray, should_notify_rule_failure};
    use std::collections::HashSet;
    use tcp_forwarder::core::RuleStatus;

    #[test]
    fn close_request_hides_only_when_snapshot_and_tray_are_available() {
        assert!(!should_hide_to_tray(false, true));
        assert!(!should_hide_to_tray(true, false));
        assert!(should_hide_to_tray(true, true));
    }

    #[test]
    fn rule_failure_notification_is_once_per_start_attempt() {
        let mut notified = HashSet::new();
        assert!(!should_notify_rule_failure(
            &mut notified,
            "rule",
            &RuleStatus::Starting
        ));
        assert!(should_notify_rule_failure(
            &mut notified,
            "rule",
            &RuleStatus::Error
        ));
        assert!(!should_notify_rule_failure(
            &mut notified,
            "rule",
            &RuleStatus::Error
        ));
        assert!(!should_notify_rule_failure(
            &mut notified,
            "rule",
            &RuleStatus::Starting
        ));
        assert!(should_notify_rule_failure(
            &mut notified,
            "rule",
            &RuleStatus::Error
        ));
    }
}
