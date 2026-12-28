//! Tauri IPC 命令（前端调用）

use crate::glow;
use crate::state::{AppState, SessionStatus, HISTORY_CAP};
use bark_adapters::registry;
use bark_adapters::{AgentStatus, InstallCtx, RegisterCtx};
use bark_channels::{BarkChannel, Channel, Notification, WebhookChannel};
use bark_core::config::BarkChannelConfig;
use bark_core::{AgentKind, BarkConfig, ChannelsConfig, EventKind, NormalizedEvent, WebhookChannelConfig};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State, Webview};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// 自定义命令的调用方窗口白名单（§2.18 ACL 纵深防御）
// ---------------------------------------------------------------------------
//
// 自定义命令不需要 capabilities 里的权限项（ACL 只管 core:*/plugin:* 命令），
// 任何 webview 发起 IPC 就能调用——CSP 挡住了直接利用链，但「托盘小窗能 save_config、
// 悬浮窗能 quit_app」这类面该收小。写命令的签名带 `webview: tauri::Webview` 首参，
// 按调用方窗口 label 白名单校验，违反返回 Err。
//
// 白名单与各窗口入口的**实际 invoke 调用面**一一对应（前端 grep 核对）：
// - "main"（index.html → main.ts → App.vue + pages）：save_config / set_agent_enabled /
//   test_channel / test_sound / glow_preview / glow_preview_burst / glow_off / dismiss_session /
//   clear_events / set_window_border_color（main.ts 主题同步）；
// - "main" + "tray-menu"（menu.html → menu.ts 直接 invoke）：recheck_sessions / toggle_mute / quit_app；
// - "widget"（widget.html → widget.ts）：start_widget_drag / save_widget_position / set_widget_pinned / take_widget_reveal / close_widget；
// - 任意窗口：show_main_panel（App.vue / widget.ts 都调）与只读命令
//   （agent_statuses / needs_agent_setup / get_config / diagnostics / list_events /
//   list_active_sessions / usage_daily / usage_by_agent / usage_hourly /
//   usage_coverage / list_monitors / check_update / open_release_page）；
// - "glow-*"（glow.html → glow.ts）：只 listen 事件，零命令。
const MAIN: &[&str] = &["main"];
/// 托盘菜单窗口里直接调用的动作（menu.ts）：主窗口与托盘菜单共用
const MAIN_OR_TRAY: &[&str] = &["main", crate::tray_menu::LABEL];
/// 悬浮窗右键菜单的动作（widget.ts）：只许悬浮窗自己调
const WIDGET_ONLY: &[&str] = &[crate::widget::WIDGET_LABEL];

/// 按界面语言取词（zh/en 双语元组模式，取词依据见 bark-core/src/i18n.rs）：
/// 返回给前端的 Err 与提示文案统一走这里，一处分支、处处双语。
/// commands 与 update 等返回 UI 文案的模块共用（app 内无第二处实现）。
pub(crate) fn tr(lang: bark_core::Lang, zh: impl Into<String>, en: impl Into<String>) -> String {
    match lang {
        bark_core::Lang::Zh => zh.into(),
        bark_core::Lang::En => en.into(),
    }
}

/// 校验命令调用方窗口是否在白名单内（判定逻辑见纯函数 [`label_allowed`]）
fn require_window(webview: &Webview, allowed: &[&str], lang: bark_core::Lang) -> Result<(), String> {
    let window = webview.window();
    let label = window.label();
    if label_allowed(label, allowed) {
        Ok(())
    } else {
        Err(tr(lang, format!("命令拒绝来自窗口「{label}」的调用"), format!("Command rejected: call from window \"{label}\" is not allowed")))
    }
}

/// 窗口 label 白名单判定（纯函数，便于测试）
fn label_allowed(label: &str, allowed: &[&str]) -> bool {
    allowed.contains(&label)
}

/// 诊断信息（配置损坏、事件服务器启动失败、hook 漂移等需要用户处理的问题）
#[derive(Debug, Clone, Serialize)]
pub struct Diagnostics {
    pub config_path: String,
    pub config_error: Option<String>,
    /// 事件服务器 bind/serve 失败（B4）：端口被占时 GUI 必须能看到
    pub server_error: Option<String>,
    /// 配置里的 port/token 与运行中的事件服务器不一致 → 需重启才生效
    pub restart_required: bool,
    /// 启动自检产生的接入故障（自愈失败 / 配置无法解析）
    pub startup_warnings: Vec<String>,
    /// 更新成功后的操作提醒，与接入故障分开展示。
    pub startup_notices: Vec<String>,
    /// 最近一次「该有声音却没响」的原因（未响过则为 null）。
    /// 判定层把每个跳过原因都带出来了，这里直接给用户看，不用翻代码猜。
    pub last_sound_skip: Option<crate::state::SoundSkipNote>,
}

/// 所有 agent 的检测状态
///
/// 注意：带 State 引用入参的 async 命令必须返回 Result（tauri 宏约束）；
/// 入体即把 State 转成 Arc，future 不再持有引用（'static 要求）。
/// Ok 路径对前端 invoke 透明，无需前端改动。
#[tauri::command]
pub async fn agent_statuses(state: State<'_, Arc<AppState>>) -> Result<Vec<AgentStatus>, String> {
    let state = state.inner().clone();
    let statuses = tokio::task::spawn_blocking(move || scan_statuses(&state))
        .await
        .map_err(|e| e.to_string())?;
    Ok(statuses)
}

/// 扫描所有 agent 的接入状态（**阻塞**，含 FS 探测；调用方负责 spawn_blocking）。
///
/// B12：先 clone 配置缩小持锁范围，FS 探测整体在锁外进行。
fn scan_statuses(state: &Arc<AppState>) -> Vec<AgentStatus> {
    let cfg = crate::state::read(&state.config).clone();
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let runtime = crate::state::watch_runtime(state);
    registry::statuses(&cfg, &exe, &runtime, state.lang())
}

/// 「这个 agent 接上了吗」：与 Agents 页开关同口径（AgentsPage 的 isOn）。
///
/// 只认「配置里开着 **且** 真的写进去了」这一种状态，两个方向都不能放宽：
/// - 不看 `registered` 会把「开关开着但 hook 被目标应用重写掉」当成已接入——用户其实
///   一个通知都收不到，启动时却看不到引导；
/// - 不看 `enabled` 会把「用户刚关掉接入、hook 已回收」当成还接着。
fn agent_integrated(s: &AgentStatus) -> bool {
    s.enabled && s.registered
}

/// 启动引导判定：本机是否**一个 agent 都没接上**（前端据此弹面板并停在 Agents 接入页）。
///
/// 为什么需要它：主窗口默认隐藏、例行启动只走托盘（见 lib.rs 的托盘注释），
/// 新用户装完不知道要先去开接入——这一页可能永远不会被打开。
///
/// 这是**当前状态**判定，不是「是否点过开关」：一个都没接上（含全被关掉的情况）时每次
/// 启动都会引导，接上任意一个即不再打扰。口径与 Agents 页的开关一致（见 `agent_integrated`）。
#[tauri::command]
pub async fn needs_agent_setup(state: State<'_, Arc<AppState>>) -> Result<bool, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || !scan_statuses(&state).iter().any(agent_integrated))
        .await
        .map_err(|e| e.to_string())
}

/// 诊断信息
#[tauri::command]
pub async fn diagnostics(state: State<'_, Arc<AppState>>) -> Result<Diagnostics, String> {
    Ok(Diagnostics {
        config_path: state.config_path.display().to_string(),
        config_error: state.config_error(),
        server_error: state.server_error(),
        restart_required: state.restart_required(),
        startup_warnings: state.startup_warnings(),
        startup_notices: state.startup_notices(),
        last_sound_skip: state.last_sound_skip(),
    })
}

/// 统一开关：勾选 = 接入（hook 型写入配置 / 监控型启动轮询），取消 = 回收/停止。
/// 返回需要展示的提示（如 CodeBuddy 的 /hooks 信任引导）。
///
/// 失败时**不留半成品**：先写 agent 配置，再落配置开关；若开关保存失败，
/// 立刻把刚写入的 hook 回滚掉，避免出现「配置里有 hook 但 UI 显示未接入」。
#[tauri::command]
pub async fn set_agent_enabled(
    webview: Webview,
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    kind: String,
    enabled: bool,
    tx: State<'_, mpsc::Sender<NormalizedEvent>>,
) -> Result<Option<String>, String> {
    require_window(&webview, MAIN, state.lang())?;
    // B12：含 agent 配置文件写入与 fsync，整体挪进 spawn_blocking。
    // Arc<AppState> 与 mpsc::Sender 都是 'static，可直接 move。
    let state = state.inner().clone();
    let tx = tx.inner().clone();
    tokio::task::spawn_blocking(move || set_agent_enabled_blocking(app, state, kind, enabled, tx))
        .await
        .map_err(|e| e.to_string())?
}

/// 配置损坏时的写盘短路（B12 补丁）：此刻内存里的配置是 `BarkConfig::default()`
/// （含**新随机 token**、渠道全空），任何落盘都会把用户真正的 config.json 覆盖掉。
/// save_config 原本就有这道守卫，但开关 / 悬浮窗位置等其余写盘路径没有——
/// 配置损坏后用户拖一下悬浮窗就会触发覆盖。所有写盘命令统一走这里。
fn ensure_config_writable(state: &Arc<AppState>) -> Result<(), String> {
    match state.config_error() {
        Some(e) => Err(tr(
            state.lang(),
            format!(
                "配置文件损坏，已阻止写入以免覆盖你的配置：{e}\n\
                 请修复或删除配置文件后重启应用。"
            ),
            format!(
                "Config file is corrupted; writes are blocked to protect your configuration: {e}\n\
                 Fix or delete the config file and restart the app."
            ),
        )),
        None => Ok(()),
    }
}

/// 格式化保存配置失败后的接入回滚反馈：区分无改动、回滚成功与回滚失败，不谎报「已回滚」。
fn format_agent_save_error(
    lang: bark_core::Lang,
    save_err: &str,
    rollback: Option<Result<(), String>>,
) -> String {
    match rollback {
        None => tr(
            lang,
            format!("配置保存失败: {save_err}"),
            format!("Failed to save config: {save_err}"),
        ),
        Some(Ok(())) => tr(
            lang,
            format!("配置保存失败，已回滚接入改动: {save_err}"),
            format!("Failed to save config; integration changes were rolled back: {save_err}"),
        ),
        Some(Err(rb_err)) => tr(
            lang,
            format!("配置保存失败（{save_err}），且回滚接入改动失败（{rb_err}），宿主状态可能与开关不一致，请重新扫描并同步"),
            format!("Failed to save config ({save_err}), and rolling back integration changes also failed ({rb_err}); host state may be out of sync — please rescan and retry"),
        ),
    }
}

/// 校验 Webhook JSON 模板（不含敏感正文），面向 UI 返回本地化报错。
fn validate_webhook_template_for_ui(template: &str, lang: bark_core::Lang) -> Result<(), String> {
    bark_channels::validate_webhook_template(template).map_err(|_| {
        tr(
            lang,
            "Webhook JSON 模板无效：请检查 JSON 语法，并确保占位符放在字符串引号内（非 GET 方法不能为空）",
            "Invalid Webhook JSON template: check the JSON syntax and ensure placeholders are inside quoted strings (cannot be empty for non-GET methods)",
        )
    })
}

/// 保存渠道分区时校验 Webhook 模板：仅对非 GET 且已启用或已填写模板的配置生效。
fn validate_channels_config(channels: &ChannelsConfig, lang: bark_core::Lang) -> Result<(), String> {
    if let Some(w) = channels.webhook.as_ref() {
        if !w.method.eq_ignore_ascii_case("GET") && (w.enabled || !w.template.trim().is_empty()) {
            validate_webhook_template_for_ui(&w.template, lang)?;
        }
    }
    Ok(())
}

/// set_agent_enabled 的阻塞实现（见上）
fn set_agent_enabled_blocking(
    app: AppHandle,
    state: Arc<AppState>,
    kind: String,
    enabled: bool,
    tx: mpsc::Sender<NormalizedEvent>,
) -> Result<Option<String>, String> {
    let lang = state.lang();
    let agent = bark_core::AgentKind::from_id(&kind)
        .ok_or_else(|| tr(lang, format!("未知 agent: {kind}"), format!("Unknown agent: {kind}")))?;
    // 配置损坏 → 整个开关操作短路（见 ensure_config_writable：此刻落任何盘都会覆盖用户配置）
    ensure_config_writable(&state)?;

    let mut hint: Option<String> = None;
    let mut wrote_hook = false;
    let mut removed_hook = false;

    if let Some(adapter) = registry::find_hook_adapter(agent) {
        if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let (port, token) = {
                let cfg = crate::state::read(&state.config);
                (cfg.server.port, cfg.server.token.clone())
            };
            let ctx =
                RegisterCtx { exe_path: exe.to_string_lossy().into_owned(), port, token, lang };
            adapter.register(&ctx).map_err(|e| format!("{e:#}"))?;
            wrote_hook = true;
            hint = adapter.trust_hint(lang).map(String::from);
        } else {
            let mut ctx = InstallCtx {
                exe_path: std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                dry_run: false,
                backup: true,
            };
            adapter.unregister(&mut ctx).map_err(|e| format!("{e:#}"))?;
            removed_hook = true;
            // 插件型（DSH / OpenCode）：删除的只是磁盘上的插件与登记，宿主进程里
            // 已加载的那份仍在内存中继续上报，必须提示用户重启宿主才彻底停止
            // （在此之前 daemon 会按开关忽略该 agent 的事件）。
            hint = adapter.unregister_hint(lang).map(String::from);
        }
    } else if agent.mode() == bark_core::AdapterMode::Watch {
        // 监控型（WorkBuddy / Kimi Work / 豆包工作）：没有 hook 配置文件可写，开关落盘后
        // 由 sync_watchers 启停。启用前先做可用性预检，把失败挡在开关翻转之前——
        // 否则开关写成功了 watcher 却起不来，UI 只会显示「已开启未生效」，
        // 用户不知道为什么（真实原因：库不存在 / schema 失效 / 已加密）。
        if enabled {
            match registry::find_watch_adapter(agent) {
                Some(a) if !a.is_installed() => {
                    return Err(tr(
                        lang,
                        format!("{} 未检测到安装，无法开启监控", agent.display_name_lang(lang)),
                        format!("{} is not installed; cannot enable monitoring", agent.display_name_lang(lang)),
                    ));
                }
                Some(a) if !a.is_available() => {
                    // unavailable_reason 按界面语言取词（见 watch.rs 各实现）；
                    // 这里只兜「取不到原因」的极小概率分支
                    let reason = a.unavailable_reason(lang).unwrap_or_else(|| {
                        tr(lang, "监控暂不可用", "Monitoring is currently unavailable")
                    });
                    return Err(reason);
                }
                _ => {}
            }
        }
    } else {
        // 无 hook 适配器且非监控型：枚举未注册或接入方式尚未支持
        return Err(tr(
            lang,
            format!("{} 暂不支持接入（无适配器）", agent.display_name_lang(lang)),
            format!("{} is not supported yet (no adapter)", agent.display_name_lang(lang)),
        ));
    }

    // 监控型：只写开关，sync_watchers 负责启停。
    // 整个「读-改-写盘」持 config_write（§2.1 单写者语义）：与 save_config 的分区
    // 合并、悬浮窗的单字段写串行，防并发保存交错丢更新（同类写路径一并纳入）。
    // 先在 RwLock 锁外落盘，成功后再原子替换内存配置，避免 fsync 阻塞读锁。
    {
        let _write_guard = crate::state::lock(&state.config_write);
        let mut next = crate::state::read(&state.config).clone();
        next.set_agent_enabled(&kind, enabled);
        if let Err(e) = next.save(&state.config_path) {
            // 按实际修改方向尝试回滚，并如实向界面汇报回滚成败：
            // 启用失败 → unregister；关闭失败 → 重新 register；无 hook 改动（监控型）不称已回滚。
            let rollback = if wrote_hook || removed_hook {
                let (port, token) = {
                    let cfg = crate::state::read(&state.config);
                    (cfg.server.port, cfg.server.token.clone())
                };
                match registry::find_hook_adapter(agent) {
                    Some(adapter) if wrote_hook => {
                        let exe = std::env::current_exe()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let mut ctx = InstallCtx { exe_path: exe, dry_run: false, backup: false };
                        Some(adapter.unregister(&mut ctx).map_err(|re| format!("{re:#}")))
                    }
                    Some(adapter) => match std::env::current_exe() {
                        Ok(p) => {
                            let ctx = RegisterCtx {
                                exe_path: p.to_string_lossy().into_owned(),
                                port,
                                token,
                                lang,
                            };
                            Some(adapter.register(&ctx).map_err(|re| format!("{re:#}")))
                        }
                        Err(ee) => Some(Err(ee.to_string())),
                    },
                    None => None,
                }
            } else {
                None
            };
            return Err(format_agent_save_error(lang, &format!("{e:#}"), rollback));
        }
        *crate::state::write(&state.config) = next;
    }
    // 开关已按用户意图落定：启动自检关于这个 agent 的告警（如「配置无法解析，已置为未启用」）
    // 到这就过时了——留着会一直挂到下次重启，看起来像「修复没生效」。
    state.clear_startup_warnings(&kind);
    // 关闭接入：立刻摘掉它在「运行中会话」面板里的残留条目，并做好流光善后。
    // 管道里那道门要等该 agent 的下一条事件才触发，而 hook 型 agent 关掉后可能再也不
    // 上报（最长挂到 10 分钟僵死判定）；善后口径必须与那道门一致——
    // 少做流光那一步就会留下一盏熄不掉的灯（历史上正是这里漏了，见
    // `state::drop_agent_sessions_and_sync` 的注释）。
    if !enabled {
        crate::state::drop_agent_sessions_and_sync(&app, &state, &kind);
    }
    let _ = crate::state::sync_watchers(tx, &state);
    Ok(hint)
}

/// 读取配置
#[tauri::command]
pub async fn get_config(state: State<'_, Arc<AppState>>) -> Result<BarkConfig, String> {
    Ok(crate::state::read(&state.config).clone())
}

/// 当前界面语言（已按配置偏好 + 操作系统语言解析）。
///
/// **任何窗口都可调用**（主面板 / 悬浮窗 / 托盘菜单三个入口启动时都要先拿它
/// 再渲染文案，见 src/i18n.ts）。语言解析点全应用只有 Rust 这一处
/// （bark-core/src/i18n.rs 的注释说明了为什么不做 webview 本地检测）。
#[tauri::command]
pub async fn get_locale(state: State<'_, Arc<AppState>>) -> Result<&'static str, String> {
    Ok(state.lang().id())
}

/// 页面只提交自己负责的分区；接入开关由 set_agent_enabled 管理。
/// server 有意不开放：当前 UI 只展示端口/token，修改需手工编辑配置并重启。
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigPatch {
    channels: Option<ChannelsConfig>,
    rules: Option<bark_core::RulesConfig>,
    notify: Option<bark_core::NotifyConfig>,
    glow: Option<bark_core::GlowConfig>,
    widget: Option<WidgetPatch>,
    /// Token 用量统计开关（设置页；关闭即停采集并隐藏菜单）
    token_monitor: Option<TokenMonitorPatch>,
    /// 界面语言（设置页「界面语言」下拉；语言变更的广播见 save_config）
    language: Option<bark_core::LanguagePref>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WidgetPatch {
    enabled: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenMonitorPatch {
    enabled: Option<bool>,
}

impl ConfigPatch {
    fn apply(self, current: &mut BarkConfig) {
        if let Some(value) = self.channels {
            current.channels = value;
        }
        if let Some(mut value) = self.rules {
            value.aggregate_window_ms = value.aggregate_window_ms.min(bark_core::config::MAX_AGGREGATE_WINDOW_MS);
            current.rules = value;
        }
        if let Some(value) = self.notify {
            current.notify = value;
        }
        if let Some(value) = self.glow {
            current.glow = value.sanitize();
        }
        if let Some(value) = self.widget {
            if let Some(enabled) = value.enabled {
                current.widget.enabled = enabled;
            }
        }
        if let Some(value) = self.token_monitor {
            if let Some(enabled) = value.enabled {
                current.token_monitor.enabled = enabled;
            }
        }
        if let Some(value) = self.language {
            current.language = value;
        }
    }
}

/// 在写锁内将页面修改合并进最新配置。
#[tauri::command]
pub async fn save_config(
    webview: Webview,
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    config: ConfigPatch,
    tx: State<'_, mpsc::Sender<NormalizedEvent>>,
) -> Result<(), String> {
    require_window(&webview, MAIN, state.lang())?;
    // B12：fsync 落盘挪进 spawn_blocking
    let state = state.inner().clone();
    let tx = tx.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        // 配置损坏时内存里是 BarkConfig::default()（含**新随机 token**），
        // 落盘会覆盖用户真正的 token 与全部设置。这里直接拒绝写入，
        // 让用户先修复文件（AgentsPage 已提示「修复文件后重启应用」）。
        ensure_config_writable(&state)?;

        // 与接入开关、悬浮窗位置等写盘串行，锁在副作用之前释放。
        let language_changed;
        let token_monitor_changed;
        let saving_channels = config.channels.is_some();
        {
            let _write_guard = crate::state::lock(&state.config_write);
            let mut incoming = crate::state::read(&state.config).clone();
            let old_lang = incoming.language;
            let old_tm = incoming.token_monitor.enabled;
            config.apply(&mut incoming);
            if saving_channels {
                validate_channels_config(&incoming.channels, state.lang())?;
            }
            language_changed = incoming.language != old_lang;
            token_monitor_changed = incoming.token_monitor.enabled != old_tm;
            // 先落盘（不持配置读写锁本体），再原子替换内存值：
            // save() 内部有 fsync，持 RwLock 写锁会阻塞 run_pipeline 的读锁
            incoming.save(&state.config_path).map_err(|e| {
                tr(state.lang(), format!("配置保存失败: {e:#}"), format!("Failed to save config: {e:#}"))
            })?;
            *crate::state::write(&state.config) = incoming;
        }

        // 界面语言变了：刷新 AppState 缓存并广播三个窗口（前端监听后实时换文案，
        // 无需重启）。emit 放锁外：广播失败只丢这次实时切换，配置已正确落盘。
        if language_changed {
            let lang = crate::state::read(&state.config).language.resolve();
            *crate::state::write(&state.lang) = lang;
            let _ = app.emit("bark://locale-changed", lang.id());
        }

        // 用量统计开关变了：广播给主窗口实时隐藏 / 恢复菜单（无需重启）
        if token_monitor_changed {
            let _ = app.emit(
                "bark://token-monitor-changed",
                crate::state::read(&state.config).token_monitor.enabled,
            );
        }

        let _ = crate::state::sync_watchers(tx, &state);
        // Token 用量统计开关可能变了：开 / 关本地库（采集器每轮看 is_enabled 停摆）
        state.usage.set_enabled(crate::state::read(&state.config).token_monitor.enabled);
        crate::usage_collect::sync(&state);
        // 流光开关 / 显示器范围 / 宽度等可能变了：重建或回收覆盖窗口
        glow::sync(&app, &state);
        // 悬浮窗开关可能变了：创建 / 销毁窗口
        crate::widget::sync(&app, &state);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 原生拖动完成信号：Windows 上必须等左键实际释放，不能把 Tauri 的启动回执当成松手。
#[tauri::command]
pub async fn start_widget_drag(webview: Webview, app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<crate::widget::DragReport, String> {
    require_window(&webview, WIDGET_ONLY, state.lang())?;
    #[cfg(target_os = "macos")]
    if crate::state::read(&state.config).widget.pinned {
        return Ok(crate::widget::DragReport { moved: false, before: (0, 0), mouse: (0.0, 0.0) });
    }
    #[cfg(not(target_os = "macos"))]
    if crate::state::read(&state.config).widget.pinned {
        return Ok(crate::widget::DragReport { moved: false, before: (0, 0) });
    }
    let window = app
        .get_webview_window(crate::widget::WIDGET_LABEL)
        .ok_or_else(|| tr(state.lang(), "悬浮窗不存在", "Widget window does not exist"))?;
    crate::widget::drag(window, app.clone()).await
}

/// 悬浮窗位置记忆（拖动松手后上报，低频）。
///
/// 只写 widget 段、不走页面分区保存：位置上报与用户在主窗口的编辑并发，
/// 整份落盘会互相覆盖。口径见 widget.rs 模块注释（x/y = 卡片左上角，逻辑像素）。
#[tauri::command]
pub async fn save_widget_position(
    webview: Webview,
    state: State<'_, Arc<AppState>>,
    x: f64,
    y: f64,
    dock_side: Option<bark_core::WidgetDockSide>,
    dock_monitor: Option<String>,
) -> Result<(), String> {
    require_window(&webview, WIDGET_ONLY, state.lang())?;
    if !x.is_finite() || !y.is_finite() {
        return Err(tr(state.lang(), "悬浮窗位置必须是有限数值", "Widget position must be finite numbers"));
    }
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        ensure_config_writable(&state)?;
        // 单写者（§2.1）：与 save_config 的分区合并串行，「读-改-写盘」全程持锁
        let _write_guard = crate::state::lock(&state.config_write);
        let mut next = crate::state::read(&state.config).clone();
        next.widget.x = x;
        next.widget.y = y;
        next.widget.dock_side = if next.widget.pinned { None } else { dock_side };
        next.widget.dock_monitor = if next.widget.dock_side.is_some() { dock_monitor } else { None };
        next.save(&state.config_path).map_err(|e| {
            tr(state.lang(), format!("保存悬浮窗位置失败: {e:#}"), format!("Failed to save widget position: {e:#}"))
        })?;
        *crate::state::write(&state.config) = next;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 悬浮窗右键菜单「固定位置」：固定时同时取消停靠（并发考量同 save_widget_position）
#[tauri::command]
pub async fn set_widget_pinned(webview: Webview, state: State<'_, Arc<AppState>>, pinned: bool) -> Result<(), String> {
    require_window(&webview, WIDGET_ONLY, state.lang())?;
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        ensure_config_writable(&state)?;
        // 单写者（§2.1）：与 save_config 的分区合并串行，「读-改-写盘」全程持锁
        let _write_guard = crate::state::lock(&state.config_write);
        let mut next = crate::state::read(&state.config).clone();
        next.widget.pinned = pinned;
        if pinned {
            next.widget.dock_side = None;
            next.widget.dock_monitor = None;
        }
        next.save(&state.config_path).map_err(|e| {
            tr(state.lang(), format!("保存固定状态失败: {e:#}"), format!("Failed to save pin state: {e:#}"))
        })?;
        *crate::state::write(&state.config) = next;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 悬浮窗右键菜单「启用/关闭详情面板」：落盘开关，关闭后行悬停不弹详情。
/// 详情已独立成窗，开关只影响前端是否发起悬停请求，无需重建窗口。
#[tauri::command]
pub async fn set_widget_detail_tip(webview: Webview, state: State<'_, Arc<AppState>>, enabled: bool) -> Result<(), String> {
    require_window(&webview, WIDGET_ONLY, state.lang())?;
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        ensure_config_writable(&state)?;
        // 单写者（§2.1）：与 save_config 的分区合并串行，「读-改-写盘」全程持锁
        let _write_guard = crate::state::lock(&state.config_write);
        let mut next = crate::state::read(&state.config).clone();
        next.widget.detail_tip = enabled;
        next.save(&state.config_path).map_err(|e| {
            tr(state.lang(), format!("保存详情面板开关失败: {e:#}"), format!("Failed to save detail tip state: {e:#}"))
        })?;
        *crate::state::write(&state.config) = next;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 订阅展开事件后领取请求；窗口尚在加载时的托盘单击也不会丢失。
#[tauri::command]
pub fn take_widget_reveal(
    webview: Webview,
    state: State<'_, Arc<AppState>>,
) -> Result<bool, String> {
    require_window(&webview, WIDGET_ONLY, state.lang())?;
    Ok(crate::widget::take_reveal(state.inner()))
}

/// 悬浮窗右键菜单「关闭悬浮窗」：等价于把开关关掉（落盘 + 销毁窗口）。
/// 广播 bark://widget-closed 让主窗口的悬浮窗设置页同步勾选态。
#[tauri::command]
pub async fn close_widget(webview: Webview, app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    require_window(&webview, WIDGET_ONLY, state.lang())?;
    let state = state.inner().clone();
    let cfg_state = state.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        ensure_config_writable(&cfg_state)?;
        // 单写者（§2.1）：与 save_config 的分区合并串行，「读-改-写盘」全程持锁，
        // 在 RwLock 锁外完成落盘，避免 fsync 阻塞读锁
        let _write_guard = crate::state::lock(&cfg_state.config_write);
        let mut next = crate::state::read(&cfg_state.config).clone();
        next.widget.enabled = false;
        next.save(&cfg_state.config_path).map_err(|e| {
            tr(cfg_state.lang(), format!("保存配置失败: {e:#}"), format!("Failed to save config: {e:#}"))
        })?;
        *crate::state::write(&cfg_state.config) = next;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;
    // 销毁窗口必须主线程，sync 内部会派发（先落盘再销毁：重启后保持关闭）；
    // 锁已在落盘块结束时释放，widget::sync 不进写锁
    crate::widget::sync(&app, &state);
    let _ = app.emit("bark://widget-closed", ());
    Ok(())
}

/// 设置页预览：临时点亮某个流光状态，几秒后自动恢复。
///
/// 无视总开关——用户点预览就是想先看效果，不该被开关挡住。
/// 恢复靠 `end_preview(seq)`：预览期间来了真实事件或被保存配置/熄灭顶掉时，
/// 序号已经失效，旧定时器不会再把流光改回去（这是「预览完停不下来」的根因）。
#[tauri::command]
pub async fn glow_preview(
    webview: Webview,
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    state_name: String,
) -> Result<(), String> {
    require_window(&webview, MAIN, state.lang())?;
    let lang = state.lang();
    let target = parse_glow_state(&state_name, lang)?;
    let state = state.inner().clone();
    // "idle" = 熄灭：立刻收起，不需要恢复定时器
    if target == glow::GlowState::Idle {
        glow::off(&app, &state);
        return Ok(());
    }
    let seq = glow::preview(&app, &state, target);
    // 预览停留时长：跟「完成」一致，但不少于 3s，太短看不清
    let hold = glow::GlowState::Completed.hold_ms().max(3_000);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(hold)).await;
        glow::end_preview(&app, &state, seq);
    });
    Ok(())
}

/// 熄灭：结束预览并立刻收起光效（下一次真实事件会重新点亮）。
/// 覆盖窗口不销毁，点一下就能灭，不用等预览的恢复定时器。
#[tauri::command]
pub async fn glow_off(webview: Webview, app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    require_window(&webview, MAIN, state.lang())?;
    let state = state.inner().clone();
    glow::off(&app, &state);
    Ok(())
}

/// 设置页组合预览：边缘亮 `edge` 状态、全屏以 `burst` 状态的颜色补放一次。
///
/// 用于预览双通道并存的效果——「一个完成、其余还在跑」这类多会话场景：
/// 边缘保持思考色呼吸，全屏按事件角色（完成 / 失败）闪一下。预览的临时接管与
/// 自动恢复语义与 `glow_preview` 一致。
#[tauri::command]
pub async fn glow_preview_burst(
    webview: Webview,
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    edge_name: String,
    burst_name: String,
) -> Result<(), String> {
    require_window(&webview, MAIN, state.lang())?;
    let lang = state.lang();
    let edge = parse_glow_state(&edge_name, lang)?;
    let burst = parse_glow_state(&burst_name, lang)?;
    if edge == glow::GlowState::Idle || burst == glow::GlowState::Idle {
        return Err(tr(
            lang,
            "组合预览的边缘与全屏状态都不能是 idle",
            "Edge and burst states in combined preview cannot be idle",
        ));
    }
    let state = state.inner().clone();
    let seq = glow::preview_burst(&app, &state, edge, burst);
    let hold = glow::GlowState::Completed.hold_ms().max(3_000);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(hold)).await;
        glow::end_preview(&app, &state, seq);
    });
    Ok(())
}

fn parse_glow_state(s: &str, lang: bark_core::Lang) -> Result<glow::GlowState, String> {
    match s {
        "running" => Ok(glow::GlowState::Running),
        "waiting" => Ok(glow::GlowState::Waiting),
        "completed" => Ok(glow::GlowState::Completed),
        "failed" => Ok(glow::GlowState::Failed),
        "idle" => Ok(glow::GlowState::Idle),
        other => Err(tr(lang, format!("未知流光状态: {other}"), format!("Unknown glow state: {other}"))),
    }
}

/// 「屏幕光效」页的「生效显示器」下拉：枚举当前所有显示器。
///
/// 插拔显示器后用户会重新打开这个页面，因此每次调用都实时枚举，不做缓存
/// （缓存会让「刚插上的屏」永远不出现，而用户没有任何刷新入口）。
#[tauri::command]
pub async fn list_monitors(app: AppHandle) -> Vec<glow::MonitorInfo> {
    // available_monitors 内部要把调用派发到主线程并等结果，会阻塞当前线程
    tokio::task::spawn_blocking(move || glow::list_monitors(&app))
        .await
        .unwrap_or_default()
}

/// 事件历史（最近 500 条，新的在前）
#[tauri::command]
pub fn list_events(state: State<'_, Arc<AppState>>, limit: Option<usize>) -> Vec<NormalizedEvent> {
    let history = crate::state::lock(&state.history);
    let limit = limit.unwrap_or(HISTORY_CAP).min(HISTORY_CAP);
    history.iter().take(limit).cloned().collect()
}

/// 清空事件历史（事件流页的「清空显示」/「清空当前筛选」），返回被删除的事件 id。
///
/// 必须落在后端：页面每次挂载都会用 `list_events` 补历史，只删前端副本的话，
/// 切走菜单再切回来被清掉的事件会被历史整批合并回来。`kind = None` 清空全部。
/// 类型由 serde 反序列化保证合法（前端选项来自 EVENT_LABELS，未知值直接报错，
/// 不会静默清错类型）。
///
/// 返回 id 而不是条数：前端按「后端确实删了哪些」删本地副本，才是两边一致的口径
/// （按点击瞬间的本地快照删，在清空请求在途时会与后端产生反向偏差）。
#[tauri::command]
pub fn clear_events(
    webview: Webview,
    state: State<'_, Arc<AppState>>,
    kind: Option<EventKind>,
) -> Result<Vec<String>, String> {
    require_window(&webview, MAIN, state.lang())?;
    Ok(state.clear_history(kind))
}

/// 运行中的 agent 会话（实时状态）。含惰性 GC，并过滤掉已关闭接入的 agent。
#[tauri::command]
pub fn list_active_sessions(state: State<'_, Arc<AppState>>) -> Vec<SessionStatus> {
    crate::state::sessions_for_ui(state.inner())
}

/// Token 用量：按日 × agent 聚合（day 闭区间，YYYY-MM-DD）。
/// 统计关闭 / 库不可用时返回空数组，前端据此显示空态而非报错。
#[tauri::command]
pub async fn usage_daily(
    state: State<'_, Arc<AppState>>,
    from: String,
    to: String,
) -> Result<Vec<crate::usage_store::DailyUsage>, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.usage.daily(&from, &to))
        .await
        .map_err(|e| e.to_string())
}

/// Token 用量：窗口内按 agent 聚合（分 agent 表格）。
#[tauri::command]
pub async fn usage_by_agent(
    state: State<'_, Arc<AppState>>,
    from: String,
    to: String,
) -> Result<Vec<crate::usage_store::AgentUsage>, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let lang = state.lang();
        let mut rows = state.usage.by_agent(&from, &to);
        for r in &mut rows {
            r.display_name = bark_core::AgentKind::ALL
                .iter()
                .find(|k| k.id() == r.agent)
                .map(|k| k.display_name_lang(lang).to_string())
                .unwrap_or_else(|| r.agent.clone());
        }
        rows
    })
    .await
    .map_err(|e| e.to_string())
}

/// Token 用量：按小时 × agent 聚合（"今天"视图）。day 闭区间 → 本地零点的毫秒边界。
#[tauri::command]
pub async fn usage_hourly(
    state: State<'_, Arc<AppState>>,
    from: String,
    to: String,
) -> Result<Vec<crate::usage_store::HourlyUsage>, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let parse = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();
        let (Some(f), Some(t)) = (parse(&from), parse(&to)) else { return Vec::new() };
        let local = chrono::Local::now().timezone();
        let Some(start) = f.and_hms_opt(0, 0, 0).and_then(|d| d.and_local_timezone(local).earliest()) else {
            return Vec::new();
        };
        let Some(end) = (t + chrono::Duration::days(1))
            .and_hms_opt(0, 0, 0)
            .and_then(|d| d.and_local_timezone(local).earliest())
        else {
            return Vec::new();
        };
        state.usage.hourly(start.timestamp_millis(), end.timestamp_millis())
    })
    .await
    .map_err(|e| e.to_string())
}

/// 用量页脚注：已安装但没有本地用量源的 agent，以及只有条件源的 Qoder。
#[derive(Debug, Clone, Serialize)]
pub struct UsageCoverage {
    pub kind: &'static str,
    pub display_name: &'static str,
    pub reason: UsageCoverageReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageCoverageReason {
    NoLocalSource,
    CustomOnly,
}

fn usage_coverage_reason(kind: &str) -> Option<UsageCoverageReason> {
    if crate::usage_collect::NO_USAGE_SOURCE_AGENTS.contains(&kind) {
        Some(UsageCoverageReason::NoLocalSource)
    } else if crate::usage_collect::CONDITIONAL_USAGE_AGENTS.contains(&kind) {
        Some(UsageCoverageReason::CustomOnly)
    } else {
        None
    }
}

fn usage_coverage_from(statuses: &[AgentStatus], lang: bark_core::Lang) -> Vec<UsageCoverage> {
    statuses
        .iter()
        .filter(|s| s.installed)
        .filter_map(|s| {
            Some(UsageCoverage {
                kind: s.kind,
                // watch 型 adapter 的 display_name 是固定的中文名（豆包工作），
                // 与同页表格一样按界面语言取展示名。
                display_name: AgentKind::from_id(s.kind)
                    .map(|k| k.display_name_lang(lang))
                    .unwrap_or(s.display_name),
                reason: usage_coverage_reason(s.kind)?,
            })
        })
        .collect()
}

/// Token 用量页脚注：只返回已安装且没有完整本地用量源的 agent。
#[tauri::command]
pub async fn usage_coverage(state: State<'_, Arc<AppState>>) -> Result<Vec<UsageCoverage>, String> {
    let state = state.inner().clone();
    let lang = state.lang();
    tokio::task::spawn_blocking(move || usage_coverage_from(&scan_statuses(&state), lang))
        .await
        .map_err(|e| e.to_string())
}

/// 只移除本应用中的显示条目，不向 Agent 发送停止指令。
#[tauri::command]
pub async fn dismiss_session(webview: Webview, app: AppHandle, state: State<'_, Arc<AppState>>,
    agent: String, session_id: String, expected_started_at: i64, expected_last_activity: i64) -> Result<(), String> {
    require_window(&webview, MAIN, state.lang())?;
    crate::state::dismiss_session(&state, &app, &agent, &session_id,
        expected_started_at, expected_last_activity).await
}

/// 渠道测试用的本次生效配置（跨模块契约，前端 api.ts 的 testChannel 已按此传参）。
enum TestTarget {
    Bark(BarkChannelConfig),
    Webhook(WebhookChannelConfig),
}

/// 合成渠道测试的本次生效配置（纯函数，§2.16 / code-review §1.14）：
/// - `url`：`Some(非空)` 用传入值构造**本次**渠道配置——「测试」测的必须是表单里
///   未保存的输入，否则新填 URL 没保存就点测试，发去的还是落盘的旧地址；
///   **空串视同 None** 回退落盘配置（表单把「清空」序列化成 ""）；
/// - `template`：`Some` 用传入值；`None` 回退落盘配置的 template，再回退默认模板
///   （漏配 template 发空 body 会被服务端 4xx）；
/// - `method`：`Some(非空)` 用传入值构造本次请求方法（未保存切换 GET/POST 直接测试）；
///   `None` / 空串回退落盘配置；
/// - 全部 `None` = 用已落盘配置（旧行为）。
/// 测试发送不受 `enabled` 开关影响（点「测试」就是要发一条看看）。
fn resolve_test_target(
    channel: &str,
    saved: &ChannelsConfig,
    url: Option<String>,
    template: Option<String>,
    method: Option<String>,
    lang: bark_core::Lang,
) -> Result<TestTarget, String> {
    let url = url.filter(|u| !u.trim().is_empty());
    let method = method
        .map(|m| m.trim().to_uppercase())
        .filter(|m| !m.is_empty());
    match channel {
        "bark" => {
            let saved = saved.bark.clone().unwrap_or_default();
            let url = url.unwrap_or(saved.url);
            if url.trim().is_empty() {
                return Err(tr(lang, "Bark 未配置", "Bark is not configured"));
            }
            Ok(TestTarget::Bark(BarkChannelConfig { enabled: true, url }))
        }
        "webhook" => {
            let saved = saved.webhook.clone().unwrap_or_default();
            let url = url.unwrap_or(saved.url);
            if url.trim().is_empty() {
                return Err(tr(lang, "Webhook 未配置", "Webhook is not configured"));
            }
            let method = method.unwrap_or(saved.method);
            let template = template.unwrap_or_else(|| {
                if saved.template.trim().is_empty() {
                    WebhookChannelConfig::default().template
                } else {
                    saved.template
                }
            });
            if !method.eq_ignore_ascii_case("GET") {
                validate_webhook_template_for_ui(&template, lang)?;
            }
            Ok(TestTarget::Webhook(WebhookChannelConfig {
                enabled: true,
                url,
                method,
                template,
            }))
        }
        other => Err(tr(lang, format!("未知渠道: {other}"), format!("Unknown channel: {other}"))),
    }
}

/// 渠道测试：发一条测试通知走指定渠道。
/// `url`/`template`/`method` 的语义见 [`resolve_test_target`]。
#[tauri::command]
pub async fn test_channel(
    webview: Webview,
    state: State<'_, Arc<AppState>>,
    channel: String,
    url: Option<String>,
    template: Option<String>,
    method: Option<String>,
) -> Result<(), String> {
    require_window(&webview, MAIN, state.lang())?;
    let lang = state.lang();
    let saved = crate::state::read(&state.config).channels.clone();
    let target = resolve_test_target(&channel, &saved, url, template, method, lang)?;
    let (title, body) = match lang {
        bark_core::Lang::Zh => ("agent-bark 测试通知".to_string(), format!("渠道 {channel} 工作正常")),
        bark_core::Lang::En => ("agent-bark Test Notification".to_string(), format!("Channel {channel} is working")),
    };
    let n = Notification {
        title,
        body,
        event: EventKind::RunCompleted,
        agent: "agent-bark".into(),
        project: None,
    };
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        match target {
            TestTarget::Bark(c) => BarkChannel(c).send(&n),
            TestTarget::Webhook(c) => WebhookChannel(c).send(&n),
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

/// 「通知」页「声音」的测试按钮：立即把选定的音效播放一次。
/// 走与真实事件同一条播放路径（bark_channels::play_sound），测的就是将来会响的那个声音。
/// effect = "custom" 时 custom_path 为用户自选的音频文件路径。
///
/// 测试不建立会话，按正常门控保活永远是冷的（每点一次都重开流 + 重新垫预缓冲）。
/// 所以这里先开一个 30s 的保活窗并立即起流：第一次仍按冷路径垫预缓冲（设备要醒），
/// 之后再点就是热路径、零延迟——连点几下去听四个状态的差别时才不会每次都等一秒。
///
/// play_sound 只把音频交给后台线程/进程就返回，所以本命令不会随着播放时长挂住——
/// 自定义音效可能长达几分钟，等它播完会让按钮一直转圈且无法取消。
/// 因此这里的 Err 只覆盖「参数不合法 / 文件不存在 / 开不出输出设备」这三类前置失败。
#[tauri::command]
pub async fn test_sound(
    webview: Webview,
    state: State<'_, Arc<AppState>>,
    effect: String,
    custom_path: Option<String>,
) -> Result<(), String> {
    require_window(&webview, MAIN, state.lang())?;
    state.hold_sound_preview();
    // 先把保活意图发过去：音频线程会开流，第一次仍按冷路径垫预缓冲
    bark_channels::keepalive_set(true);
    // 音量也跟着「声音」页的滑杆走：试听听到的就是真实事件会用的音量
    let volume = state.sound_volume();
    tokio::task::spawn_blocking(move || {
        // preview 会等音频线程确认（最多 1.5s），放阻塞线程里等，不占 async 运行时
        bark_channels::preview_sound(&effect, custom_path.as_deref().map(std::path::Path::new), volume)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 「声音」区自定义音效的文件选择：原生文件对话框（音频格式过滤），
/// 返回所选文件绝对路径；用户取消返回 null。对话框是阻塞调用，走 spawn_blocking。
#[tauri::command]
pub async fn pick_sound_file(
    webview: Webview,
    state: State<'_, Arc<AppState>>,
) -> Result<Option<String>, String> {
    let lang = state.lang();
    require_window(&webview, MAIN, lang)?;
    tokio::task::spawn_blocking(move || {
        let title = match lang {
            bark_core::Lang::Zh => "选择自定义音效文件",
            bark_core::Lang::En => "Choose a custom sound file",
        };
        rfd::FileDialog::new()
            .set_title(title)
            .add_filter(
                match lang {
                    bark_core::Lang::Zh => "音频",
                    bark_core::Lang::En => "Audio",
                },
                &["mp3", "wav", "flac", "ogg", "m4a", "aac", "wma", "opus", "aiff", "aif"],
            )
            .pick_file()
            .map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| e.to_string())
}

// ---- 托盘菜单 / 悬浮窗的窗口动作 ----
// 自定义命令不需要 capabilities 里的权限项（ACL 只管 core:*/plugin:* 命令），
// 窗口能发起 IPC 即可调用；各窗口能调哪些动作在此按窗口 label 白名单收口
// （见文件头的白名单注释）。

/// 显示主面板：托盘菜单「显示主窗口」与悬浮窗双击共用。
/// 隐藏时先居中再显示，已可见只聚焦（口径见 lib.rs show_main）。
/// 任意窗口可调（App.vue 启动引导、widget.ts 双击、menu.ts 菜单项都用它）。
#[tauri::command]
pub fn show_main_panel(app: AppHandle) {
    crate::show_main(&app);
}

/// 主窗口边缘描边色跟随主题（main.ts 在主题落地 / 变化时调）。
/// 仅 Windows 生效：Win11 无边框窗口的 DWM 默认描边是黑线，换成「浅色深一档 / 深色浅一档」。
/// macOS 带原生红绿灯的 titled 窗口由系统画边框（公开 API 改不了色），这里空操作。
#[tauri::command]
pub fn set_window_border_color(webview: Webview, app: AppHandle, theme: String) -> Result<(), String> {
    let state = app.state::<Arc<AppState>>();
    require_window(&webview, MAIN, state.lang())?;
    #[cfg(windows)]
    {
        let dark = match theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => return Err(tr(state.lang(), format!("未知主题「{theme}」"), format!("Unknown theme \"{theme}\""))),
        };
        if let Some(win) = app.get_webview_window("main") {
            crate::set_main_border_color(&win, dark);
        }
    }
    #[cfg(not(windows))]
    let _ = theme;
    Ok(())
}

/// 托盘菜单「检测运行状态」：触发来源核验，并按当前会话恢复光效。
#[tauri::command]
pub fn recheck_sessions(webview: Webview, app: AppHandle) -> Result<(), String> {
    require_window(&webview, MAIN_OR_TRAY, app.state::<Arc<AppState>>().lang())?;
    crate::state::recheck_sessions(&app.state::<Arc<AppState>>(), &app);
    Ok(())
}

/// 托盘菜单「静音」：切换静音（事件仍入历史，仅暂停推送），返回切换后的状态供菜单勾选。
#[tauri::command]
pub fn toggle_mute(webview: Webview, app: AppHandle) -> Result<bool, String> {
    require_window(&webview, MAIN_OR_TRAY, app.state::<Arc<AppState>>().lang())?;
    Ok(app.state::<Arc<AppState>>().toggle_mute())
}

/// 托盘菜单「退出」：整个应用退出（主窗口关闭只是隐藏到托盘，不在这里）。
#[tauri::command]
pub fn quit_app(webview: Webview, app: AppHandle) -> Result<(), String> {
    require_window(&webview, MAIN_OR_TRAY, app.state::<Arc<AppState>>().lang())?;
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::agent_integrated;
    use bark_adapters::{AgentStatus, VerifyReport};
    use bark_core::{AdapterMode, Lang};

    fn status(enabled: bool, registered: bool) -> AgentStatus {
        AgentStatus {
            kind: "claude-code",
            display_name: "Claude Code",
            mode: AdapterMode::Hook,
            installed: true,
            registered,
            enabled,
            trust_hint: None,
            config_paths: Vec::new(),
            verify: Some(if registered {
                VerifyReport::Ok
            } else {
                VerifyReport::NotRegistered
            }),
            last_error: None,
        }
    }

    /// 「接上了」= 配置里开着 **且** hook 真的写进去了。
    ///
    /// 半死状态（开关开着、hook 被目标应用重写掉）必须仍算「没接上」：这种机器上
    /// 用户收不到任何通知，正是最需要被引导到 Agents 接入页的情形。
    #[test]
    fn integrated_needs_switch_and_registration() {
        assert!(agent_integrated(&status(true, true)));
        assert!(!agent_integrated(&status(true, false)));
        assert!(!agent_integrated(&status(false, true)));
        assert!(!agent_integrated(&status(false, false)));
    }

    /// §2.18 回归：命令调用方窗口白名单与各窗口入口的实际 invoke 调用面一致。
    /// 托盘菜单（menu.ts 直接调 recheck_sessions / toggle_mute / quit_app）不能被弄坏，
    /// 悬浮窗专属命令不许主窗口（反之亦然）。
    #[test]
    fn command_window_whitelist_matches_frontend_call_sites() {
        // 写命令：仅主窗口
        for label in ["main"] {
            assert!(label_allowed(label, MAIN));
        }
        assert!(!label_allowed("widget", MAIN) && !label_allowed("tray-menu", MAIN));
        // 托盘菜单动作：main 与 tray-menu（menu.ts）共用，widget/glow 拒绝
        assert!(label_allowed("main", MAIN_OR_TRAY) && label_allowed("tray-menu", MAIN_OR_TRAY));
        assert!(!label_allowed("widget", MAIN_OR_TRAY) && !label_allowed("glow-0", MAIN_OR_TRAY));
        // 悬浮窗专属：仅 widget（widget.ts 右键菜单）
        assert!(label_allowed("widget", WIDGET_ONLY));
        assert!(!label_allowed("main", WIDGET_ONLY) && !label_allowed("tray-menu", WIDGET_ONLY));
    }

    /// §2.16 跨模块契约：test_channel 的 url/template/method 语义
    /// （Some 用传入值构造本次配置；url/method 空串视同 None；template None 回退落盘→默认；
    /// 非 GET 方法下无效 JSON 模板直接拒发）
    #[test]
    fn test_target_uses_form_input_and_falls_back_to_saved() {
        let empty = ChannelsConfig::default();
        let saved = ChannelsConfig {
            bark: Some(BarkChannelConfig { enabled: true, url: "https://old/bark".into() }),
            webhook: Some(WebhookChannelConfig {
                enabled: true,
                url: "https://old/hook".into(),
                method: "PUT".into(),
                template: r#"{"t": "{title}"}"#.into(),
            }),
        };

        // url Some（非空）= 测表单里未保存的新地址
        let TestTarget::Bark(b) = resolve_test_target("bark", &saved, Some("https://new/bark".into()), None, None, Lang::Zh).unwrap() else {
            panic!("bark 渠道");
        };
        assert_eq!(b.url, "https://new/bark");
        // url 空串视同 None → 回退落盘配置
        let TestTarget::Bark(b) = resolve_test_target("bark", &saved, Some("  ".into()), None, None, Lang::Zh).unwrap() else {
            panic!("bark 渠道");
        };
        assert_eq!(b.url, "https://old/bark");
        // 全 None = 用已落盘配置（旧行为）
        let TestTarget::Bark(b) = resolve_test_target("bark", &saved, None, None, None, Lang::Zh).unwrap() else {
            panic!("bark 渠道");
        };
        assert_eq!(b.url, "https://old/bark");
        // 都没配过 → 明确报「未配置」（zh 原文 + en 用例都钉住）
        assert!(matches!(resolve_test_target("bark", &empty, None, None, None, Lang::Zh), Err(e) if e == "Bark 未配置"));
        assert!(matches!(resolve_test_target("bark", &empty, None, None, None, Lang::En), Err(e) if e == "Bark is not configured"));

        // template / method Some 用传入值；None 回退落盘值；落盘模板为空再回退默认模板
        let TestTarget::Webhook(w) = resolve_test_target(
            "webhook",
            &saved,
            Some("https://new/hook".into()),
            Some(r#"{"x": 1}"#.into()),
            None,
            Lang::Zh,
        )
        .unwrap() else {
            panic!("webhook 渠道");
        };
        assert_eq!(w.url, "https://new/hook");
        assert_eq!(w.template, r#"{"x": 1}"#);
        assert_eq!(w.method, "PUT", "未传 method 时沿用落盘值");
        // 表单切到未保存的 GET：直接用 GET 测试，且 GET 不要求合法 JSON 模板
        let TestTarget::Webhook(w) = resolve_test_target(
            "webhook",
            &saved,
            Some("https://new/hook".into()),
            Some("{invalid".into()),
            Some("get".into()),
            Lang::Zh,
        )
        .unwrap() else {
            panic!("webhook 渠道");
        };
        assert_eq!(w.method, "GET");
        // 表单为 POST 且模板无效：直接拦截报错，不发送请求
        assert!(
            resolve_test_target(
                "webhook",
                &saved,
                Some("https://new/hook".into()),
                Some(r#"{"event": "{event}",}"#.into()),
                Some("POST".into()),
                Lang::Zh,
            )
            .is_err(),
            "无效 POST 模板必须在测试时报错"
        );
        let TestTarget::Webhook(w) = resolve_test_target("webhook", &saved, None, None, None, Lang::Zh).unwrap() else {
            panic!("webhook 渠道");
        };
        assert_eq!(w.template, r#"{"t": "{title}"}"#);
        let cleared = ChannelsConfig {
            webhook: Some(WebhookChannelConfig {
                url: "https://old/hook".into(),
                template: String::new(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let TestTarget::Webhook(w) = resolve_test_target("webhook", &cleared, None, None, None, Lang::Zh).unwrap() else {
            panic!("webhook 渠道");
        };
        assert_eq!(w.template, WebhookChannelConfig::default().template, "落盘 template 为空 → 默认模板");
        assert!(resolve_test_target("nope", &saved, None, None, None, Lang::Zh).is_err(), "未知渠道报错");
    }

    #[test]
    fn save_channels_rejects_invalid_post_template_and_allows_get() {
        let bad_post = ChannelsConfig {
            bark: None,
            webhook: Some(WebhookChannelConfig {
                enabled: true,
                url: "https://example.com/hook".into(),
                method: "POST".into(),
                template: r#"{"event": "{event}",}"#.into(),
            }),
        };
        assert!(validate_channels_config(&bad_post, Lang::Zh).is_err());

        let get_cfg = ChannelsConfig {
            bark: None,
            webhook: Some(WebhookChannelConfig {
                enabled: true,
                url: "https://example.com/hook".into(),
                method: "GET".into(),
                template: "not-json".into(),
            }),
        };
        assert!(validate_channels_config(&get_cfg, Lang::Zh).is_ok());

        let disabled_empty = ChannelsConfig {
            bark: None,
            webhook: Some(WebhookChannelConfig {
                enabled: false,
                url: String::new(),
                method: "POST".into(),
                template: String::new(),
            }),
        };
        assert!(validate_channels_config(&disabled_empty, Lang::Zh).is_ok());
    }

    #[test]
    fn agent_save_error_reports_actual_rollback_outcome() {
        let no_hook = format_agent_save_error(Lang::Zh, "disk full", None);
        assert!(!no_hook.contains("已回滚"), "无 hook 改动不应称已回滚: {no_hook}");

        let ok_rb = format_agent_save_error(Lang::Zh, "disk full", Some(Ok(())));
        assert!(ok_rb.contains("已回滚"), "回滚成功应明确提示: {ok_rb}");

        let bad_rb = format_agent_save_error(Lang::Zh, "disk full", Some(Err("permission denied".into())));
        assert!(bad_rb.contains("回滚接入改动失败"), "回滚失败不能谎报已回滚: {bad_rb}");
        assert!(bad_rb.contains("permission denied"));

        let bad_rb_en = format_agent_save_error(Lang::En, "disk full", Some(Err("eacces".into())));
        assert!(bad_rb_en.contains("rolling back integration changes also failed"));
    }

    #[test]
    fn section_saves_preserve_other_pages_and_live_widget_fields() {
        let mut current = BarkConfig::default();
        current.widget.x = -1920.0;
        current.widget.y = 60.0;
        current.widget.pinned = true;
        current.widget.dock_side = Some(bark_core::WidgetDockSide::Left);
        current.widget.dock_monitor = Some("display-2".into());
        current.set_agent_enabled("kimi-code", true);
        let token = current.server.token.clone();
        let patches = [
            serde_json::json!({"widget": {"enabled": false}}),
            serde_json::json!({"channels": {"bark": {"enabled": true, "url": "https://example.com"}}}),
            serde_json::json!({"rules": {"aggregate_window_ms": 2000}}),
            serde_json::json!({"notify": {"enabled": false}, "glow": {"enabled": false}}),
        ];
        for patch in patches {
            serde_json::from_value::<ConfigPatch>(patch).unwrap().apply(&mut current);
        }
        assert!(!current.widget.enabled);
        assert_eq!(current.widget.x, -1920.0);
        assert_eq!(current.widget.y, 60.0);
        assert!(current.widget.pinned);
        assert_eq!(current.widget.dock_side, Some(bark_core::WidgetDockSide::Left));
        assert_eq!(current.widget.dock_monitor.as_deref(), Some("display-2"));
        assert!(current.agent_enabled("kimi-code"));
        assert_eq!(current.server.token, token);
        assert_eq!(current.channels.bark.unwrap().url, "https://example.com");
        assert_eq!(current.rules.aggregate_window_ms, 2000);
        assert!(!current.notify.enabled);
        assert!(!current.glow.enabled);
        assert!(serde_json::from_value::<ConfigPatch>(serde_json::json!({"agents": []})).is_err());
    }
}

#[cfg(test)]
mod usage_coverage_tests {
    use super::*;

    fn status(kind: &'static str, installed: bool) -> AgentStatus {
        AgentStatus {
            kind,
            display_name: kind,
            mode: bark_core::AdapterMode::Hook,
            installed,
            registered: false,
            enabled: true,
            trust_hint: None,
            config_paths: Vec::new(),
            verify: None,
            last_error: None,
        }
    }

    #[test]
    fn maps_only_unreadable_installed_agents() {
        let rows = usage_coverage_from(
            &[
                status("cursor", true),
                status("trae-code", false),
                status("qoder", true),
                status("claude-code", true),
            ],
            bark_core::Lang::Zh,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, "cursor");
        assert_eq!(rows[0].reason, UsageCoverageReason::NoLocalSource);
        assert_eq!(rows[1].kind, "qoder");
        assert_eq!(rows[1].reason, UsageCoverageReason::CustomOnly);

        let en = usage_coverage_from(&[status("doubao-work", true)], bark_core::Lang::En);
        assert_eq!(en[0].display_name, "Doubao Work");
    }

    #[test]
    fn coverage_reason_covers_every_no_source_agent() {
        for kind in crate::usage_collect::NO_USAGE_SOURCE_AGENTS {
            assert_eq!(usage_coverage_reason(kind), Some(UsageCoverageReason::NoLocalSource));
        }
        assert_eq!(usage_coverage_reason("qoder"), Some(UsageCoverageReason::CustomOnly));
        assert_eq!(usage_coverage_reason("claude-code"), None);
    }
}
