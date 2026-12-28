mod abort_watch;
mod antigravity_watch;
mod codebuddy_watch;
mod codex_watch;
mod evidence;
mod qoder_watch;
mod trae_abort_watch;
mod commands;
mod glow;
mod sound_policy;
mod state;
mod task_lifecycle;
mod tray_menu;
mod update;
mod usage_collect;
mod usage_sources;
mod usage_store;
mod usage_trae;
mod widget;

use bark_core::NormalizedEvent;
use state::AppState;
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager};
use tokio::sync::mpsc;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // 二次启动 exe 视为用户显式要打开应用，唤出面板；
            // 例行启动（含开机自启）不弹面板——主窗口 visible:false，走托盘。
            // （唯一例外：一个 agent 都没接上时的启动引导，由前端主动弹出，见 App.vue）
            show_main(app);
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .invoke_handler(tauri::generate_handler![
            commands::agent_statuses,
            commands::needs_agent_setup,
            commands::set_agent_enabled,
            commands::get_config,
            commands::save_config,
            commands::get_locale,
            commands::list_events,
            commands::clear_events,
            commands::list_active_sessions,
            commands::usage_daily,
            commands::usage_by_agent,
            commands::usage_hourly,
            commands::usage_coverage,
            commands::dismiss_session,
            commands::test_channel,
            commands::test_sound,
            commands::pick_sound_file,
            commands::diagnostics,
            commands::glow_preview,
            commands::glow_preview_burst,
            commands::glow_off,
            commands::list_monitors,
            commands::save_widget_position,
            commands::start_widget_drag,
            commands::set_widget_pinned,
            commands::set_widget_detail_tip,
            commands::take_widget_reveal,
            commands::close_widget,
            commands::show_main_panel,
            commands::set_window_border_color,
            commands::recheck_sessions,
            commands::toggle_mute,
            commands::quit_app,
            update::check_update,
            update::open_release_page,
        ])
        .on_window_event(|window, event| match event {
            // 关闭窗口 → 隐藏到托盘，退出走托盘菜单。
            // 只拦主窗口：流光覆盖窗没有关闭按钮，但被系统/其它途径关闭时应真的关掉，
            // 否则会留下一层无法回收的透明覆盖层。
            tauri::WindowEvent::CloseRequested { api, .. } => {
                if window.label() == "main" {
                    let _ = window.hide();
                    api.prevent_close();
                }
            }
            // 托盘菜单是自绘小窗：失焦即收（点窗口外任何地方、切到别的应用都会触发），
            // 与原生菜单「点外面就消失」同款行为。Esc / 菜单项的自收在 menu.ts。
            // 刚打开的宽限期内例外：懒建窗首帧 WebView2 会抖出虚假失焦，照收的话
            // 菜单刚弹出就被藏掉——「第一次右键托盘没反应」的元凶。
            tauri::WindowEvent::Focused(false) => {
                if window.label() == tray_menu::LABEL && !tray_menu::opened_recently() {
                    let _ = window.hide();
                }
            }
            _ => {}
        })
        .setup(|app| {
            // macOS：悬浮窗/流光转 NSPanel 的插件（Sonoma+ 的「点壁纸显示桌面」和
            // 调度中心「显示桌面」只推走普通应用窗口，utility/auxiliary 面板存活）。
            // 必须在建窗（widget sync / glow create）之前注册。
            #[cfg(target_os = "macos")]
            app.handle().plugin(tauri_nspanel::init())?;
            // macOS：无感悬浮窗的关键——accessory 政策让应用不出现在 Dock、
            // 点击悬浮窗不会激活应用（菜单栏保持用户当前的应用）；托盘
            // NSStatusItem 不受影响，主面板仍可正常打开使用。Raycast 等悬浮
            // 工具条类应用的标准做法。
            #[cfg(target_os = "macos")]
            {
                use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
                let mtm = unsafe { objc2_foundation::MainThreadMarker::new_unchecked() };
                NSApplication::sharedApplication(mtm)
                    .setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            }
            // 配置：损坏时**不再 panic**，用默认值把界面拉起来并把错误展示给用户，
            // 让用户有机会去修文件（而不是应用直接起不来）。
            let (config, config_path, config_error) = match bark_core::BarkConfig::load_or_init() {
                Ok((c, p)) => (c, p, None),
                Err(e) => {
                    let msg = format!("{e:#}");
                    tracing::error!("配置加载失败: {msg}");
                    let path = bark_core::BarkConfig::path().unwrap_or_else(|_| std::path::PathBuf::from("config.json"));
                    (bark_core::BarkConfig::default(), path, Some(msg))
                }
            };
            let port = config.server.port;
            let token = config.server.token.clone();

            // 渠道「填了 URL 但没启用」是常见配置误操作：静默不推送很难排查
            if let Some(b) = config.channels.bark.as_ref() {
                if !b.enabled && !b.url.trim().is_empty() {
                    tracing::warn!("Bark 渠道已填 URL 但未启用（enabled=false），不会推送");
                }
            }
            if let Some(w) = config.channels.webhook.as_ref() {
                if !w.enabled && !w.url.trim().is_empty() {
                    tracing::warn!("Webhook 渠道已填 URL 但未启用（enabled=false），不会推送");
                }
            }

            let state = AppState::new_with_config_error(config, config_path, config_error);
            state::spawn_keepalive_watch(state.clone());

            // 事件管道（server 需在 Tauri 的 async runtime 中启动）
            // B4：serve 返回 Result，bind 失败记入 AppState，diagnostics 命令暴露给 UI
            let (tx, rx) = mpsc::channel::<NormalizedEvent>(256);
            {
                let server_state = state.clone();
                let server_tx = tx.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = bark_server::serve(port, token, server_tx).await {
                        // 日志保持中文（非 UI）；UI 消息经 diagnostics 展示，按界面语言取词
                        tracing::error!("事件服务器启动失败（127.0.0.1:{port}）: {e}");
                        let msg = match server_state.lang() {
                            bark_core::Lang::Zh => format!("事件服务器启动失败（127.0.0.1:{port}）: {e}"),
                            bark_core::Lang::En => format!("Failed to start the event server (127.0.0.1:{port}): {e}"),
                        };
                        server_state.set_server_error(Some(msg));
                    }
                });
            }

            app.manage(state.clone());
            app.manage(tx.clone());

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(state::run_pipeline(rx, handle, state.clone()));

            // 配置损坏时只保留诊断界面：不消费离线补投队列（hook 正是因为配置损坏
            // 才落盘待修好后补投），也不按默认配置开启用量采集或后台监控。
            if state.config_error().is_none() {
                // 补投 daemon 离线期间落盘的事件（hook 兜底路径写入的）
                // B5：通道容量 256 < PENDING_CAP 500，try_send 失败时把剩余事件
                // requeue 回 pending.jsonl，否则事件静默丢失。
                // §1.16：drain 之后**不删** pending.jsonl.draining* 文件——此刻事件只在
                // 内存里，先删后投的崩溃窗口会丢事件。语义是**至少一次投递 + daemon id
                // 去重**（RecentIds 的 seen-ids 持久化，见 state.rs）：投递全部处置完
                // （全部 try_send 成功，或剩余 requeue 写回 pending.jsonl）之后才 ack 删除；
                // 中途崩溃则残留 draining 文件被下次 drain 重复回放，重复事件由 id 去重吞掉。
                replay_pending_on_startup(&state, &tx, bark_cli::drain_pending, bark_cli::requeue_pending, bark_cli::ack_drained);

                // 启动对齐：已开启的接入一律刷新一遍（并自愈被冲掉/漂移的 hook 与插件），
                // 这样「升级应用 → 重启应用」就能把新版的生成产物（如 DSH 插件）刷到用户机器上；
                // 配置读不了时保留接入开关，原因交给 UI 展示。
                // 完成 hook 对齐后，再启动监控型适配器。
                let warnings = state::sync_hook_integrations(&state);
                if !warnings.is_empty() {
                    for w in &warnings {
                        if w.informational {
                            tracing::info!("启动对齐[{}]: {}", w.agent, w.message);
                        } else {
                            tracing::warn!("启动对齐[{}]: {}", w.agent, w.message);
                        }
                    }
                }
                state.set_startup_warnings(warnings);

                // 回合终态看门狗（非官方）：这些来源的明确终态不一定走 hook——ZCode 的
                // 中断/致命失败、Codex/Qoder 的额度类失败、CodeBuddy 漏收的 Stop，都只能
                // 从本地日志/transcript 补。必须在 sync_watchers 之前：那一步会拿走 tx 的
                // 所有权。
                abort_watch::spawn(state.clone(), tx.clone());
                antigravity_watch::spawn(state.clone(), tx.clone());
                codebuddy_watch::spawn(state.clone(), tx.clone());
                codex_watch::spawn(state.clone(), tx.clone());
                qoder_watch::spawn(state.clone(), tx.clone());
                trae_abort_watch::spawn(state.clone(), tx.clone());

                // 监控型 adapter
                state::sync_watchers(tx, &state);

                // Token 用量采集（独立通道；开关关闭时 sync 内部不起线程）
                usage_collect::sync(&state);
            } else {
                tracing::warn!("配置文件损坏，已跳过补投队列消费与可选后台采集，请修复配置后重启应用");
            }

            // 悬浮窗：开关开着就按记住的位置建窗（sync 内部会派发到主线程）
            widget::sync(&app.handle(), &state);

            // 5 分钟主动核验一次；显示器布局维护仍保持 30 秒周期。
            {
                let handle = app.handle().clone();
                let sweep_state = state.clone();
                tauri::async_runtime::spawn(async move {
                    const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
                    let mut last_recheck = std::time::Instant::now();
                    loop {
                        tokio::time::sleep(SWEEP_INTERVAL).await;
                        if last_recheck.elapsed() >= state::RECHECK_INTERVAL {
                            state::recheck_sessions(&sweep_state, &handle);
                            last_recheck = std::time::Instant::now();
                        }
                        // 流光窗口随巡检对齐显示器布局：热插拔 / 改分辨率后自愈
                        // （对齐是差量的：布局没变时只是枚举一遍显示器）
                        glow::maintain(&handle, &sweep_state);
                    }
                });
            }

            // 覆盖层保持在任务栏之上：任务栏在它自己刷新时会重新升到最上层，把屏幕
            // **底部**那条光带整条盖住（本层已经没有「无边框全屏应用」身份让任务栏退位
            // 了，见 glow.rs 的 `raise`）。只在灯常驻亮着时动手，5s 一次——周期要短到
            // 用户察觉不到底边光效断过。
            {
                let handle = app.handle().clone();
                let topmost_state = state.clone();
                tauri::async_runtime::spawn(async move {
                    const INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
                    loop {
                        tokio::time::sleep(INTERVAL).await;
                        glow::keep_topmost(&handle, &topmost_state);
                    }
                });
            }

            // 托盘（B15：默认图标缺失时降级为系统默认，不再 panic）。
            // 右键单击弹出 tray_menu 的自绘菜单——样式与悬浮窗右键菜单同一套；
            // 左键单击临时展开已启用的悬浮窗，双击左键直接开面板。
            // 主面板只从这里（双击托盘 / 菜单「显示主窗口」）
            // 和悬浮窗双击打开，启动时不再自动显示——唯一例外：本机一个 agent 都没接上时，
            // 前端会主动引导弹出并停在「Agents 接入」页（commands::needs_agent_setup）。
            let mut tray = TrayIconBuilder::with_id("main-tray");
            match app.default_window_icon() {
                Some(icon) => {
                    tray = tray.icon(icon.clone());
                }
                None => tracing::warn!("未找到默认窗口图标，托盘将使用系统默认图标"),
            }
            tray
                .tooltip("AgentBark")
                .on_tray_icon_event(|tray, event| match event {
                    // 双击仍打开面板；其中的左键单击也可临时展开悬浮窗。
                    tauri::tray::TrayIconEvent::DoubleClick {
                        button: tauri::tray::MouseButton::Left,
                        ..
                    } => {
                        show_main(tray.app_handle());
                    }
                    tauri::tray::TrayIconEvent::Click {
                        button: tauri::tray::MouseButton::Left,
                        button_state: tauri::tray::MouseButtonState::Up,
                        ..
                    } => widget::reveal(tray.app_handle()),
                    // 右键抬起弹菜单（原生菜单同款时机）。
                    tauri::tray::TrayIconEvent::Click {
                        position,
                        rect,
                        button: tauri::tray::MouseButton::Right,
                        button_state: tauri::tray::MouseButtonState::Up,
                        ..
                    } => {
                        tray_menu::open(tray.app_handle(), position, rect.clone());
                    }
                    _ => {}
                })
                .build(app)?;

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running agent-bark");
}

/// 打开主面板（托盘菜单「显示主窗口」/ 悬浮窗双击 / 二次启动唤起共用）。
/// 隐藏状态打开时先居中（tauri.conf.json 的 center 只管启动首 placement，
/// 托盘唤起走这里）；已可见（含最小化）只聚焦唤醒，不打断用户摆好的位置。
pub(crate) fn show_main(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if matches!(win.is_visible(), Ok(false)) {
            let _ = win.center();
        }
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        // 托盘 / 悬浮窗双击 / 二次启动唤出：前端监听后落到第一个可见菜单
        let _ = app.emit("bark://panel-shown", ());
    }
}

/// 启动时补投离线事件：配置损坏时直接短路（保留 `pending.jsonl` 给修好重启后补投）。
fn replay_pending_on_startup<D, R, A>(
    state: &AppState,
    tx: &mpsc::Sender<NormalizedEvent>,
    drain: D,
    requeue: R,
    ack: A,
) where
    D: FnOnce() -> bark_cli::DrainedPending,
    R: FnOnce(&[NormalizedEvent]) -> std::io::Result<()>,
    A: FnOnce(bark_cli::DrainedPending),
{
    if state.config_error().is_some() {
        return;
    }
    let drained = drain();
    let mut overflow_at = None;
    for (i, ev) in drained.events.iter().enumerate() {
        if tx.try_send(ev.clone()).is_err() {
            overflow_at = Some(i);
            break;
        }
    }
    let mut can_ack = true;
    if let Some(i) = overflow_at {
        tracing::warn!("补投通道已满，{} 条事件写回 pending.jsonl 等待下次启动", drained.events.len() - i);
        if let Err(e) = requeue(&drained.events[i..]) {
            tracing::warn!("补投写回失败，保留原始文件供下次重试: {e}");
            can_ack = false;
        }
    }
    // 全部入队或剩余事件成功写回后，只确认本批次读取成功的文件。
    if can_ack {
        ack(drained);
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn broken_config_skips_usage_and_preserves_pending_queue() {
        // 默认配置下 token_monitor.enabled == true；配置损坏时必须保持停用，
        // 且不得启动用量采集线程、不得消费/删除补投文件。
        let cfg = bark_core::BarkConfig::default();
        assert!(cfg.token_monitor.enabled);
        let state = AppState::new_with_config_error(
            cfg,
            std::path::PathBuf::from("broken-config.json"),
            Some("invalid json".into()),
        );
        assert!(!state.usage.is_enabled(), "配置损坏时不得按默认策略打开用量库");
        usage_collect::sync(&state);
        assert!(
            state.usage_thread.lock().unwrap().is_none(),
            "配置损坏时不得启动用量采集线程"
        );

        let (tx, mut rx) = mpsc::channel::<NormalizedEvent>(16);
        let drained_called = AtomicBool::new(false);
        let acked_called = AtomicBool::new(false);
        replay_pending_on_startup(
            &state,
            &tx,
            || {
                drained_called.store(true, Ordering::SeqCst);
                bark_cli::DrainedPending::default()
            },
            |_| Ok(()),
            |_| {
                acked_called.store(true, Ordering::SeqCst);
            },
        );
        assert!(!drained_called.load(Ordering::SeqCst), "配置损坏时不得读取/移除补投队列");
        assert!(!acked_called.load(Ordering::SeqCst), "配置损坏时不得确认删除补投文件");
        assert!(rx.try_recv().is_err());
    }
}

// Windows 11 给无边框窗口画的 DWM 默认描边是一条黑线（DWMWA_BORDER_COLOR 的默认值）。
// 手写 extern 同 glow.rs 的 DWM 圆角声明：只用一个函数，不引整套 windows crate。
// 仅 Win11（22000+）起效，更早系统调用失败——预期内，忽略。
#[cfg(windows)]
#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: *mut core::ffi::c_void,
        attribute: u32,
        value: *const core::ffi::c_void,
        size: u32,
    ) -> i32;
}

/// 主窗口边缘描边色跟随主题（COLORREF = 0x00BBGGRR）：浅色深一档 / 深色浅一档，
/// 对齐系统原生窗口的 1px 边缘观感。macOS 原生标题栏自带系统描边，不走这里。
#[cfg(windows)]
pub(crate) fn set_main_border_color(win: &tauri::WebviewWindow, dark: bool) {
    // DWMWINDOWATTRIBUTE::DWMWA_BORDER_COLOR
    const DWMWA_BORDER_COLOR: u32 = 34;
    // 深色 #46464e / 浅色 #c6c6ce（与 style.css 的 --bg 配套）
    let color: u32 = if dark { 0x004e4646 } else { 0x00cec6c6 };
    let Ok(hwnd) = win.hwnd() else { return };
    unsafe {
        DwmSetWindowAttribute(
            hwnd.0,
            DWMWA_BORDER_COLOR,
            std::ptr::addr_of!(color).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}
