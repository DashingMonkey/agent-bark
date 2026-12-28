//! 应用共享状态与事件管道：
//! EventServer → mpsc → 规则引擎（子代理过滤 / 免打扰 / 聚合）→ 通知分发
//!   → 前端事件流 + 历史

use bark_adapters::{RegisterCtx, VerifyReport};
use bark_channels::{BarkChannel, Channel, Notification, WebhookChannel};
use bark_core::{AdapterMode, AgentKind, BarkConfig, EventKind, NormalizedEvent};
use chrono::Timelike;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;

use crate::glow::GlowState;
use crate::sound_policy;

pub const HISTORY_CAP: usize = 500;

/// 最近一次「该有声音却没响」的记录（诊断页直接展示）。
///
/// 用户排障时问的就是「刚才那一声为什么没响」，这里直接给原因，不用再去翻
/// 事件管道 / 判定层 / 播放层三处代码。
#[derive(Debug, Clone, Serialize)]
pub struct SoundSkipNote {
    /// [`crate::sound_policy::SkipReason`] 的稳定标识，如 `no_effect` / `quiet_hours`
    pub reason: String,
    /// 触发事件类型（如 `run_completed`）
    pub kind: String,
    /// unix 毫秒
    pub at: i64,
}

/// 会话实时状态（由 Activity 心跳与打断/终态事件推导，前端经 bark://sessions 订阅）
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    /// 模型推理中：回合已开始、当前无工具在跑（UserPromptSubmit 之后，
    /// 或每次工具收尾 PostToolUse 之后——工具之间的间隙也是思考期）
    Thinking,
    /// 工具执行中：最近一次心跳带 tool_name（PreToolUse）
    ToolRunning,
    /// 打断：等待用户授权/确认权限
    WaitingPermission,
    /// 打断：等待用户输入
    WaitingInput,
    /// 主回合已结束，后代仍未收尾；不需要用户操作。
    WaitingChildren,
    /// 等待结果交接/主代理续跑，不把旧回合完成当作任务完成。
    Settling,
}

/// 一条 agent 会话的实时运行状态
#[derive(Debug, Clone, Serialize)]
pub struct SessionStatus {
    #[serde(skip)]
    pub lifecycle: crate::task_lifecycle::RunState,
    pub active_descendants: usize,
    pub agent: String,
    pub session_id: String,
    pub project: Option<String>,
    pub cwd: String,
    /// agent 声明的本地会话日志路径（hook 的 `transcript_path`）。
    /// 不出快照：前端不需要，且它不是会话状态的一部分。带本地证据 watcher 的 agent
    /// （Qoder 的额度/鉴权失败核验、CodeBuddy 漏收 Stop 时的回合完成核验）用它精确
    /// 尾读当前回合的日志：缺失时 Qoder 按精确 session id 自己找，CodeBuddy 不做
    /// 查找、只保留最后已知状态。
    #[serde(skip)]
    pub transcript_path: Option<String>,
    pub phase: SessionPhase,
    /// 当前/最近回合的 prompt（截断展示用）
    pub prompt: Option<String>,
    /// 最近一次执行的工具名
    pub last_tool: Option<String>,
    /// 心跳统计：完成的回合数 / 工具调用次数
    pub turn_count: u32,
    pub tool_calls: u32,
    /// 当前回合开始时刻（unix ms）
    pub started_at: i64,
    /// 最近一次心跳（unix ms）
    pub last_activity: i64,
    /// 父会话 id（`None` = 主会话）。前端据此把子代理行挂到父行下面
    /// 并显示血缘小字；`Some` 同时等价于「这是子代理」——只有被派生的会话才带
    /// 血缘边（见 `new_session`），与事件侧的 `is_subagent` 同一份来源。
    ///
    /// **给完整 id，不给截断值**：前端要拿它和自己的 `session_id` 精确比对才能认父子，
    /// 也要靠它判断「父行还在不在本批快照里」（不在就不能缩进，见 `sessionRows`）。
    /// 截成尾 6 位会在多会话并存时失去这两条能力——同一个 agent 开着两个工作区时，
    /// 两边的子代理行长得一模一样。展示用的短标识由前端自己截（`parentTail`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// 父会话的**内部 key**（`agent|session_id`，供 [`touch_ancestors_at`] 沿链递归传播
    /// 存活心跳）。不出快照——前端要的是能直接与 `session_id` 比对的 [`Self::parent`]。
    #[serde(skip)]
    pub parent_key: Option<String>,
}

/// 离线补投状态有效期：旧事件不改会话表、不驱动光效/音效，历史与通知仍保留。
/// 不限制活跃任务的运行时长。
const REPLAY_MAX_AGE_MS: i64 = 10 * 60 * 1000;
/// 主动核验周期；实际来源观察器仍按自己的秒级周期持续读取。
pub const RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// 状态表上限：满时拒绝新建显示条目，绝不淘汰正在执行的旧任务。
const ACTIVE_SESSIONS_CAP: usize = 64;
/// 回合刚结束后的「空闲回声」宽限窗：TraeCode 实测每回合 Stop 后都会立即跟一条
/// Notification（空闲类），若按打断处理，流光会在完成色后误转等待色。宽限窗内的
/// 打断事件（仅限无活跃条目时）视为回声：不建档、不通知，完成色照常停留淡出。
pub const IDLE_ECHO_GRACE_MS: i64 = 10_000;

/// 监控线程句柄：停止标志 + 线程 join 句柄
pub type WatcherHandle = (Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>);

pub struct AppState {
    pub config: RwLock<BarkConfig>,
    pub config_path: std::path::PathBuf,
    /// Token 用量本地库（独立于事件管道，见 usage_store.rs）；
    /// 开关关闭时为关连接态，采集器每轮看 is_enabled() 停摆
    pub usage: crate::usage_store::UsageStore,
    /// 用量采集线程（usage_collect.rs）；开关同步时停旧起新
    pub usage_thread: Mutex<Option<WatcherHandle>>,
    /// 解析后的界面语言（见 bark-core::i18n）。缓存而非每次现解析：
    /// 推送标题等调用点在事件管道热路径上，且「语言只在启动 / 保存配置时变化」
    /// 的语义要钉死——save_config 检测到 language 变化时在这里同步刷新并广播。
    pub lang: RwLock<bark_core::Lang>,
    /// 配置写入的**单写者**语义（§2.1）：所有「读-改-写盘-换内存」的配置保存路径
    /// （save_config 的分区合并、save_widget_position / set_widget_pinned /
    /// close_widget 的单字段写）全程持它，保证两个并发保存不会交错成
    /// 「旧快照后落盘」的丢更新。锁序恒为 config_write → config(RwLock)，
    /// 且**在 sync_watchers / glow::sync / widget::sync 等副作用之前释放**——
    /// 那些动作会再读配置，不许把它们拖进写锁里。
    pub config_write: Mutex<()>,
    /// 配置文件损坏时的错误，UI 直接展示（不要静默用默认值顶替）
    pub config_error: Mutex<Option<String>>,
    /// 启动自检的故障与操作提醒，UI 分开展示。
    /// 带 agent id，切换接入后可精确清除（见 clear_startup_warnings）；
    /// 信息提醒还允许用户在前端确认隐藏，故障警告保留到处理或应用重启。
    pub startup_warnings: Mutex<Vec<StartupWarning>>,
    /// 事件服务器启动失败（端口被占等）的错误，UI 经 diagnostics 展示
    pub server_error: Mutex<Option<String>>,
    /// 启动时实际监听的端口 / token 副本：事件服务器与 hook 命令都烧入了这份值，
    /// 运行中改配置不会让它换端口换 token（save_config 据此强制保留，见 B3 注释）
    pub server_port: u16,
    pub server_token: String,
    pub history: Mutex<VecDeque<NormalizedEvent>>,
    /// 会话实时状态表（key = agent|session_id，由心跳事件推导）
    pub active_sessions: Mutex<HashMap<String, SessionStatus>>,
    /// 用户移除的显示条目：旧事件、缓存心跳和核验重读不能把它重新放回。
    dismissed_sessions: Mutex<HashMap<String, i64>>,
    /// key → 会话最近一次因终态事件被移除的时刻。
    /// 仅当移除时条目真实存在才记录（= 该 agent 会发心跳）——据此把「回合刚结束
    /// 的空闲回声」与「无心跳 agent 的真等待」区分开（见 apply_session_event）
    pub recent_finished: Mutex<HashMap<String, i64>>,
    pub codex_turns: Mutex<crate::codex_watch::Turns>,
    pub antigravity_waits: Mutex<crate::antigravity_watch::Waits>,
    /// 监控型 adapter 的运行线程（kind_id → 停止标志 + 线程句柄）
    pub watchers: Mutex<HashMap<String, WatcherHandle>>,
    /// 全局静音（托盘开关，仅暂停推送，事件仍入历史；重启后恢复）
    pub muted: std::sync::atomic::AtomicBool,
    /// 音频保持窗的截止时刻：这段时间内即使没有活跃会话也让设备醒着
    /// （见 [`AppState::hold_audio`]）。
    ///
    /// 两个来源共用一个字段，取较晚的那个：
    /// - 真实事件要响（[`SOUND_PLAY_WINDOW`]）：先把设备叫醒，播完到点再放睡；
    /// - 「声音」页点测试（[`SOUND_PREVIEW_WINDOW`]）：测试不建立会话，按正常门控
    ///   永远是冷的，得开个长一点的窗让连续试听走热路径。
    ///
    /// 用单调钟：墙钟跳变不会把窗口变成「永久保活」或「立刻失效」。
    audio_hold_until: Mutex<Option<Instant>>,
    /// 各状态上一次真正响的时刻，节流窗口（`notify.throttle_ms`）据此判定。
    /// 只有四个 key，天然有界，不需要清理。
    sound_last_played: Mutex<HashMap<sound_policy::SoundKey, Instant>>,
    /// 最近一次「该有声音却没响」的原因，诊断页直接展示。
    /// 只存一条：用户排障时看的就是「刚才那一声为什么没响」。
    last_sound_skip: Mutex<Option<SoundSkipNote>>,
    /// 托盘单击的展开请求：前端订阅完成后领取，避免建窗期间丢事件。
    pub widget_reveal_pending: std::sync::atomic::AtomicBool,
    /// 屏幕边缘流光的当前状态（glow 模块读写，UI 只经 command 改它做预览）
    pub glow: Mutex<GlowState>,
    /// 正在进行的预览：`Some((序号, 预览前要恢复到的状态))`。
    ///
    /// 预览是**临时接管**，真实事件、托盘重置、保存配置、点「熄灭」都会把它作废；
    /// 挂着的恢复定时器靠序号对不上而自动失效。
    /// 少了这个守卫就会出现「点两次预览之后灯再也灭不掉」：第二次预览会把第一次的
    /// 预览态当成真实状态记下来，恢复时又把它点亮。
    pub glow_preview: Mutex<Option<(u64, GlowState)>>,
    /// 聚合窗口内的待发通知（key = agent|kind|session）。
    /// 每条带派发世代号 `seq`（见 [`PendingNotify`]）：聚合定时器只派发自己那一代的条目
    pending: tokio::sync::Mutex<HashMap<String, PendingNotify>>,
    /// 聚合派发的世代号发放器（§2.3：旧定时器不得提前派发新一代条目）
    notify_seq: std::sync::atomic::AtomicU64,
    /// 已处理事件 id 的环形窗口：实时投递与启动补投可能送来同一条事件
    /// （hook POST 超时后落盘、daemon 稍后又收下同一 id），去重避免重复通知。
    /// **持久化**（§2.10）：新见到的事件 id 落盘到 seen-ids.jsonl，跨 daemon 重启
    /// 仍然判重——「POST 超时但 daemon 实际已收下 → hook 落盘 → 下次启动补投」
    /// 的重复通知正是靠它拦住的（至少一次投递 + 本窗口去重）
    recent_ids: Mutex<RecentIds>,
    /// 最近一次「同 agent 同类同会话」通知的落点时刻。同一状态跃迁被两条
    /// 独立通道各报一次时（如 WorkBuddy 轮询的撕裂快照把同一终态报两遍，
    /// 两次事件 id 不同、id 去重拦不住），在短窗口内压制第二条。
    /// 用 `Instant`（单调钟）度量窗口流逝（§1.7）：墙钟被 NTP 前跳/回拨会让
    /// 6s 窗变成长期压制的通知黑洞。跨进程事件时间仍使用墙钟，
    /// 本窗口只衡量进程内流逝时间。
    recent_notified: Mutex<HashMap<String, Instant>>,
    /// 会话快照最近一次推送时刻（§4.4 限频）：纯 last_activity/计数变化的推送
    /// 节流到 ≥500ms 一次；相位跃迁/建档/摘档立即推（见 should_push_snapshot）
    snapshot_pushed: Mutex<Option<Instant>>,
}

/// 固定容量的 id 去重窗口（FIFO 淘汰），带**持久化**（§2.10）。
///
/// 为什么必须落盘：POST 超时但 daemon 实际已收下 → hook 把同一事件落盘 →
/// 下次 daemon 启动补投——内存窗口一重启就清空，同一事件会通知两次。
/// 新见到的事件 id 追加到 `seen-ids.jsonl`（单次 write_all 一行），重启加载后
/// 旧 id 照常判重。文件自身有界：>256KB 就裁到 CAP 行、启动时同样裁到 CAP 行。
#[derive(Default)]
pub struct RecentIds {
    set: std::collections::HashSet<String>,
    order: VecDeque<String>,
    /// 持久化路径；None = 纯内存（测试 / 配置目录不可用）
    path: Option<std::path::PathBuf>,
}

impl RecentIds {
    const CAP: usize = 2048;
    /// 持久化文件的大小上限：超过就裁到 CAP 行（约 2048 × 40B ≈ 80KB，256KB 留足余量）
    const LOG_MAX_BYTES: u64 = 256 * 1024;

    /// 从 `seen-ids.jsonl` 加载（文件不存在 = 空窗口）。启动时裁到 CAP 行。
    pub fn load(path: std::path::PathBuf) -> Self {
        let mut ids = Self { path: Some(path.clone()), ..Default::default() };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return ids;
        };
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        // 启动即裁到 CAP 行（内存窗口只有 CAP，留着更长的历史只是白占磁盘）
        let start = lines.len().saturating_sub(Self::CAP);
        for l in &lines[start..] {
            ids.insert(l.to_string());
        }
        if start > 0 {
            ids.rewrite_log(&lines[start..]);
        }
        ids
    }

    fn insert(&mut self, id: String) {
        if self.set.contains(&id) {
            return;
        }
        self.set.insert(id.clone());
        self.order.push_back(id);
        while self.order.len() > Self::CAP {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
    }

    /// 首次见到返回 false；重复事件返回 true。
    /// `persist`：本类事件值不值得跨重启判重（心跳/工具收尾时效为零，不落盘）。
    fn seen(&mut self, id: &str, persist: bool) -> bool {
        if self.set.contains(id) {
            return true;
        }
        self.insert(id.to_string());
        if persist {
            self.append_log(id);
        }
        false
    }

    /// 新 id 追加一行：**单次 write_all**（append 模式原子追加，行不会被并发写交错拼坏）。
    /// 文件明显超量时裁到 CAP 行（读-改-写的窗口极小：只在超量后触发）。
    fn append_log(&mut self, id: &str) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        {
            use std::io::Write;
            let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) else {
                return;
            };
            let _ = f.write_all(format!("{id}\n").as_bytes());
        }
        if std::fs::metadata(path).map(|m| m.len() > Self::LOG_MAX_BYTES).unwrap_or(false) {
            if let Ok(text) = std::fs::read_to_string(path) {
                let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                let start = lines.len().saturating_sub(Self::CAP);
                self.rewrite_log(&lines[start..]);
            }
        }
    }

    /// 把日志文件整体重写成给定行（tmp+rename，读者永远看不到半写文件）。
    /// 失败只吞掉：持久化是去重的增强，不该反过来打断事件管道。
    fn rewrite_log(&self, lines: &[&str]) {
        let Some(path) = &self.path else { return };
        let tmp = path.with_extension("jsonl.trim-tmp");
        let body = lines.join("\n") + "\n";
        if std::fs::write(&tmp, body).is_ok() {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// 启动自检的一条故障或信息提示：`agent` 是 kind_id（用于用户处理后精确清除），
/// `message` 是给用户看的整句文案（UI 直接展示）。
#[derive(Debug, Clone)]
pub struct StartupWarning {
    pub agent: String,
    pub message: String,
    /// 已成功完成更新后的操作提醒，不表示接入故障。
    pub informational: bool,
}

/// 入队时的推送渠道快照：只记录当时已启用且地址非空的渠道配置。
/// 派发时与当前配置比对——窗口期内关闭、改地址/方法/模板，或原本关闭后来才开启的渠道，
/// 一律不接收这条旧通知，避免隐私串发到新接收方。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BoundChannels {
    bark: Option<bark_core::config::BarkChannelConfig>,
    webhook: Option<bark_core::config::WebhookChannelConfig>,
}

impl BoundChannels {
    fn capture(channels: &bark_core::ChannelsConfig) -> Self {
        Self {
            bark: channels.bark.clone().filter(|c| c.enabled && !c.url.trim().is_empty()),
            webhook: channels.webhook.clone().filter(|c| c.enabled && !c.url.trim().is_empty()),
        }
    }
}

/// 将新事件合入已有 pending 或按新渠道快照重建条目。
/// 返回 `true` 表示写入了新一代条目（需要起新定时器）；`false` 表示并入了同快照旧条目。
/// 当聚合窗口内渠道配置发生变化时，绝不把新事件并入旧快照——否则派发时会把新事件连同旧事件一起丢弃。
fn merge_or_replace_pending(
    pending: &mut HashMap<String, PendingNotify>,
    key: &str,
    notification: Notification,
    seq: u64,
    bound: BoundChannels,
) -> bool {
    if let Some(p) = pending.get_mut(key) {
        if p.bound == bound {
            p.merged += 1;
            return false;
        }
    }
    pending.insert(key.to_string(), PendingNotify { notification, merged: 0, seq, bound });
    true
}

/// 聚合窗内的一条待发通知。
///
/// `seq` 是派发世代号（§2.3）：条目由哪一代定时器负责派发，就带那一代的编号。
/// 旧定时器 sleep 到期与 `pending.lock()` 之间若被插入了新一代条目，旧任务
/// remove 后校验 seq 不符就把条目放回——否则新条目会被提前派发（聚合窗被截断），
/// 新定时器 remove 到 None 空转。
struct PendingNotify {
    notification: Notification,
    merged: u32,
    seq: u64,
    bound: BoundChannels,
}

impl AppState {
    #[cfg(test)]
    pub fn new(config: BarkConfig, config_path: std::path::PathBuf) -> Arc<Self> {
        Self::new_with_config_error(config, config_path, None)
    }

    /// 带启动配置错误构造状态：配置损坏时不得按默认配置开启用量库/采集，
    /// 避免原本已关闭用量统计的用户在配置损坏后被动扫描本机历史。
    pub fn new_with_config_error(
        config: BarkConfig,
        config_path: std::path::PathBuf,
        config_error: Option<String>,
    ) -> Arc<Self> {
        let server_port = config.server.port;
        let server_token = config.server.token.clone();
        let lang = config.language.resolve();
        // id 去重窗口从 seen-ids.jsonl 恢复（§2.10）：跨 daemon 重启的重复通知靠它拦。
        // 加载失败/目录不可用只降级为纯内存窗口，不挡启动。
        let recent_ids = bark_core::BarkConfig::dir()
            .map(|d| RecentIds::load(d.join("seen-ids.jsonl")))
            .unwrap_or_default();
        let usage_path = bark_core::BarkConfig::dir()
            .map(|d| d.join("usage.sqlite3"))
            .unwrap_or_else(|_| std::env::temp_dir().join("agent-bark-usage.sqlite3"));
        let usage = crate::usage_store::UsageStore::new(usage_path);
        usage.set_enabled(config_error.is_none() && config.token_monitor.enabled);
        Arc::new(Self {
            config: RwLock::new(config),
            config_path,
            usage,
            usage_thread: Mutex::new(None),
            lang: RwLock::new(lang),
            config_write: Mutex::new(()),
            config_error: Mutex::new(config_error),
            startup_warnings: Mutex::new(Vec::new()),
            server_error: Mutex::new(None),
            server_port,
            server_token,
            history: Mutex::new(VecDeque::with_capacity(HISTORY_CAP)),
            active_sessions: Mutex::new(HashMap::new()),
            dismissed_sessions: Mutex::new(HashMap::new()),
            recent_finished: Mutex::new(HashMap::new()),
            codex_turns: Mutex::new(crate::codex_watch::Turns::default()),
            antigravity_waits: Mutex::new(crate::antigravity_watch::Waits::default()),
            watchers: Mutex::new(HashMap::new()),
            muted: std::sync::atomic::AtomicBool::new(false),
            audio_hold_until: Mutex::new(None),
            sound_last_played: Mutex::new(HashMap::new()),
            last_sound_skip: Mutex::new(None),
            widget_reveal_pending: std::sync::atomic::AtomicBool::new(false),
            glow: Mutex::new(GlowState::Idle),
            glow_preview: Mutex::new(None),
            pending: tokio::sync::Mutex::new(HashMap::new()),
            notify_seq: std::sync::atomic::AtomicU64::new(0),
            recent_ids: Mutex::new(recent_ids),
            recent_notified: Mutex::new(HashMap::new()),
            snapshot_pushed: Mutex::new(None),
        })
    }

    /// 事件 id 去重：返回 true 表示这条事件此前已处理过（应跳过）。
    /// 新见到的**非心跳类**事件 id 持久化（心跳/工具收尾时效为零，不值跨重启判重）。
    pub fn mark_seen(&self, event: &NormalizedEvent) -> bool {
        lock(&self.recent_ids).seen(&event.id, persist_seen(event.kind))
    }

    /// 下一个聚合派发世代号（§2.3）
    fn next_notify_seq(&self) -> u64 {
        self.notify_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    /// 运行中的事件服务器是否还在用启动时的 port/token（用户改了配置但未重启）
    pub fn restart_required(&self) -> bool {
        let cfg = read(&self.config);
        cfg.server.port != self.server_port || cfg.server.token != self.server_token
    }

    /// 当前界面语言（推送标题、错误提示等 Rust 侧文案的取词依据）
    pub fn lang(&self) -> bark_core::Lang {
        *read(&self.lang)
    }

    /// 切换静音，返回切换后的状态
    pub fn toggle_mute(&self) -> bool {
        use std::sync::atomic::Ordering;
        // fetch_not 原子取反并返回旧值；取反即新状态。
        // （不能用 swap(true)：那会让开关永远停在「静音」，再也无法取消）
        let prev = self.muted.fetch_not(Ordering::Relaxed);
        !prev
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 当前提示音音量（0.0~1.0）。测试按钮与判定层共用，避免两处各算一遍百分比。
    pub fn sound_volume(&self) -> f32 {
        f32::from(read(&self.config).notify.volume.min(100)) / 100.0
    }

    /// 「声音」页点测试：开一个 [`SOUND_PREVIEW_WINDOW`] 的保活窗口。
    ///
    /// 测试不建立会话，按正常门控保活永远是冷的——每点一次都要重开流、重新垫预缓冲。
    /// 开窗后第一次仍按冷路径（设备要醒），之后几次直接插队，听到的就和真实会话中一样。
    /// 反复点会顺延；过期后由编排循环在下一轮（≤5s）把设备放睡。
    pub fn hold_sound_preview(&self) {
        self.hold_audio(SOUND_PREVIEW_WINDOW);
    }

    /// 把「设备保持醒着」的截止时刻推到 `now + window`（只延后，不提前）。
    ///
    /// 两个调用点：真实事件要响之前先叫醒设备（[`SOUND_PLAY_WINDOW`]），
    /// 以及设置页点测试（[`SOUND_PREVIEW_WINDOW`]）。合用一个字段取较晚者，
    /// 避免「事件把窗推短、测试把窗推长」互相覆盖。
    ///
    /// 为什么需要这个窗：事件里通常紧跟着发 `keepalive_set(true)`，而编排循环
    /// 每 5s 会按「有没有会话」重算一次——冷启动收到终态事件时可能算出 false，
    /// 把刚开的流 drop 掉，正在播的预缓冲+音效就被切断了。
    pub fn hold_audio(&self, window: std::time::Duration) {
        let until = Instant::now() + window;
        let mut cur = lock(&self.audio_hold_until);
        if cur.map_or(true, |t| t < until) {
            *cur = Some(until);
        }
    }

    /// 音频保持窗是否仍然有效
    pub fn audio_hold_active(&self) -> bool {
        preview_active(*lock(&self.audio_hold_until), Instant::now())
    }

    /// 最近一次「该响却没响」的原因（诊断页展示）
    pub fn last_sound_skip(&self) -> Option<SoundSkipNote> {
        lock(&self.last_sound_skip).clone()
    }

    pub fn config_error(&self) -> Option<String> {
        lock(&self.config_error).clone()
    }

    pub fn set_server_error(&self, err: Option<String>) {
        *lock(&self.server_error) = err;
    }

    pub fn server_error(&self) -> Option<String> {
        lock(&self.server_error).clone()
    }

    /// 记录启动自检的故障与操作提醒（空列表 = 无待展示信息）
    pub fn set_startup_warnings(&self, warnings: Vec<StartupWarning>) {
        *lock(&self.startup_warnings) = warnings;
    }

    /// 给 UI 的告警文案（前端只需要字符串列表）
    pub fn startup_warnings(&self) -> Vec<String> {
        lock(&self.startup_warnings)
            .iter()
            .filter(|w| !w.informational)
            .map(|w| w.message.clone())
            .collect()
    }

    pub fn startup_notices(&self) -> Vec<String> {
        lock(&self.startup_warnings)
            .iter()
            .filter(|w| w.informational)
            .map(|w| w.message.clone())
            .collect()
    }

    /// 清掉某个 agent 的启动告警：用户按横幅提示处理过之后（重新开启接入 / 关掉接入），
    /// 那条告警就已经过时了，留着会让人以为修复没生效（要等下次重启才消失）。
    pub fn clear_startup_warnings(&self, agent: &str) {
        lock(&self.startup_warnings).retain(|w| w.agent != agent);
    }

    /// 清空事件历史（UI 的「清空显示」）：`None` 清空全部，`Some(kind)` 只清该类型
    /// （对应「清空当前筛选」，不误删其他类型）。返回**实际被删掉的事件 id**。
    ///
    /// 为什么必须清后端这份：`list_events` 读的就是它，而事件流页每次挂载都会拉一遍
    /// 历史补齐，只清前端内存里的副本，切走菜单再切回来被清掉的事件会整批复活（旧 bug）。
    /// 历史是只给界面看的环形缓冲（通知、状态机、去重窗口都不读它），删除无副作用。
    ///
    /// 返回 id 而不是条数：前端要按「后端确实删了哪些」来删本地副本。按「点击瞬间的
    /// 本地快照」删会出现两种反向不一致——清空请求在途时新到的事件后端没删、本地却删了
    /// （重挂载又冒出来），或是后端删了、本地还留着（切页面前一直显示幽灵事件）。
    pub fn clear_history(&self, kind: Option<EventKind>) -> Vec<String> {
        let mut history = lock(&self.history);
        let mut cleared = Vec::new();
        match kind {
            Some(k) => {
                let mut kept = VecDeque::with_capacity(history.len());
                for e in history.drain(..) {
                    if e.kind == k {
                        cleared.push(e.id);
                    } else {
                        kept.push_back(e);
                    }
                }
                *history = kept;
            }
            None => cleared.extend(history.drain(..).map(|e| e.id)),
        }
        cleared
    }
}

// ---------------------------------------------------------------------------
// std 锁统一中毒恢复（B11）：通知/配置路径上一处 panic 不应让全局状态从此不可用，
// 保持原有行为、吞掉中毒标记即可。
// ---------------------------------------------------------------------------
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub(crate) fn read<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(|p| p.into_inner())
}

pub(crate) fn write<T>(l: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(|p| p.into_inner())
}

/// 事件管道主循环
pub async fn run_pipeline(mut rx: mpsc::Receiver<NormalizedEvent>, app: AppHandle, state: Arc<AppState>) {
    while let Some(mut event) = rx.recv().await {
        event.completion_deferred = false;
        // 0. 事件去重：同一条事件可能既被实时投递又被启动补投（hook 超时后落盘）。
        //    重复处理会让历史和通知都出现两条。
        if state.mark_seen(&event) {
            tracing::debug!(id = %event.id, "duplicate event, skip");
            continue;
        }

        // 0.25 已关闭接入的 agent：磁盘上的 hook / 插件登记已被回收，但宿主进程里
        //      已加载的那份可能还在跑（插件型尤其明显——DSH 重启前插件仍在内存里 POST）。
        //      这类事件仍进历史与前端事件流（看得见残留，便于排查），但不进状态机、
        //      不亮流光、不通知：开关关掉之后就不该再收到这个 agent 的通知。
        //      判定用 agent_disabled（**显式**关闭）而不是 !agent_enabled：后者对
        //      从未写进配置的 agent 也返回 false，会把本该正常上报的事件误杀。
        if read(&state.config).agent_disabled(&event.agent) {
            tracing::debug!(agent = %event.agent, "agent integration disabled, skip state/notify");
            // 顺手摘掉该 agent 残留的「运行中」条目（含流光善后）：它的终态事件从此
            // 被丢弃，否则面板会一直挂着一条永远不会结束的会话。
            // 善后口径与「关闭开关时的即时清理」共用，见 drop_agent_sessions_and_sync。
            drop_agent_sessions_and_sync(&app, &state, &event.agent);
            publish_event(&state, &app, &event);
            continue;
        }

        // 0.3 空 session_id 的事件不进状态机/glow/音效/通知聚合，只入历史与事件流：
        //     stdin 超时的空 payload 照样能 normalize 出事件（§2.11），session_key 会
        //     建出 `"agent|"` 幻影会话并留下无主光效。幻影会话没有任何
        //     展示价值，但事件本身要留痕（排查「hook 超时」要用）。
        if skips_state_machine(&event) {
            tracing::debug!(agent = %event.agent, "empty session_id, publish only");
            publish_event(&state, &app, &event);
            continue;
        }

        // 本地证据源（Codex rollout / Qoder transcript 补出来的终态）的入口门：
        // 回合身份与「是否仍属于当前会话」由 evidence 注册表里各 watcher 自己声明的
        // 判据决定。状态机不认识具体 agent；普通 hook / 监控型事件直接放行。
        if !crate::evidence::admit(&state, &event) {
            continue;
        }

        // 0.5 会话实时状态：所有事件（含心跳）都参与推导，变化即推送前端快照。
        //     陈旧补投（时间戳老过补投有效期）不进状态表——它声称的任何状态都已过时。
        let preserve_wait = crate::evidence::preserve_wait(&state, &event);
        let stale = is_stale_replay(&event);
        let (suppressed_echo, phase_changed, deferred) = {
            let mut sessions = lock(&state.active_sessions);
            let mut finished = lock(&state.recent_finished);
            if event.cwd.is_empty() {
                let source_key = event.parent_session_id.as_ref()
                    .map(|parent| session_key(&event.agent, parent))
                    .unwrap_or_else(|| session_key(&event.agent, &event.session_id));
                if let Some(source) = sessions.get(&source_key) {
                    event.cwd = source.cwd.clone();
                    event.project = source.project.clone();
                }
            }
            if event.kind == EventKind::RunCompleted && event.message.is_empty() {
                if let Some(s) = sessions.get(&session_key(&event.agent, &event.session_id)) {
                    event.message = s.lifecycle.candidate_message.clone();
                }
            }
            let delta = if suppress_dismissed(&mut lock(&state.dismissed_sessions), &event) {
                SessionDelta { suppressed_echo: true, ..Default::default() }
            } else {
                apply_session_event_with_wait(&mut sessions, &mut finished, &event, stale, preserve_wait)
            };
            // 子代理事件声明了血缘（parent_session_id）→ 存活心跳向祖先递归传播：
            // 子代理干活期间父会话没有任何自己的事件（实测 DSH `Agent` 工具单次可跑
            // 27 分钟），传播可让父行的最后活动反映后代进展。陈旧补投不算存活
            // ——它只证明事件时刻活着，与 stale 不进状态表同口径。
            if !stale {
                if let Some(parent) = &event.parent_session_id {
                    touch_ancestors_at(
                        &mut sessions,
                        session_key(&event.agent, parent),
                        event.timestamp,
                    );
                }
            }
            if delta.changed {
                let snapshot = sessions_snapshot(&sessions);
                drop(sessions);
                // 快照限频（§4.4）：一回合上百条心跳都只刷 last_activity/计数，
                // 全量快照每条一推纯属浪费 IPC；相位跃迁/建档/摘档（urgent）立即推
                if should_push_snapshot(&state.snapshot_pushed, delta.urgent) {
                    let _ = app.emit("bark://sessions", &snapshot);
                }
            }
            (delta.suppressed_echo, delta.phase_changed, delta.deferred)
        };
        event.completion_deferred = deferred || (suppressed_echo && event.kind == EventKind::RunCompleted);
        if deferred {
            crate::glow::sync_task_state(&app, &state);
        }
        // 新运行/暂扣会取消尚在聚合窗口内的旧完成提醒。
        if deferred || (!suppressed_echo && matches!(event.kind, EventKind::Activity | EventKind::RunFailed | EventKind::RunAborted)) {
            let key = format!("{}|run_completed|{}", event.agent, event.session_id);
            state.pending.lock().await.remove(&key);
        }
        // 0.6 屏幕边缘流光：会话表已更新完，据此推导颜色。
        //     放在锁外——内部可能要建窗口（会派发到主线程）。
        //     终态回声（如上文 Stop 之后紧跟的 SessionEnd）不改状态表，也不该改流光，
        //     否则正常回合的完成色会被迟到事件覆盖。
        //     陈旧补投（stale）不驱动 glow/音效（§1.6）：它声称的状态早已过时，
        //     照常驱动会「开局红光 + 失败音」；历史与通知保留（离线兜底的本意）。
        if !deferred && should_drive_glow(stale, suppressed_echo) {
            crate::glow::update_from_event(&app, &state, &event);
            // 状态音效：判定全部交给 sound_policy::decide（子代理、相位、静音、
            // 免打扰、未配置、节流都在那里），这里只取状态、落节流时刻、丢后台播放。
            play_event_sound(&state, &event, phase_changed);
        }

        // 心跳与工具收尾不入历史不入事件流：一个回合可达多次，会把 500 条容量的
        // 历史全部冲掉（它们的价值只在实时状态，上面已经消费完了）
        if matches!(event.kind, EventKind::Activity | EventKind::ToolFinished) {
            continue;
        }

        // 1. 历史与前端流（不受任何规则影响）
        publish_event(&state, &app, &event);

        // 2. 回合刚结束的空闲回声不通知：「任务完成」的通知已经覆盖了它，
        //    再来一条「等待输入」纯属噪音（事件本身仍入历史与前端事件流）
        if suppressed_echo || deferred {
            continue;
        }

        // 3. SessionStart 不通知
        if !event.kind.should_notify() {
            continue;
        }

        // 4. 子代理事件一律不通知：一个任务被拆成十几个子代理会刷屏
        //    （原为 rules.notify_subagents 开关，已下线——没人需要给子代理开通知）
        if event.is_subagent {
            tracing::debug!(agent = %event.agent, "subagent event, skip notify");
            continue;
        }

        // 5. 免打扰 + 入队时绑定渠道快照（窗口期内切换/新开的渠道不得收到旧通知）
        let (quiet, window_ms, bound) = {
            let cfg = read(&state.config);
            (
                in_quiet_hours(&cfg.rules.quiet_hours),
                cfg.rules.aggregate_window_ms,
                BoundChannels::capture(&cfg.channels),
            )
        };
        if quiet {
            tracing::info!(agent = %event.agent, "quiet hours, skip notify");
            continue;
        }

        // 6. 聚合窗口 + 6.5 短窗口去重（§1.4 统一语义，不再互相架空）：
        //    - 同 agent + 同事件类型 + **同会话**才有共同的聚合键（不带 session 维度会把
        //      「两个会话都完成了」压成一条，丢掉一个结果）；
        //    - 聚合窗内已有同 key 的 pending 条目 → **合并计数**（`合并了 N 条同类事件`），
        //      不丢事件——旧实现在 6s 窗内直接 `continue`，把真实新事件整条吞掉，
        //      且 merged 计数在默认配置下永远走不到；
        //    - 仅**监控型 agent**（轮询撕裂快照会把同一状态跃迁报两遍，两次 id 不同、
        //      id 去重拦不住）在「无 pending 条目 + 6s 内同 key 已通知」时整条压制；
        //    - hook 型 agent 不受 6s 窗压制：id 去重 + 聚合窗已覆盖它们，快速追问两回合
        //      各自完成的两条真实终态必须都通知到（第二条进新聚合窗）。
        let key = format!("{}|{}|{}", event.agent, kind_name(&event.kind), event.session_id);
        let is_watch = is_watch_agent(&event.agent);
        let recently_notified = {
            let mut recent = lock(&state.recent_notified);
            recent_notified(&mut recent, &key)
        };
        let notification = Notification {
            title: event.notify_title(state.lang()),
            body: event.notify_body(),
            event: event.kind,
            agent: event.agent.clone(),
            project: event.project.clone(),
        };
        let seq = state.next_notify_seq();
        {
            let mut pending = state.pending.lock().await;
            let has_pending = pending.contains_key(&key);
            match notify_action(is_watch, has_pending, recently_notified) {
                NotifyAction::Suppress => {
                    tracing::debug!(key = %key, "watch 型撕裂快照重复，压制");
                    continue;
                }
                NotifyAction::Merge => {
                    // 记录保持：每次落点都刷新（压制只对 watch 型生效，见 notify_action）
                    lock(&state.recent_notified).insert(key.clone(), Instant::now());
                    // 渠道配置未变 → 并入旧条目；若等待期内切过渠道 → 用新快照重建条目并起新定时器
                    if !merge_or_replace_pending(&mut pending, &key, notification, seq, bound) {
                        continue;
                    }
                }
                NotifyAction::Enqueue => {
                    lock(&state.recent_notified).insert(key.clone(), Instant::now());
                    pending.insert(key.clone(), PendingNotify { notification, merged: 0, seq, bound });
                }
            }
        }
        let completion_session = (event.kind == EventKind::RunCompleted)
            .then(|| session_key(&event.agent, &event.session_id));
        let state2 = state.clone();
        tokio::spawn(async move {
            // 窗口夹取：load() 已夹过一次，这里再兜一道（防手改配置绕过）
            let window_ms = window_ms.clamp(1, bark_core::MAX_AGGREGATE_WINDOW_MS);
            tokio::time::sleep(std::time::Duration::from_millis(window_ms)).await;
            // B10：先在小作用域取出并释放锁，再 await dispatch——
            // 持 tokio Mutex guard 跨 await 会把整个聚合表锁死在 dispatch 期间。
            let p = {
                let mut pending = state2.pending.lock().await;
                claim_pending(&mut pending, &key, seq)
            };
            if let Some(mut p) = p {
                if completion_session.as_ref().is_some_and(|key| lock(&state2.active_sessions).contains_key(key)) {
                    return; // 聚合窗口内恢复运行，旧完成不再可派发。
                }
                if p.merged > 0 {
                    p.notification.body = append_merged_note(p.notification.body, p.merged, state2.lang());
                }
                dispatch(&state2, &p.notification, &p.bound).await;
            }
        });
    }
}

// ---------------------------------------------------------------------------
// 通知聚合/去重的纯决策（§1.4、§2.3）：抽出来直接钉死语义，管道只做搬运
// ---------------------------------------------------------------------------

/// 聚合窗内同 key 事件的处置
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotifyAction {
    /// 合并进已有 pending 条目（`merged += 1`，不丢事件）
    Merge,
    /// 整条压制（仅限监控型 agent 的撕裂快照重复，见 [`notify_action`]）
    Suppress,
    /// 进新聚合窗
    Enqueue,
}

/// 聚合/去重的统一决策（纯函数）。
///
/// - 已有 pending 条目 → `Merge`：**命中聚合窗就合并计数**，绝不整条丢弃——
///   旧实现把 6s 压制窗判在聚合窗之前且判中即丢，快速追问两回合的真实终态
///   （T0+2s / T0+4s）会被整条吞掉，且「合并了 N 条」文案在默认配置下永不出现；
/// - 仅**监控型 agent**（`AdapterMode::Watch`，轮询撕裂快照会把同一状态跃迁报两遍、
///   两次 id 不同）在无 pending 且短窗内已通知过时才 `Suppress`；
/// - hook 型 agent 不被 6s 窗压制：id 去重 + 聚合窗已覆盖它们，
///   窗外 2s 的第二条真实事件必须进新聚合窗照常通知。
fn notify_action(is_watch: bool, has_pending: bool, recently_notified: bool) -> NotifyAction {
    if has_pending {
        NotifyAction::Merge
    } else if is_watch && recently_notified {
        NotifyAction::Suppress
    } else {
        NotifyAction::Enqueue
    }
}

/// 该 agent 是不是监控型（轮询/推断式 adapter）。
/// 未知 agent（配置里残留的旧 id）按 hook 型对待：宁可多通知一条，不做撕裂快照压制。
fn is_watch_agent(agent: &str) -> bool {
    AgentKind::from_id(agent).is_some_and(|k| k.mode() == AdapterMode::Watch)
}

/// 撕裂快照去重的短窗口（略大于 watch 轮询间隔，见 [`recent_notified`]）
const NOTIFY_DUP_SUPPRESS: std::time::Duration = std::time::Duration::from_millis(6000);

/// 「同 key 在短窗口内已通知过」判定 + 顺手清过期条目（§1.4）。
///
/// 窗口用 `Instant` 单调钟（§1.7）：墙钟被 NTP 前跳/回拨时，`i64` 差值口径会把
/// 压制窗拉成永久通知黑洞（回拨后 `now - t` 恒小于窗、条目永不过期）。
/// 判定不刷新条目时间戳：窗口从上一次**落点**起算。
fn recent_notified(recent: &mut HashMap<String, Instant>, key: &str) -> bool {
    recent.retain(|_, t| t.elapsed() < NOTIFY_DUP_SUPPRESS);
    recent.contains_key(key)
}

/// 「合并了 N 条同类事件」的附注（纯函数，便于测试钉死文案）
fn append_merged_note(body: String, merged: u32, lang: bark_core::Lang) -> String {
    format!("{body}{}", lang.merged_note(merged))
}

/// 认领聚合条目：**seq 对得上**（还是自己派发的那一代）才移除返回；否则把条目
/// 原样放回并返回 None——新代条目属于更晚的事件，旧定时器无权提前派发它
/// （那会把新事件的聚合窗截断，新定时器又 remove 到 None 空转）。
fn claim_pending(
    pending: &mut HashMap<String, PendingNotify>,
    key: &str,
    seq: u64,
) -> Option<PendingNotify> {
    let p = pending.remove(key)?;
    if p.seq == seq {
        Some(p)
    } else {
        pending.insert(key.to_string(), p);
        None
    }
}

/// 本次事件是否驱动 glow/音效（纯函数，§1.6）。
///
/// 陈旧补投（stale）**不驱动**：它声称的状态早已过时，照常驱动会「开局红光 + 失败音」
/// （启动补投一条 40 分钟前的 RunFailed 即复现）；历史与通知保留（离线兜底的本意）。
/// 终态回声不重复触发光效。
fn should_drive_glow(stale: bool, suppressed_echo: bool) -> bool {
    !stale && !suppressed_echo
}

/// 空 session_id 的事件只入历史与事件流（§2.11）：stdin 超时的空 payload 照样
/// normalize 出事件，进状态机会建出 `"agent|"` 幻影会话并点亮无主光效。
fn skips_state_machine(ev: &NormalizedEvent) -> bool {
    ev.session_id.trim().is_empty()
}

/// 该事件 id 是否值得跨重启判重（§2.10）。心跳/工具收尾一轮可达多次、时效为零，
/// 落盘只会把 seen-ids 冲爆——它们的重复由内存窗口就够（实时路径唯一来源）。
fn persist_seen(kind: EventKind) -> bool {
    !matches!(kind, EventKind::Activity | EventKind::ToolFinished)
}

/// 快照推送限频（§4.4，纯逻辑）：纯 last_activity/计数变化的推送至少间隔 500ms；
/// 相位跃迁/建档/摘档（`urgent`）立即推。窗口用 `Instant`（单调钟），
/// 墙钟跳变不会把限频窗拉长成「永不推送」。
fn should_push_snapshot(last: &Mutex<Option<Instant>>, urgent: bool) -> bool {
    const SNAPSHOT_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
    let mut last = lock(last);
    if !urgent && last.is_some_and(|t| t.elapsed() < SNAPSHOT_MIN_INTERVAL) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

/// 推送闸门（纯函数，§2.5）：静音与**派发时刻**的免打扰都拦下推送。
/// 免打扰必须在 dispatch 时复查——入聚合窗时还没到免打扰、到点已经免打扰的
/// 通知不该照常推出去（音效路径一直有这道复查，推送渠道补齐同口径）。
fn dispatch_gate(muted: bool, quiet_now: bool) -> bool {
    !muted && !quiet_now
}

/// 这条状态音此刻是否该响（纯函数，便于测试）。
///
/// 只有思考音需要跃迁门：它与保活心跳共用同一种事件载体（无工具名的
/// Activity）——监控型 adapter（WorkBuddy）运行期间每 60s 重发一条保活
/// （watch.rs 的 HEARTBEAT_EVERY_ROUNDS），不设门的话思考音每隔一个保活
/// 周期就凭空响一声（用户实测），而它与新回合在事件层面无法区分，只能靠
/// 状态表「相位没变」识别。其余状态音的事件（终态 / 打断）天然一次性，
/// 不该被这道门拦——终态会把条目摘掉，相位无从比对，门只会误杀
/// 「daemon 晚启动、终态是唯一信号」的会话。
/// 「声音」页测试按钮触发的保活窗口：30s 够连点几下把四个状态都试一遍，
/// 又不至于用户离开设置页之后还长时间占着设备。
const SOUND_PREVIEW_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// 真实事件播放前的保活窗口：要盖住「冷启动预缓冲 + 音效本身」，否则编排循环
/// 下一轮（≤5s）可能把刚开的流关掉、把正在播的声音切断。内置音效最长 1.9s，
/// 加 1s 预缓冲，10s 富余；更长的自定义文件若恰在「无会话」时播放，仍可能被切。
const SOUND_PLAY_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// 测试保活窗口判定。抽成纯函数便于单测（`Instant` 不能凭空构造，now 由调用方传入）。
fn preview_active(until: Option<Instant>, now: Instant) -> bool {
    until.is_some_and(|t| t > now)
}

/// 判定并播放这一条事件的状态音。
///
/// 判定全部交给 [`crate::sound_policy::decide`]（纯函数、可单测）：这里只做三件
/// 有状态的事——取配置/静音/免打扰、记「上一次响的时刻」（节流）、把跳过的原因
/// 留给诊断页——然后丢到后台线程播放，不阻塞事件管道。
fn play_event_sound(state: &Arc<AppState>, event: &NormalizedEvent, phase_changed: bool) {
    let (notify, quiet) = {
        let cfg = read(&state.config);
        (cfg.notify.clone(), in_quiet_hours(&cfg.rules.quiet_hours))
    };
    let now = Instant::now();
    let last = crate::sound_policy::key_for(event)
        .and_then(|k| lock(&state.sound_last_played).get(&k).copied());

    match crate::sound_policy::decide(crate::sound_policy::SoundInput {
        event,
        phase_changed,
        cfg: &notify,
        muted: state.is_muted(),
        quiet_now: quiet,
        last_played: last,
        now,
    }) {
        crate::sound_policy::Verdict::Skip(reason) => {
            tracing::debug!("状态音效未播放（{}）", reason.as_str());
            // 只留最近一条「用户真会问」的原因：子代理、相位未变这类设计内行为
            // 记下来只会把诊断长期占住（见 SkipReason::is_notable）
            if reason.is_notable() {
                *lock(&state.last_sound_skip) = Some(SoundSkipNote {
                    reason: reason.as_str().to_string(),
                    kind: kind_name(&event.kind),
                    at: chrono::Local::now().timestamp_millis(),
                });
            }
        }
        crate::sound_policy::Verdict::Play { key, source, volume } => {
            // 事件驱动唤醒：要响就先把设备叫醒，不等编排循环那 5s 轮询
            // （那段空窗里的声音只能走冷路径垫预缓冲）。「关」仍由编排循环负责
            // ——没会话 / 静音 / 免打扰时把设备放睡；这个 10s 窗保证它不会
            // 在播放途中就关。
            // 顺序有讲究：先立「保持窗」再叫醒设备。反过来的话，编排循环可能
            // 恰在这两行之间算出 wanted=false，把刚开的流关掉。
            state.hold_audio(SOUND_PLAY_WINDOW);
            bark_channels::keepalive_set(true);
            lock(&state.sound_last_played).insert(key, now);
            let (effect, custom) = match source {
                crate::sound_policy::SoundSource::Builtin(id) => (id, None),
                crate::sound_policy::SoundSource::Custom(p) => ("custom".to_string(), Some(p)),
            };
            // 只做一次 mpsc send（win/mac）或起一个进程（linux），不再是阻塞调用，
            // 所以不需要 spawn_blocking——事件管道这条线程上只多几微秒
            tracing::debug!("状态音效 {}（{}）", key.as_str(), effect);
            if let Err(e) = bark_channels::play_sound(&effect, custom.as_deref(), volume) {
                tracing::warn!("状态音效播放失败: {e:#}");
            }
        }
    }
}

/// 会话期保活编排：每 5s 把「该不该让设备醒着」重新算一遍发给音频层。
///
/// 判定本身在 [`sound_policy::wants_keepalive`]——与播放门共用同一份配置和同样的
/// 三关（总开关 / 静音 / 免打扰）。这两组条件以前各写一份，结果漏成「静音了还在
/// 占着设备」；现在只有一处。
///
/// 5s 轮询只负责「关」和「维持」：「要响」的那一刻播放路径会先发 `keepalive_set(true)`，
/// 不等这一轮（否则会话刚开始那几声全走冷路径）。
pub fn spawn_keepalive_watch(state: Arc<AppState>) {
    tauri::async_runtime::spawn(async move {
        let mut last_seen: Option<std::time::Instant> = None;
        loop {
            // 一次读锁取两个字段，避免每 5s 重复加锁
            let (notify, quiet) = {
                let cfg = read(&state.config);
                (cfg.notify.clone(), in_quiet_hours(&cfg.rules.quiet_hours))
            };
            let has = !lock(&state.active_sessions).is_empty();
            if has {
                last_seen = Some(std::time::Instant::now());
            }
            let in_grace = last_seen
                .map(|t| t.elapsed() < std::time::Duration::from_secs(30))
                .unwrap_or(false);
            let wanted = crate::sound_policy::wants_keepalive(
                crate::sound_policy::KeepAliveInput {
                    cfg: &notify,
                    muted: state.is_muted(),
                    quiet_now: quiet,
                    has_sessions: has,
                    in_grace,
                    hold: state.audio_hold_active(),
                },
            );
            bark_channels::keepalive_set(wanted);
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
}

fn kind_name(kind: &EventKind) -> String {
    serde_json::to_string(kind).unwrap_or_default().trim_matches('"').to_string()
}

/// 摘掉某个 agent 在「运行中会话」表里的全部条目（**纯表操作**，不做任何善后）。
///
/// 返回 `(表是否有变化, 表是否已空)`。**故意不对外可见**：调用方一律走
/// [`drop_agent_sessions_and_sync`]（它补上「推前端快照 + 流光善后」）——
/// 只摘表不碰流光正是「关闭接入后灯常亮」那类 bug 的入口，不给第二次机会。
/// 拆成两步是为了让「表是否被改」这一步能单独测（见 `drop_agent_sessions_matches_whole_agent_id`）。
fn drop_agent_sessions(state: &AppState, agent: &str) -> (bool, bool) {
    let mut sessions = lock(&state.active_sessions);
    let before = sessions.len();
    // key 形如 "agent|session_id"：带上分隔符前缀匹配，避免 "ds" 误伤 "dsh"
    let prefix = format!("{agent}|");
    sessions.retain(|key, _| !key.starts_with(&prefix));
    (sessions.len() != before, sessions.is_empty())
}

/// 摘掉某个 agent 的会话并完成善后：推前端快照 + 把流光重新对齐到剩余会话。
///
/// **两处调用点必须走这里，口径必须一致**：管道里「已关闭接入」的门，以及关闭开关时的
/// 即时清理。历史上后者只手写了 `drop_agent_sessions` 而漏掉流光那一步，后果是一盏
/// 熄不掉的灯：关掉最后一个在跑的 agent 接入后，它的事件从此被门丢弃（`changed` 永远
/// 为 false，再也走不到善后），后台也不再有事件能触发状态刷新——思考色 / 等待色会一直挂在屏幕上，因此关闭接入时必须同步清理显示。
///
/// 流光不区分 agent，所以摘完要按**剩余**会话重新推导，而不是只在一处分叉上处理：
/// - 表已空：当前不是终态指示（会自己过期的绿/红不受影响）时收回，免得留下僵尸色；
/// - 表非空：走 `refresh_from_sessions` 按剩余会话聚合。只做「表空才收回」是不够的——
///   被摘掉的恰好是那个等待确认的会话时，橙色得降回其余会话的思考色，
///   否则会一直挂着一条已经不存在的等待指示（下一次事件才自愈）。
pub fn drop_agent_sessions_and_sync(app: &AppHandle, state: &Arc<AppState>, agent: &str) {
    let (changed, empty) = drop_agent_sessions(state, agent);
    if !changed {
        return;
    }
    // 快照按 UI 口径取（`sessions_for_ui` 会剔除已关闭接入的 agent）：
    // 关闭开关这条路里配置已经落盘为 enabled=false，被关掉那个 agent 的残留条目
    // 不该再出现在面板上，免得「关掉了还挂在运行中」。
    let snapshot = sessions_for_ui(state);
    let _ = app.emit("bark://sessions", &snapshot);
    match glow_after_drop(empty, crate::glow::current(state).is_terminal()) {
        GlowAfterDrop::Reset => crate::glow::reset(app, state),
        GlowAfterDrop::Refresh => crate::glow::refresh_from_sessions(app, state),
        GlowAfterDrop::Keep => {}
    }
}

/// 摘完某个 agent 的会话后，流光该怎么处理（抽成纯函数便于直接测这条分叉）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlowAfterDrop {
    /// 表已空、当前不是终态：收回光效
    Reset,
    /// 表已空、当前是终态（绿/红）：保持不动，让它自己淡出
    Keep,
    /// 还有别的活跃会话：按剩余会话重新推导
    Refresh,
}

fn glow_after_drop(empty: bool, current_terminal: bool) -> GlowAfterDrop {
    if !empty {
        GlowAfterDrop::Refresh
    } else if current_terminal {
        GlowAfterDrop::Keep
    } else {
        GlowAfterDrop::Reset
    }
}

/// 事件入历史 + 推前端事件流（不受通知规则影响）。
///
/// 心跳与工具收尾不入历史也不进事件流：一个回合可达多次，会把 500 条容量的历史
/// 全部冲掉（它们的价值只在实时状态，调用方在此之前已消费完）。
fn publish_event(state: &AppState, app: &AppHandle, event: &NormalizedEvent) {
    if matches!(event.kind, EventKind::Activity | EventKind::ToolFinished) {
        return;
    }
    {
        let mut history = lock(&state.history);
        history.push_front(event.clone());
        while history.len() > HISTORY_CAP {
            history.pop_back();
        }
    }
    let _ = app.emit("bark://event", event);
}

/// 启动时对齐所有「已开启」的接入：**刷新 + 自愈**。
///
/// 为什么每次启动都重写一遍，而不是只在坏掉时修：
/// - 目标应用会整份重写自己的配置、把我们的 hook 冲掉（实测 Qoder CN 桌面应用启动时
///   连 CN IDE 自己的插件键一起冲），程序被移动/重装会让 hook 指向旧路径，patch 条目
///   或插件文件也可能被清理；只修坏掉的，会让接入在用户不再进设置页时静默死掉；
/// - 我们**生成的产物本身会随应用版本变化**（例如 DSH 插件的事件面）：只在坏掉时才写，
///   就等于「升级了 agent-bark，机器上仍是旧版插件」，用户只能手动关一次再开一次——
///   实测踩过：应用重编重启后 `plugin.js` 仍是旧模板，通知内容与事件面都没更新。
///
/// 幂等性由各 adapter 自己保证：配置文件只有内容变化才写（claude_style / opencode），
/// 生成的插件文件也是内容一致就不写（dsh / opencode），所以「什么都没变」时这里
/// 不产生任何写盘，也不换 mtime。
///
/// `ConfigUnreadable` 例外：**不能写**（写下去会把用户整份配置替换成只剩我们的条目）。
/// 曾经会把该 agent 落成未启用——实测有反例：opencode.json 是 JSONC（带注释）时
/// 我们读不了，但既有 hook 仍然有效，自动关闭等于把一条活着的接入掐死，且用户
/// 每次修好文件重启前都会被反复关闭。改为**保留开关、只告警**：UI 的「配置损坏」
/// 徽标（verify 独立上报）照常显示，用户修好文件后点一下开关即重写。
///
/// 返回需要展示给用户的告警（空 = 一切正常）。每条都带 agent id，
/// 用户处理后（重新开启/关闭该 agent）由 `clear_startup_warnings` 精确清掉。
pub fn sync_hook_integrations(state: &Arc<AppState>) -> Vec<StartupWarning> {
    let lang = state.lang();
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (port, token) = {
        let cfg = read(&state.config);
        (cfg.server.port, cfg.server.token.clone())
    };
    let register_ctx = RegisterCtx { exe_path: exe, port, token, lang };
    let mut warnings = Vec::new();

    for adapter in bark_adapters::registry::hook_adapters() {
        let id = adapter.kind().id().to_string();
        let want = {
            let cfg = read(&state.config);
            cfg.agent_enabled(&id)
        };
        if !want || !adapter.is_installed() {
            continue;
        }
        match adapter.verify(&register_ctx) {
            VerifyReport::ConfigUnreadable { path, reason } => {
                // 不能写（会覆盖用户配置），但也**不自动关闭**：配置我们读不了
                // 不代表既有 hook 已失效（JSONC 是典型），掐死活接入比留着更糟
                tracing::warn!(agent = %id, path = %path.display(), "配置无法解析，跳过对齐（保留开关）");
                warnings.push(StartupWarning {
                    agent: id.clone(),
                    informational: false,
                    message: match lang {
                        bark_core::Lang::Zh => format!(
                            "「{}」的配置无法解析（{}：{}），本次未对齐、接入开关保持原样；修好该文件后在 Agents 页点一下开关即可重写",
                            adapter.kind().display_name_lang(lang),
                            path.display(),
                            reason
                        ),
                        bark_core::Lang::En => format!(
                            "The config of \"{}\" could not be parsed ({}: {}); it was not re-aligned this run and the integration switch stays unchanged; after fixing the file, toggle the integration on the Agents page to rewrite it",
                            adapter.kind().display_name_lang(lang),
                            path.display(),
                            reason
                        ),
                    },
                });
            }
            report => match adapter.register_for_startup(&register_ctx) {
                Ok(notice) => {
                    if let Some(message) = notice {
                        warnings.push(StartupWarning {
                            agent: id.clone(), message: message.to_string(), informational: true,
                        });
                    }
                    if matches!(&report, VerifyReport::Ok) {
                        tracing::debug!(agent = %id, "启动对齐：接入已刷新");
                    } else {
                        tracing::info!(agent = %id, report = ?report, "启动对齐：接入已就地修复");
                    }
                }
                Err(e) => {
                    tracing::warn!(agent = %id, "启动对齐：接入重写失败：{e:#}");
                    warnings.push(StartupWarning {
                        agent: id.clone(),
                        informational: false,
                        message: match lang {
                            bark_core::Lang::Zh => format!(
                                "「{}」的接入已失效且自动重写失败：{e:#}；可在 Agents 页手动重新开启",
                                adapter.kind().display_name_lang(lang)
                            ),
                            bark_core::Lang::En => format!(
                                "The integration of \"{}\" is broken and the automatic rewrite failed: {e:#}; re-enable it manually on the Agents page",
                                adapter.kind().display_name_lang(lang)
                            ),
                        },
                    });
                }
            },
        }
    }
    warnings
}

// ---------------------------------------------------------------------------
// 会话实时状态机：Activity 心跳 → Thinking/ToolRunning，打断 → Waiting*，
// 终态 → 移除。纯函数，便于测试。
// ---------------------------------------------------------------------------

pub(crate) fn session_key(agent: &str, session_id: &str) -> String {
    format!("{agent}|{session_id}")
}

/// 日志活动刷新已有会话的 `last_activity`；不改相位、不建档。
/// 静默不再触发终止。真实日志活动仍供界面展示，并沿子代理血缘传播。
pub fn touch_session(state: &AppState, agent: &str, session_id: &str) {
    let mut sessions = lock(&state.active_sessions);
    touch_session_at(&mut sessions, agent, session_id, bark_core::now_millis());
}

/// `touch_session` 的纯逻辑（便于测试）：返回是否刷到了已有条目
fn touch_session_at(
    sessions: &mut HashMap<String, SessionStatus>,
    agent: &str,
    session_id: &str,
    now_ms: i64,
) -> bool {
    match sessions.get_mut(&session_key(agent, session_id)) {
        Some(s) => {
            s.last_activity = now_ms;
            true
        }
        None => false,
    }
}

/// 子代理活动向**祖先**递归传播存活心跳（纯逻辑，便于测试）。
///
/// 血缘边来自事件的 `parent_session_id`（建档时存进 [`SessionStatus::parent_key`]）：
/// 子代理干活时父会话自己没有任何事件（实测 DSH `Agent` 工具单次可跑 27 分钟、
/// 父会话静默 21 分钟），需要沿父链更新最后活动以反映后代进展。
/// 与 ZCode 日志存活的 parentSessionId 传播同一套口径。
///
/// 只刷 `last_activity`、不动相位（[`touch_session_at`] 同语义）——子代理的活动
/// 不代表父会话的等待已被解除。链在中间断掉（祖先条目已不在表里）就到此为止：
/// 再往上的祖先收不到本次心跳，属于已知残余缺口（祖先条目只会在其终态后缺席）。
fn touch_ancestors_at(
    sessions: &mut HashMap<String, SessionStatus>,
    mut parent_key: String,
    now_ms: i64,
) {
    // 深度上限防环：血缘来自外部输入（DSH 事件），出现环时宁可少刷也不死循环
    for _ in 0..16 {
        let Some(entry) = sessions.get_mut(&parent_key) else {
            return;
        };
        entry.last_activity = now_ms;
        let Some(next) = entry.parent_key.clone() else {
            return;
        };
        parent_key = next;
    }
}

/// 一次事件引起的状态表变化
#[derive(Default)]
struct SessionDelta {
    /// 状态表内容有变化（含摘档），应推前端快照
    changed: bool,
    /// 本事件是回合刚结束的「空闲回声」：状态表不动、不推送快照、不发通知
    /// （完成色照常停留淡出；事件仍入历史与前端事件流）
    suppressed_echo: bool,
    /// 会话相位真的跃迁了（建档、摘档或相位字段变化）。保活心跳只刷
    /// last_activity、相位不动，此值为 false——思考音靠它挡住监控型 adapter
    /// 周期性重发的保活心跳（见 run_pipeline 的音效门与 should_play_state_sound）。
    phase_changed: bool,
    /// 快照必须**立即**推送（相位跃迁 / 建档 / 摘档）：只有纯 last_activity、
    /// 计数刷新才允许被 should_push_snapshot 节流（§4.4）
    urgent: bool,
    deferred: bool,
}

/// 状态表快照：长任务和等待用户的会话不因静默而隐藏。
fn sessions_snapshot(sessions: &HashMap<String, SessionStatus>) -> Vec<SessionStatus> {
    let mut out: Vec<SessionStatus> = sessions
        .values()
        .cloned()
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.started_at));
    out
}

/// 「运行中会话」面板的数据源：只过滤已显式关闭接入的 agent。
///
/// 关闭接入后该 agent 可能再也不会上报（hook 型：hook 已被摘掉），等不到管道门那条事件
/// 来清表，所以这里按开关即时过滤——EventsPage 每 15s 对账一次，最迟一个周期后消失。
///
/// 过滤口径必须与事件管道门同用 `agent_disabled`（首条匹配，§2.6）：旧实现按
/// 「任一条目 !enabled」收集隐藏名单，手改出重复 kind 条目（首 true 次 false）时
/// 事件照进状态表、UI 却把会话藏掉——正是 config.rs 注释防的「自相矛盾」的镜像。
pub fn sessions_for_ui(state: &AppState) -> Vec<SessionStatus> {
    // 持 config 读锁跨过滤即可：本仓库没有「持 active_sessions 锁再取 config」的
    // 反向路径，锁序无环（config → active_sessions）
    let cfg = read(&state.config);
    let sessions = lock(&state.active_sessions);
    let mut out = sessions_snapshot(&sessions);
    out.retain(|s| !cfg.agent_disabled(&s.agent));
    out
}

/// 定时与手动共用的主动核验入口。唤醒来源监控后，证据事件走原有管道。
/// 不把静默、读取失败、未知 schema 或不支持核验解释为终止。
pub fn recheck_sessions(state: &Arc<AppState>, app: &AppHandle) {
    bark_adapters::watch::request_recheck();
    let snapshot = sessions_for_ui(state);
    let _ = app.emit("bark://sessions", &snapshot);
    crate::glow::reconcile(app, state);
}

/// 移除只影响本应用，不生成终态、不停止宿主。锁序与管道一致：sessions → dismissed。
pub async fn dismiss_session(state: &Arc<AppState>, app: &AppHandle, agent: &str, sid: &str,
    expected_started_at: i64, expected_last_activity: i64) -> Result<(), String> {
    {
        let mut sessions = lock(&state.active_sessions);
        let mut dismissed = lock(&state.dismissed_sessions);
        dismiss_session_at(&mut sessions, &mut dismissed, &session_key(agent, sid),
            expected_started_at, expected_last_activity, bark_core::now_millis(), state.lang())?;
    }
    // 已在聚合窗口内的旧提醒也不能在移除后弹出。
    let mut pending = state.pending.lock().await;
    pending.retain(|key, _| {
        let mut parts = key.splitn(3, '|');
        let owner = parts.next();
        parts.next();
        owner != Some(agent) || parts.next() != Some(sid)
    });
    drop(pending);
    let _ = app.emit("bark://sessions", sessions_for_ui(state));
    crate::glow::sync_task_state(app, state);
    Ok(())
}

fn dismiss_session_at(sessions: &mut HashMap<String, SessionStatus>, dismissed: &mut HashMap<String, i64>,
    key: &str, started_at: i64, last_activity: i64, now: i64, lang: bark_core::Lang) -> Result<(), String> {
    let Some(session) = sessions.get(key) else { return Ok(()); };
    if session.started_at != started_at || session.last_activity != last_activity {
        return Err(match lang {
            bark_core::Lang::Zh => "会话状态已更新，请查看最新状态后重试".into(),
            bark_core::Lang::En => "Session state has changed; review the latest state and retry".into(),
        });
    }
    if dismissed.len() >= 4096 && !dismissed.contains_key(key) {
        return Err(match lang {
            bark_core::Lang::Zh => "本次运行的移除记录已满，请重启应用后重试".into(),
            bark_core::Lang::En => "The removal log for this run is full; restart the app and retry".into(),
        });
    }
    sessions.remove(key);
    dismissed.insert(key.into(), now);
    crate::task_lifecycle::refresh(sessions);
    Ok(())
}

fn suppress_dismissed(dismissed: &mut HashMap<String, i64>, event: &NormalizedEvent) -> bool {
    let key = session_key(&event.agent, &event.session_id);
    let Some(at) = dismissed.get(&key) else { return false; };
    // 仅真实新活动恢复显示；库里的重复 running 状态、核验重读、保活均不恢复。
    // 「核验重读」按本地证据注册表判断，不绑定具体 agent。
    let live_activity = !event.keepalive && event.timestamp > *at
        && !crate::evidence::is_local_evidence(event)
        && (event.run.as_ref().is_some_and(|r| r.boundary == bark_core::RunBoundary::Started)
            || event.codex.as_ref().is_some_and(|c| c.is_user_prompt)
            || event.kind == EventKind::Activity);
    if live_activity {
        dismissed.remove(&key);
        false
    } else {
        // 终态也只留历史：移除是显示操作，不应补放完成/失败特效。
        true
    }
}

fn apply_session_event_with_wait(sessions: &mut HashMap<String, SessionStatus>, finished: &mut HashMap<String, i64>,
    event: &NormalizedEvent, stale: bool, preserve_wait: bool) -> SessionDelta {
    let key = session_key(&event.agent, &event.session_id);
    let previous = sessions.get(&key).map(|s| s.phase.clone());
    let mut delta = apply_session_event_inner(sessions, finished, event, stale);
    if preserve_wait && !stale {
        if let Some(s) = sessions.get_mut(&key) {
            s.phase = match previous {
                Some(SessionPhase::WaitingInput) => SessionPhase::WaitingInput,
                _ => SessionPhase::WaitingPermission,
            };
            delta.phase_changed = previous != Some(s.phase.clone());
        }
    }
    delta
}

/// 心跳/打断/终态事件 → 状态表跃迁。返回 true 表示状态表有变化（应推送前端）。
///
/// 心跳语义按 tool_name 是否存在区分：
/// - 无 tool_name（UserPromptSubmit）→ 新回合：Thinking，重置 started_at，记 prompt；
/// - 有 tool_name（PreToolUse）→ ToolRunning，累计 tool_calls。
/// 终态（RunCompleted/RunFailed/RunAborted）移除条目；SessionStart 不建条目（会话建立≠在跑）。
/// 工具失败（ToolFailed）当心跳：会话留在表里、相位回落 Thinking（工具级失败，
/// agent 会自行重试——它不是终态）。
/// 真实工具收尾（ToolFinished 且非 keepalive）令相位回落 Thinking。它是**等待状态解除的
/// 第一信号**——答完提问 / 批完权限之后到下一个工具开始之间的唯一事件，
/// 没有它「等待输入/等待确认」会一直卡到下一个 PreToolUse（实测 ZCode）。
/// keepalive 只更新时间与血缘信息，不改变相位。
///
/// 打断（PermissionRequired/InputRequired）分两种情形：
/// - 会话有条目 → 回合进行中被打断，置 Waiting 相位；
/// - 会话无条目 → 可能是 agent 不发心跳（Claude Code 系，打断是唯一信号，必须建档），
///   也可能是「空闲回声」：agent 发心跳（如 TraeCode），Stop 后紧跟一条 Notification。
///   两者用行为特征区分——只有 `finished` 里记录了「该会话刚因终态移除过条目」
///   （= 它会发心跳且刚才真的在跑、现已结束），宽限窗内的打断才判定为回声：
///   不建档、不通知，否则完成色会被误压成等待色。
/// 会话表更新入口（测试用包装：stale 恒为 false；生产管道走 `apply_session_event_inner`）
#[cfg(test)]
fn apply_session_event(
    sessions: &mut HashMap<String, SessionStatus>,
    finished: &mut HashMap<String, i64>,
    ev: &NormalizedEvent,
) -> SessionDelta {
    apply_session_event_inner(sessions, finished, ev, false)
}

/// `stale` = 这是一条陈旧补投（时间戳比现在老过补投状态有效期，离线兜底路径会送来
/// 最长 1 小时前的事件）。陈旧事件**整体不进状态表**：它声称的「正在跑/等待/
/// 结束」都早已不可信——建条目可能产生无主光效、迟到的心跳会复活
/// 已终态会话、迟到的终态会把仍活着的会话误清场。事件本身仍入历史与通知
/// （这是离线兜底的本意，见 run_pipeline）。
fn apply_session_event_inner(
    sessions: &mut HashMap<String, SessionStatus>,
    finished: &mut HashMap<String, i64>,
    ev: &NormalizedEvent,
    stale: bool,
) -> SessionDelta {
    let mut delta = SessionDelta {
        changed: false,
        suppressed_echo: false,
        phase_changed: false,
        urgent: false,
        deferred: false,
    };
    if stale {
        // 可靠回合边界的离线补投只留诊断；不能把旧候选完成当作当前任务成功。
        delta.suppressed_echo = ev.run.is_some();
        return delta;
    }
    // 日志轮询与 hook 投递并行：排队期间可能已经开始下一回合。
    // 必须持会话锁再次比较原始日志时间，旧中止和无活跃会话的残留都不能驱动流光。
    if ev.agent == "trae-code" && ev.id.starts_with(crate::trae_abort_watch::EVENT_PREFIX) {
        let key = session_key(&ev.agent, &ev.session_id);
        if sessions.get(&key).is_none_or(|s| ev.timestamp < s.last_activity) {
            delta.suppressed_echo = true;
            return delta;
        }
    }
    let key = session_key(&ev.agent, &ev.session_id);
    // 跃迁判定的基准：本事件处理前的相位。
    // 摘档后取不到 → None，与建档后的 Some(...) 天然不等。
    let prev_phase = sessions.get(&key).map(|s| s.phase.clone());
    if ev.keepalive && ev.kind == EventKind::Activity {
        if let Some(s) = sessions.get_mut(&key) {
            s.last_activity = s.last_activity.max(ev.timestamp);
            delta.changed = true;
            delta.urgent = backfill_lineage(s, ev);
        }
        return delta;
    }

    // 不让新会话挤掉正在执行但长期静默的旧会话。容量满时保留已有条目，
    // 新事件仍留历史；用户可移除已结束但缺少终态的条目来释放位置。
    if prev_phase.is_none() && sessions.len() >= ACTIVE_SESSIONS_CAP
        && !matches!(ev.kind, EventKind::RunCompleted | EventKind::RunFailed | EventKind::RunAborted)
    {
        delta.suppressed_echo = true;
        tracing::warn!(agent = %ev.agent, session = %ev.session_id, "活跃会话显示容量已满，保留已有会话");
        return delta;
    }

    // 可靠 Started 不得复活一个已处理过终态的旧回合（日志/hook 乱序）。
    if ev.run.as_ref().is_some_and(|r| r.boundary == bark_core::RunBoundary::Started)
        && finished.get(&key).is_some_and(|at| ev.timestamp <= *at)
    {
        delta.suppressed_echo = true;
        return delta;
    }
    if ev.kind == EventKind::RunCompleted && ev.run.is_some()
        && !sessions.contains_key(&key) && !finished.contains_key(&key)
        && (ev.run.as_ref().is_some_and(|r| r.children_active == Some(true))
            || crate::task_lifecycle::descendant_count(sessions, &key) > 0)
    {
        sessions.insert(key.clone(), new_session(ev, SessionPhase::WaitingChildren));
    }
    match crate::task_lifecycle::prepare(sessions, ev) {
        crate::task_lifecycle::Decision::Ignore => {
            delta.suppressed_echo = true;
            return delta;
        }
        crate::task_lifecycle::Decision::Defer => {
            delta.deferred = true;
            delta.changed = true;
            delta.urgent = true;
            return delta;
        }
        crate::task_lifecycle::Decision::Apply => {}
    }
    match ev.kind {
        EventKind::RunCompleted | EventKind::RunFailed | EventKind::RunAborted => {
            // 回合结束 → 会话回到空闲，不再出现在「运行中」列表。
            // 移除的条目真实存在 = agent 会发心跳：记下终态时刻，供紧随其后的
            // 打断事件判别「空闲回声」。无心跳 agent 的终态本来就建不了档，
            // 不记录——它们之后的第一条打断仍按真等待处理（行为不变）。
            if sessions.remove(&key).is_some() {
                delta.changed = true;
                // 只保留宽限窗内的记录，天然有界（时钟回拨后「未来」的记录一并清掉）
                finished.retain(|_, t| echo_within_grace(*t, ev.timestamp));
                finished.insert(key.clone(), ev.timestamp);
            } else if finished
                .get(&key)
                .is_some_and(|t| echo_within_grace(*t, ev.timestamp))
            {
                // 终态回声：同一次回合结束会被两个事件报告（实测 Qoder 系是
                // Stop + SessionEnd，相隔约 150ms）。第二条不该再通知一次，
                // 也不该把刚亮起的完成色压成失败色——用户主动中断的回合则只有
                // SessionEnd 一条，不在此列，照常按「已中止」处理（收起流光，不亮失败色）。
                tracing::debug!(agent = %ev.agent, "terminal echo after terminal, suppress");
                delta.suppressed_echo = true;
            }
        }
        EventKind::PermissionRequired | EventKind::InputRequired => {
            // 打断：会话仍在，只是卡在等用户；无心跳的 agent（未注册 Activity
            // 事件的）也会经此路径建档，让「等待中」同样可见
            let phase = if ev.kind == EventKind::PermissionRequired {
                SessionPhase::WaitingPermission
            } else {
                SessionPhase::WaitingInput
            };
            match sessions.get_mut(&key) {
                Some(s) => {
                    if s.phase != phase {
                        s.phase = phase;
                        delta.changed = true;
                    }
                    s.last_activity = ev.timestamp;
                    // 血缘回填：DSH 的授权请求 / 提问同样带新鲜血缘，而「建档时空血缘、
                    // 之后只等到授权」的子代理没有别的回填机会（keepalive 不建档、Activity
                    // 心跳的 parent 是插件启动时缓存的那份）——不补它就一直当主会话显示
                    if backfill_lineage(s, ev) {
                        delta.urgent = true;
                    }
                }
                None => {
                    // 无条目：先看是不是回合刚结束的空闲回声
                    if finished.get(&key).is_some_and(|t| echo_within_grace(*t, ev.timestamp)) {
                        tracing::debug!(agent = %ev.agent, "idle echo after terminal, skip");
                        delta.suppressed_echo = true;
                        return delta;
                    }
                    sessions.insert(key.clone(), new_session(ev, phase));
                    delta.changed = true;
                }
            }
        }
        EventKind::Activity => match sessions.get_mut(&key) {
            Some(s) => {
                s.last_activity = ev.timestamp;
                // cwd 兜底回填：插件型（OpenCode）的 cwd 靠插件侧按 sessionID 记忆补送，
                // daemon 晚启动 / 复用旧会话时首个心跳可能带空 cwd——之后任何带 cwd 的
                // 事件都回填，避免会话卡片与通知一直缺项目名
                if s.cwd.is_empty() && !ev.cwd.is_empty() {
                    s.cwd = ev.cwd.clone();
                    s.project = ev.project.clone();
                }
                // transcript 路径兜底回填：Qoder 首个钩子之后才能拿到日志位置，
                // 而终态核验要看的是「当前回合」这份文件——缺了就一直只能按 id 查。
                if s.transcript_path.is_none() && ev.transcript_path.is_some() {
                    s.transcript_path = ev.transcript_path.clone();
                }
                // 血缘兜底回填（见 backfill_lineage）：补上就算结构变化，快照立即推
                if backfill_lineage(s, ev) {
                    delta.changed = true;
                    delta.urgent = true;
                }
                match &ev.tool_name {
                    Some(tool) => {
                        s.phase = SessionPhase::ToolRunning;
                        s.last_tool = Some(tool.clone());
                        s.tool_calls = s.tool_calls.saturating_add(1);
                    }
                    None => {
                        // UserPromptSubmit：新回合开始
                        s.phase = SessionPhase::Thinking;
                        s.turn_count = s.turn_count.saturating_add(1);
                        s.started_at = ev.timestamp;
                        if !ev.message.is_empty() {
                            s.prompt = Some(bark_core::truncate_chars(&ev.message, 120));
                        }
                    }
                }
                delta.changed = true;
            }
            None => {
                // 带工具名的心跳**不可能开启新回合**：会话刚终态（宽限窗内）又来的
                // PreToolUse/PostToolUse 是乱序回声——Stop 与工具 hook 是两个独立进程，
                // 没有全局顺序保证（工具 hook 慢几百毫秒就会「先完成、后心跳」）。
                // 放它建档会把刚收起的完成色复活成持续思考色。
                // 不带工具名的心跳（UserPromptSubmit）是真实新回合，照常建档。
                if ev.tool_name.is_some()
                    && finished
                        .get(&key)
                        .is_some_and(|t| echo_within_grace(*t, ev.timestamp))
                {
                    tracing::debug!(agent = %ev.agent, "tool heartbeat echo after terminal, skip");
                    delta.suppressed_echo = true;
                    return delta;
                }
                let phase = if ev.tool_name.is_some() {
                    SessionPhase::ToolRunning
                } else {
                    SessionPhase::Thinking
                };
                sessions.insert(key.clone(), new_session(ev, phase));
                delta.changed = true;
            }
        },
        EventKind::ToolFailed => {
            // 工具级失败 ≠ 回合失败：agent 会自行重试（实测 ZCode 编辑前没先读文件，
            // 失败后立刻重试成功），会话**留在表里**继续表达「在跑」，只把相位回落
            // 「思考中」（失败的工具已不在执行）。不摘表、不通知、不触发失败色；
            // 事件本身仍入历史与事件流（中性色「工具失败」，可排查不吓人）。
            // 无条目时建档：PostToolUseFailure 可能是低频心跳 agent（Claude Code 系
            // 不订阅 PreToolUse）唯一的「正在跑」信号，漏建会让流光在失败瞬间熄掉。
            match sessions.get_mut(&key) {
                Some(s) => {
                    s.phase = SessionPhase::Thinking;
                    s.last_activity = ev.timestamp;
                    // 血缘回填：工具失败同样是「这个会话还在跑」的信号，顺手把缺的血缘补上
                    // （与 Activity / ToolFinished 同一口径，DSH 的失败事件带新鲜血缘）
                    if backfill_lineage(s, ev) {
                        delta.urgent = true;
                    }
                    delta.changed = true;
                }
                None => {
                    let mut s = new_session(ev, SessionPhase::Thinking);
                    // 错误文本不是任务 prompt，不占 prompt 位（事件流里看得到）
                    s.prompt = None;
                    sessions.insert(key.clone(), s);
                    delta.changed = true;
                }
            }
        }
        EventKind::ToolFinished => {
            // 工具收尾（PostToolUse）当心跳：工具已结束、回合仍在跑，相位回落思考中，
            // 会话留在表里。它是**等待状态解除的第一信号**——答完 AskUserQuestion /
            // 批完权限之后到下一个工具开始之前没有任何 PreToolUse，不收它的话相位
            // 会一直卡在 Waiting*、等待色一直亮到下一个工具开始（实测 ZCode）。
            // 与 ToolFailed 同款：不摘表、不通知、不触发失败色；不入历史（见
            // run_pipeline），音效也不响（sound_key_for 落在通配臂）。
            match sessions.get_mut(&key) {
                Some(s) => {
                    if !ev.keepalive {
                        s.phase = SessionPhase::Thinking;
                    }
                    s.last_activity = ev.timestamp;
                    // 血缘回填：DSH 的保活心跳走的正是 ToolFinished（见 backfill_lineage）
                    if backfill_lineage(s, ev) {
                        delta.urgent = true;
                    }
                    delta.changed = true;
                }
                None => {
                    // **纯保活心跳绝不建档**（§DSH 幻影行）：插件按「回合开着就定期补心跳」
                    // 续命时，这条心跳只证明「我上次看到的那个会话还活着」，不是「这个会话
                    // 现在开始干活了」。表里没有条目 = 这条心跳的对象在当前进程里从未被
                    // 观察到（daemon 重启 / 建档心跳丢失），或早已被终态收档——建档就会造出
                    // 一条**没有任何终态能收掉**的「思考中」。
                    // 用户实测症状：没有会话在跑，面板却一直显示
                    // 一个事件流在「思考中」。
                    //
                    // 保留前面状态机产生的 delta。
                    if ev.keepalive {
                        return delta;
                    }
                    // 无条目 + 宽限窗内有终态记录 = 乱序回声：Stop 与工具 hook 是两个
                    // 独立进程、没有全局顺序保证，PostToolUse 慢几百毫秒就会「先完成、
                    // 后收尾」。放它建档会把刚收起的完成色复活成持续思考色
                    // （同 Activity 分支对带工具名心跳的防回声处理）。
                    if finished
                        .get(&key)
                        .is_some_and(|t| echo_within_grace(*t, ev.timestamp))
                    {
                        tracing::debug!(agent = %ev.agent, "tool-finished echo after terminal, skip");
                        delta.suppressed_echo = true;
                        return delta;
                    }
                    // 真无条目（daemon 晚启动 / 低频信号 agent）：建档占位
                    let mut s = new_session(ev, SessionPhase::Thinking);
                    // 工具结果不是任务 prompt，不占 prompt 位
                    s.prompt = None;
                    sessions.insert(key.clone(), s);
                    delta.changed = true;
                }
            }
        }
        EventKind::SessionStart => {}
    }

    if let Some(session) = sessions.get_mut(&key) {
        if let Some(run) = &ev.run {
            if session.lifecycle.turn_id.is_none() {
                session.lifecycle.turn_id = Some(run.turn_id.clone());
                session.lifecycle.started_at = ev.timestamp;
            }
        }
    }
    if crate::task_lifecycle::refresh(sessions) {
        delta.changed = true;
        delta.urgent = true;
    }
    // 相位跃迁 = 建档 / 摘档 / 相位字段变化。同相位重复心跳（监控型 adapter 的
    // 保活）只刷 last_activity，不算跃迁。
    delta.phase_changed = sessions.get(&key).map(|s| s.phase.clone()) != prev_phase;
    // 快照「立即推」的口径（§4.4）：本 key 的建档/摘档/相位变化（phase_changed 全覆盖）、
    // 血缘等结构变化也必须立即可见；只有纯 last_activity / 计数刷新允许限频。
    delta.urgent = delta.urgent || delta.phase_changed;

    delta
}

/// 「事件时间在终态时刻之后的宽限窗内」＝回声。回拨的系统时钟会让
/// `saturating_sub` 饱和为 0、恒小于宽限窗——所以必须同时要求
/// `ev_ts >= finished_t`：时钟回拨后到达的真实打断不得被当回声吞掉。
fn echo_within_grace(finished_t: i64, ev_ts: i64) -> bool {
    ev_ts >= finished_t && ev_ts.saturating_sub(finished_t) < IDLE_ECHO_GRACE_MS
}

/// 解析事件声明的父会话 id，非法值（空串 / 指向自身）一律当「没有血缘」。
///
/// 建档与回填共用这一条判据：`parent_session_id` 是从请求体原样反序列化的（插件照抄
/// 会话头的 `parentSession`），自指或伪造都能透传。真出现 `parent == session_id` 时，
/// 前端 `sessionRows` 会把这条判成子代理、却又找不到父行，于是先合成一个 ghost 父行、
/// 再用 `visited` 键把它自己吃掉——界面上只剩一条没有徽标、没有 prompt 的假父行，
/// 且它被判为子代理，通知 / 音效 / 全屏特效一并被门挡掉。
/// 这里直接拒绝，让它退回「主会话」这个诚实的降级（宁可少一层缩进，不要一条假行）。
fn valid_parent_id<'a>(ev: &'a NormalizedEvent) -> Option<&'a str> {
    let p = ev.parent_session_id.as_deref().filter(|p| !p.is_empty())?;
    if p == ev.session_id {
        tracing::warn!(agent = %ev.agent, session = %ev.session_id, "parent_session_id 指向自身，已忽略");
        return None;
    }
    Some(p)
}

fn new_session(ev: &NormalizedEvent, phase: SessionPhase) -> SessionStatus {
    // 血缘：事件声明了非空 parent_session_id 才算派生会话（见 SessionStatus::parent）
    let parent = valid_parent_id(ev);
    // 新建条目时 tool_name 存在 → 首个心跳就是 PreToolUse：tool_calls 记 1
    SessionStatus {
        lifecycle: Default::default(),
        active_descendants: 0,
        agent: ev.agent.clone(),
        session_id: ev.session_id.clone(),
        project: ev.project.clone(),
        cwd: ev.cwd.clone(),
        transcript_path: ev.transcript_path.clone(),
        phase,
        prompt: if ev.message.is_empty() { None } else { Some(bark_core::truncate_chars(&ev.message, 120)) },
        last_tool: ev.tool_name.clone(),
        turn_count: 1,
        tool_calls: if ev.tool_name.is_some() { 1 } else { 0 },
        started_at: ev.timestamp,
        last_activity: ev.timestamp,
        // 对外的血缘边是**父会话 id 本身**（不带 agent 前缀），供前端与 session_id 精确比对
        parent: parent.map(str::to_string),
        parent_key: parent.map(|p| session_key(&ev.agent, p)),
    }
}

/// 回填缺失的血缘边（`parent` / `parent_key`），返回是否真的补上了。
///
/// 为什么必须回填：`parent` 原先**只在建档时写一次**，而建档那条事件可能拿不到血缘——
/// DSH 插件的心跳在启动时读一次 `session.header.parentSession` 就缓存住
/// （`startHeartbeat`），会话头异步加载时会读到空，之后所有 keepalive 心跳都带着空血缘，
/// 而 keepalive **不建档**（防幻影行），于是这条子代理终生被当成主会话：在卡片上跟真正的
/// 会话并排显示，用户读到的就是「子代理跑到别的会话下面去了」。cwd 早有同款回填，
/// 血缘比 cwd 更要紧（它还决定父子挂树）。
///
/// 只在「当前没有父」时写：血缘一旦确立不会变，不覆盖已有值（也避免被伪造事件改写既有归属）。
fn backfill_lineage(s: &mut SessionStatus, ev: &NormalizedEvent) -> bool {
    if s.parent.is_some() {
        return false;
    }
    // 非法血缘（空串 / 自指）由 valid_parent_id 统一挡掉，判据与建档同源
    let Some(p) = valid_parent_id(ev) else {
        return false;
    };
    s.parent = Some(p.to_string());
    s.parent_key = Some(session_key(&ev.agent, p));
    true
}

/// 过期离线 hook 仅进入历史，不用旧活动创建幻影会话。
/// 此有效期不清理活跃任务；精确匹配当前回合的本地核验不受此限制。
fn is_stale_replay(ev: &NormalizedEvent) -> bool {
    // 调用前 evidence::admit 已按精确回合验证过本地证据源；它们的旧终态仍须闭环
    // 当前已建档回合，不能因为时间久远就当陈年补投丢掉。
    if crate::evidence::is_local_evidence(ev) {
        return false;
    }
    bark_core::now_millis().saturating_sub(ev.timestamp) > REPLAY_MAX_AGE_MS
}

/// 核对入队绑定的渠道快照与派发时的当前渠道配置：
/// 仅当某渠道在入队时已启用、派发时仍启用、且目标配置（地址/方法/模板）未变化时才派发。
fn resolve_dispatch_channels(
    bound: &BoundChannels,
    current: &bark_core::ChannelsConfig,
) -> (Option<bark_core::config::BarkChannelConfig>, Option<bark_core::config::WebhookChannelConfig>) {
    let cur = BoundChannels::capture(current);
    let bark = match (&bound.bark, cur.bark) {
        (Some(orig), Some(now)) if *orig == now => Some(now),
        _ => None,
    };
    let webhook = match (&bound.webhook, cur.webhook) {
        (Some(orig), Some(now)) if *orig == now => Some(now),
        _ => None,
    };
    (bark, webhook)
}

/// 分发：Bark / Webhook（桌面 Toast 与系统提示音已下线，声音走状态音效）
async fn dispatch(state: &Arc<AppState>, n: &Notification, bound: &BoundChannels) {
    // 静音 + 免打扰都在**派发时**复查（§2.5）：入聚合窗时未免打扰、到点已免打扰的
    // 不再推送（聚合窗最长 10 分钟，跨过免打扰边界很常见）；
    // 同时复核入队时绑定的渠道配置，防止旧通知投向中途更换或中途启用的渠道。
    let (bark, webhook) = {
        let cfg = read(&state.config);
        let quiet = in_quiet_hours(&cfg.rules.quiet_hours);
        if cfg.agent_disabled(&n.agent) || !dispatch_gate(state.is_muted(), quiet) {
            tracing::info!("muted / quiet hours at dispatch, skip");
            return;
        }
        resolve_dispatch_channels(bound, &cfg.channels)
    };

    if bark.is_some() || webhook.is_some() {
        let n = n.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(b) = bark {
                if let Err(e) = BarkChannel(b).send(&n) {
                    tracing::warn!("bark channel: {e:#}");
                }
            }
            if let Some(w) = webhook {
                if let Err(e) = WebhookChannel(w).send(&n) {
                    tracing::warn!("webhook channel: {e:#}");
                }
            }
        });
    }
}

/// 免打扰区间判断，支持 "23:00-08:00" 跨零点
pub fn in_quiet_hours(ranges: &[String]) -> bool {
    let now = chrono::Local::now();
    in_quiet_hours_at(ranges, now.hour() as i32 * 60 + now.minute() as i32)
}

/// 纯函数版本，便于测试
pub fn in_quiet_hours_at(ranges: &[String], mins: i32) -> bool {
    if ranges.is_empty() {
        return false;
    }
    for r in ranges {
        let Some((start, end)) = parse_hhmm_range(r) else {
            tracing::warn!("无法解析免打扰区间: {r}");
            continue;
        };
        let hit = if start <= end {
            mins >= start && mins < end
        } else {
            mins >= start || mins < end
        };
        if hit {
            return true;
        }
    }
    false
}

fn parse_hhmm_range(s: &str) -> Option<(i32, i32)> {
    let (a, b) = s.split_once('-')?;
    let (start, end) = (parse_hhmm(a)?, parse_hhmm(b)?);
    // start == end 的区间「头含尾不含」恒为空集（"23:00-23:00" 永非免打扰），
    // 按非法配置跳过并留痕——用户多半想写的是跨零点的 "23:00-23:00" 之外的东西，
    // 静默接受会让免打扰「配了但不生效」，是最难排查的形态
    if start == end {
        tracing::warn!("免打扰区间起止相同（{s}），恒为空集，已按非法跳过");
        return None;
    }
    Some((start, end))
}

fn parse_hhmm(s: &str) -> Option<i32> {
    let (h, m) = s.trim().split_once(':')?;
    let h: i32 = h.trim().parse().ok()?;
    let m: i32 = m.trim().parse().ok()?;
    if h == 24 && m == 0 {
        return Some(24 * 60);
    }
    if (0..24).contains(&h) && (0..60).contains(&m) {
        Some(h * 60 + m)
    } else {
        None
    }
}

/// 按当前配置同步监控型 adapter（启动/停止）。
/// 返回运行时状态，供 UI 区分「真的在跑」和「勾了但起不来」。
pub fn sync_watchers(tx: mpsc::Sender<NormalizedEvent>, state: &Arc<AppState>) -> bark_adapters::registry::WatchRuntime {
    use bark_adapters::registry::WatchRuntime;
    use std::sync::atomic::Ordering;

    let mut runtime = WatchRuntime::default();
    let cfg = read(&state.config);
    let mut watchers = lock(&state.watchers);

    for adapter in bark_adapters::registry::watch_adapters() {
        let id = adapter.kind().id().to_string();
        let want = cfg.agent_enabled(&id) && adapter.is_installed() && adapter.is_available();
        let running = watchers.contains_key(&id);

        if !adapter.is_available() {
            if let Some(reason) = adapter.unavailable_reason(state.lang()) {
                runtime.errors.insert(id.clone(), reason);
            }
        }

        match (want, running) {
            (true, false) => {
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                match adapter.spawn(stop.clone(), tx.clone()) {
                    Ok(handle) => {
                        watchers.insert(id.clone(), (stop, handle));
                        runtime.running.insert(id.clone(), true);
                        tracing::info!(agent = %id, "watcher started");
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        runtime.errors.insert(id.clone(), msg.clone());
                        tracing::warn!(agent = %id, "watcher failed: {msg}");
                    }
                }
            }
            (false, true) => {
                if let Some((stop, _)) = watchers.remove(&id) {
                    stop.store(true, Ordering::Relaxed);
                    tracing::info!(agent = %id, "watcher stopping");
                }
            }
            (true, true) => {
                runtime.running.insert(id.clone(), true);
            }
            _ => {}
        }
    }
    runtime
}

/// 只读的监控运行时快照（UI 状态展示用，不启停任何东西）
pub fn watch_runtime(state: &Arc<AppState>) -> bark_adapters::registry::WatchRuntime {
    use bark_adapters::registry::{watch_adapters, WatchRuntime};
    let mut runtime = WatchRuntime::default();
    let watchers = lock(&state.watchers);
    for id in watchers.keys() {
        runtime.running.insert(id.clone(), true);
    }
    for adapter in watch_adapters() {
        if !adapter.is_available() {
            if let Some(reason) = adapter.unavailable_reason(state.lang()) {
                runtime.errors.insert(adapter.kind().id().to_string(), reason);
            }
        }
    }
    runtime
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: EventKind, ts: i64, tool: Option<&str>, msg: &str) -> NormalizedEvent {
        NormalizedEvent {
            run: None,
            completion_deferred: false,
            id: format!("id-{ts}"),
            agent: "trae-code".into(),
            kind,
            session_id: "s1".into(),
            transcript_path: None,
            cwd: "C:/p".into(),
            project: Some("p".into()),
            message: msg.into(),
            timestamp: ts,
            is_subagent: false,
            tool_name: tool.map(str::to_string),
            parent_session_id: None,
            keepalive: false,
            codex: None,
        }
    }

    /// (活跃表, 终态记录表) 组合，测试用
    fn table() -> (HashMap<String, SessionStatus>, HashMap<String, i64>) {
        (HashMap::new(), HashMap::new())
    }

    #[test]
    fn codex_failure_removes_running_session_without_late_hook_resurrection() {
        use bark_adapters::HookAdapter;
        let adapter = bark_adapters::claude_style::codex();
        let mut turns = crate::codex_watch::Turns::default();
        let (mut sessions, mut finished) = table();
        let mut prompt = adapter.normalize("UserPromptSubmit", &serde_json::json!({
            "session_id":"s1", "turn_id":"t1", "prompt":"work"
        })).unwrap();
        prompt.timestamp = 1000;
        assert!(turns.accept(&prompt));
        apply_session_event(&mut sessions, &mut finished, &prompt);
        assert_eq!(sessions.len(), 1);
        let mut failure = prompt.clone();
        failure.kind = EventKind::RunFailed;
        failure.id = format!("{}s1:t1", crate::codex_watch::EVENT_PREFIX);
        failure.codex.as_mut().unwrap().is_user_prompt = false;
        failure.timestamp = 2000;
        assert!(turns.accept(&failure));
        assert!(!is_stale_replay(&failure), "主动核验的旧终态仍应生效");
        apply_session_event_inner(&mut sessions, &mut finished, &failure, is_stale_replay(&failure));
        assert!(sessions.is_empty());
        assert_eq!(
            crate::sound_policy::key_for(&failure).map(|k| k.as_str()),
            Some("failed")
        );
        let mut late = adapter.normalize("PostToolUse", &serde_json::json!({
            "session_id":"s1", "turn_id":"t1"
        })).unwrap();
        late.timestamp = 27000;
        assert!(!turns.accept(&late));
        assert!(sessions.is_empty());
        prompt.timestamp = 30000;
        prompt.codex.as_mut().unwrap().turn_id = Some("t2".into());
        assert!(turns.accept(&prompt));
        apply_session_event(&mut sessions, &mut finished, &prompt);
        assert_eq!(sessions["codex|s1"].phase, SessionPhase::Thinking);
        assert!(!turns.accept(&failure));
        assert_eq!(sessions["codex|s1"].started_at, 30000);
    }

    #[test]
    fn qoder_transcript_failure_closes_only_the_turn_it_belongs_to() {
        use bark_adapters::HookAdapter;
        let adapter = bark_adapters::claude_style::qoder();
        let (mut sessions, mut finished) = table();
        let turn = |at: i64, prompt: &str| {
            let mut event = adapter.normalize("UserPromptSubmit", &serde_json::json!({
                "session_id": "s1",
                "cwd": "D:/work/demo",
                "prompt": prompt,
                "transcript_path": "C:/qoder/projects/D--work-demo/s1.jsonl",
            })).unwrap();
            event.timestamp = at;
            event
        };
        let first = turn(1000, "work");
        apply_session_event(&mut sessions, &mut finished, &first);
        assert_eq!(
            sessions["qoder|s1"].transcript_path.as_deref(),
            Some("C:/qoder/projects/D--work-demo/s1.jsonl"),
            "hook 声明的 transcript 路径要留在会话上，供终态核验精确定位"
        );
        let mut failure = first.clone();
        failure.kind = EventKind::RunFailed;
        failure.id = format!("{}s1:2000", crate::qoder_watch::EVENT_PREFIX);
        failure.timestamp = 2000;
        failure.message = "Qoder 账户额度或套餐不足（HTTP 403）".into();
        assert!(
            !is_stale_replay(&failure),
            "当前回合的 transcript 失败不受补投有效期限制"
        );
        assert!(crate::qoder_watch::still_current(sessions.get("qoder|s1"), &failure));
        assert_eq!(
            crate::sound_policy::key_for(&failure).map(|k| k.as_str()),
            Some("failed")
        );
        let delta = apply_session_event_inner(&mut sessions, &mut finished, &failure, false);
        assert!(delta.changed);
        assert!(!sessions.contains_key("qoder|s1"), "失败终态必须把会话收出运行中列表");
        // 下一回合开始后，上一回合的 transcript 失败不能再收掉它。
        let second = turn(5000, "next");
        apply_session_event(&mut sessions, &mut finished, &second);
        assert!(
            !crate::qoder_watch::still_current(sessions.get("qoder|s1"), &failure),
            "错误早于新回合起点时，管道前必须把它丢掉"
        );
        assert_eq!(sessions["qoder|s1"].started_at, 5000);
        assert_eq!(sessions["qoder|s1"].phase, SessionPhase::Thinking);
    }

    #[test]
    fn trae_log_abort_clears_only_the_matching_current_turn() {
        let (mut sessions, mut finished) = table();
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, None, "prompt"));
        let mut other = ev(EventKind::Activity, 1000, None, "other");
        other.session_id = "s2".into();
        apply_session_event(&mut sessions, &mut finished, &other);
        let mut abort = ev(EventKind::RunAborted, 2000, None, "");
        abort.id = format!("{}s1:2000", crate::trae_abort_watch::EVENT_PREFIX);
        let delta = apply_session_event(&mut sessions, &mut finished, &abort);
        assert!(delta.changed);
        assert!(!sessions.contains_key("trae-code|s1"));
        assert!(sessions.contains_key("trae-code|s2"));
        assert!(apply_session_event(&mut sessions, &mut finished, &abort).suppressed_echo);

        // 同一会话立即重开：旧日志已在队列里也不能清掉新回合。
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 3000, None, "next"));
        assert!(apply_session_event(&mut sessions, &mut finished, &abort).suppressed_echo);
        assert!(sessions.contains_key("trae-code|s1"));
        abort.timestamp = 4000;
        abort.id = format!("{}s1:4000", crate::trae_abort_watch::EVENT_PREFIX);
        assert!(apply_session_event(&mut sessions, &mut finished, &abort).changed);
        assert!(!sessions.contains_key("trae-code|s1"));
    }

    #[test]
    fn sound_key_follows_event_roles() {
        // 映射本身在 sound_policy 里（那里有全量单测）；这里保留一层「事件角色
        // 落到哪个状态」的回归，防止有人改 key_for 时把 ToolFinished 也算进去
        let key = |kind, tool: Option<&str>| {
            crate::sound_policy::key_for(&ev(kind, 1000, tool, "")).map(|k| k.as_str())
        };
        for (kind, expected) in [
            (EventKind::RunCompleted, Some("completed")), (EventKind::RunFailed, Some("failed")),
            (EventKind::RunAborted, None), (EventKind::PermissionRequired, Some("waiting")),
            (EventKind::InputRequired, Some("waiting")), (EventKind::ToolFinished, None),
            (EventKind::ToolFailed, None), (EventKind::Activity, Some("thinking")),
        ] { assert_eq!(key(kind, None), expected); }
        assert_eq!(key(EventKind::Activity, Some("Read")), None);
    }

    #[test]
    fn sound_preview_window_expires() {
        // 测试保活窗：未点过 / 已过期都不该让设备醒着，只有仍未来到的截止时刻才算
        let now = Instant::now();
        assert!(!preview_active(None, now), "没点过测试 = 不保活");
        assert!(preview_active(Some(now + std::time::Duration::from_secs(1)), now));
        assert!(!preview_active(Some(now), now), "到点即失效");
        assert!(!preview_active(Some(now - std::time::Duration::from_secs(1)), now));
    }

    #[test]
    fn thinking_sound_gated_on_phase_transition() {
        // 保活心跳与新回合在事件层面无法区分，只有相位能分开（实测：不加门时
        // 思考期间每个心跳周期都凭空响一声）。判定顺序里相位门在配置之前，
        // 所以这里不需要给 thinking 配音效也能验到。
        let cfg = bark_core::config::NotifyConfig::default();
        let e = ev(EventKind::Activity, 1000, None, "");
        let verdict = |phase_changed: bool| {
            crate::sound_policy::decide(crate::sound_policy::SoundInput {
                event: &e,
                phase_changed,
                cfg: &cfg,
                muted: false,
                quiet_now: false,
                last_played: None,
                now: Instant::now(),
            })
        };
        assert_eq!(
            verdict(false),
            crate::sound_policy::Verdict::Skip(crate::sound_policy::SkipReason::PhaseUnchanged),
            "保活心跳不重播思考音"
        );
        assert!(
            verdict(true) != crate::sound_policy::Verdict::Skip(crate::sound_policy::SkipReason::PhaseUnchanged),
            "真实跃迁不该被相位门拦"
        );
    }

    #[test]
    fn keepalive_heartbeat_is_not_a_phase_transition() {
        // 监控型 adapter（WorkBuddy）的保活心跳与真实新回合是同一种事件
        // （无工具名的 Activity）：已建档且相位不变的心跳不是跃迁，思考音靠
        // 这道区别挡住，否则思考期间每个保活周期（60s）凭空响一声。
        let (mut sessions, mut finished) = table();
        // 首条心跳建档 = 跃迁：思考音该响这一次
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, None, ""));
        assert!(d.changed && d.phase_changed);
        // 60s 后的保活：仍要刷新 last_activity（反映最近观测），但不是跃迁
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 61_000, None, ""));
        assert!(d.changed, "保活心跳照常刷新活跃时间");
        assert!(!d.phase_changed, "同相位重复心跳不是跃迁");
        // 真实相位变化仍是跃迁（工具开始 / 收尾 / 打断）
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 62_000, Some("Bash"), ""));
        assert!(d.phase_changed);
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::ToolFinished, 63_000, Some("Bash"), ""));
        assert!(d.phase_changed, "工具执行 → 思考是真实回落");
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::ToolFinished, 64_000, Some("Bash"), ""));
        assert!(!d.phase_changed, "思考期内的重复收尾心跳不是跃迁");
        // 终态摘档 = 跃迁；其后的终态回声（条目已不在）不是
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 65_000, None, "done"));
        assert!(d.changed && d.phase_changed);
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 66_000, None, "done"));
        assert!(d.suppressed_echo);
        assert!(!d.phase_changed, "终态回声不是跃迁");
    }

    #[test]
    fn late_tool_heartbeat_does_not_revive_finished_session() {
        // Stop 与工具 hook 是独立进程，无顺序保证：RunCompleted 先到、
        // 带工具名的心跳（PreToolUse/PostToolUse）后到 = 乱序回声。
        // 不得复活会话或重新点亮思考色。
        let (mut sessions, mut finished) = table();
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, Some("Bash"), ""));
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 2000, None, "done")).changed);
        assert!(sessions.is_empty());

        // 宽限窗内的工具心跳：抑制，不建档
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 2500, Some("Edit"), ""));
        assert!(d.suppressed_echo, "宽限窗内的工具心跳必须判为回声");
        assert!(!d.changed);
        assert!(sessions.is_empty(), "会话不得被迟到心跳复活");
        // 宽限窗外的工具心跳：建档（它可能真是新一轮的起点信号，如低频 agent）
        let d = apply_session_event(
            &mut sessions,
            &mut finished,
            &ev(EventKind::Activity, 2000 + IDLE_ECHO_GRACE_MS + 1, Some("Edit"), ""),
        );
        assert!(d.changed && !d.suppressed_echo);
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::ToolRunning);
    }

    #[test]
    fn late_prompt_heartbeat_still_starts_new_turn() {
        // 不带工具名的心跳（UserPromptSubmit）是真实新回合：即便紧跟着上一回合的
        // 终态到达，也必须建档——否则用户快速追问时新回合前 10s 不可见
        let (mut sessions, mut finished) = table();
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, Some("Bash"), ""));
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 2000, None, "done"));
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 2200, None, "再问一句"));
        assert!(d.changed && !d.suppressed_echo, "新回合的 UserPromptSubmit 不是回声");
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::Thinking);
    }

    #[test]
    fn stale_replay_does_not_touch_session_table() {
        // 离线兜底补投的事件（时间戳老过补投状态有效期）：声称的任何状态都不可信，
        // 整体不进状态表；新鲜事件照常
        let (mut sessions, mut finished) = table();
        let old = ev(EventKind::Activity, 1000, Some("Bash"), "");
        let d = apply_session_event_inner(&mut sessions, &mut finished, &old, true);
        assert!(!d.changed, "陈旧心跳不得建档");
        assert!(sessions.is_empty());

        let old_wait = ev(EventKind::InputRequired, 1000, None, "");
        let d = apply_session_event_inner(&mut sessions, &mut finished, &old_wait, true);
        assert!(!d.changed, "陈旧等待不得建档");

        // 活着的会话不会被一条陈旧终态清场（那是 40 分钟前旧回合的补投）
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 2000, Some("Bash"), ""));
        let old_done = ev(EventKind::RunCompleted, 1000, None, "");
        let d = apply_session_event_inner(&mut sessions, &mut finished, &old_done, true);
        assert!(!d.changed, "陈旧终态不得清掉活跃会话");
        assert_eq!(sessions.len(), 1);
    }

    #[test]
    fn session_lifecycle_from_prompt_to_completion() {
        let (mut sessions, mut finished) = table();
        // UserPromptSubmit → Thinking，记 prompt
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, None, "帮我修 bug")).changed);
        let s = &sessions["trae-code|s1"];
        assert_eq!(s.phase, SessionPhase::Thinking);
        assert_eq!(s.prompt.as_deref(), Some("帮我修 bug"));
        assert_eq!(s.turn_count, 1);
        // PreToolUse → ToolRunning，累计工具次数
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 2000, Some("Bash"), "")).changed);
        let s = &sessions["trae-code|s1"];
        assert_eq!(s.phase, SessionPhase::ToolRunning);
        assert_eq!(s.last_tool.as_deref(), Some("Bash"));
        assert_eq!(s.tool_calls, 1);
        // 下一个 UserPromptSubmit → 新回合，重置 started_at
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 3000, None, "再写个测试")).changed);
        let s = &sessions["trae-code|s1"];
        assert_eq!(s.phase, SessionPhase::Thinking);
        assert_eq!(s.turn_count, 2);
        assert_eq!(s.started_at, 3000);
        // 权限打断 → WaitingPermission（工具数不变）
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::PermissionRequired, 3500, None, "")).changed);
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::WaitingPermission);
        // 授权后继续干活 → 回到 ToolRunning
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 4000, Some("Edit"), "")).changed);
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::ToolRunning);
        // Stop → 移除
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 5000, None, "done")).changed);
        assert!(sessions.is_empty());
        // 再收到终态：表已空，无变化
        assert!(!apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 6000, None, "")).changed);
    }

    #[test]
    fn activity_backfills_missing_cwd() {
        // 插件型（OpenCode）首个心跳可能带空 cwd（插件侧 cwd 记忆尚未建立），
        // 之后带 cwd 的事件必须回填，会话卡片/通知不能一直缺项目名
        let (mut sessions, mut finished) = table();
        let mut first = ev(EventKind::Activity, 1000, None, "");
        first.cwd = String::new();
        first.project = None;
        apply_session_event(&mut sessions, &mut finished, &first);
        assert_eq!(sessions["trae-code|s1"].cwd, "");

        let mut later = ev(EventKind::Activity, 2000, Some("Bash"), "");
        later.cwd = r"D:\work\demo".into();
        later.project = Some("demo".into());
        apply_session_event(&mut sessions, &mut finished, &later);
        let s = &sessions["trae-code|s1"];
        assert_eq!(s.cwd, r"D:\work\demo");
        assert_eq!(s.project.as_deref(), Some("demo"));
        // 已有 cwd 不被后续事件覆盖（同会话 cwd 理论不变，防乱序事件抖动）
        let mut another = ev(EventKind::Activity, 3000, None, "");
        another.cwd = r"D:\elsewhere".into();
        apply_session_event(&mut sessions, &mut finished, &another);
        assert_eq!(sessions["trae-code|s1"].cwd, r"D:\work\demo");
    }

    #[test]
    fn tool_finished_returns_phase_to_thinking() {
        // PostToolUse 是等待状态解除的第一信号：
        // - 工具收尾 → 思考中（工具之间的间隙也是思考期）
        // - 等待输入被回答 → 思考中（实测 ZCode：答完 AskUserQuestion 后等待色
        //   一直亮到下一个工具开始，就是缺这条信号）
        let (mut sessions, mut finished) = table();
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, Some("Bash"), ""));
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::ToolRunning);

        // 工具收尾：相位回落思考中，会话留在表里，工具次数不重复累计
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::ToolFinished, 2000, Some("Bash"), ""));
        assert!(d.changed);
        let s = &sessions["trae-code|s1"];
        assert_eq!(s.phase, SessionPhase::Thinking);
        assert_eq!(s.tool_calls, 1, "收尾不算新的一次工具调用");
        assert_eq!(s.last_activity, 2000, "工具收尾兼作心跳，刷新活跃时间");

        // 等待输入（提问挂起）→ 收尾信号到达（用户已答完）→ 立即回到思考中
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::InputRequired, 3000, None, ""));
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::WaitingInput);
        let d = apply_session_event(
            &mut sessions,
            &mut finished,
            &ev(EventKind::ToolFinished, 4000, Some("AskUserQuestion"), ""),
        );
        assert!(d.changed);
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::Thinking, "答完提问的收尾信号必须解除等待");

        // 下一个工具 → 回到执行中；回合正常收尾不受影响
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 5000, Some("Edit"), ""));
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::ToolRunning);
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 6000, None, "done")).changed);
        assert!(sessions.is_empty());
    }

    #[test]
    fn tool_finished_after_terminal_is_echo_within_grace() {
        // Stop 与工具 hook 是两个独立进程，PostToolUse 乱序晚到 = 回声：
        // 宽限窗内不得复活会话（否则会留下持续思考色）
        let (mut sessions, mut finished) = table();
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, Some("Bash"), ""));
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 2000, None, "done"));
        assert!(sessions.is_empty());

        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::ToolFinished, 2500, Some("Bash"), ""));
        assert!(d.suppressed_echo, "宽限窗内的乱序收尾必须判为回声");
        assert!(!d.changed);
        assert!(sessions.is_empty(), "回声不得把刚结束的会话重新建档");

        // 宽限窗之外：按真实信号建档（daemon 晚启动 / 低频信号 agent 的占位）
        let late = 2000 + IDLE_ECHO_GRACE_MS + 1;
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::ToolFinished, late, Some("Bash"), ""));
        assert!(d.changed && !d.suppressed_echo);
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::Thinking);
    }

    #[test]
    fn keepalive_preserves_waiting_until_real_tool_result() {
        for (event, phase) in [
            (EventKind::InputRequired, SessionPhase::WaitingInput),
            (EventKind::PermissionRequired, SessionPhase::WaitingPermission),
        ] {
            let (mut sessions, mut finished) = table();
            apply_session_event(&mut sessions, &mut finished, &ev(event, 2000, None, "wait"));
            for kind in [EventKind::ToolFinished, EventKind::Activity] {
                let mut beat = ev(kind, 3000, None, "cached");
                beat.keepalive = true;
                let d = apply_session_event(&mut sessions, &mut finished, &beat);
                let session = &sessions["trae-code|s1"];
                assert!(!d.phase_changed);
                assert_eq!(session.phase, phase);
                assert_eq!(session.last_activity, 3000);
                assert_eq!(session.started_at, 2000);
                assert_eq!(session.turn_count, 1);
                assert_eq!(session.prompt.as_deref(), Some("wait"));
            }
            let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::ToolFinished, 4000, None, ""));
            assert!(d.phase_changed && d.urgent);
            assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::Thinking);
        }
    }

    #[test]
    fn keepalive_heartbeat_never_creates_a_session() {
        // 纯保活心跳（keepalive=true）只续命、绝不建档——DSH 插件按「回合开着就定期
        // 补心跳」续命时用的就是它。表里没有条目说明这条心跳没有可续的对象：建档会留下
        // 一条永远没有终态的「思考中」。
        let (mut sessions, mut finished) = table();
        let mut beat = ev(EventKind::ToolFinished, 1000, None, "");
        beat.keepalive = true;
        let d = apply_session_event(&mut sessions, &mut finished, &beat);
        assert!(!d.changed, "保活心跳不得造出状态表变化");
        assert!(sessions.is_empty(), "保活心跳不得凭空建档（幻影行的来源）");

        // 已有条目时照常续命——这才是保活心跳的用途（长工具 / 长子代理的静默窗口）
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 2000, None, ""));
        let mut later = ev(EventKind::ToolFinished, 30_000, None, "");
        later.keepalive = true;
        let d = apply_session_event(&mut sessions, &mut finished, &later);
        assert!(d.changed);
        assert_eq!(sessions["trae-code|s1"].last_activity, 30_000, "保活心跳只刷存活时刻");

        // 终态收档之后的保活心跳同样不得复活会话（这是用户实测的那条幽灵行）
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 31_000, None, "done"));
        assert!(sessions.is_empty());
        let mut after = ev(EventKind::ToolFinished, 31_000 + IDLE_ECHO_GRACE_MS + 1, None, "");
        after.keepalive = true;
        let d = apply_session_event(&mut sessions, &mut finished, &after);
        assert!(!d.changed);
        assert!(sessions.is_empty(), "宽限窗之外的保活心跳也不得复活已终态会话");

        // 不带标志的 tool_finished 仍是真实信号（hook 型 agent 靠 PostToolUse 建档）
        let (mut sessions2, mut finished2) = table();
        let d = apply_session_event(&mut sessions2, &mut finished2, &ev(EventKind::ToolFinished, 1000, Some("Bash"), ""));
        assert!(d.changed && !d.suppressed_echo);
        assert_eq!(sessions2["trae-code|s1"].phase, SessionPhase::Thinking);
    }

    #[test]
    fn tool_failure_keeps_session_running() {
        // 工具失败 ≠ 回合失败（实测 ZCode 编辑前没先读文件、失败后立刻重试成功）：
        // 会话必须留在运行中表里、相位回落思考中——既不摘表也不判终态
        let (mut sessions, mut finished) = table();
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, Some("Bash"), ""));
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 2000, Some("Edit"), ""));

        // 工具失败：留在表中，ToolRunning → Thinking
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::ToolFailed, 2500, Some("Edit"), "File has not been read yet"));
        assert!(d.changed);
        assert!(!d.suppressed_echo);
        let s = &sessions["trae-code|s1"];
        assert_eq!(s.phase, SessionPhase::Thinking, "失败的工具已不在执行，相位回落思考中");
        assert_eq!(s.last_activity, 2500, "工具失败兼作心跳，刷新活跃时间");

        // 重试成功 → 回到 ToolRunning；回合正常收尾不受这次失败影响
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 3000, Some("Edit"), ""));
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::ToolRunning);
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 4000, None, "done")).changed);
        assert!(sessions.is_empty(), "回合结束后照常清场");

        // 无条目时的工具失败要建档：低频心跳 agent（Claude Code 系不订阅 PreToolUse）
        // 唯一的「正在跑」信号就是它，漏建会让流光在失败瞬间熄掉
        let (mut sessions2, mut finished2) = table();
        let d = apply_session_event(&mut sessions2, &mut finished2, &ev(EventKind::ToolFailed, 1000, Some("Edit"), "boom"));
        assert!(d.changed);
        let s = &sessions2["trae-code|s1"];
        assert_eq!(s.phase, SessionPhase::Thinking);
        assert!(s.prompt.is_none(), "错误文本不是任务 prompt，不占 prompt 位");
    }

    #[test]
    fn terminal_echo_after_terminal_is_suppressed_but_interrupt_is_not() {
        // Qoder 系实测序列：正常回合是 Stop(RunCompleted) + SessionEnd(RunAborted) 相隔约 150ms；
        // 用户主动中断的回合只有 SessionEnd。前者必须被当回声抑制，后者要照常清场。
        let (mut sessions, mut finished) = table();
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, Some("Bash"), ""));
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 2000, None, ""));
        assert!(sessions.is_empty(), "Stop 已把会话移出运行中列表");

        // 紧随其后的 SessionEnd（映射为 RunAborted）= 终态回声
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunAborted, 2150, None, ""));
        assert!(d.suppressed_echo, "正常回合的第二条终态事件必须被抑制（否则会多一条通知、完成色被压成失败色）");
        assert!(!d.changed);
        assert!(sessions.is_empty());

        // 用户中断：只有 SessionEnd，没有 Stop —— 该会话此前在运行中，必须清场
        let (mut sessions2, mut finished2) = table();
        apply_session_event(&mut sessions2, &mut finished2, &ev(EventKind::Activity, 1000, Some("Bash"), ""));
        let d = apply_session_event(&mut sessions2, &mut finished2, &ev(EventKind::RunAborted, 3000, None, ""));
        assert!(!d.suppressed_echo, "中断回合的 SessionEnd 不是回声");
        assert!(d.changed);
        assert!(sessions2.is_empty(), "中断后不得继续留在运行中列表");
    }

    #[test]
    fn idle_echo_after_completion_does_not_relight_waiting() {
        // TraeCode 实测序列：回合结束后 Stop 立即跟一条 Notification，
        // 流光应在完成色后停留淡出，而不是被压成等待色
        let (mut sessions, mut finished) = table();
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, None, "问题"));
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 2000, None, ""));
        assert!(sessions.is_empty());

        // 紧随其后的打断 = 空闲回声：不建档、标记回声
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::InputRequired, 2500, None, ""));
        assert!(d.suppressed_echo);
        assert!(!d.changed);
        assert!(sessions.is_empty(), "回声不得把刚结束的会话重新建档");
        // 权限请求类同理
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::PermissionRequired, 2600, None, ""));
        assert!(d.suppressed_echo);
        assert!(sessions.is_empty());

        // 宽限窗过后：视为真实等待，正常建档（orange）
        let late = 2000 + IDLE_ECHO_GRACE_MS + 1;
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::InputRequired, late, None, ""));
        assert!(!d.suppressed_echo);
        assert!(d.changed);
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::WaitingInput);

        // 真实等待中又来一轮「新回合 → 完成 → 回声」：回声只压刚结束的那次
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, late + 100, None, "继续"));
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, late + 200, None, ""));
        assert!(sessions.is_empty());
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::InputRequired, late + 250, None, ""));
        assert!(d.suppressed_echo);
        assert!(sessions.is_empty());
    }

    #[test]
    fn no_heartbeat_agent_waiting_after_completion_still_visible() {
        // Claude Code 系（无心跳）：终态事件建不了档 → 不记终态时刻，
        // 其后哪怕紧贴着的打断也按真等待建档（行为与修复前一致）
        let (mut sessions, mut finished) = table();
        assert!(!apply_session_event(&mut sessions, &mut finished, &ev(EventKind::RunCompleted, 1000, None, "")).changed);
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::InputRequired, 1100, None, "问题?"));
        assert!(!d.suppressed_echo);
        assert!(d.changed);
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::WaitingInput);
    }

    #[test]
    fn waiting_event_creates_entry_without_heartbeat() {
        // 未注册心跳事件的 agent（如 claude-code 默认配置）：打断事件也能建档，
        // 「等待中」同样可见
        let (mut sessions, mut finished) = table();
        assert!(apply_session_event(&mut sessions, &mut finished, &ev(EventKind::InputRequired, 1000, None, "问题?")).changed);
        assert_eq!(sessions["trae-code|s1"].phase, SessionPhase::WaitingInput);
        // 同相位重复打断：无变化
        assert!(!apply_session_event(&mut sessions, &mut finished, &ev(EventKind::InputRequired, 1100, None, "")).changed);
    }

    #[test]
    fn quiet_sessions_survive_snapshot_and_unrelated_events() {
        for kind in [EventKind::Activity, EventKind::PermissionRequired, EventKind::InputRequired] {
            let (mut sessions, mut finished) = table();
            apply_session_event(&mut sessions, &mut finished, &ev(kind, 1000, Some("LongTool"), ""));
            let late = 1000 + 24 * 60 * 60 * 1000;
            assert_eq!(sessions_snapshot(&sessions).len(), 1);
            let mut other = ev(EventKind::Activity, late, Some("Read"), "");
            other.session_id = "other".into();
            let delta = apply_session_event(&mut sessions, &mut finished, &other);
            assert!(delta.changed);
            assert_eq!(sessions.len(), 2);
            assert_eq!(sessions["trae-code|s1"].started_at, 1000);
            let end = ev(EventKind::RunAborted, late + 1, None, "");
            apply_session_event(&mut sessions, &mut finished, &end);
            assert!(!sessions.contains_key("trae-code|s1"));
            assert!(sessions.contains_key("trae-code|other"));
        }
    }

    #[test]
    fn log_activity_updates_existing_session_timestamp() {
        // 日志存活心跳：长静默期间 agent 日志还在写 → 刷新已有条目的 last_activity
        let stale = REPLAY_MAX_AGE_MS;
        let (mut sessions, mut finished) = table();
        apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, 1000, Some("Agent"), ""));
        // 较久没有 hook，日志活动仍应刷新条目的最后活动时间
        let now = 1000 + stale + 1;
        assert!(touch_session_at(&mut sessions, "trae-code", "s1", now - stale / 2));
        assert_eq!(sessions["trae-code|s1"].last_activity, now - stale / 2);
        let d = apply_session_event(&mut sessions, &mut finished, &ev(EventKind::Activity, now, Some("Read"), ""));
        assert!(d.changed);
        assert_eq!(sessions["trae-code|s1"].last_activity, now);
        assert!(sessions.contains_key("trae-code|s1"), "条目应保留");

        // 刷不到的会话不建档：日志里的陈年会话不该造出幻影条目
        assert!(!touch_session_at(&mut sessions, "trae-code", "unknown", now));
        assert!(!sessions.contains_key("trae-code|unknown"));
    }

    #[test]
    fn subagent_activity_touches_ancestors_recursively() {
        // 子代理活动沿血缘链向祖先传播存活：root ← mid ← leaf
        let stale = REPLAY_MAX_AGE_MS;
        let (mut sessions, mut finished) = table();
        for (sid, parent) in [("s1", None), ("s2", Some("s1")), ("s3", Some("s2"))] {
            let mut e = ev(EventKind::Activity, 1000, Some("Agent"), "");
            e.session_id = sid.into();
            e.parent_session_id = parent.map(str::to_string);
            apply_session_event(&mut sessions, &mut finished, &e);
        }
        assert_eq!(sessions.len(), 3, "三代会话都建档");
        // leaf 的事件（管道里由 apply 刷自己的条目）向上传播：mid 与 root 都续命
        let now = 1000 + stale + 1;
        touch_ancestors_at(&mut sessions, session_key("trae-code", "s2"), now - 1);
        for sid in ["s1", "s2"] {
            let s = &sessions[&session_key("trae-code", sid)];
            assert!(now - s.last_activity < stale, "{sid} 应被子代理活动续命");
        }
        // 中间断链（祖先条目不在表里）到此为止：不 panic、不建条目
        touch_ancestors_at(&mut sessions, session_key("trae-code", "ghost"), now);
        assert!(!sessions.contains_key(&session_key("trae-code", "ghost")));
        // 环状血缘（外部输入不可信）不死循环：深度上限兜底
        sessions.get_mut(&session_key("trae-code", "s1")).unwrap().parent_key = Some(session_key("trae-code", "s2"));
        touch_ancestors_at(&mut sessions, session_key("trae-code", "s2"), now);
    }

    /// 血缘下发口径：快照里 `parent` = **父会话 id 本体**（前端拿它与 `session_id`
    /// 精确比对、并判断父行是否还在快照里），内部用的 `agent|id` key（`parent_key`）
    /// **不得**出现在序列化结果里。
    #[test]
    fn snapshot_exposes_full_parent_id_and_hides_lineage_key() {
        let (mut sessions, mut finished) = table();
        let parent_id = "sess_4b98fe9a-84ec-4cf9-8872-b8ec9fb1fdb2";
        let mut root = ev(EventKind::Activity, 1000, None, "");
        root.session_id = parent_id.into();
        apply_session_event(&mut sessions, &mut finished, &root);
        let mut child = ev(EventKind::Activity, 1100, None, "");
        child.session_id = "sess_child_1".into();
        child.parent_session_id = Some(parent_id.into());
        apply_session_event(&mut sessions, &mut finished, &child);

        let snap = sessions_snapshot(&sessions);
        let child = snap.iter().find(|s| s.session_id == "sess_child_1").expect("子代理条目");
        // 完整 id 而不是尾 6 位：前端能拿它精确等于父行的 session_id（截断就只能猜，
        // 多工作区并存时两边的子代理行会长得一模一样）
        assert_eq!(child.parent.as_deref(), Some(parent_id), "父会话 id 原样下发");
        assert!(
            snap.iter().any(|s| Some(s.session_id.as_str()) == child.parent.as_deref()),
            "下发的 parent 必须能与快照里某条 session_id 精确对上"
        );
        assert_eq!(
            child.parent_key.as_deref(),
            Some(format!("trae-code|{parent_id}").as_str()),
            "内部血缘边仍是完整 key（touch_ancestors_at 要用）"
        );
        let json = serde_json::to_string(child).unwrap();
        assert!(json.contains(&format!("\"parent\":\"{parent_id}\"")), "快照必须带 parent: {json}");
        assert!(!json.contains("parent_key"), "内部血缘边不得出快照: {json}");

        // 主会话不带 parent 字段（skip_serializing_if）：前端据此把「无父」与「父未知」分开
        let root = snap.iter().find(|s| s.session_id == parent_id).expect("主会话条目");
        assert_eq!(root.parent, None);
        assert!(!serde_json::to_string(root).unwrap().contains("parent"), "主会话不该有这个字段");
    }

    /// 血缘回填：建档事件拿不到 `parent_session_id` 时（DSH 会话头异步加载，
    /// 插件心跳缓存了空血缘），后续带血缘的心跳必须补上——否则这条子代理终生被当成
    /// 主会话，在卡片上与真正的会话并排显示（用户看到的「子代理跑到别的会话下面」）。
    /// 两条心跳路径都要覆盖：带工具名的 Activity 与 DSH 保活用的 ToolFinished。
    #[test]
    fn lineage_is_backfilled_by_later_heartbeats() {
        let parent_id = "sess_parent_001";
        let (mut sessions, mut finished) = table();
        let key = session_key("dsh", "sess_child_001");

        // 建档时没血缘（模拟插件读到空 parentSession）
        let mut first = ev(EventKind::Activity, 1000, Some("Bash"), "");
        first.agent = "dsh".into();
        first.session_id = "sess_child_001".into();
        first.parent_session_id = None;
        apply_session_event(&mut sessions, &mut finished, &first);
        assert_eq!(sessions[&key].parent, None, "建档时确实没有血缘");

        // 之后的心跳带上血缘 → 回填，并且必须标成 urgent（结构变化，快照立即推）
        let mut second = ev(EventKind::Activity, 2000, Some("Bash"), "");
        second.agent = "dsh".into();
        second.session_id = "sess_child_001".into();
        second.parent_session_id = Some(parent_id.into());
        let d = apply_session_event(&mut sessions, &mut finished, &second);
        assert!(d.changed && d.urgent, "回填血缘 = 结构变化，必须立即推快照");
        assert_eq!(sessions[&key].parent.as_deref(), Some(parent_id), "parent 回填成父会话 id 本体");
        assert_eq!(
            sessions[&key].parent_key.as_deref(),
            Some(format!("dsh|{parent_id}").as_str()),
            "parent_key 同步回填（touch_ancestors_at 要用）"
        );

        // 已有血缘不被覆盖（血缘不会变，也别让伪造事件改写既有归属）
        let mut third = ev(EventKind::Activity, 3000, Some("Bash"), "");
        third.agent = "dsh".into();
        third.session_id = "sess_child_001".into();
        third.parent_session_id = Some("sess_attacker".into());
        apply_session_event(&mut sessions, &mut finished, &third);
        assert_eq!(sessions[&key].parent.as_deref(), Some(parent_id), "不覆盖已有血缘");

        // ToolFinished（DSH keepalive 用的就是它）同样要能回填
        let (mut sessions2, mut finished2) = table();
        // 第一条建档**必须**非 keepalive：keepalive 按设计绝不建档（防幻影行）
        let mut k1 = ev(EventKind::ToolFinished, 1000, None, "");
        k1.agent = "dsh".into();
        k1.session_id = "sess_child_002".into();
        k1.parent_session_id = None;
        k1.keepalive = false;
        apply_session_event(&mut sessions2, &mut finished2, &k1);
        assert!(sessions2.contains_key(&session_key("dsh", "sess_child_002")), "首条非 keepalive 已建档");
        let mut k2 = ev(EventKind::ToolFinished, 2000, None, "");
        k2.agent = "dsh".into();
        k2.session_id = "sess_child_002".into();
        k2.parent_session_id = Some(parent_id.into());
        k2.keepalive = true;
        let d2 = apply_session_event(&mut sessions2, &mut finished2, &k2);
        assert!(d2.urgent, "ToolFinished 回填也要立即推");
        assert_eq!(
            sessions2[&session_key("dsh", "sess_child_002")].parent.as_deref(),
            Some(parent_id),
            "保活心跳也能补上血缘"
        );
    }

    /// ZCode 子代理生命周期（日志看门狗合成的事件形态，2026-10-21）：子代理不触发
    /// 任何 hook，看门狗把日志行折成带 `parent_session_id` + `is_subagent` 的
    /// Activity / RunCompleted——这条测试用**与 abort_watch 完全相同的构造**钉住
    /// 「建档挂树 → 工具相位 → 摘表」整条链路，前端据此渲染 `↳` + 「子代理」标记。
    #[test]
    fn zcode_log_synthesized_subagent_lifecycle_creates_and_clears_row() {
        let (mut sessions, mut finished) = table();
        let parent_id = "session_4b98fe9a84ec4cf98872b8ec9fb1fdb2";
        let sub_id = "sess_subagent_agent_55166edb-f294-4605-9f31-bad5885b3754";

        // 父会话在跑（主会话自己的 hook 通道：PreToolUse Agent）
        let mut p = ev(EventKind::Activity, 1000, Some("Agent"), "");
        p.agent = "zcode".into();
        p.session_id = parent_id.into();
        apply_session_event(&mut sessions, &mut finished, &p);

        // 看门狗合成 turn.started → Activity（无工具名，思考中），带血缘建档
        let mut start = ev(EventKind::Activity, 1100, None, "");
        start.agent = "zcode".into();
        start.session_id = sub_id.into();
        start.is_subagent = true;
        start.parent_session_id = Some(parent_id.into());
        apply_session_event(&mut sessions, &mut finished, &start);
        let key = session_key("zcode", sub_id);
        let s = &sessions[&key];
        assert_eq!(s.phase, SessionPhase::Thinking, "turn.started 建档为思考中");
        assert_eq!(s.parent.as_deref(), Some(parent_id), "建档即带血缘（前端挂树判据）");
        assert_eq!(s.parent_key.as_deref(), Some(format!("zcode|{parent_id}").as_str()));

        // 看门狗合成 tool.call.started → Activity（带工具名，执行工具）
        let mut tool = ev(EventKind::Activity, 1200, Some("Read"), "");
        tool.agent = "zcode".into();
        tool.session_id = sub_id.into();
        tool.is_subagent = true;
        tool.parent_session_id = Some(parent_id.into());
        apply_session_event(&mut sessions, &mut finished, &tool);
        assert_eq!(sessions[&key].phase, SessionPhase::ToolRunning, "工具行折成执行工具");
        assert_eq!(sessions[&key].last_tool.as_deref(), Some("Read"));

        // 父会话仍在（子代理活动经 parent_session_id 向祖先传播存活，不在本表断言——
        // 由 touch_ancestors 的专项测试覆盖）
        assert!(sessions.contains_key(&session_key("zcode", parent_id)));

        // 看门狗合成 turn.completed → RunCompleted 摘表；父会话不受影响
        let mut done = ev(EventKind::RunCompleted, 1300, None, "");
        done.agent = "zcode".into();
        done.session_id = sub_id.into();
        done.is_subagent = true;
        done.parent_session_id = Some(parent_id.into());
        let d = apply_session_event(&mut sessions, &mut finished, &done);
        assert!(d.changed, "摘表是状态变化");
        assert!(!sessions.contains_key(&key), "turn.completed 后子代理行收掉");
        assert!(sessions.contains_key(&session_key("zcode", parent_id)), "父会话照常在跑");
    }

    /// 自指血缘（`parent_session_id == session_id`）在建档路径也要挡掉。
    ///
    /// 不挡的后果不是「少一层缩进」而是整条会话从界面上消失：前端 `sessionRows` 把它判成
    /// 子代理 → 找不到父行 → 合成一个同 key（`agent|session_id`）的占位父行 → 真行被
    /// `visited` 吃掉。剩下的假行没有徽标、没有 prompt，还被判为子代理，通知 / 音效 /
    /// 全屏特效一并被门挡掉。
    #[test]
    fn self_referential_parent_is_rejected_on_insert_too() {
        let (mut sessions, mut finished) = table();
        let mut selfref = ev(EventKind::Activity, 1000, None, "");
        selfref.agent = "dsh".into();
        selfref.session_id = "sess_self_001".into();
        selfref.parent_session_id = Some("sess_self_001".into());
        apply_session_event(&mut sessions, &mut finished, &selfref);

        let s = &sessions[&session_key("dsh", "sess_self_001")];
        assert_eq!(s.parent, None, "自指血缘不得写进 parent（否则前端只剩一条假行）");
        assert_eq!(s.parent_key, None, "parent_key 同步不写");

        // 空串同样按「没有血缘」处理
        let (mut sessions2, mut finished2) = table();
        let mut empty = ev(EventKind::Activity, 1000, None, "");
        empty.agent = "dsh".into();
        empty.session_id = "sess_empty_001".into();
        empty.parent_session_id = Some(String::new());
        apply_session_event(&mut sessions2, &mut finished2, &empty);
        assert_eq!(sessions2[&session_key("dsh", "sess_empty_001")].parent, None);
    }

    /// 回填路径要覆盖**所有**带新鲜血缘的既有行分支，不只是 Activity / ToolFinished：
    /// DSH 的授权请求、提问、工具失败都带 `parent_session_id`，而「建档时空血缘、之后只等到
    /// 授权或提问」的子代理没有别的回填机会（keepalive 不建档、周期心跳的 parent 是插件
    /// 启动时缓存的那份）——漏一条就一直当主会话显示。
    #[test]
    fn lineage_is_backfilled_by_waiting_and_failure_events() {
        let parent_id = "sess_parent_002";
        for (kind, phase_msg) in [
            (EventKind::PermissionRequired, "授权请求"),
            (EventKind::InputRequired, "提问"),
            (EventKind::ToolFailed, "工具失败"),
        ] {
            let (mut sessions, mut finished) = table();
            let key = session_key("dsh", "sess_child_003");
            let mut first = ev(EventKind::ToolFinished, 1000, None, "");
            first.agent = "dsh".into();
            first.session_id = "sess_child_003".into();
            first.parent_session_id = None;
            first.keepalive = false;
            apply_session_event(&mut sessions, &mut finished, &first);
            assert_eq!(sessions[&key].parent, None, "{phase_msg}: 建档时确实没有血缘");

            let mut second = ev(kind, 2000, Some("Bash"), "");
            second.agent = "dsh".into();
            second.session_id = "sess_child_003".into();
            second.parent_session_id = Some(parent_id.into());
            let d = apply_session_event(&mut sessions, &mut finished, &second);
            assert!(d.urgent, "{phase_msg}: 回填血缘 = 结构变化，必须立即推快照");
            assert_eq!(
                sessions[&key].parent.as_deref(),
                Some(parent_id),
                "{phase_msg}: 也要回填血缘"
            );
        }
    }

    #[test]
    fn clear_history_by_kind_and_all() {
        let state = AppState::new(BarkConfig::default(), std::path::PathBuf::from("config.json"));
        let ids = {
            let mut h = lock(&state.history);
            h.push_back(ev(EventKind::RunCompleted, 1000, None, ""));
            h.push_back(ev(EventKind::RunFailed, 2000, None, ""));
            h.push_back(ev(EventKind::RunCompleted, 3000, None, ""));
            h.iter().map(|e| e.id.clone()).collect::<Vec<_>>()
        };
        // 「清空当前筛选」：只掉该类型，别的类型必须留下（否则等于误删）；
        // 返回值必须是被删事件的 id（前端按它删本地副本，不能按本地快照删）
        let mut cleared = state.clear_history(Some(EventKind::RunCompleted));
        cleared.sort();
        let mut want = vec![ids[0].clone(), ids[2].clone()];
        want.sort();
        assert_eq!(cleared, want, "只应清掉 RunCompleted 的两条");
        let left: Vec<EventKind> = lock(&state.history).iter().map(|e| e.kind).collect();
        assert_eq!(left, vec![EventKind::RunFailed]);

        // 「清空显示」：全部清空，返回剩下那条的 id
        assert_eq!(state.clear_history(None), vec![ids[1].clone()]);
        assert!(lock(&state.history).is_empty());
        // 空历史重复清空：幂等，返回空列表
        assert!(state.clear_history(None).is_empty());
        assert!(state.clear_history(Some(EventKind::RunFailed)).is_empty());
    }

    #[test]
    fn startup_warnings_are_cleared_per_agent() {
        let state = AppState::new(BarkConfig::default(), std::path::PathBuf::from("config.json"));
        state.set_startup_warnings(vec![
            StartupWarning { agent: "qoder".into(), message: "qoder 告警".into(), informational: false },
            StartupWarning { agent: "dsh".into(), message: "dsh 告警".into(), informational: false },
            StartupWarning { agent: "dsh".into(), message: "重启 dsh 提醒".into(), informational: true },
        ]);
        assert_eq!(state.startup_warnings(), vec!["qoder 告警", "dsh 告警"]);
        assert_eq!(state.startup_notices(), vec!["重启 dsh 提醒"]);

        // 用户处理了 qoder：只清它那条，别的 agent 的告警不该被顺手抹掉
        state.clear_startup_warnings("qoder");
        assert_eq!(state.startup_warnings(), vec!["dsh 告警"]);
        // 重复清理与未知 agent：幂等
        state.clear_startup_warnings("qoder");
        state.clear_startup_warnings("nope");
        assert_eq!(state.startup_warnings(), vec!["dsh 告警"]);
        assert_eq!(state.startup_notices(), vec!["重启 dsh 提醒"]);
        state.clear_startup_warnings("dsh");
        assert!(state.startup_warnings().is_empty());
        assert!(state.startup_notices().is_empty());
    }

    #[test]
    fn drop_agent_sessions_matches_whole_agent_id() {
        let state = AppState::new(BarkConfig::default(), std::path::PathBuf::from("config.json"));
        {
            let mut s = lock(&state.active_sessions);
            for key in ["ds|s1", "dsh|s1", "dsh|s2"] {
                let mut e = ev(EventKind::Activity, 1000, Some("Read"), "");
                e.agent = key.split('|').next().unwrap().to_string();
                e.session_id = key.split('|').nth(1).unwrap().to_string();
                s.insert(key.to_string(), new_session(&e, SessionPhase::ToolRunning));
            }
        }
        // 前缀必须带分隔符匹配："ds" 不能摘掉 "dsh" 的会话
        let (changed, empty) = drop_agent_sessions(&state, "ds");
        assert!(changed && !empty, "只摘掉 ds 自己那条");
        assert_eq!(lock(&state.active_sessions).len(), 2);
        let (changed, empty) = drop_agent_sessions(&state, "dsh");
        assert!(changed && empty, "dsh 两条都摘掉后表为空");
        assert!(lock(&state.active_sessions).is_empty());
        // 幂等：没有该 agent 的条目时什么都不发生
        assert_eq!(drop_agent_sessions(&state, "dsh"), (false, true));
    }

    /// 摘完会话后的流光善后必须覆盖三种情形：漏掉 Refresh 会把僵尸等待色（橙色）留在
    /// 屏幕上，漏掉 Reset 会留下一盏熄不掉的灯——两者都实测过（后者正是「关闭最后一个
    /// 在跑的 agent 接入后灯一直亮」的根因）。
    #[test]
    fn glow_after_drop_covers_all_three_cases() {
        // 表空了、当前不是终态 → 收回
        assert_eq!(glow_after_drop(true, false), GlowAfterDrop::Reset);
        // 表空了但当前是终态绿/红 → 不打断，让它自己淡出
        assert_eq!(glow_after_drop(true, true), GlowAfterDrop::Keep);
        // 还有别的会话在跑 → 按剩余会话重新推导（哪怕当前亮的是终态）
        assert_eq!(glow_after_drop(false, false), GlowAfterDrop::Refresh);
        assert_eq!(glow_after_drop(false, true), GlowAfterDrop::Refresh);
    }

    #[test]
    fn sessions_for_ui_hides_disabled_agents() {
        let mut cfg = BarkConfig::default();
        cfg.set_agent_enabled("dsh", false); // 显式关闭
        let state = AppState::new(cfg, std::path::PathBuf::from("config.json"));
        let now = bark_core::now_millis();
        {
            let mut s = lock(&state.active_sessions);
            for (agent, sid) in [("dsh", "s1"), ("qoder", "s2")] {
                let mut e = ev(EventKind::Activity, now, Some("Read"), "");
                e.agent = agent.to_string();
                e.session_id = sid.to_string();
                s.insert(format!("{agent}|{sid}"), new_session(&e, SessionPhase::ToolRunning));
            }
        }
        let out = sessions_for_ui(&state);
        assert_eq!(out.len(), 1, "已关闭接入的 agent 不该出现在面板里");
        assert_eq!(out[0].agent, "qoder");
        // 只是不展示、条目本身保留：重新开启后不必等新事件就能再看到它（僵死照旧由 GC 淘汰）
        assert_eq!(lock(&state.active_sessions).len(), 2);
    }

    #[test]
    fn quiet_hours() {
        assert!(in_quiet_hours(&["00:00-24:00".into()]));
        // 跨零点：23:00-08:00 在 02:00 命中、在 12:00 不命中
        let cross = vec!["23:00-08:00".to_string()];
        assert!(in_quiet_hours_at(&cross, 2 * 60));
        assert!(!in_quiet_hours_at(&cross, 12 * 60));
        // 普通区间
        let day = vec!["12:30-13:30".to_string()];
        assert!(in_quiet_hours_at(&day, 13 * 60));
        assert!(!in_quiet_hours_at(&day, 14 * 60));
        // 空配置
        assert!(!in_quiet_hours_at(&[], 0));
    }

    #[test]
    fn parse_range() {
        assert_eq!(parse_hhmm_range("23:00-08:00"), Some((1380, 480)));
        assert_eq!(parse_hhmm_range("bad"), None);
        assert_eq!(parse_hhmm("24:00"), Some(1440));
        assert_eq!(parse_hhmm("25:00"), None);
    }

    #[test]
    fn toggle_mute_flips_back() {
        // B1 回归：连续切换两次必须回到未静音（swap(true) 的旧实现会卡在静音态）
        let state = AppState::new(BarkConfig::default(), std::path::PathBuf::from("config.json"));
        assert!(!state.is_muted());
        assert!(state.toggle_mute());
        assert!(state.is_muted());
        assert!(!state.toggle_mute());
        assert!(!state.is_muted());
        // 再切一轮确认可反复切换
        assert!(state.toggle_mute());
        assert!(state.is_muted());
    }

    fn notification(body: &str) -> Notification {
        Notification {
            title: "t".into(),
            body: body.into(),
            event: EventKind::RunCompleted,
            agent: "workbuddy".into(),
            project: None,
        }
    }

    /// 测试用临时目录（不引 uuid 依赖：时间戳 + 进程内自增计数足够唯一）
    fn temp_dir() -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "agent-bark-test-{}-{}",
            bark_core::now_millis(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// §1.4 回归①：同 key 两事件落聚合窗内 → 一条通知 +「合并了 1 条」。
    /// 旧实现在 6s 窗内把第二条整条丢弃（不通知、不入 pending、不计 merged），
    /// 「合并了 N 条」在默认配置下永远走不到。
    #[test]
    fn same_key_events_in_window_merge_into_one_notification() {
        let mut pending: HashMap<String, PendingNotify> = HashMap::new();
        let key = "workbuddy|run_completed|s1".to_string();
        // 第一条：无 pending → 进聚合窗
        assert_eq!(notify_action(false, pending.contains_key(&key), false), NotifyAction::Enqueue);
        pending.insert(
            key.clone(),
            PendingNotify { notification: notification("done"), merged: 0, seq: 1, bound: BoundChannels::default() },
        );
        // 第二条（聚合窗内）：命中 pending → 合并计数，绝不丢
        assert_eq!(notify_action(false, pending.contains_key(&key), true), NotifyAction::Merge);
        pending.get_mut(&key).unwrap().merged += 1;
        // 到点仍只派发一条通知，附注合并条数
        let p = claim_pending(&mut pending, &key, 1).expect("本代定时器正常认领");
        assert_eq!(p.merged, 1);
        assert_eq!(
            append_merged_note(p.notification.body.clone(), p.merged, bark_core::Lang::Zh),
            "done\n（合并了 1 条同类事件）"
        );
        assert_eq!(
            append_merged_note(p.notification.body.clone(), p.merged, bark_core::Lang::En),
            "done\n(merged 1 similar events)"
        );
        assert!(pending.is_empty());
    }

    /// §1.4 回归②：hook 型 agent 不被 6s 窗丢弃——窗外 2s 的第二条真实事件
    ///（快速追问两回合各自完成）必须进新聚合窗照常通知；聚合窗内则合并。
    #[test]
    fn hook_agent_real_second_event_is_never_dropped() {
        assert_eq!(notify_action(false, false, true), NotifyAction::Enqueue, "窗外 2s 的第二条不丢");
        assert_eq!(notify_action(false, true, true), NotifyAction::Merge, "窗内走合并而不是丢弃");
        assert_eq!(notify_action(false, false, false), NotifyAction::Enqueue);
    }

    /// §1.4 回归③：仅监控型 agent 的撕裂快照重复（6s 内、无 pending）被整条压制
    #[test]
    fn watch_agent_torn_snapshot_duplicate_is_suppressed() {
        assert_eq!(notify_action(true, false, true), NotifyAction::Suppress);
        assert_eq!(notify_action(true, true, true), NotifyAction::Merge, "有 pending 合并计数，不压制");
        assert_eq!(notify_action(true, false, false), NotifyAction::Enqueue, "窗外照常");
        // 只有监控型受 6s 窗压制
        assert!(is_watch_agent("kimi-work") && is_watch_agent("workbuddy"));
        assert!(!is_watch_agent("claude-code") && !is_watch_agent("zcode"));
        assert!(!is_watch_agent("retired-agent"), "未知 id 按 hook 型对待");
    }

    /// §2.3 回归：聚合派发定时器带世代号——旧定时器不得提前派发新一代条目
    #[test]
    fn flush_timer_only_claims_its_own_generation() {
        let mut pending: HashMap<String, PendingNotify> = HashMap::new();
        let key = "k".to_string();
        pending.insert(
            key.clone(),
            PendingNotify { notification: notification("old"), merged: 0, seq: 1, bound: BoundChannels::default() },
        );
        // 旧定时器到点前，同 key 的新一代条目已就位
        pending.insert(
            key.clone(),
            PendingNotify { notification: notification("new"), merged: 0, seq: 2, bound: BoundChannels::default() },
        );
        // 旧定时器（seq=1）认领失败，条目原样放回（新条目的聚合窗不被截断）
        assert!(claim_pending(&mut pending, &key, 1).is_none());
        assert_eq!(pending[&key].seq, 2, "条目必须原样放回");
        assert_eq!(pending[&key].notification.body, "new");
        // 新定时器正常认领
        let p = claim_pending(&mut pending, &key, 2).expect("本代定时器认领成功");
        assert_eq!(p.seq, 2);
        // 无条目时幂等
        assert!(claim_pending(&mut pending, &key, 2).is_none());
    }

    /// §1.6 回归：stale 补投不得驱动 glow/音效（历史与通知保留）。
    /// 附 §1.7 交接（S1）：被服务端夹到 now-1h 的过旧事件必须判 stale、不建档。
    #[test]
    fn stale_replay_drives_neither_glow_nor_sound() {
        assert!(!should_drive_glow(true, false));
        assert!(!should_drive_glow(true, true));
        assert!(should_drive_glow(false, false));
        assert!(!should_drive_glow(false, true));

        // S1：now-1h（服务端夹取下限）的事件比补投状态有效期（10min）更老 → stale
        {
            let mut old = ev(EventKind::RunFailed, 0, None, "boom");
            old.timestamp = bark_core::now_millis() - 60 * 60 * 1000;
            assert!(is_stale_replay(&old), "被夹到 now-1h 的过旧事件必须判 stale");
            let (mut sessions, mut finished) = table();
            let d = apply_session_event_inner(&mut sessions, &mut finished, &old, is_stale_replay(&old));
            assert!(!d.changed && !d.urgent && sessions.is_empty(), "stale 事件不建档");
        }
    }

    /// §2.10 回归（重启模拟）：新实例从 seen-ids 加载后旧 id 被判重；
    /// 心跳/工具收尾不落盘（不值跨重启判重）
    #[test]
    fn seen_ids_survive_restart() {
        assert!(persist_seen(EventKind::RunCompleted));
        assert!(persist_seen(EventKind::RunFailed));
        assert!(persist_seen(EventKind::InputRequired));
        assert!(!persist_seen(EventKind::Activity), "心跳不落盘");
        assert!(!persist_seen(EventKind::ToolFinished), "工具收尾不落盘");

        let dir = temp_dir();
        let path = dir.join("seen-ids.jsonl");
        {
            let mut first = RecentIds::load(path.clone());
            assert!(!first.seen("evt-1", true));
            assert!(first.seen("evt-1", true), "进程内判重");
            assert!(!first.seen("hb-1", false), "心跳新 id 照常放行");
        }
        // 重启模拟：新实例加载后旧 id 被判重
        let mut second = RecentIds::load(path.clone());
        assert!(second.seen("evt-1", true), "跨 daemon 重启必须仍判重（§2.10）");
        assert!(!second.seen("hb-1", false), "未持久化的心跳不跨重启判重");
        assert!(!second.seen("evt-2", true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §2.10：seen-ids 文件有界——启动时裁到 CAP=2048 行（窗口本身也只有 CAP）
    #[test]
    fn seen_ids_log_trimmed_to_cap_at_startup() {
        let dir = temp_dir();
        let path = dir.join("seen-ids.jsonl");
        let total = RecentIds::CAP + 52;
        let body: String = (0..total).map(|i| format!("id-{i}\n")).collect();
        std::fs::write(&path, body).unwrap();

        let ids = RecentIds::load(path.clone());
        assert!(ids.set.contains("id-2099") || ids.set.contains(&format!("id-{}", total - 1)));
        assert_eq!(ids.order.len(), RecentIds::CAP, "只保留尾部 CAP 条");
        assert!(!ids.set.contains("id-0"), "最旧的被淘汰");
        // 文件本身也裁到 CAP 行
        let lines = std::fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(lines, RecentIds::CAP);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §4.4 回归：纯 last_activity/计数变化的快照推送节流到 ≥500ms 一次；
    /// 相位跃迁/建档/摘档（urgent）立即推
    #[test]
    fn snapshot_push_is_throttled_but_urgent_pushes_immediately() {
        let last = Mutex::new(None);
        assert!(should_push_snapshot(&last, false), "首次照常推");
        assert!(!should_push_snapshot(&last, false), "500ms 内纯活跃时间刷新被节流");
        assert!(!should_push_snapshot(&last, false));
        assert!(should_push_snapshot(&last, true), "相位跃迁/建档/摘档立即推");
        // 超过窗口后照常（Instant 单调钟，墙钟跳变不影响窗口）
        *lock(&last) = Instant::now().checked_sub(std::time::Duration::from_millis(600));
        assert!(should_push_snapshot(&last, false));
    }

    /// §1.7（客户端半边）：recent_notified 的 6s 窗用 Instant 单调钟，
    /// 窗口从上一次落点起算、到期必须放行（墙钟回拨不会造成通知黑洞）
    #[test]
    fn recent_notified_window_expires_on_monotonic_clock() {
        let mut recent: HashMap<String, Instant> = HashMap::new();
        recent.insert("k".into(), Instant::now());
        assert!(recent_notified(&mut recent, "k"), "6s 窗内判重");
        // 判定不刷新时间戳：窗口从上一次落点起算
        assert!(recent_notified(&mut recent, "k"));
        // 7s 前的落点已过期：放行并清掉条目（无黑洞）
        recent.insert("k".into(), Instant::now().checked_sub(std::time::Duration::from_secs(7)).unwrap());
        assert!(!recent_notified(&mut recent, "k"));
        assert!(recent.is_empty(), "过期条目顺手清理（map 有界）");
    }

    /// §2.5 回归：免打扰在**派发时**复查（入窗时未免打扰、到点已免打扰的不再推送）；
    /// 起止相同的区间恒为空集，按非法跳过（不再「配了但不生效」）
    #[test]
    fn dispatch_rechecks_quiet_and_empty_range_is_rejected() {
        assert!(dispatch_gate(false, false));
        assert!(!dispatch_gate(true, false), "静音不推送");
        assert!(!dispatch_gate(false, true), "派发时已入免打扰 → 不推送");
        // "23:00-23:00"：头含尾不含恒为空集 → 非法跳过
        assert_eq!(parse_hhmm_range("23:00-23:00"), None, "起止相同的区间按非法跳过");
        assert_eq!(parse_hhmm_range("23:00-08:00"), Some((1380, 480)));
        assert!(!in_quiet_hours_at(&["23:00-23:00".to_string()], 23 * 60 + 30));
    }

    /// §2.6 回归：sessions_for_ui 与事件管道门同用 agent_disabled（首条匹配）。
    /// 重复 kind 条目「首 true 次 false」时事件照进状态表，会话必须仍显示
    /// （旧实现按「任一条目 !enabled」隐藏，自相矛盾）。
    #[test]
    fn sessions_for_ui_follows_first_match_disabled_semantics() {
        let mut cfg = BarkConfig::default();
        cfg.set_agent_enabled("dsh", true);
        cfg.agents.push(bark_core::AgentState { kind: "dsh".into(), enabled: false });
        let state = AppState::new(cfg, std::path::PathBuf::from("config.json"));
        let now = bark_core::now_millis();
        {
            let mut s = lock(&state.active_sessions);
            let mut e = ev(EventKind::Activity, now, Some("Read"), "");
            e.agent = "dsh".into();
            e.session_id = "s1".into();
            s.insert("dsh|s1".to_string(), new_session(&e, SessionPhase::ToolRunning));
        }
        let out = sessions_for_ui(&state);
        assert_eq!(out.len(), 1, "重复条目首 true 次 false → 会话仍显示（首条匹配口径）");
        // 反向：首条 false → 隐藏（与 agent_disabled 同口径）
        let mut cfg2 = BarkConfig::default();
        cfg2.set_agent_enabled("dsh", false);
        cfg2.agents.push(bark_core::AgentState { kind: "dsh".into(), enabled: true });
        let state2 = AppState::new(cfg2, std::path::PathBuf::from("config.json"));
        {
            let mut s = lock(&state2.active_sessions);
            let mut e = ev(EventKind::Activity, now, Some("Read"), "");
            e.agent = "dsh".into();
            e.session_id = "s1".into();
            s.insert("dsh|s1".to_string(), new_session(&e, SessionPhase::ToolRunning));
        }
        assert!(sessions_for_ui(&state2).is_empty(), "首条 false → 隐藏（与管道门一致）");
    }

    /// §2.11 回归：空 session_id 事件只入历史与事件流，不进状态机/glow/音效/通知聚合
    ///（否则 `"agent|"` 幻影会话凭空建档、点亮无主光效）
    #[test]
    fn empty_session_id_events_skip_state_machine() {
        assert_eq!(session_key("claude-code", ""), "claude-code|", "幻影键形态（回归说明）");
        let mut e = ev(EventKind::Activity, 1000, None, "");
        e.session_id = String::new();
        assert!(skips_state_machine(&e));
        e.session_id = "   ".into();
        assert!(skips_state_machine(&e), "纯空白同视为无会话");
        e.session_id = "s1".into();
        assert!(!skips_state_machine(&e), "真实会话照常进状态机");
    }

    fn boundary(sid: &str, parent: Option<&str>, turn: &str, kind: EventKind, boundary: bark_core::RunBoundary, at: i64) -> NormalizedEvent {
        let mut e = ev(kind, at, None, "");
        e.agent = "zcode".into();
        e.session_id = sid.into();
        e.parent_session_id = parent.map(str::to_owned);
        e.is_subagent = parent.is_some();
        e.run = Some(bark_core::RunContext { turn_id: turn.into(), boundary, children_active: None });
        e
    }

    #[test]
    fn task_completion_waits_through_child_handoff_and_parent_summary() {
        use bark_core::RunBoundary::{Started, Finished};
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        let apply = |s: &mut HashMap<_, _>, f: &mut HashMap<_, _>, e| apply_session_event(s, f, &e);
        apply(&mut sessions, &mut finished, boundary("p", None, "1", EventKind::Activity, Started, 100));
        apply(&mut sessions, &mut finished, boundary("c", Some("p"), "1", EventKind::Activity, Started, 200));
        let d = apply(&mut sessions, &mut finished, boundary("p", None, "1", EventKind::RunCompleted, Finished, 300));
        assert!(d.deferred);
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::WaitingChildren);
        assert_eq!(sessions["zcode|p"].active_descendants, 1);
        assert!(!finished.contains_key("zcode|p"));
        apply(&mut sessions, &mut finished, boundary("c", Some("p"), "1", EventKind::RunCompleted, Finished, 400));
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::Settling);
        assert_eq!(sessions["zcode|p"].active_descendants, 0);
        let duplicate = apply(&mut sessions, &mut finished, boundary("p", None, "1", EventKind::RunCompleted, Finished, 450));
        assert!(duplicate.deferred, "最后一个子代理结束不能释放旧完成");
        apply(&mut sessions, &mut finished, boundary("p", None, "2", EventKind::Activity, Started, 500));
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::Thinking);
        let late = apply(&mut sessions, &mut finished, boundary("p", None, "1", EventKind::RunCompleted, Finished, 300));
        assert!(late.suppressed_echo);
        let done = apply(&mut sessions, &mut finished, boundary("p", None, "2", EventKind::RunCompleted, Finished, 600));
        assert!(!done.deferred && !done.suppressed_echo);
        assert!(sessions.is_empty());
    }

    #[test]
    fn stop_candidate_needs_authoritative_end_and_preserves_reply() {
        use bark_core::RunBoundary::{Started, Finished, Candidate};
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "1", EventKind::Activity, Started, 100));
        let mut candidate = boundary("p", None, "1", EventKind::RunCompleted, Candidate, 200);
        candidate.message = "final answer".into();
        assert!(apply_session_event(&mut sessions, &mut finished, &candidate).deferred);
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::Settling);
        assert_eq!(sessions["zcode|p"].lifecycle.candidate_message, "final answer");
        assert!(!apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "1", EventKind::RunCompleted, Finished, 300)).deferred);
        assert!(sessions.is_empty());
        assert!(apply_session_event(&mut sessions, &mut finished, &candidate).suppressed_echo);
    }

    #[test]
    fn nested_descendants_hold_each_parent_until_its_own_summary() {
        use bark_core::RunBoundary::{Started, Finished};
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        for (sid, parent) in [("p", None), ("c", Some("p")), ("g", Some("c"))] {
            apply_session_event(&mut sessions, &mut finished, &boundary(sid, parent, "1", EventKind::Activity, Started, 100));
        }
        for sid in ["p", "c"] {
            assert!(apply_session_event(&mut sessions, &mut finished, &boundary(sid, None, "1", EventKind::RunCompleted, Finished, 200)).deferred);
        }
        apply_session_event(&mut sessions, &mut finished, &boundary("g", Some("c"), "1", EventKind::RunCompleted, Finished, 300));
        assert_eq!(sessions["zcode|c"].phase, SessionPhase::Settling);
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::WaitingChildren);
        apply_session_event(&mut sessions, &mut finished, &boundary("c", Some("p"), "2", EventKind::Activity, Started, 400));
        apply_session_event(&mut sessions, &mut finished, &boundary("c", Some("p"), "2", EventKind::RunCompleted, Finished, 500));
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::Settling);
    }

    #[test]
    fn abort_or_failure_cancels_held_completion_without_child_resurrection() {
        use bark_core::RunBoundary::{Started, Finished};
        for terminal in [EventKind::RunAborted, EventKind::RunFailed] {
            let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
            for (sid, parent) in [("p", None), ("c", Some("p"))] {
                apply_session_event(&mut sessions, &mut finished, &boundary(sid, parent, "1", EventKind::Activity, Started, 100));
            }
            apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "1", EventKind::RunCompleted, Finished, 200));
            let d = apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "1", terminal, Finished, 300));
            assert!(!d.deferred);
            assert!(!sessions.contains_key("zcode|p"));
            apply_session_event(&mut sessions, &mut finished, &boundary("c", Some("p"), "1", EventKind::RunCompleted, Finished, 400));
            assert!(sessions.is_empty());
        }
    }

    #[test]
    fn held_parent_ignores_tool_echo_but_keeps_heartbeat_and_user_attention() {
        use bark_core::RunBoundary::{Started, Finished, Progress};
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        for (sid, parent) in [("p", None), ("c", Some("p"))] {
            apply_session_event(&mut sessions, &mut finished, &boundary(sid, parent, "1", EventKind::Activity, Started, 100));
        }
        apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "1", EventKind::RunCompleted, Finished, 200));
        let mut echo = boundary("p", None, "1", EventKind::ToolFinished, Progress, 300);
        assert!(apply_session_event(&mut sessions, &mut finished, &echo).suppressed_echo);
        echo.keepalive = true;
        apply_session_event(&mut sessions, &mut finished, &echo);
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::WaitingChildren);
        echo.kind = EventKind::PermissionRequired;
        echo.keepalive = false;
        apply_session_event(&mut sessions, &mut finished, &echo);
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::WaitingPermission);
    }

    #[test]
    fn legacy_adapter_completion_is_unchanged() {
        use bark_core::RunBoundary::Started;
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        let mut parent = boundary("p", None, "1", EventKind::Activity, Started, 100);
        parent.run = None;
        apply_session_event(&mut sessions, &mut finished, &parent);
        let mut child = boundary("c", Some("p"), "1", EventKind::Activity, Started, 100);
        child.run = None;
        apply_session_event(&mut sessions, &mut finished, &child);
        parent.kind = EventKind::RunCompleted;
        parent.timestamp = 200;
        assert!(!apply_session_event(&mut sessions, &mut finished, &parent).deferred);
        assert!(!sessions.contains_key("zcode|p"));
    }


    #[test]
    fn provisional_stop_can_continue_in_the_same_turn() {
        use bark_core::RunBoundary::{Started, Candidate, Progress, Finished};
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "1", EventKind::Activity, Started, 100));
        apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "1", EventKind::RunCompleted, Candidate, 200));
        let mut tool = boundary("p", None, "1", EventKind::Activity, Progress, 300);
        tool.tool_name = Some("Bash".into());
        assert!(!apply_session_event(&mut sessions, &mut finished, &tool).suppressed_echo);
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::ToolRunning);
        assert!(!apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "1", EventKind::RunCompleted, Finished, 400)).deferred);
        assert!(sessions.is_empty());
    }

    #[test]
    fn producer_child_fact_holds_completion_when_start_delivery_was_missed() {
        use bark_core::RunBoundary::Finished;
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        let mut end = boundary("p", None, "1", EventKind::RunCompleted, Finished, 100);
        end.run.as_mut().unwrap().children_active = Some(true);
        assert!(apply_session_event(&mut sessions, &mut finished, &end).deferred);
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::WaitingChildren);
        let stale = apply_session_event_inner(&mut sessions, &mut finished, &end, true);
        assert!(stale.suppressed_echo, "旧离线边界不再发送完成提醒");
    }

    #[test]
    fn producer_finished_children_override_delayed_child_terminal_delivery() {
        use bark_core::RunBoundary::{Started, Finished};
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        for (sid, parent) in [("p", None), ("c", Some("p"))] {
            apply_session_event(&mut sessions, &mut finished, &boundary(sid, parent, "1", EventKind::Activity, Started, 100));
        }
        let mut end = boundary("p", None, "1", EventKind::RunCompleted, Finished, 300);
        end.run.as_mut().unwrap().children_active = Some(false);
        let delta = apply_session_event(&mut sessions, &mut finished, &end);
        assert!(!delta.deferred && !delta.suppressed_echo);
        assert!(!sessions.contains_key("zcode|p"));
        assert!(sessions.contains_key("zcode|c"), "子终态还在传输，不伪造子代理结束事件");
        apply_session_event(&mut sessions, &mut finished, &boundary("c", Some("p"), "1", EventKind::RunCompleted, Finished, 200));
        assert!(sessions.is_empty());
    }

    #[test]
    fn producer_finished_children_do_not_release_a_previously_held_turn() {
        use bark_core::RunBoundary::{Started, Finished};
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "1", EventKind::Activity, Started, 100));
        let mut end = boundary("p", None, "1", EventKind::RunCompleted, Finished, 200);
        end.run.as_mut().unwrap().children_active = Some(true);
        assert!(apply_session_event(&mut sessions, &mut finished, &end).deferred);
        end.timestamp = 300;
        end.run.as_mut().unwrap().children_active = Some(false);
        assert!(apply_session_event(&mut sessions, &mut finished, &end).deferred);
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::Settling);
        apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "2", EventKind::Activity, Started, 400));
        let delta = apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "2", EventKind::RunCompleted, Finished, 500));
        assert!(!delta.deferred && !delta.suppressed_echo);
        assert!(sessions.is_empty());
    }

    #[test]
    fn old_abort_without_turn_id_cannot_remove_a_newer_run() {
        use bark_core::RunBoundary::{Started, Finished};
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        apply_session_event(&mut sessions, &mut finished, &boundary("p", None, "2", EventKind::Activity, Started, 300));
        let mut old = boundary("p", None, "1", EventKind::RunAborted, Finished, 200);
        old.run = None;
        assert!(apply_session_event(&mut sessions, &mut finished, &old).suppressed_echo);
        assert_eq!(sessions["zcode|p"].phase, SessionPhase::Thinking);
        assert_eq!(sessions["zcode|p"].lifecycle.turn_id.as_deref(), Some("2"));
    }

    #[test]
    fn zcode_log_sequence_replays_through_the_common_state_machine() {
        let parent = "session_4b98fe9a84ec4cf98872b8ec9fb1fdb2";
        let child = "sess_subagent_agent_55166edb";
        let (mut sessions, mut finished) = (HashMap::new(), HashMap::new());
        let steps = [(parent,"turn.started","p1"), (child,"turn.started","c1"),
            (parent,"turn.completed","p1"), (child,"turn.completed","c1"),
            (parent,"turn.started","p2"), (parent,"turn.completed","p2")];
        let mut completions = 0;
        for (index, (sid, name, turn)) in steps.into_iter().enumerate() {
            let row = serde_json::json!({"event":name,"sessionId":sid,"turnId":turn,
                "timestamp":format!("2026-10-22T00:00:0{index}Z"),
                "context": if sid == child { serde_json::json!({"parentSessionId":parent}) } else { serde_json::json!({}) }});
            let event = bark_adapters::zcode::parse_lifecycle_event(&row.to_string()).unwrap();
            let delta = apply_session_event(&mut sessions, &mut finished, &event);
            if event.kind == EventKind::RunCompleted && !event.is_subagent && !delta.deferred && !delta.suppressed_echo {
                completions += 1;
            }
            if index == 3 { assert_eq!(sessions[&session_key("zcode", parent)].phase, SessionPhase::Settling); }
        }
        assert_eq!(completions, 1);
        assert!(sessions.is_empty());
    }

    #[test]
    fn missing_codex_transcript_does_not_drop_tools_or_failures() {
        use bark_adapters::HookAdapter;
        let adapter = bark_adapters::claude_style::codex();
        let mut turns = crate::codex_watch::Turns::default();
        let (mut sessions, mut finished) = table();
        for (name, tool, kind, at) in [
            ("PreToolUse", "request_user_input_async", EventKind::PermissionRequired, 1000),
            ("PostToolUse", "request_user_input_async", EventKind::ToolFinished, 1100),
            ("PreToolUse", "Read", EventKind::Activity, 1200),
            ("PostToolUse", "Read", EventKind::ToolFailed, 1300),
            ("Stop", "", EventKind::RunCompleted, 1400),
        ] {
            let mut event = adapter.normalize(name, &serde_json::json!({
                "session_id":"s1", "turn_id":"t1", "tool_name":tool,
            })).unwrap();
            event.kind = kind;
            event.timestamp = at;
            assert!(event.codex.as_ref().unwrap().transcript_path.is_none());
            assert!(turns.accept(&event), "事件不能因等待状态被吞掉");
            apply_session_event_with_wait(&mut sessions, &mut finished, &event, false, turns.preserve_wait(&event));
            if kind != EventKind::RunCompleted {
                let s = &sessions["codex|s1"];
                assert_eq!(s.phase, SessionPhase::WaitingPermission);
                assert_eq!(s.last_activity, at);
                if at >= 1200 { assert_eq!(s.tool_calls, 2, "提问工具与 Read 都计入调用数"); }
            }
        }
        assert!(sessions.is_empty());
    }

    #[test]
    fn dismiss_is_local_and_ignores_cached_heartbeats_until_real_activity() {
        let (mut sessions, mut finished) = table();
        let mut dismissed = HashMap::new();
        let start = ev(EventKind::Activity, 1000, Some("Read"), "work");
        apply_session_event(&mut sessions, &mut finished, &start);
        // 状态已变化的拒绝文案：zh 原文 + en 用例都钉住（Err 直接给前端展示）
        let stale_err =
            dismiss_session_at(&mut sessions, &mut dismissed, "trae-code|s1", 1000, 999, 2000, bark_core::Lang::Zh)
                .unwrap_err();
        assert_eq!(stale_err, "会话状态已更新，请查看最新状态后重试");
        let stale_err =
            dismiss_session_at(&mut sessions, &mut dismissed, "trae-code|s1", 1000, 999, 2000, bark_core::Lang::En)
                .unwrap_err();
        assert_eq!(stale_err, "Session state has changed; review the latest state and retry");
        assert!(dismissed.is_empty());
        dismiss_session_at(&mut sessions, &mut dismissed, "trae-code|s1", 1000, 1000, 2000, bark_core::Lang::Zh).unwrap();
        assert!(sessions.is_empty());
        assert!(finished.is_empty(), "移除不是终态");
        let mut heartbeat = ev(EventKind::Activity, 3000, None, "");
        heartbeat.keepalive = true;
        assert!(suppress_dismissed(&mut dismissed, &heartbeat));
        assert!(suppress_dismissed(&mut dismissed, &start));
        assert!(suppress_dismissed(&mut dismissed, &ev(EventKind::RunCompleted, 3500, None, "")));
        let resumed = ev(EventKind::Activity, 4000, Some("Read"), "new work");
        assert!(!suppress_dismissed(&mut dismissed, &resumed));
        apply_session_event(&mut sessions, &mut finished, &resumed);
        assert_eq!(sessions.len(), 1);
        assert!(dismissed.is_empty());
    }

    #[test]
    fn cached_activity_cannot_recreate_a_removed_session() {
        let (mut sessions, mut finished) = table();
        let mut heartbeat = ev(EventKind::Activity, 1000, None, "cached");
        heartbeat.keepalive = true;
        assert!(!apply_session_event(&mut sessions, &mut finished, &heartbeat).changed);
        assert!(sessions.is_empty());
    }

    #[test]
    fn capacity_does_not_evict_an_existing_quiet_task() {
        let (mut sessions, mut finished) = table();
        for i in 0..ACTIVE_SESSIONS_CAP {
            let mut event = ev(EventKind::Activity, 1000 + i as i64, Some("LongTool"), "");
            event.session_id = format!("s{i}");
            apply_session_event(&mut sessions, &mut finished, &event);
        }
        let original = sessions["trae-code|s0"].last_activity;
        let mut extra = ev(EventKind::Activity, 100_000_000, None, "new");
        extra.session_id = "extra".into();
        assert!(apply_session_event(&mut sessions, &mut finished, &extra).suppressed_echo);
        assert_eq!(sessions.len(), ACTIVE_SESSIONS_CAP);
        assert_eq!(sessions["trae-code|s0"].last_activity, original);
    }

    #[test]
    fn antigravity_ask_question_preserves_waiting_input_across_parallel_tools_and_aborts_cleanly() {
        let adapter = bark_adapters::registry::find_hook_adapter(AgentKind::Antigravity).unwrap();
        let mut waits = crate::antigravity_watch::Waits::default();
        let (mut sessions, mut finished) = table();

        let step = |event_name: &str, payload: serde_json::Value, at: i64| {
            let mut e = adapter.normalize(event_name, &payload).unwrap();
            e.timestamp = at;
            e
        };

        // 1) PreInvocation 开启思考
        let e1 = step(
            "PreInvocation",
            serde_json::json!({ "conversationId": "c1", "lastUserInput": "帮我看看" }),
            1000,
        );
        waits.observe(&e1);
        apply_session_event_with_wait(&mut sessions, &mut finished, &e1, false, waits.preserve_wait(&e1));
        assert_eq!(sessions["antigravity|c1"].phase, SessionPhase::Thinking);

        // 2) PreToolUse(ask_question) 进入 WaitingInput
        let e2 = step(
            "PreToolUse",
            serde_json::json!({
                "conversationId": "c1",
                "toolCall": {
                    "name": "ask_question",
                    "args": { "questions": [{ "question": "选哪项？", "options": ["A", "B"] }] }
                }
            }),
            2000,
        );
        waits.observe(&e2);
        apply_session_event_with_wait(&mut sessions, &mut finished, &e2, false, waits.preserve_wait(&e2));
        assert_eq!(sessions["antigravity|c1"].phase, SessionPhase::WaitingInput);

        // 3) 并行工具 update_focus 的开始与结束不得把 WaitingInput 冲回 Thinking / ToolRunning
        let e3 = step(
            "PreToolUse",
            serde_json::json!({ "conversationId": "c1", "toolCall": { "name": "update_focus" } }),
            2010,
        );
        waits.observe(&e3);
        let d3 = apply_session_event_with_wait(&mut sessions, &mut finished, &e3, false, waits.preserve_wait(&e3));
        assert_eq!(sessions["antigravity|c1"].phase, SessionPhase::WaitingInput);
        assert!(!d3.phase_changed, "等待相位未变，不应重播提示音");

        let e4 = step(
            "PostToolUse",
            serde_json::json!({ "conversationId": "c1", "toolCall": { "name": "update_focus" } }),
            2020,
        );
        waits.observe(&e4);
        let d4 = apply_session_event_with_wait(&mut sessions, &mut finished, &e4, false, waits.preserve_wait(&e4));
        assert_eq!(sessions["antigravity|c1"].phase, SessionPhase::WaitingInput);
        assert!(!d4.phase_changed);

        // 4) ask_question 自己的 PostToolUse 到达后，相位恢复 Thinking
        let e5 = step(
            "PostToolUse",
            serde_json::json!({ "conversationId": "c1", "toolCall": { "name": "ask_question" } }),
            5000,
        );
        waits.observe(&e5);
        let d5 = apply_session_event_with_wait(&mut sessions, &mut finished, &e5, false, waits.preserve_wait(&e5));
        assert_eq!(sessions["antigravity|c1"].phase, SessionPhase::Thinking);
        assert!(d5.phase_changed);

        // 5) 过时的日志中止不得误清会话；当前时刻的日志中止立即移除会话
        let mut stale_abort = NormalizedEvent::from_raw(
            "antigravity",
            EventKind::RunAborted,
            &serde_json::json!({ "conversationId": "c1" }),
        );
        stale_abort.id = format!("{}c1:4000", crate::antigravity_watch::EVENT_PREFIX);
        stale_abort.timestamp = 4000;
        assert!(!crate::antigravity_watch::still_current(
            sessions.get("antigravity|c1"),
            &stale_abort
        ));

        let mut fresh_abort = stale_abort;
        fresh_abort.id = format!("{}c1:6000", crate::antigravity_watch::EVENT_PREFIX);
        fresh_abort.timestamp = 6000;
        assert!(crate::antigravity_watch::still_current(
            sessions.get("antigravity|c1"),
            &fresh_abort
        ));
        waits.observe(&fresh_abort);
        apply_session_event_with_wait(
            &mut sessions,
            &mut finished,
            &fresh_abort,
            false,
            waits.preserve_wait(&fresh_abort),
        );
        assert!(sessions.is_empty(), "手动中止后会话必须立即释放");
    }

    #[test]
    fn dispatch_channel_binding_blocks_switched_and_newly_enabled_targets() {
        let wh_a = bark_core::WebhookChannelConfig {
            enabled: true,
            url: "http://127.0.0.1:9001/a".into(),
            method: "POST".into(),
            template: r#"{"event": "{event}"}"#.into(),
        };
        let wh_b = bark_core::WebhookChannelConfig {
            url: "http://127.0.0.1:9002/b".into(),
            ..wh_a.clone()
        };
        let wh_get = bark_core::WebhookChannelConfig {
            method: "GET".into(),
            ..wh_a.clone()
        };
        let wh_tpl = bark_core::WebhookChannelConfig {
            template: r#"{"title": "{title}"}"#.into(),
            ..wh_a.clone()
        };
        let bark_a = bark_core::config::BarkChannelConfig {
            enabled: true,
            url: "http://127.0.0.1:9003/bark-a".into(),
        };

        let at_enqueue = bark_core::ChannelsConfig {
            bark: Some(bark_a.clone()),
            webhook: Some(wh_a.clone()),
        };
        let bound = BoundChannels::capture(&at_enqueue);

        // 1) 未变动：两路均正常派发
        let (b, w) = resolve_dispatch_channels(&bound, &at_enqueue);
        assert_eq!(b, Some(bark_a.clone()));
        assert_eq!(w, Some(wh_a.clone()));

        // 2) Webhook 换 URL / 换方法 / 换模板：仅取消 Webhook，未动的 Bark 照常派发
        for changed in [wh_b.clone(), wh_get, wh_tpl] {
            let cur = bark_core::ChannelsConfig {
                bark: Some(bark_a.clone()),
                webhook: Some(changed),
            };
            let (b, w) = resolve_dispatch_channels(&bound, &cur);
            assert_eq!(b, Some(bark_a.clone()));
            assert!(w.is_none(), "变更后的 Webhook 不得收到旧通知");
        }

        // 3) 窗口期内关闭渠道：取消该渠道派发
        let disabled_cur = bark_core::ChannelsConfig {
            bark: Some(bark_core::config::BarkChannelConfig { enabled: false, ..bark_a.clone() }),
            webhook: Some(wh_a.clone()),
        };
        let (b, w) = resolve_dispatch_channels(&bound, &disabled_cur);
        assert!(b.is_none());
        assert_eq!(w, Some(wh_a.clone()));

        // 4) 入队时原本关闭、窗口期内打开：新开的渠道不得收到旧通知
        let bound_disabled = BoundChannels::capture(&bark_core::ChannelsConfig {
            bark: None,
            webhook: Some(bark_core::WebhookChannelConfig { enabled: false, ..wh_a.clone() }),
        });
        let enabled_now = bark_core::ChannelsConfig {
            bark: Some(bark_a),
            webhook: Some(wh_b.clone()),
        };
        let (b, w) = resolve_dispatch_channels(&bound_disabled, &enabled_now);
        assert!(b.is_none());
        assert!(w.is_none());

        // 5) 仅含空白的 URL 视作未配置（与 commands.rs .trim() 口径一致）
        let blank_bound = BoundChannels::capture(&bark_core::ChannelsConfig {
            bark: Some(bark_core::config::BarkChannelConfig { enabled: true, url: "   ".into() }),
            webhook: Some(bark_core::WebhookChannelConfig { url: " \t ".into(), ..wh_b.clone() }),
        });
        assert!(blank_bound.bark.is_none());
        assert!(blank_bound.webhook.is_none());

        // 6) 聚合窗内切换渠道后到达的新事件不得并入旧快照（否则新事件会被连带丢弃）
        let mut pending: HashMap<String, PendingNotify> = HashMap::new();
        let key = "claude-code|run_completed|s1";
        let bound_a = BoundChannels::capture(&at_enqueue);
        let cfg_b = bark_core::ChannelsConfig { bark: None, webhook: Some(wh_b.clone()) };
        let bound_b = BoundChannels::capture(&cfg_b);
        assert!(merge_or_replace_pending(&mut pending, key, notification("ev1-A"), 1, bound_a.clone()));
        // 同快照合并：复用旧定时器（返回 false）
        assert!(!merge_or_replace_pending(&mut pending, key, notification("ev1b-A"), 2, bound_a));
        assert_eq!(pending[key].merged, 1);
        // 渠道切到 B 后新事件到达：替换为新快照与新世代号（返回 true），旧定时器认领不到
        assert!(merge_or_replace_pending(&mut pending, key, notification("ev2-B"), 3, bound_b));
        assert!(claim_pending(&mut pending, key, 1).is_none(), "旧批次定时器不得抢发新事件");
        let fresh = claim_pending(&mut pending, key, 3).expect("新批次定时器正常认领");
        assert_eq!(fresh.notification.body, "ev2-B");
        assert_eq!(fresh.merged, 0);
        let (_, target_wh) = resolve_dispatch_channels(&fresh.bound, &cfg_b);
        assert_eq!(target_wh, Some(wh_b), "切渠道后的新事件必须正常派发给新渠道");
    }

    #[tokio::test]
    async fn dispatch_does_not_deliver_to_switched_or_newly_enabled_webhook_server() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn spawn_mock_receiver() -> (String, Arc<AtomicUsize>) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits2 = hits.clone();
            std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(600);
                while std::time::Instant::now() < deadline {
                    if let Ok((mut stream, _)) = listener.accept() {
                        hits2.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 512];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            });
            (format!("http://{addr}/hook"), hits)
        }

        let (url_a, hits_a) = spawn_mock_receiver();
        let (url_b, hits_b) = spawn_mock_receiver();

        // 场景 1：入队时指向接收端 A，等待期内换成接收端 B → B 绝不能收到旧消息
        let mut cfg = BarkConfig::default();
        cfg.channels.webhook = Some(bark_core::WebhookChannelConfig {
            enabled: true,
            url: url_a.clone(),
            method: "POST".into(),
            template: r#"{"event": "{event}"}"#.into(),
        });
        let state = AppState::new(cfg, std::path::PathBuf::from("config.json"));
        let bound_a = BoundChannels::capture(&read(&state.config).channels);
        write(&state.config).channels.webhook.as_mut().unwrap().url = url_b.clone();
        dispatch(&state, &notification("from-project-A"), &bound_a).await;

        // 场景 2：入队时渠道关闭，等待期内开启并指向接收端 B → B 绝不能收到旧消息
        let bound_off = BoundChannels::capture(&bark_core::ChannelsConfig::default());
        dispatch(&state, &notification("while-disabled"), &bound_off).await;

        // 场景 3：入队时与派发时均为接收端 A（未变更）→ A 正常收到 1 条
        write(&state.config).channels.webhook.as_mut().unwrap().url = url_a;
        dispatch(&state, &notification("still-A"), &bound_a).await;

        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert_eq!(hits_b.load(Ordering::SeqCst), 0, "切换后/中途开启的新接收端 B 不得收到旧事件");
        assert_eq!(hits_a.load(Ordering::SeqCst), 1, "未变更的原接收端 A 应正常收到对应通知");
    }
}
