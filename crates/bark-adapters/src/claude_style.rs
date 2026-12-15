//! Claude Code 风格配置的通用 hook 引擎。
//! Claude Code / TraeCode / CodeBuddy / Qoder（含国内版 Qoder CN）/ Codex 的 hooks
//! 均为 `{ "hooks": { "<Event>": [ { "hooks": [ { "type": "command", "command": "..." } ] } ] } }`
//! 的变体，仅事件名集合、配置路径、信任机制不同，全部复用本引擎。
//!
//! 写入原则（外科手术式）：
//! 1. 只添加/移除 command 中含 `agent-bark` 标记的**单个条目**，同组内用户自己的
//!    hook 必须原样保留，绝不整组删除；
//! 2. 配置文件存在但解析失败时**拒绝写入**（不能把用户配置替换成空对象）；
//! 3. 首次写入前备份为 `<file>.agent-bark.bak`；
//! 4. 目标配置目录不存在（agent 未安装/未初始化）时跳过，绝不凭空创建。

use crate::jsonio;
use crate::{HookAdapter, InstallCtx, InstallEnv, RegisterCtx, VerifyReport};
use bark_core::{AgentKind, EventKind, NormalizedEvent};
use serde_json::{json, Value};
use std::path::PathBuf;

/// 配置文件路径的来源。
/// 用枚举而不是 `fn` 指针，既支持按 home 推导，也支持测试里注入固定路径。
pub enum ConfigPaths {
    /// 按当前用户 home 推导（生产路径）
    FromHome(fn(&InstallEnv) -> Vec<PathBuf>),
    /// 固定列表（测试用）
    #[cfg(test)]
    Fixed(Vec<PathBuf>),
}

/// hook 条目在配置文件里的组织形态。
///
/// 两类宿主并存（官方文档逐字核对，见各 adapter 注释）：
/// - **嵌套**（Claude 系）：`hooks.<Event>[] = { hooks: [entry] }`，
///   entry 外还包一层组，组上可带 matcher 等字段；
/// - **扁平**（Cursor / Copilot CLI）：`hooks.<Event>[] = entry`，
///   数组元素就是 hook 条目本身。
#[derive(Clone, Copy)]
pub enum HookShape {
    Nested,
    /// `version = true` 时保证顶层有 `"version": 1` 键（Cursor / Copilot
    /// 缺它整份 hooks 不生效）。
    Flat { version: bool },
}

/// 标准命令条目：`{ "type": "command", "command": <cmd> }`（嵌套与 Cursor / Copilot 通用）
fn command_entry(command: &str) -> Value {
    json!({ "type": "command", "command": command })
}

pub struct ClaudeStyleSpec {
    pub kind: AgentKind,
    /// 任一存在即视为 agent 已安装（通常是 agent 的配置目录）
    pub install_markers: Vec<PathBuf>,
    /// 要写入 hook 的配置文件（可能多个，如 TraeCode 国内/国际版）
    pub config_paths: ConfigPaths,
    /// agent 事件名 → 统一事件类型。**只能包含该 agent 确认支持的事件名**：
    /// 未知事件名可能导致 agent 丢弃整份 hooks 配置。
    pub event_map: &'static [(&'static str, EventKind)],
    pub trust_hint: Option<&'static str>,
    /// 条目组织形态（嵌套 / 扁平）
    pub shape: HookShape,
    /// 追加新条目时的构造函数（各扁平宿主的字段习惯不同）
    pub entry: fn(&str) -> Value,
    /// 配置文件所在目录不存在时，是否创建**最后一层**目录。
    ///
    /// 专用文件（`~/.copilot/hooks/agent-bark.json`、`~/.grok/hooks/agent-bark.json`）
    /// 的 `hooks/` 子目录宿主自己不会创建，不建就无法注册；
    /// 前提是 agent 根目录已存在（即 `install_markers` 命中的那个目录），
    /// 根目录都没有说明未安装，绝不凭空造整棵树。
    pub create_parent_dir: bool,
}

pub struct ClaudeStyleAdapter {
    pub spec: ClaudeStyleSpec,
}

impl ClaudeStyleAdapter {
    pub fn new(spec: ClaudeStyleSpec) -> Self {
        Self { spec }
    }

    /// hook 命令：token/port 不入命令，由子命令从配置文件读取，
    /// 避免 token 散落在各 agent 配置文件中。
    /// TRAE / Codex 在 Windows 使用 PowerShell：引号内路径必须通过 & 调用。
    /// 其它宿主保留原有命令格式，不能把 PowerShell 语法写进 Bash/cmd 配置。
    fn hook_command(&self, ctx: &RegisterCtx, event: &str) -> String {
        let exe = ctx.exe_path.replace('\\', "/");
        if cfg!(windows) && matches!(self.spec.kind, AgentKind::TraeCode | AgentKind::Codex) {
            return format!("& '{}' hook --agent {} --event {}", exe.replace('\'', "''"), self.spec.kind.id(), event);
        }
        let escaped = jsonio::escape_double_quoted_exe(&exe);
        format!("\"{}\" hook --agent {} --event {}", escaped, self.spec.kind.id(), event)
    }

    /// 该 adapter 实际要写的配置文件列表
    fn config_paths_for(&self) -> Vec<PathBuf> {
        match &self.spec.config_paths {
            ConfigPaths::FromHome(f) => f(&InstallEnv::detect()),
            #[cfg(test)]
            ConfigPaths::Fixed(v) => v.clone(),
        }
    }
}

/// 该组里我们的条目是否与当前 exe 一致。
/// 用与 is_our_entry 相同的精确解析：比较命令第一个 token 指向的可执行文件路径
/// （旧实现用 contains(exe_path)，`AgentBark.exe.old` 这类同前缀路径会被误判为一致）
fn group_has_current(group: &Value, ctx: &RegisterCtx) -> bool {
    group
        .get("hooks")
        .and_then(|h| h.as_array())
        .is_some_and(|hs| {
            hs.iter().any(|e| {
                jsonio::is_our_entry(e)
                    && e.get("command")
                        .and_then(|c| c.as_str())
                        .is_some_and(|c| jsonio::command_exe_matches(c, &ctx.exe_path))
            })
        })
}

/// 扁平条目是否指向当前可执行文件（嵌套版是 [`group_has_current`]）
fn entry_is_current(entry: &Value, ctx: &RegisterCtx) -> bool {
    entry
        .get("command")
        .and_then(|c| c.as_str())
        .is_some_and(|c| jsonio::command_exe_matches(c, &ctx.exe_path))
}

/// 扁平形态（Cursor / Copilot CLI）的写入逻辑：`hooks.<Event>[]` 的
/// 数组元素就是条目本身，没有组包装。语义与嵌套路径一致：优先就地更新我们的
/// 条目（修 exe 漂移）、事件级去重（§1.9 同款）、用户条目原样保留、没有则追加。
/// 顶层 version 键由 `register` 主流程处理（它不在 hooks 子对象里）。
fn register_flat(
    adapter: &ClaudeStyleAdapter,
    hooks: &mut Value,
    ctx: &RegisterCtx,
    path: &std::path::Path,
) -> (bool, Option<anyhow::Error>) {
    let mut changed = false;

    let mut err: Option<anyhow::Error> = None;
    changed |= strip_retired_entries_flat(hooks);
    for event in adapter.hook_events() {
        let command = adapter.hook_command(ctx, event);
        let slot = hooks
            .as_object_mut()
            .expect("hooks 是对象")
            .entry(event)
            .or_insert_with(|| json!([]));
        if !slot.is_array() {
            err = Some(anyhow::anyhow!(
                "{} 的 hooks.{} 不是数组，已跳过",
                path.display(),
                event
            ));
            continue;
        }
        let arr = slot.as_array_mut().expect("已确认是数组");

        let pre_nulls: Vec<bool> = arr.iter().map(|e| e.is_null()).collect();
        let mut updated = false;
        let mut seen_ours = false;
        for entry in arr.iter_mut() {
            if !jsonio::is_our_entry(entry) {
                continue;
            }
            if seen_ours {
                // 历史遗留的重复条目：标记为删除（事件级去重，嵌套路径 §1.9 同款）
                *entry = json!(null);
                changed = true;
                continue;
            }
            seen_ours = true;
            if entry.get("command").and_then(|c| c.as_str()) != Some(command.as_str()) {
                entry["command"] = json!(command);
                changed = true;
            }
            updated = true;
        }
        // 只清我们造的 null 哨兵；用户数组里合法的 null 元素原样保留
        let mut i = 0usize;
        arr.retain(|e| {
            let ours = e.is_null() && !pre_nulls.get(i).copied().unwrap_or(true);
            i += 1;
            !ours
        });
        if !updated {
            arr.push((adapter.spec.entry)(&command));
            changed = true;
        }
    }
    (changed, err)
}

impl HookAdapter for ClaudeStyleAdapter {
    fn kind(&self) -> AgentKind {
        self.spec.kind
    }

    fn display_name(&self) -> &'static str {
        self.spec.kind.display_name()
    }

    fn is_installed(&self) -> bool {
        self.spec.install_markers.iter().any(|p| p.exists())
    }

    fn is_registered(&self) -> bool {
        self.config_paths_for()
            .iter()
            .filter(|p| p.exists())
            .any(|p| {
                jsonio::read_doc(p)
                    .map(|doc| match self.spec.shape {
                        HookShape::Nested => doc_has_active_entry(&doc),
                        HookShape::Flat { .. } => doc_has_active_entry_flat(&doc),
                    })
                    .unwrap_or(false)
            })
    }

    fn config_paths(&self) -> Vec<PathBuf> {
        self.config_paths_for()
    }

    fn hook_events(&self) -> Vec<&'static str> {
        self.spec.event_map.iter().map(|(name, _)| *name).collect()
    }

    fn event_kind(&self, event_name: &str) -> Option<EventKind> {
        self.spec
            .event_map
            .iter()
            .find(|(name, _)| *name == event_name)
            .map(|(_, kind)| *kind)
    }

    fn register_for_startup(&self, ctx: &RegisterCtx) -> anyhow::Result<Option<&'static str>> {
        if !matches!(self.spec.kind, AgentKind::Codex | AgentKind::TraeCode) {
            self.register(ctx)?;
            return Ok(None);
        }
        let paths = self.config_paths_for();
        let before: Vec<_> = paths.iter().map(|p| std::fs::read(p).ok()).collect();
        self.register(ctx)?;
        let changed = paths.iter().zip(before).any(|(p, old)| std::fs::read(p).ok() != old);
        Ok(if changed { self.trust_hint(ctx.lang) } else { None })
    }

    fn register(&self, ctx: &RegisterCtx) -> anyhow::Result<()> {
        let mut wrote_any = false;
        let mut last_err: Option<anyhow::Error> = None;

        for path in self.config_paths_for() {
            // 只写入其父目录已存在的配置（agent 已安装）。专用文件（Copilot / Grok 的
            // hooks/ 子目录）宿主自己不会创建，按 spec 允许补建**最后一层**——
            // 前提是 agent 根目录已存在，根目录都没有就是未安装，绝不凭空造整棵树。
            match path.parent() {
                Some(p) if p.exists() => {}
                Some(p) => {
                    let root_ok = p.parent().is_some_and(|r| r.exists());
                    if !(self.spec.create_parent_dir && root_ok) {
                        continue;
                    }
                    if let Err(e) = std::fs::create_dir_all(p) {
                        last_err =
                            Some(anyhow::Error::new(e).context(format!("创建 {} 失败", p.display())));
                        continue;
                    }
                }
                None => continue,
            }
            // 解析失败 → 跳过该路径继续写其余路径（多路径 adapter 如 TraeCode/Qoder，
            // 之前 `?` 直接中止会让「第一份已改、第二份没写」还没提示就退出）
            let mut doc = match jsonio::Doc::read(&path) {
                Ok(d) => d,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            let existed = path.exists();

            // 扁平宿主的顶层 version 键（Cursor / Copilot 要求，缺了整份 hooks 不生效）：
            // 它在**文档顶层**而不是 hooks 子对象里，必须在 hooks 提取之前写。
            // 已有（哪怕值不对）不动——那是用户的文件；verify 会把接入失效暴露出来
            let mut changed = false;
            if matches!(self.spec.shape, HookShape::Flat { version: true }) {
                let obj = doc.value.as_object_mut().expect("read_doc 保证顶层是对象");
                if !obj.contains_key("version") {
                    obj.insert("version".into(), json!(1));
                    changed = true;
                }
            }

            let hooks = doc
                .value
                .as_object_mut()
                .expect("read_doc 保证顶层是对象")
                .entry("hooks")
                .or_insert_with(|| json!({}));
            if !hooks.is_object() {
                last_err = Some(anyhow::anyhow!("{} 的 hooks 字段不是对象，已跳过", path.display()));
                continue;
            }

            // 扁平宿主（Cursor / Copilot CLI）：`hooks.<Event>[]` 的元素
            // 就是条目本身，没有组包装，走独立路径——语义与嵌套一致（只增改自己的
            // 条目、用户条目原样保留、事件级去重），落盘口径也相同
            if let HookShape::Flat { .. } = self.spec.shape {
                let (flat_changed, flat_err) = register_flat(self, hooks, ctx, &path);
                let changed = changed || flat_changed;
                if changed {
                    if existed {
                        jsonio::backup_once(&path);
                    }
                    // Doc::write 自带 CAS：文件被并发修改（宿主应用整份重写）时报错而非覆盖
                    jsonio::Doc::write(doc, &path)?;
                    wrote_any = true;
                }
                match flat_err {
                    // 结构性损坏且什么都没写成 → 交给尾部按嵌套路径同口径报错
                    Some(e) if !wrote_any => last_err = Some(e),
                    // 部分写入成功也要留痕，否则用户永远不知道有配置没写上
                    Some(e) => {
                        tracing::warn!("{} 部分配置文件被跳过：{e:#}", self.spec.kind.display_name())
                    }
                    None => {}
                }
                continue;
            }
            // 顺手清掉指向已下线 agent 的死条目（如删掉 qoder-cn-cli 后配置里遗留的
            // `--agent qoder-cn-cli` hook）：它们只会拉起一个立刻 exit 0 的进程。
            // 只认「我们的条目 + 已下线 id」，用户自己的 hook 一律不碰。
            changed |= strip_retired_entries(hooks);
            for event in self.hook_events() {
                let command = self.hook_command(ctx, event);
                let groups = hooks
                    .as_object_mut()
                    .expect("hooks 是对象")
                    .entry(event)
                    .or_insert_with(|| json!([]));
                if !groups.is_array() {
                    last_err = Some(anyhow::anyhow!("{} 的 hooks.{} 不是数组，已跳过", path.display(), event));
                    continue;
                }
                let arr = groups.as_array_mut().expect("已确认是数组");

                // 1) 优先就地更新我们的条目（修复 exe 路径漂移，且不碰用户条目）。
                //    去重是**事件级**（跨组，§1.9）：用户手工复制/旧版本并组写入形成
                //    `Stop: [{hooks:[我们的+用户的]}, {hooks:[我们的]}]` 时，两个「我们的
                //    条目」都会被就地修复保留 → 每个事件起两个 hook 进程、两条不同 uuid
                //    的事件绕过 daemon 的 id 去重 → 同一事件双触发、双通知。所以
                //    seen_ours 提升到 event 级，第二个起沿用「标记 null + retain 删除」。
                let mut updated = false;
                let mut seen_ours = false;
                for group in arr.iter_mut() {
                    let Some(entries) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) else {
                        continue;
                    };
                    // 清理时只删我们造的 null 哨兵；用户 hooks 数组里合法的
                    // null 元素原样保留（blanket retain 会误删）
                    let pre_nulls: Vec<bool> = entries.iter().map(|e| e.is_null()).collect();
                    for entry in entries.iter_mut() {
                        if !jsonio::is_our_entry(entry) {
                            continue;
                        }
                        if seen_ours {
                            // 历史遗留的重复条目：标记为删除
                            *entry = json!(null);
                            changed = true;
                            continue;
                        }
                        seen_ours = true;
                        if entry.get("command").and_then(|c| c.as_str()) != Some(command.as_str()) {
                            entry["command"] = json!(command);
                            changed = true;
                        }
                        updated = true;
                    }
                    let mut i = 0usize;
                    entries.retain(|e| {
                        let ours = e.is_null() && !pre_nulls.get(i).copied().unwrap_or(true);
                        i += 1;
                        !ours
                    });
                }

                // 2) 没有我们的条目 → 新增一个独立组（不并入用户的组）
                if !updated {
                    arr.push(json!({
                        "hooks": [ { "type": "command", "command": command } ]
                    }));
                    changed = true;
                }
            }

            if changed {
                if existed {
                    jsonio::backup_once(&path);
                }
                // Doc::write 自带 CAS：文件被并发修改（宿主应用整份重写）时报错而非覆盖
                jsonio::Doc::write(doc, &path)?;
                wrote_any = true;
            }
        }

        if let Some(e) = last_err {
            if wrote_any {
                // 部分配置写入成功、部分因结构性损坏被跳过：整体算 Ok，但必须留痕，
                // 否则调用方（和用户）永远不知道有配置没写上
                tracing::warn!("{} 部分配置文件被跳过：{e:#}", self.spec.kind.display_name());
            } else {
                return Err(e);
            }
        }
        if !wrote_any && !self.is_registered() {
            anyhow::bail!(
                "未找到可写入的配置（{} 可能未安装或未初始化）",
                self.spec.kind.display_name()
            );
        }
        Ok(())
    }

    fn unregister(&self, ctx: &mut InstallCtx) -> anyhow::Result<()> {
        let mut last_err: Option<anyhow::Error> = None;
        for path in self.config_paths_for() {
            if !path.exists() {
                continue;
            }
            // 解析失败就跳过，宁可留着自己的条目，也不破坏用户文件
            let Ok(doc) = jsonio::Doc::read(&path) else {
                continue;
            };
            let mut doc = doc;
            let Some(hooks) = doc.value.get_mut("hooks").and_then(|h| h.as_object_mut()) else {
                continue;
            };
            let mut changed = false;
            // 扁平宿主（Cursor / Copilot CLI）：数组元素即条目，独立清理
            // 路径——摘掉我们的条目，因此清空的事件键一并移除（与嵌套同口径）
            if let HookShape::Flat { .. } = self.spec.shape {
                let event_names: Vec<String> = hooks.keys().cloned().collect();
                for event in event_names {
                    let Some(arr) = hooks.get_mut(&event).and_then(|g| g.as_array_mut()) else {
                        continue;
                    };
                    let before = arr.len();
                    arr.retain(|e| !jsonio::is_our_entry(e));
                    if arr.len() != before {
                        changed = true;
                        if arr.is_empty() {
                            hooks.remove(&event);
                        }
                    }
                }
                // 与嵌套路径同口径：dry_run 只计算不落盘；backup=false 时不动最初备份
                if changed && !ctx.dry_run {
                    if ctx.backup {
                        jsonio::backup_once(&path);
                    }
                    if let Err(e) = jsonio::Doc::write(doc, &path) {
                        last_err = Some(e);
                    }
                }
                continue;
            }
            let event_names: Vec<String> = hooks.keys().cloned().collect();
            for event in event_names {
                let Some(groups) = hooks.get_mut(&event).and_then(|g| g.as_array_mut()) else {
                    continue;
                };
                // 条目级删除：只摘掉含 agent-bark 的 hook，组内用户条目保留
                let mut removed_here = false;
                for group in groups.iter_mut() {
                    if let Some(entries) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                        let before = entries.len();
                        entries.retain(|e| !jsonio::is_our_entry(e));
                        if entries.len() != before {
                            changed = true;
                            removed_here = true;
                        }
                    }
                }
                // 只有这一轮真的删过我们的条目才顺手清空壳：用户（或第三方工具）
                // 预存的空组 / 空事件键（如 {"Stop": []}）不属于我们，不碰
                if removed_here {
                    let before = groups.len();
                    groups.retain(|g| {
                        !g.get("hooks")
                            .and_then(|h| h.as_array())
                            .is_some_and(|hs| hs.is_empty())
                    });
                    if groups.len() != before {
                        changed = true;
                    }
                    if groups.is_empty() {
                        hooks.remove(&event);
                    }
                }
            }
            // 尊重 ctx 语义：dry_run 只计算不落盘；backup=false 时不动最初备份。
            // Doc::write 自带 CAS；单路径失败不中断其余路径的清理，最后统一报错
            if changed && !ctx.dry_run {
                if ctx.backup {
                    jsonio::backup_once(&path);
                }
                if let Err(e) = jsonio::Doc::write(doc, &path) {
                    last_err = Some(e);
                }
            }
        }
        if let Some(e) = last_err {
            return Err(e);
        }
        Ok(())
    }

    fn verify(&self, ctx: &RegisterCtx) -> VerifyReport {
        let mut current_any = false;
        let mut stale_any = false;
        let mut first_stale: Option<PathBuf> = None;
        for path in self.config_paths_for() {
            if !path.exists() {
                continue;
            }
            let doc = match jsonio::read_doc(&path) {
                Ok(d) => d,
                Err(e) => return VerifyReport::ConfigUnreadable { path: path.clone(), reason: e.to_string() },
            };
            let Some(hooks) = doc.get("hooks").and_then(|h| h.as_object()) else {
                continue;
            };
            // 扁平宿主：hooks.<Event>[] 的元素本身就是条目
            if let HookShape::Flat { .. } = self.spec.shape {
                for entries in hooks.values() {
                    let Some(entries) = entries.as_array() else { continue };
                    for entry in entries {
                        // 收集完**所有事件**再判定（与嵌套路径 §2.18g 同理）：
                        // 「旧路径残留 + 当前路径并存」是有效接入，不得误报 StalePath
                        if jsonio::is_our_entry(entry) && !is_retired_entry(entry) {
                            if entry_is_current(entry, ctx) {
                                current_any = true;
                            } else {
                                stale_any = true;
                                first_stale.get_or_insert_with(|| path.clone());
                            }
                        }
                    }
                }
                continue;
            }
            for groups in hooks.values() {
                let Some(groups) = groups.as_array() else { continue };
                for group in groups {
                    // 只认有效的条目：指向已下线 agent 的旧条目（如合并前的
                    // `--agent qoder-cn`）算「没接入」，UI 会提示点开关重写。
                    // 收集完**所有组**再判定（§2.18g）：多组场景下不能在首个漂移组
                    // 提前 return——「一组旧路径残留 + 一组当前路径」是有效接入，
                    // 早退会误报 StalePath（多路径 adapter 如 TraeCode/Qoder 同理）
                    if group_has_active_ours(group) {
                        if group_has_current(group, ctx) {
                            current_any = true;
                        } else {
                            stale_any = true;
                            first_stale.get_or_insert_with(|| path.clone());
                        }
                    }
                }
            }
        }
        // 有当前路径的有效条目即算已接入（残留的旧路径条目由下一次 register 就地
        // 修复/去重）；只有全部漂移才报 StalePath
        if current_any {
            VerifyReport::Ok
        } else if stale_any {
            VerifyReport::StalePath { path: first_stale.expect("stale_any 时必有路径") }
        } else {
            VerifyReport::NotRegistered
        }
    }

    fn normalize(&self, event_name: &str, raw: &Value) -> Option<NormalizedEvent> {
        // TRAE 明确用 idle_prompt 表示已完成，不能把异步的完成通知当成等待输入。
        // 完成由 Stop 上报；忽略这条回声，也避免它晚于 daemon 宽限窗到达时重开等待态。
        if self.spec.kind == AgentKind::TraeCode && event_name == "Notification"
            && raw.get("notification_type").and_then(Value::as_str) == Some("idle_prompt") {
            return None;
        }
        // CodeBuddy 的 Notification 同样分「要授权」与「空闲提醒」两类（官方 hooks 文档的
        // matcher：permission_prompt / idle_prompt / auth_success / elicitation_dialog）。
        // 空闲提醒是**回合结束 60 秒**必到的回声：本机 2026-12-14 实测 `[cbc-kw=HOOK]
        // event=Stop` 20:00:26.194 → `--event Notification` 20:01:57.910、
        // 19:59:02.307 → 20:00:02.310，两次都是整 60 秒后。它远超状态机的 10 秒终态回声窗
        // （`state::IDLE_ECHO_GRACE_MS`），按 InputRequired 收下就会给**刚完成的会话**凭空
        // 建一行「等待输入」（用户报的「结束后过一段时间变成等待输入」就是它）。
        // 完成本身由 Stop 上报，这里整条丢弃。
        if self.spec.kind == AgentKind::CodeBuddy && event_name == "Notification" && is_idle_notification(raw)
        {
            return None;
        }
        // Qoder 的内置「记忆」后台代理会在主回合 `Stop` 之后起跑 fork 回合，用工具读写
        // `~/.qoder[-cn]` 自己的记忆库，却按**父会话 id**触发我们的工具 hook、且没有终态——
        // 放它进管道就会给一个刚完成的会话凭空建出一条永远收不掉的「思考中」行
        // （实测记录见 [`touches_qoder_home`]）。
        if self.spec.kind == AgentKind::Qoder
            && is_tool_event(event_name)
            && touches_qoder_home(raw, &InstallEnv::detect().home)
        {
            return None;
        }
        let kind = match (self.spec.kind, event_name) {
            // Cursor 的 stop 是回合结束，不能仅凭事件名断言成功。
            // https://cursor.com/docs/agent/hooks（2026-10-14 核对）
            (AgentKind::Cursor, "stop") => match raw.get("status").and_then(Value::as_str) {
                Some("aborted") => EventKind::RunAborted,
                Some("error") => EventKind::RunFailed,
                Some("completed") | None => EventKind::RunCompleted,
                Some(_) => return None, // 新的未知状态不得谎报完成。
            },
            (AgentKind::Cursor, "sessionEnd") => match raw.get("reason").and_then(Value::as_str) {
                Some("completed") => EventKind::RunCompleted,
                Some("error") => EventKind::RunFailed,
                _ => EventKind::RunAborted, // aborted / window_close / user_close：释放会话。
            },
            // Copilot sessionEnd 同时覆盖正常结束、取消与失败，reason 是官方枚举。
            // https://docs.github.com/en/copilot/reference/hooks-configuration
            (AgentKind::CopilotCli, "sessionEnd") => match raw.get("reason").and_then(Value::as_str) {
                Some("complete") => EventKind::RunCompleted,
                Some("error" | "timeout") => EventKind::RunFailed,
                _ => EventKind::RunAborted, // abort / user_exit：释放会话。
            },
            _ => self.event_kind(event_name)?,
        };
        // 通知类事件里显式声明「这是权限请求」时按 PermissionRequired 归一。
        // 依据 2026-09 实测：Qoder（桌面应用 v0.2.3 / IDE / CLI 三个入口一致）的
        // 「等你授权」走 Notification + notification_type="permission_prompt"
        // （载荷形如 {"notification_type":"permission_prompt",
        //            "message":"Tool Bash requires confirmation"}），
        // 而它注册的 PermissionRequest 一次都没触发过。
        // 不归一的话通知标题会是「等待输入」、会话相位记成 WaitingInput，
        // 与真实情况（等人点授权）不符。
        // 选择框由工具调用发起，不一定触发 PermissionRequest。
        let input_tool = self.spec.kind == AgentKind::Codex
            && raw.get("tool_name").and_then(Value::as_str).is_some_and(is_codex_input_tool);
        let kind = if input_tool && event_name == "PreToolUse" {
            EventKind::PermissionRequired
        } else if kind == EventKind::InputRequired && is_permission_prompt(raw) {
            EventKind::PermissionRequired
        } else {
            kind
        };
        let mut event = NormalizedEvent::from_raw(self.spec.kind.id(), kind, raw);
        // TRAE（TraeCode）的 hook 载荷**每条**都带 agent_id/agent_type——2026-11-23 实测
        // （Trae CN 的 Agent Hooks 日志）：SessionStart / UserPromptSubmit / Stop / Notification
        // 全是 `solo_agent`，而它的事件面只有官方 6 个事件、没有子代理事件。通用的
        // 「agent_id/agent_type 非空即子代理」启发式（bark_core::event::detect_subagent）会把
        // 主会话的**每一条**事件都判成子代理：通知被静默丢掉，悬浮窗还把完成行标成
        // 「子代理 01」——实测被点名「没走子代理却显示子代理」。与 ZCode 同款处理
        // （见 zcode.rs 的 is_subagent）：只认显式布尔字段，其余一律按主会话。
        if self.spec.kind == AgentKind::TraeCode {
            event.is_subagent = explicit_subagent_flag(raw);
        }
        if input_tool && event_name == "PostToolUse"
            && raw.get("tool_name").and_then(Value::as_str)
                .is_some_and(|name| name.rsplit('.').next() == Some("request_user_input_async"))
        {
            let response = raw.get("tool_response");
            let parsed = response.and_then(Value::as_str).and_then(|v| serde_json::from_str::<Value>(v).ok());
            let response = parsed.as_ref().or(response);
            // accepted/未知返回都不能证明用户回答；显式 answers 或 error 才解除等待。
            let resolved = response.is_some_and(|v|
                v.get("answers").is_some_and(|a| !a.is_null()) || v.get("error").is_some_and(|e| !e.is_null()));
            event.keepalive = !resolved;
            if resolved { event.tool_name = Some("__user_input_answered".into()); }
        }
        if input_tool && event_name == "PreToolUse" && event.message.is_empty() {
            let message = raw.pointer("/tool_input/questions").and_then(Value::as_array)
                .map(|questions| questions.iter()
                    .filter_map(|q| q.get("question").or_else(|| q.get("title")).and_then(Value::as_str))
                    .collect::<Vec<_>>().join("\n"))
                .unwrap_or_else(|| "请选择或回答问题".into());
            event.message = bark_core::event::truncate_chars(&message, bark_core::event::MAX_MESSAGE_CHARS);
        }
        if self.spec.kind == AgentKind::Codex {
            // 2026-10-15 本机实测：桌面端的 composer_predictions 也触发
            // UserPromptSubmit，额度耗尽时没有 Stop。保留内部请求标记，
            // 由 daemon 按回合过滤后续事件，不能仅丢掉这一条 prompt。
            let is_user_prompt = event_name == "UserPromptSubmit";
            event.codex = Some(bark_core::event::CodexContext {
                turn_id: raw.get("turn_id").and_then(Value::as_str)
                    .filter(|v| !v.is_empty()).map(str::to_owned),
                transcript_path: raw.get("transcript_path").and_then(Value::as_str)
                    .filter(|v| !v.is_empty()).map(str::to_owned),
                is_user_prompt,
                is_background: is_user_prompt && raw.get("prompt").and_then(Value::as_str)
                    .is_some_and(|p| p.starts_with("This is an app-generated request for a suggested next user message. The user did not write this message.")),
            });
        }
        Some(event)
    }

    fn trust_hint(&self, lang: bark_core::Lang) -> Option<&'static str> {
        match lang {
            bark_core::Lang::Zh => self.spec.trust_hint,
            bark_core::Lang::En => spec_trust_hint_en(self.spec.kind),
        }
    }
}

/// 子代理标记只认**显式布尔字段**（`is_subagent` / `subagent`）。
///
/// 给「载荷里恒带 agent_id / agent_type、但事件面没有子代理事件」的 agent 用（TraeCode；
/// ZCode 另有会话命名判定，见 zcode.rs 的 `is_subagent`）。通用启发式的依据是 Claude Code
/// 只在子代理内部才给这些字段——对 TRAE 不成立，见 `normalize` 里的实测记录。
///
/// 取值口径与 `bark_core::event::detect_subagent` / `zcode::is_subagent` 一致：**首个**布尔
/// 字段说了算（`is_subagent` 优先于 `subagent`），不是「任一为 true」。
fn explicit_subagent_flag(raw: &Value) -> bool {
    ["is_subagent", "subagent"]
        .iter()
        .find_map(|key| raw.get(*key).and_then(Value::as_bool))
        .unwrap_or(false)
}

/// 英文界面的信任引导（与各 spec 的 `trust_hint` 中文原文一一对应；仅这几个
/// 宿主有提示）。中文留在 spec 数据里，英文按 kind 在这里取词——提示是
/// 直接整句展示的用户可见文案，须跟随界面语言。
fn spec_trust_hint_en(kind: AgentKind) -> Option<&'static str> {
    match kind {
        AgentKind::TraeCode => Some(
            "TRA (formerly TraeCode): after integrating, enable the global config under Settings > Hooks and switch \"Run Mode\" from the default \"Sandbox Run\" to \"Local Auto Run\", otherwise it will not take effect; Agent Hooks logs are shown on the same page",
        ),
        AgentKind::CodeBuddy => None, // 启用即生效，没有需要用户做的事（见 codebuddy() 的 trust_hint）
        AgentKind::Qoder => Some(
            "Qoder: if it doesn't take effect, fully quit and restart the app",
        ),
        AgentKind::Codex => Some(
            "Codex: after the first integration or hook updates, review and trust the new or changed hooks in the CLI's /hooks; untrusted hooks will not run",
        ),
        _ => None,
    }
}

/// Codex 原生提问工具；精确匹配末段，兼容 functions 命名空间。
pub fn is_codex_input_tool(name: &str) -> bool {
    matches!(name.rsplit('.').next(), Some("request_user_input" | "request_user_input_async"))
}

/// 工具类 hook 事件名（`PreToolUse` / `PostToolUse`，含 `PreToolUse:Read` 这种带工具名
/// 后缀的写法——Qoder 自己的日志里 hook_name 就是这么记的）。`PostToolUseFailure` 也算：
/// 它归一成「工具失败」，在状态机里同样会**建档 / 改相位**（见 state.rs 的 ToolFailed 分支）。
fn is_tool_event(event_name: &str) -> bool {
    event_name.starts_with("PreToolUse") || event_name.starts_with("PostToolUse")
}

/// hook 载荷里指向文件的字段名：`Read` / `Write` / `Edit` / `MultiEdit` 用 `file_path`，
/// `Glob` / `Grep` 用 `path`，工具结果里是 `filePath`（2026-11-18 逐条核对 Qoder 日志）。
const TOOL_PATH_KEYS: [&str; 5] = ["file_path", "filePath", "path", "notebook_path", "notebookPath"];

/// 工具事件是否碰的是 **Qoder 自己的家目录**（`~/.qoder` / `~/.qoder-cn`）。
///
/// 为什么需要这条判据（2026-11-18 本机实测，Qoder CN 0.5.14）：Qoder 内置的
/// `qoder-memory` 插件注册的是 **async `Stop` hook**，主回合 `Stop` 之后约 1 分钟起跑一个
/// **memory-fork 回合**，用 `Read / Write / Edit / Glob` 读写自己的记忆库
/// （`~/.qoder-cn/memory/*.md`、`~/.qoder-cn/projects/<项目>/memory/`）。这些工具调用
/// **会触发我们注册的 `PreToolUse` / `PostToolUse`，载荷里的 `session_id` 是父会话**，
/// 而那个 fork 回合**没有 `Stop`、没有 `SessionEnd`**：
///
/// - 主回合 `Stop` → 会话行照常摘掉（完成色）；
/// - 64 秒后 memory-fork 的 `PreToolUse:Read` 到达，已过状态机的 10 秒终态回声窗
///   （`state::IDLE_ECHO_GRACE_MS`），于是按「真心跳」**新建一行**，随后的 `PostToolUse`
///   把相位改成「思考中」；
/// - 之后再没有任何事件能收掉它——用户看到的就是
///   「Qoder 完成后过几分钟又自动变成思考中」。
///
/// 判据取「路径前缀」而不是「工具名 + memory 子目录」：记忆库只是眼下最常撞上的一处，
/// 同一个家目录下还有 `file-history` / `tasks` / `shell-snapshots` 等内部目录，
/// 以后 Qoder 再加别的后台代理、只要同样走带路径字段的文件工具，同一条规则继续生效。
/// 用户的工程不可能落在 agent 自己的配置目录里；万一真有人让 Qoder 去改 `~/.qoder`
/// 里的文件，代价也只是这一轮少显示「执行工具」相位（会话行由 `UserPromptSubmit` 建好，
/// 完成仍由 `Stop` 收尾）。
///
/// 边界——认的是**路径**，不是 fork 回合本身，两类事件拦不住：
/// - `Bash` 这类载荷只有 `command`、没有路径字段的工具；
/// - fork 回合若发 `UserPromptSubmit` / `Notification` 等非工具事件（过滤只作用于工具事件）。
///
/// 实测至今 memory-fork 只用 `Read / Write / Edit / Glob`，眼下够用；
/// 僵尸行若复现，先查 fork 是否换了工具或发了非工具事件，再考虑按回合识别。
fn touches_qoder_home(raw: &Value, home: &std::path::Path) -> bool {
    let mut paths = Vec::new();
    collect_tool_paths(raw, 0, &mut paths);
    if paths.is_empty() {
        return false;
    }
    let roots = qoder_home_roots(home);
    paths
        .iter()
        .map(|path| fold_path(path))
        .any(|path| roots.iter().any(|root| path.starts_with(root.as_str())))
}

/// Qoder 两个版本的家目录（带结尾分隔符：`~/.qoder-x` 这种同前缀目录不得误命中）。
fn qoder_home_roots(home: &std::path::Path) -> Vec<String> {
    [".qoder", ".qoder-cn"]
        .iter()
        .map(|name| fold_path(&home.join(name).to_string_lossy()) + "/")
        .collect()
}

/// 统一分隔符并折叠大小写：hook 载荷里的路径形态不可控（`C:\…` 与 `C:/…` 混用），
/// Windows 上盘符 / 目录名的大小写也可能与配置里不一致。判据只关心「属于谁的目录」。
fn fold_path(path: &str) -> String {
    path.replace('\\', "/").to_lowercase()
}

/// 递归收集 hook 载荷里「文件路径」字段的值（深度有限：`tool_input` 正常只有两层）。
fn collect_tool_paths(value: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if TOOL_PATH_KEYS.contains(&key.as_str()) {
                    match child {
                        Value::String(path) => out.push(path.clone()),
                        Value::Array(items) => {
                            out.extend(items.iter().filter_map(Value::as_str).map(str::to_owned));
                        }
                        _ => {}
                    }
                }
                collect_tool_paths(child, depth + 1, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_tool_paths(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// 一组 hook 里是否有**有效**的我们的条目：指向已下线 agent 的旧条目不算。
///
/// 那种条目（如合并前的 `--agent qoder-cn`）对应的 id 已被 bark-cli 判为未知、
/// 只会拉起一个立刻 exit 0 的进程空转。不把它算作「已接入」才能让 UI 显示成
/// 「hook 已丢失」，用户点一下开关即重写成当前 id。
fn group_has_active_ours(group: &Value) -> bool {
    group
        .get("hooks")
        .and_then(|h| h.as_array())
        .is_some_and(|hs| hs.iter().any(|e| jsonio::is_our_entry(e) && !is_retired_entry(e)))
}

/// 文档里是否存在有效的我们的条目（见 group_has_active_ours）
fn doc_has_active_entry(doc: &Value) -> bool {
    doc.get("hooks")
        .and_then(|h| h.as_object())
        .is_some_and(|events| {
            events.values().any(|groups| {
                groups
                    .as_array()
                    .is_some_and(|gs| gs.iter().any(group_has_active_ours))
            })
        })
}

/// 扁平形态版：hooks.<Event>[] 的元素本身就是条目
fn doc_has_active_entry_flat(doc: &Value) -> bool {
    doc.get("hooks")
        .and_then(|h| h.as_object())
        .is_some_and(|events| {
            events.values().any(|entries| {
                entries
                    .as_array()
                    .is_some_and(|es| es.iter().any(|e| jsonio::is_our_entry(e) && !is_retired_entry(e)))
            })
        })
}

/// 扁平形态版：清掉指向已下线 agent 的条目（含因此变空的事件键）。返回是否有改动。
fn strip_retired_entries_flat(hooks: &mut Value) -> bool {
    let Some(events) = hooks.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    let keys: Vec<String> = events.keys().cloned().collect();
    for key in keys {
        let Some(arr) = events.get_mut(&key).and_then(|v| v.as_array_mut()) else {
            continue;
        };
        let before = arr.len();
        arr.retain(|e| !is_retired_entry(e));
        if arr.len() != before {
            changed = true;
            if arr.is_empty() {
                events.remove(&key);
            }
        }
    }
    changed
}

/// 通知型事件是否在声明「这是权限请求」（各 agent 的实测取值，见 normalize）。
///
/// 大小写不敏感的 `contains("permission")`（§2.18h）：旧实现精确等值
/// `"permission_prompt"`，各版本/各 agent 的变体（`Permission_Prompt`、
/// `permission-request`……）会退化成 InputRequired——通知标题写「等待输入」、
/// 相位记成 WaitingInput，与真实情况（等人点授权）不符。
fn is_permission_prompt(raw: &Value) -> bool {
    raw.get("notification_type")
        .and_then(|v| v.as_str())
        .is_some_and(|v| v.to_ascii_lowercase().contains("permission"))
}

/// 通知型事件是否是「空闲提醒」（回合结束 60 秒后自动发的回声），不是新的等待信号。
///
/// 判据来源：CodeBuddy 官方 hooks 文档把 `Notification` 的 matcher 列为
/// `permission_prompt`（要授权）/ `idle_prompt`（空闲超过 60 秒）/ `auth_success` /
/// `elicitation_dialog`，本机实测 Stop 后整 60 秒必到一条（见 `normalize` 的实测记录）。
/// 无 `notification_type` 的旧版/变体载荷才退回正文判断（中英文案都认），
/// 有类型时**只认类型**——不能按正文猜，`permission_prompt` 的正文里也可能带「等你输入」。
fn is_idle_notification(raw: &Value) -> bool {
    if let Some(kind) = raw.get("notification_type").and_then(Value::as_str) {
        return kind.to_ascii_lowercase().contains("idle");
    }
    raw.get("message").and_then(Value::as_str).is_some_and(|message| {
        let message = message.to_ascii_lowercase();
        message.contains("waiting for your input")
            || message.contains("waiting for input")
            || message.contains("等待你的输入")
            || message.contains("等待您的输入")
    })
}

/// 清掉 hooks 里指向已下线 agent 的 agent-bark 条目（含因此变空的组与事件键）。
/// 返回是否有改动。
fn strip_retired_entries(hooks: &mut Value) -> bool {
    let Some(events) = hooks.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for groups in events.values_mut() {
        let Some(arr) = groups.as_array_mut() else { continue };
        for group in arr.iter_mut() {
            let Some(entries) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) else {
                continue;
            };
            let before = entries.len();
            entries.retain(|e| !is_retired_entry(e));
            if entries.len() != before {
                changed = true;
            }
        }
        // 组变空才删组（用户条目所在组保持不变）
        let before = arr.len();
        arr.retain(|g| {
            !g.get("hooks")
                .and_then(|h| h.as_array())
                .is_some_and(|hs| hs.is_empty())
        });
        if arr.len() != before {
            changed = true;
        }
    }
    let emptied: Vec<String> = events
        .iter()
        .filter(|(_, v)| v.as_array().is_some_and(|a| a.is_empty()))
        .map(|(k, _)| k.clone())
        .collect();
    for key in emptied {
        events.remove(&key);
        changed = true;
    }
    changed
}

/// 是否是指向已下线 agent 的旧条目（如 `... hook --agent qoder-cn-cli ...`）。
/// 空格写法（`--agent <id>`）与等值写法（`--agent=<id>`）都要认（§2.18h）：
/// 只认前者会让等值写法的死条目清不掉、永远空转触发。
fn is_retired_entry(entry: &Value) -> bool {
    if !jsonio::is_our_entry(entry) {
        return false;
    }
    let Some(cmd) = entry.get("command").and_then(|c| c.as_str()) else {
        return false;
    };
    let mut tokens = cmd.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "--agent" {
            return tokens
                .next()
                .is_some_and(|id| bark_core::RETIRED_AGENT_IDS.contains(&id));
        }
        if let Some(id) = tok.strip_prefix("--agent=") {
            return bark_core::RETIRED_AGENT_IDS.contains(&id);
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 各 agent 的具体规格
// ---------------------------------------------------------------------------

fn home(env: &InstallEnv) -> PathBuf {
    env.home.clone()
}

/// Claude Code：~/.claude/settings.json
///
/// 事件表按官方 hooks 文档（code.claude.com/docs/en/hooks，33 个事件）取子集。
/// **本机未安装 Claude Code，以下为文档映射、未实测**；有官方文档背书的取舍：
/// - `UserPromptSubmit` / `PreToolUse` → Activity 心跳：hooks 最初版本就有的两个
///   核心事件（payload 带 `prompt` / `tool_name`）。没有它们，Claude Code 会话
///   只有 Notification / 失败时才可见，「运行中」列表与流光思考色基本失效。
/// - `Stop` → RunCompleted。官方明确：**用户中断（Esc）时不触发**——所以中断的
///   回合收不到完成信号，这正是「手动中止卡黄到判死」的根因，靠下面的
///   SessionEnd 释放。
/// - `StopFailure` → RunFailed：回合因 API 错误结束（限流/超载/鉴权失败等），
///   这是 Claude Code 唯一的「回合真失败」信号。较新版本才有（文档标注部分
///   错误类型需 v2.1.267+）；若旧版本对未知事件键严格校验会丢整份 hooks——
///   概率低（hooks 加载按已知事件查表，未知键通常 inert），真遇到就关掉开关
///   回退，事件流可观测。
/// - `SessionEnd` → RunAborted：会话级结束信号，`reason` ∈ clear / logout /
///   prompt_input_exit / other。**这是中止释放的关键**：中断回合后退出会话
///   （prompt_input_exit）就靠它把「运行中」条目释放掉；正常回合 Stop 之后
///   紧跟的 SessionEnd 落在终态回声宽限窗（10s）内被抑制，更晚的退出会记一条
///   「已中止」——会话确实结束了，语义成立（中止不通知，无噪音）。
/// - `PostToolUse` → ToolFinished（工具收尾，官方文档的事件子集内）：**等待状态
///   解除的唯一信号**——答完 AskUserQuestion / 批完权限后到下一个 PreToolUse 之间
///   没有别的事件，不收它的话相位会一直卡在「等待中/执行工具」、等待色亮到下一个
///   工具开始（§1.11，与 zcode.rs 的 EVENTS 表同口径）。
/// - `PostToolUseFailure` → ToolFailed（工具级失败，官方确认存在）。
pub fn claude_code() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("SessionStart", EventKind::SessionStart),
        ("UserPromptSubmit", EventKind::Activity),
        ("PreToolUse", EventKind::Activity),
        ("PostToolUse", EventKind::ToolFinished),
        ("Notification", EventKind::InputRequired),
        ("PostToolUseFailure", EventKind::ToolFailed),
        ("Stop", EventKind::RunCompleted),
        ("StopFailure", EventKind::RunFailed),
        ("SessionEnd", EventKind::RunAborted),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::ClaudeCode,
        install_markers: vec![dirs::home_dir().unwrap_or_default().join(".claude")],
        config_paths: ConfigPaths::FromHome(|env| vec![home(env).join(".claude").join("settings.json")]),
        event_map: MAP,
        trust_hint: None,
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: false,
    })
}

/// TraeCode：国内版 ~/.trae-cn/hooks.json，国际版 ~/.trae/hooks.json（存在则都写）
/// 事件只有 6 个，且**没有失败事件**；`Notification` 是异步的、忽略 stdout 与退出码，
/// 是最安全的接入点。
/// UserPromptSubmit / PreToolUse 映射为 Activity 心跳（官方文档确认支持），
/// 用于推导会话实时状态（思考中 / 执行工具）；PreToolUse 为阻塞型 hook，
/// 子命令永远退出 0、stdout 不输出，即恒为放行，不影响 agent。
///
/// **手动中止无信号**（官方文档 docs.trae.cn/ide_hook-configuration-reference，2026-09 核对）：
/// 官方事件表就这 6 个（SessionStart / UserPromptSubmit / PreToolUse / PostToolUse /
/// Stop / Notification），**没有 SessionEnd，也没有任何中断事件**；Stop 只在
/// 「智能体完成输出、准备结束当前查询时」触发。所以中断的回合收不到任何事件，
/// GUI 通过 renderer.log 的 DoneHandler canceled 记录补充 RunAborted；
/// 日志不可用时仍退回 10 分钟判死，不注册宿主不支持的事件。
pub fn trae_code() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("SessionStart", EventKind::SessionStart),
        ("UserPromptSubmit", EventKind::Activity),
        ("PreToolUse", EventKind::Activity),
        // PostToolUse 在官方 6 事件表内（上面注释自列）：工具收尾是等待状态解除的
        // 唯一信号（§1.11）——答完问题/批完权限后不收它，相位卡「等待中」到下个工具
        ("PostToolUse", EventKind::ToolFinished),
        ("Stop", EventKind::RunCompleted),
        ("Notification", EventKind::InputRequired),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::TraeCode,
        install_markers: vec![
            dirs::home_dir().unwrap_or_default().join(".trae-cn"),
            dirs::home_dir().unwrap_or_default().join(".trae"),
        ],
        config_paths: ConfigPaths::FromHome(|env| {
            vec![
                home(env).join(".trae-cn").join("hooks.json"),
                home(env).join(".trae").join("hooks.json"),
            ]
        }),
        event_map: MAP,
        // TraeCode 需在 IDE 设置 > Hooks 中确认外部修改已启用（无程序化绕过）
        trust_hint: Some("TRAE（原 TraeCode）接入后，请在 设置 > Hooks 启用全局配置，并将「运行方式」从默认的「沙箱运行」改为「本地自动运行」，否则无法生效；执行失败可在同页查看 Agent Hooks 日志"),
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: false,
    })
}

/// CodeBuddy：~/.codebuddy/settings.json
///
/// 事件表按官方 CLI 文档（codebuddy.ai/docs/zh/cli/hooks，CodeBuddy Code CLI
/// v1.16.0+，Beta）取子集——该文档是 Claude Code hooks 的近逐字镜像，27+ 事件，
/// 含 `SessionEnd`（reason: clear / logout / prompt_input_exit / other）与
/// `StopFailure`（回合因 API 错误结束）。此前这里只写 3 个事件是囿于「官方
/// 事件表未公开」；现在有文档了，按 Claude Code 同款口径补齐：
/// - `Stop` 官方同样明确「用户中断时不触发」→ 中止回合靠 `SessionEnd` 释放。
/// - `UserPromptSubmit` / `PreToolUse` → Activity 心跳（此前会话只在等待/失败时可见）。
/// - `PostToolUseFailure` → ToolFailed（工具级失败）。
///
/// **2026-12-14 本机实测（CodeBuddy Code CLI 5.14.0）**：
/// - `Stop` / `UserPromptSubmit` / `Notification` / `SessionEnd` 都按预期触发；
/// - **写入 `~/.codebuddy/settings.json` 的 hooks 下一回合直接执行，不需要任何审核**——
///   配置文件里没有 trust/approved 字段，CodeBuddy 日志里也没有审核记录。官方文档那句
///   「外部修改的 hooks 需在 `/hooks` 面板审核后生效」与实测不符，所以本适配器
///   **不挂 trust_hint**（卡片上那个感叹号是「需要你处理」的语义，没事情要处理就不该出现）；
/// - 回合结束 60 秒后必到一条 `Notification`（`notification_type=idle_prompt`），
///   见 `normalize` 里的过滤；
/// CodeBuddy 的安装标记（2026-09 收紧）。**不能**用 `~/.codebuddy` 目录本身：
/// WorkBuddy（同厂产品，内嵌 CodeBuddy CLI 内核）只装 WorkBuddy 也会创建该目录——
/// 实测 WorkBuddy-only 机器（注册表无 CodeBuddy、PATH 无 codebuddy）上，目录里只有
/// WorkBuddy 自己写的 code-ratio/、diagnostics/、logs/memwatch/（CliMemWatch 日志），
/// 且 `%LOCALAPPDATA%\CodeBuddyExtension` 与 WorkBuddy 首次运行同秒出现；官方文档
/// （codebuddy.ai/docs/zh/cli/installation）也把「与 WorkBuddy 共存」列为
/// CODEBUDDY_CONFIG_DIR 重定向的使用场景，等于承认两者共用 `~/.codebuddy`。
/// 这里只认 WorkBuddy 不会创建的真实 CodeBuddy 足迹：
/// - 配置目录内官方文档列出的三件套（CLI 至少跑过一次才生成，npm 安装亦然）：
///   `~/.codebuddy/settings.json` / `.mcp.json` / `skills/`
/// - 原生二进制安装：Windows `%LOCALAPPDATA%\codebuddy\bin`、macOS/Linux `~/.local/bin/codebuddy`
fn codebuddy_install_markers() -> Vec<PathBuf> {
    let mut markers: Vec<PathBuf> = ["settings.json", ".mcp.json", "skills"]
        .iter()
        .map(|f| dirs::home_dir().unwrap_or_default().join(".codebuddy").join(f))
        .collect();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        markers.push(PathBuf::from(local).join("codebuddy").join("bin"));
    }
    markers.push(dirs::home_dir().unwrap_or_default().join(".local/bin/codebuddy"));
    markers
}
pub fn codebuddy() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("SessionStart", EventKind::SessionStart),
        ("UserPromptSubmit", EventKind::Activity),
        ("PreToolUse", EventKind::Activity),
        ("PostToolUse", EventKind::ToolFinished),
        ("Notification", EventKind::InputRequired),
        ("PostToolUseFailure", EventKind::ToolFailed),
        ("Stop", EventKind::RunCompleted),
        ("StopFailure", EventKind::RunFailed),
        ("SessionEnd", EventKind::RunAborted),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::CodeBuddy,
        install_markers: codebuddy_install_markers(),
        config_paths: ConfigPaths::FromHome(|env| vec![home(env).join(".codebuddy").join("settings.json")]),
        event_map: MAP,
        // 官方文档写「外部修改的 hooks 需在 /hooks 面板审核后生效」，但本机实测
        // （CodeBuddy Code CLI 5.14.0，2026-12-14）不成立：settings.json 里写进去的
        // hooks 下一个回合就直接执行，配置里没有任何 trust/approved 字段，CodeBuddy
        // 自己的日志里也没有审核记录。既然**启用即生效、没有需要用户做的事**，
        // 就不再给卡片挂常驻的感叹号（那个图标是「需要你处理」的语义，留着会让人
        // 以为还差一步没做完）。真出问题时走文档的排查清单：事件流无记录 →
        // 会话内运行 /hooks 面板确认 hooks 已加载。
        trust_hint: None,
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: false,
    })
}

/// Qoder（国际版 + 国内版 Qoder CN，**一条 adapter 覆盖两个版本**，与 TraeCode 同样式）：
/// - 国际版：`~/.qoder/settings.json`
/// - 国内版：`~/.qoder-cn/settings.json`
///
/// 存在哪个写哪个，都存在则都写；安装标记同理看这两个目录（一般人不会同时装两个版本）。
///
/// **2026-09 探针实测**（见仓库外 qoder-hook-probe）：
/// - 国际版：桌面应用（Qoder v0.2.3）、IDE、CLI 三个入口**共用** `~/.qoder/settings.json`，
///   应用重写该文件时会保留我们写入的 hooks；官方文档
///   https://docs.qoder.com/extensions/hooks 也写「Config files are shared between the
///   IDE and the CLI」。
/// - 国内版：**实测读 `~/.qoder-cn/settings.json`**（`QODER_HOOK_SOURCE=ide`、协议 1.29.0），
///   ⚠️ 而官方帮助文档至今仍写 `~/.lingma/settings.json` —— 那是灵码时代「VS Code 插件线」
///   的家（埋在那儿的探针一次都没被调起；CN IDE 自带引擎里也搜不到任何 `.lingma` 文件路径）。
///   别照文档改回去。
/// - ⚠️ 国内版的**桌面应用**启动时会**整份重写** `~/.qoder-cn/settings.json`（连 IDE 自己的
///   插件键都一起冲掉），我们写的 hooks 会被清掉。UI 侧已把「配置开着但 hook 不在」显示成
///   开关关闭，用户点一下即重新写入（见 AgentsPage 的 isOn / actionHint）。
///
/// 事件表取**两个版本都支持的交集**，安全且无功能损失：
/// - `UserPromptSubmit` / `PreToolUse` → Activity 心跳（会话实时状态：思考中 / 执行工具）
/// - `Notification` → InputRequired；payload 带 `notification_type="permission_prompt"` 时
///   由 `normalize` 升级成 PermissionRequired → 等待色「需要确认」（两版实测一致）
/// - `PostToolUseFailure` → ToolFailed（工具级失败，agent 会自行重试，不亮失败色不通知）
/// - `Stop` → RunCompleted（payload 的 `last_assistant_message` 是助手回复全文，
///   已被 extract_message 优先取作通知正文）
/// - `SessionEnd` → **RunAborted**：**用户主动中断回合时只有它、没有 Stop**（实测），
///   不注册的话那条会话会永远留在「运行中」列表、流光一直停在思考色。按「中止」归一
///   而不是「失败」：用户自己按的停止不该亮失败色、更不该弹「任务失败」；正常回合
///   Stop 之后紧跟的那条会被状态机的「终态回声」抑制，不重复通知、也不压掉完成色。
///
/// 没注册的两个（都是交集之外、且实测无功能损失）：
/// - `SessionStart`：在本仓库是空操作（不通知、不建档，见 state.rs 的 apply_session_event）
/// - `PermissionRequest`：国际版实测**从不触发**（授权等待走 Notification），CN 文档也没列它
///
/// 额外的入口过滤：工具事件里的文件落在 `~/.qoder` / `~/.qoder-cn` 内判为 **agent 内部维护**
/// 并整条丢弃——`qoder-memory` 的 memory-fork 回合会在 `Stop` 之后几十秒用工具读写自己的
/// 记忆库，却按父会话 id 触发 hook 且没有终态，见 [`touches_qoder_home`] 的实测记录。
pub fn qoder() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("UserPromptSubmit", EventKind::Activity),
        ("PreToolUse", EventKind::Activity),
        ("PostToolUse", EventKind::ToolFinished),
        ("Notification", EventKind::InputRequired),
        ("PostToolUseFailure", EventKind::ToolFailed),
        ("Stop", EventKind::RunCompleted),
        ("SessionEnd", EventKind::RunAborted),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::Qoder,
        install_markers: vec![
            dirs::home_dir().unwrap_or_default().join(".qoder"),
            dirs::home_dir().unwrap_or_default().join(".qoder-cn"),
        ],
        config_paths: ConfigPaths::FromHome(|env| {
            vec![
                home(env).join(".qoder").join("settings.json"),
                home(env).join(".qoder-cn").join("settings.json"),
            ]
        }),
        event_map: MAP,
        // 桌面版实测改完即生效；CLI 仍只在启动时加载 hooks，所以提示「未生效再重启」
        trust_hint: Some("Qoder 若未生效，请完全退出并重启对应应用"),
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: false,
    })
}

/// Codex：~/.codex/hooks.json。
/// 事件与信任契约按 2026-10-14 官方文档核对：https://learn.chatgpt.com/docs/hooks
/// UserPromptSubmit / PreToolUse 提供运行态；PostToolUse 解除工具/审批等待；
/// Stop 表示回合完成，Interrupt / SessionEnd 释放中断或结束的主会话。
/// agent-turn-complete 属于旧 notify 协议，不是 hooks.json 的事件名。
/// 新增或修改钩子后必须由用户在 /hooks 重新审阅信任（不能沿用旧定义的 hash）。
pub fn codex() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("SessionStart", EventKind::SessionStart),
        ("UserPromptSubmit", EventKind::Activity),
        ("PreToolUse", EventKind::Activity),
        ("PostToolUse", EventKind::ToolFinished),
        ("Stop", EventKind::RunCompleted),
        ("Interrupt", EventKind::RunAborted),
        ("SessionEnd", EventKind::RunAborted),
        ("PermissionRequest", EventKind::PermissionRequired),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::Codex,
        install_markers: vec![dirs::home_dir().unwrap_or_default().join(".codex")],
        config_paths: ConfigPaths::FromHome(|env| vec![home(env).join(".codex").join("hooks.json")]),
        event_map: MAP,
        trust_hint: Some("Codex 首次接入或钩子更新后，需在 CLI 的 /hooks 中审阅并信任新增或变更的钩子；未信任的钩子不会执行"),
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: false,
    })
}

/// Gemini CLI：~/.gemini/settings.json（Claude 嵌套变体）。
///
/// 事件表按官方 hooks 文档（google-gemini/gemini-cli docs/hooks，11 个事件）取
/// 子集，并与 AgentPet 的实现交叉验证一致（**未实测**）。取舍：
/// - `BeforeAgent` → Activity 心跳（回合开始，等价 Claude 的 UserPromptSubmit）；
///   `BeforeTool` → Activity（工具开始）。
/// - `AfterTool` → ToolFinished：等待状态解除的唯一信号（§1.11 同口径）。
/// - `Notification` → InputRequired（payload 带 notification_type/message，
///   permission 字样时由 normalize 升级为 PermissionRequired）。
/// - `AfterAgent` → RunCompleted（agent 完成回答）；`SessionEnd` → RunAborted
///   （reason: exit / clear / logout / prompt_input_exit / other，会话级释放）。
/// - 没注册：SessionStart（本仓库空操作）、BeforeModel / AfterModel /
///   BeforeToolSelection（模型层心跳，BeforeTool 已覆盖工具期，多注册只多空转
///   hook 进程）、PreCompress（压缩信号无通知语义）。
/// - 安装标记不能用 `~/.gemini` 目录本身：Antigravity（同家产品）也会创建它
///   （其配置在 `~/.gemini/config/`），只装 Antigravity 会被误判为装了 Gemini CLI。
pub fn gemini_cli() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("BeforeAgent", EventKind::Activity),
        ("BeforeTool", EventKind::Activity),
        ("AfterTool", EventKind::ToolFinished),
        ("Notification", EventKind::InputRequired),
        ("AfterAgent", EventKind::RunCompleted),
        ("SessionEnd", EventKind::RunAborted),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::GeminiCli,
        install_markers: vec![
            dirs::home_dir().unwrap_or_default().join(".gemini/settings.json"),
            dirs::home_dir().unwrap_or_default().join(".gemini/tmp"),
        ],
        config_paths: ConfigPaths::FromHome(|env| vec![home(env).join(".gemini").join("settings.json")]),
        event_map: MAP,
        trust_hint: None,
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: false,
    })
}

/// Qwen Code：~/.qwen/settings.json（Gemini CLI 的 fork，但事件名已转向 Claude 风格）。
///
/// 事件表按官方文档（qwenlm.github.io/qwen-code-docs hooks，22 个事件）取子集
/// （**未实测**）。映射与 Claude Code 同口径：
/// - `UserPromptSubmit` / `PreToolUse` → Activity 心跳；`PostToolUse` → ToolFinished。
/// - `PostToolUseFailure` → ToolFailed（工具级失败，agent 自行重试）。
/// - `Notification` → InputRequired；`PermissionRequest` → PermissionRequired
///   （官方 22 事件表内有；是否真的触发未实测，有 Notification 兜底）。
/// - `Stop` → RunCompleted；`StopFailure` → RunFailed；`SessionEnd` → RunAborted
///   （payload 带 reason，会话级释放；用户中断是否触发 Stop 未实测，判死兜底）。
/// - payload 为 snake_case 且带 `permission_mode`，与 Claude 系同构。
pub fn qwen_code() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("UserPromptSubmit", EventKind::Activity),
        ("PreToolUse", EventKind::Activity),
        ("PostToolUse", EventKind::ToolFinished),
        ("PostToolUseFailure", EventKind::ToolFailed),
        ("Notification", EventKind::InputRequired),
        ("PermissionRequest", EventKind::PermissionRequired),
        ("Stop", EventKind::RunCompleted),
        ("StopFailure", EventKind::RunFailed),
        ("SessionEnd", EventKind::RunAborted),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::QwenCode,
        install_markers: vec![
            dirs::home_dir().unwrap_or_default().join(".qwen/settings.json"),
            dirs::home_dir().unwrap_or_default().join(".qwen/projects"),
        ],
        config_paths: ConfigPaths::FromHome(|env| vec![home(env).join(".qwen").join("settings.json")]),
        event_map: MAP,
        trust_hint: None,
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: false,
    })
}

/// Factory Droid：~/.factory/hooks.json（官方文档 docs.factory.ai/docs/harness/hooks，
/// 9 个事件，Claude 同构嵌套 + snake_case payload；AgentPet 实现与官方一致）。
///
/// 映射（**未实测**）：`UserPromptSubmit` / `PreToolUse` → Activity；
/// `PostToolUse` → ToolFinished（等待解除的唯一信号）；`Notification` →
/// InputRequired——AgentPet 注释明确「Notification 是权限/审批请求或 60s 空闲」，
/// permission 字样时升级为 PermissionRequired；`Stop` → RunCompleted；
/// `SessionEnd` → RunAborted（会话级释放）。官方事件表里没有 StopFailure。
/// trust：Droid 启动时快照 hooks，外部修改需在 /hooks 面板审核。
pub fn droid() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("UserPromptSubmit", EventKind::Activity),
        ("PreToolUse", EventKind::Activity),
        ("PostToolUse", EventKind::ToolFinished),
        ("Notification", EventKind::InputRequired),
        ("Stop", EventKind::RunCompleted),
        ("SessionEnd", EventKind::RunAborted),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::Droid,
        install_markers: vec![dirs::home_dir().unwrap_or_default().join(".factory")],
        config_paths: ConfigPaths::FromHome(|env| vec![home(env).join(".factory").join("hooks.json")]),
        event_map: MAP,
        trust_hint: Some("Droid 启动时快照 hooks，外部修改需在会话内 /hooks 面板审核确认"),
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: false,
    })
}

/// xAI Grok CLI（Grok Build）：~/.grok/hooks/agent-bark.json（**专用文件**，
/// 该目录下每个 *.json 都是一份 hooks，独占自己的文件名即不碰用户条目）。
///
/// 事件表按官方文档（docs.x.ai / grok-build 仓库用户手册，15 个事件）取子集
/// （**未实测**）；AgentPet 的实现与官方 payload 描述逐字一致：
/// - payload 是 **camelCase 键**（`sessionId` / `toolName`），且 `hookEventName`
///   携带 snake_case 值——会话 id / 工具名靠 from_raw 的别名兜底，事件名本身走
///   `--event` 参数，不受影响。
/// - `StopCancelled` → RunAborted：**显式的用户取消信号**，比「Stop 不触发中断」
///   的 Claude 系干净得多；`SessionEnd` → RunAborted（会话级释放）。
/// - `Stop` → RunCompleted；`StopFailure` → RunFailed；`PostToolUseFailure` →
///   ToolFailed；`Notification` → InputRequired。
/// - 没注册：SessionStart（空操作）、SubagentStart / SubagentStop（子代理噪音，
///   管道会滤掉但白起进程）、PermissionDenied（已被拒，不是等待）、PreCompact /
///   PostCompact（无通知语义）。
/// - PreToolUse 有语义风险（官方：PreToolUse hook exit 2 会拒绝该工具），本子命令
///   恒退出 0 + stdout 不输出，恒为放行。
pub fn grok() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("UserPromptSubmit", EventKind::Activity),
        ("PreToolUse", EventKind::Activity),
        ("PostToolUse", EventKind::ToolFinished),
        ("PostToolUseFailure", EventKind::ToolFailed),
        ("Notification", EventKind::InputRequired),
        ("Stop", EventKind::RunCompleted),
        ("StopFailure", EventKind::RunFailed),
        ("StopCancelled", EventKind::RunAborted),
        ("SessionEnd", EventKind::RunAborted),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::Grok,
        install_markers: vec![dirs::home_dir().unwrap_or_default().join(".grok")],
        config_paths: ConfigPaths::FromHome(|env| {
            vec![home(env).join(".grok").join("hooks").join("agent-bark.json")]
        }),
        event_map: MAP,
        // 官方仅项目级 hooks 需要 /hooks-trust；用户级 ~/.grok/hooks 直接加载
        trust_hint: None,
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: true,
    })
}

/// Cursor：~/.cursor/hooks.json（扁平结构 + 顶层 version:1，camelCase 事件，
/// 官方文档 cursor.com/docs/agent/hooks；AgentPet 实现与官方逐字一致）。
///
/// 官方 18 个 agent 事件里取子集（**未实测**）：
/// - `beforeSubmitPrompt` → Activity（回合开始）；`preToolUse` → Activity。
/// - `postToolUse` → ToolFinished（等待解除的唯一信号，§1.11）。
/// - `stop` 按 status 区分 completed / aborted / error；`sessionEnd` 按 reason
///   区分 completed / error / aborted 或窗口关闭，后续终态回声由状态机抑制。
/// - 没注册：sessionStart（空操作）、subagentStart / subagentStop（子代理噪音）、
///   beforeShellExecution 等细分事件（preToolUse 已覆盖，多注册只多空转进程）。
/// - payload 用 `conversation_id` + `workspace_roots`（数组），由 from_raw 别名兜底。
/// - 无等待类事件（官方没有 Notification 类钩子）——Cursor 只有运行/完成两态，
///   权限等待退化为事件静止 + 判死。
/// - 覆盖 IDE 端；Cursor CLI（cursor-agent）对 hooks 的支持官方未文档化，不承诺。
pub fn cursor() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("beforeSubmitPrompt", EventKind::Activity),
        ("preToolUse", EventKind::Activity),
        ("postToolUse", EventKind::ToolFinished),
        ("stop", EventKind::RunCompleted),
        ("sessionEnd", EventKind::RunAborted),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::Cursor,
        install_markers: vec![dirs::home_dir().unwrap_or_default().join(".cursor")],
        config_paths: ConfigPaths::FromHome(|env| vec![home(env).join(".cursor").join("hooks.json")]),
        event_map: MAP,
        trust_hint: None,
        shape: HookShape::Flat { version: true },
        entry: command_entry,
        create_parent_dir: false,
    })
}

/// GitHub Copilot CLI：~/.copilot/hooks/agent-bark.json（**专用文件**——官方按
/// `~/.copilot/hooks/*.json` 逐文件加载，独占文件名即不碰用户条目）。
///
/// ⚠️ 事件名与 AgentPet 的实现不同：官方 CLI 文档（docs.github.com copilot
/// reference/hooks-reference）的主事件集是 **camelCase**——`agentStop`（不是
/// `Stop`）、`userPromptSubmitted`（不是 `UserPromptSubmit`）；PascalCase 集是
/// VS Code 兼容层。按官方 CLI 文档为准（**未实测**，若实机收到 PascalCase 回调
/// 再切换映射表）：
/// - `userPromptSubmitted` → Activity；`postToolUse` → ToolFinished；
///   `postToolUseFailure` → ToolFailed。
/// - `notification` → InputRequired；`permissionRequest` → PermissionRequired。
/// - `agentStop` → RunCompleted；`sessionEnd` 按 reason 区分 complete、error/timeout、abort/user_exit。
/// - **故意不注册 preToolUse**：Copilot 的 command hook 是 fail-closed（hook 出错
///   会阻塞用户工具），少一个高风险挂载点（AgentPet 同样省略，注释同因）；
///   本子命令虽恒退出 0，但纵深防御。camelCase 事件的 payload 是 camelCase
///   （`sessionId` / `toolName`），由 from_raw 别名兜底。
pub fn copilot_cli() -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("userPromptSubmitted", EventKind::Activity),
        ("postToolUse", EventKind::ToolFinished),
        ("postToolUseFailure", EventKind::ToolFailed),
        ("notification", EventKind::InputRequired),
        ("permissionRequest", EventKind::PermissionRequired),
        ("agentStop", EventKind::RunCompleted),
        ("sessionEnd", EventKind::RunAborted),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::CopilotCli,
        install_markers: vec![dirs::home_dir().unwrap_or_default().join(".copilot")],
        config_paths: ConfigPaths::FromHome(|env| {
            vec![home(env).join(".copilot").join("hooks").join("agent-bark.json")]
        }),
        event_map: MAP,
        trust_hint: None,
        shape: HookShape::Flat { version: true },
        entry: command_entry,
        create_parent_dir: true,
    })
}

/// 供测试构造 adapter（可指定 config 路径）
#[cfg(test)]
pub fn test_adapter(configs: Vec<PathBuf>) -> ClaudeStyleAdapter {
    const MAP: &[(&str, EventKind)] = &[
        ("Stop", EventKind::RunCompleted),
        ("Notification", EventKind::InputRequired),
    ];
    ClaudeStyleAdapter::new(ClaudeStyleSpec {
        kind: AgentKind::ClaudeCode,
        install_markers: vec![],
        config_paths: ConfigPaths::Fixed(configs),
        event_map: MAP,
        trust_hint: None,
        shape: HookShape::Nested,
        entry: command_entry,
        create_parent_dir: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ctx() -> RegisterCtx {
        RegisterCtx {
            exe_path: r"C:\Program Files\AgentBark\AgentBark.exe".into(),
            port: 1,
            token: "t".into(),
            lang: bark_core::Lang::Zh,
        }
    }

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("agent-bark-claude-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn codex_upgrade_adds_lifecycle_hooks_without_rewriting_existing_trust_definitions() {
        let dir = tmpdir();
        let cfg = dir.join("hooks.json");
        let mut adapter = codex();
        adapter.spec.config_paths = ConfigPaths::Fixed(vec![cfg.clone()]);
        let old_stop = command_entry(&adapter.hook_command(&ctx(), "Stop"));
        jsonio::write_doc(&cfg, &json!({"hooks":{"Stop":[{"hooks":[old_stop.clone()]}]}})).unwrap();
        assert!(adapter.register_for_startup(&ctx()).unwrap().is_some());
        let doc = jsonio::read_doc(&cfg).unwrap();
        assert_eq!(doc["hooks"]["Stop"][0]["hooks"][0], old_stop);
        for event in ["UserPromptSubmit", "PreToolUse", "PostToolUse", "Interrupt", "SessionEnd"] {
            assert!(doc["hooks"][event].is_array(), "缺少 {event}");
        }
        let first = std::fs::read(&cfg).unwrap();
        assert!(adapter.register_for_startup(&ctx()).unwrap().is_none());
        assert_eq!(std::fs::read(&cfg).unwrap(), first);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_powershell_migration_is_idempotent_and_uninstalls_only_our_hooks() {
        for mut adapter in [trae_code(), codex()] {
            let dir = tmpdir();
            let cfg = dir.join("hooks.json");
            adapter.spec.config_paths = ConfigPaths::Fixed(vec![cfg.clone()]);
            let foreign = json!({"type":"command", "command":"& 'D:/user-tools/run.ps1'"});
            jsonio::write_doc(&cfg, &json!({"hooks":{"Stop":[{"hooks":[
                command_entry(&format!("\"D:/old/AgentBark.exe\" hook --agent {} --event Stop", adapter.kind().id())), foreign.clone()
            ]}]}})).unwrap();
            let mut context = ctx();
            context.exe_path = "D:/Dev O'Brien/$tools/AgentBark.exe".into();
            assert!(adapter.register_for_startup(&context).unwrap().is_some());
            let doc = jsonio::read_doc(&cfg).unwrap();
            assert_eq!(doc["hooks"]["Stop"][0]["hooks"][1], foreign);
            assert!(doc["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap().starts_with("& '"));
            assert!(matches!(adapter.verify(&context), VerifyReport::Ok));
            let first = std::fs::read(&cfg).unwrap();
            assert!(adapter.register_for_startup(&context).unwrap().is_none());
            assert_eq!(std::fs::read(&cfg).unwrap(), first);
            adapter.unregister(&mut InstallCtx { exe_path: context.exe_path, dry_run: false, backup: false }).unwrap();
            let doc = jsonio::read_doc(&cfg).unwrap();
            assert_eq!(doc["hooks"]["Stop"][0]["hooks"], json!([foreign]));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_generated_commands_run_in_powershell_and_preserve_stdin_and_args() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let dir = tmpdir();
        let special = dir.join("space $tools O'Brien & 中文");
        std::fs::create_dir_all(&special).unwrap();
        let probe = special.join("probe.ps1");
        std::fs::write(&probe, "[Console]::InputEncoding = [Text.UTF8Encoding]::new($false)\n[ordered]@{argv=@($args);stdin=[Console]::In.ReadToEnd()} | ConvertTo-Json -Compress\n").unwrap();
        let mut context = ctx();
        context.exe_path = probe.to_string_lossy().into_owned();
        for adapter in [trae_code(), codex()] {
            let command = adapter.hook_command(&context, "UserPromptSubmit");
            let mut child = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &command])
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
                .spawn().unwrap();
            let payload = r#"{"session_id":"probe","prompt":"test"}"#;
            child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let result: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["stdin"], payload);
            assert_eq!(result["argv"], json!(["hook", "--agent", adapter.kind().id(), "--event", "UserPromptSubmit"]));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn count_foreign(doc: &Value) -> usize {
        doc.get("hooks")
            .and_then(|h| h.as_object())
            .map(|events| {
                events
                    .values()
                    .filter_map(|g| g.as_array())
                    .flat_map(|gs| gs.iter())
                    .filter_map(|g| g.get("hooks").and_then(|h| h.as_array()))
                    .flat_map(|hs| hs.iter())
                    .filter(|e| !jsonio::is_our_entry(e))
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn codebuddy_markers_exclude_workbuddy_shared_footprint() {
        // 回归网：~/.codebuddy 目录本身不能当安装标记——WorkBuddy（内嵌 CodeBuddy
        // 内核）只装 WorkBuddy 也会创建它（实测只有 code-ratio/、diagnostics/、logs/）。
        // 标记必须全部是 WorkBuddy 不会写的具体足迹（settings.json / .mcp.json /
        // skills/ / 原生二进制路径），防止有人图省事改回目录级标记。
        let markers = codebuddy_install_markers();
        assert!(!markers.is_empty());
        for m in &markers {
            let s = m.to_string_lossy().replace('\\', "/");
            assert!(
                s.ends_with("/settings.json")
                    || s.ends_with("/.mcp.json")
                    || s.ends_with("/skills")
                    || s.ends_with("/codebuddy/bin")
                    || s.ends_with("/.local/bin/codebuddy"),
                "可疑的 CodeBuddy 安装标记 {s}：WorkBuddy 共享目录下的痕迹会被误判"
            );
        }
    }

    #[test]
    fn register_then_unregister_preserves_foreign_hooks() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        // 用户已有配置：一个纯用户组 + 一个「用户与我们的条目同组」的混合组
        std::fs::write(
            &cfg,
            serde_json::to_string_pretty(&json!({
                "model": "opus",
                "hooks": {
                    "Stop": [
                        { "hooks": [ { "type": "command", "command": "echo user-only" } ] },
                        { "hooks": [
                            { "type": "command", "command": "echo user-mixed" },
                            { "type": "command", "command": "\"C:/old/AgentBark.exe\" hook --agent claude-code --event Stop" }
                        ] }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let adapter = test_adapter(vec![cfg.clone()]);
        adapter.register(&ctx()).unwrap();

        let doc = jsonio::read_doc(&cfg).unwrap();
        // 用户的其他顶层键必须保留
        assert_eq!(doc["model"], "opus");
        assert_eq!(count_foreign(&doc), 2, "用户的两条 hook 都应保留");
        assert_eq!(doc["hooks"]["Stop"].as_array().unwrap().len(), 2, "不应重复新增组");

        // 卸载：用户条目必须一条不少
        let mut ictx = InstallCtx { exe_path: ctx().exe_path, dry_run: false, backup: true };
        adapter.unregister(&mut ictx).unwrap();
        let doc = jsonio::read_doc(&cfg).unwrap();
        assert_eq!(count_foreign(&doc), 2, "卸载后用户 hook 必须原样保留");
        assert_eq!(doc["model"], "opus");
        assert!(!doc_has_active_entry(&doc));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unregister_dry_run_writes_nothing() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        std::fs::write(&cfg, "{}").unwrap();
        let adapter = test_adapter(vec![cfg.clone()]);
        adapter.register(&ctx()).unwrap();
        // 清掉 register 留下的备份，便于观察 dry_run 是否新建文件
        let bak = jsonio::backup_path(&cfg);
        let _ = std::fs::remove_file(&bak);
        let before = std::fs::read_to_string(&cfg).unwrap();

        let mut ictx = InstallCtx { exe_path: ctx().exe_path, dry_run: true, backup: true };
        adapter.unregister(&mut ictx).unwrap();
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before, "dry_run 不得改文件");
        assert!(!bak.exists(), "dry_run 不得创建备份");

        // backup=false 时不应产生 .bak
        let mut ictx = InstallCtx { exe_path: ctx().exe_path, dry_run: false, backup: false };
        adapter.unregister(&mut ictx).unwrap();
        assert!(!bak.exists(), "backup=false 不应备份");
        assert!(!doc_has_active_entry(&jsonio::read_doc(&cfg).unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_config_aborts_without_overwriting() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        let original = "{ \"model\": \"opus\", }"; // 尾随逗号 → 非法
        std::fs::write(&cfg, original).unwrap();

        let adapter = test_adapter(vec![cfg.clone()]);
        let err = adapter.register(&ctx()).expect_err("非法 JSON 必须中止");
        assert!(err.to_string().contains("不是合法 JSON"));
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), original, "文件不能被改写");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_repairs_stale_exe_path_in_place() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        std::fs::write(&cfg, "{}").unwrap();
        let adapter = test_adapter(vec![cfg.clone()]);
        adapter.register(&ctx()).unwrap();

        // 模拟程序被移动到新位置
        let moved = RegisterCtx {
            exe_path: r"D:\new\AgentBark.exe".into(),
            port: 1,
            token: "t".into(),
            lang: bark_core::Lang::Zh,
        };
        assert!(matches!(adapter.verify(&moved), VerifyReport::StalePath { .. }));
        adapter.register(&moved).unwrap();
        assert!(matches!(adapter.verify(&moved), VerifyReport::Ok));
        let doc = jsonio::read_doc(&cfg).unwrap();
        assert_eq!(doc["hooks"]["Stop"].as_array().unwrap().len(), 1, "就地修复不应新增组");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_reports_not_registered_on_empty_config() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        std::fs::write(&cfg, "{}").unwrap();
        let adapter = test_adapter(vec![cfg.clone()]);
        assert!(matches!(adapter.verify(&ctx()), VerifyReport::NotRegistered));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hook_command_uses_forward_slashes() {
        let dir = tmpdir();
        let adapter = test_adapter(vec![dir.join("settings.json")]);
        let cmd = adapter.hook_command(&ctx(), "Stop");
        assert!(cmd.starts_with("\"C:/Program Files/AgentBark/AgentBark.exe\" hook"));
        assert!(!cmd.contains('\\'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_failure_is_not_run_failure() {
        // PostToolUseFailure 是工具级失败（agent 会自行重试），归一成 ToolFailed：
        // 不通知、不亮失败色，事件仍入历史与事件流（中性色「工具失败」可排查）。
        // 以前映射成 RunFailed 时，一次瞬时工具失败会亮失败色全屏特效 + 弹「任务失败」
        // （实测 ZCode 编辑前没先读文件、失败后立刻重试成功，全是噪音）。
        // 用真实规格测：钉死 Claude Code 的事件映射不漂移。
        let adapter = claude_code();
        let ev = adapter
            .normalize(
                "PostToolUseFailure",
                &json!({ "session_id": "s", "tool_name": "Edit", "error": "File has not been read yet" }),
            )
            .expect("claude_code 注册了 PostToolUseFailure");
        assert_eq!(ev.kind, EventKind::ToolFailed);
        assert_eq!(ev.kind.default_title(bark_core::Lang::Zh), "工具失败");
        assert!(!ev.kind.should_notify(), "工具失败不该弹「任务失败」通知");
    }

    /// Claude Code / CodeBuddy 的官方文档均明确：
    /// - Stop 在**用户中断时不触发** → 中止的回合收不到完成信号；
    /// - SessionEnd（带 reason）是会话级结束信号 → 释放「运行中」条目的唯一途径；
    /// - StopFailure 是回合因 API 错误结束 → 唯一的「回合真失败」信号。
    /// 本机未装 Claude Code，这些映射按官方文档钉死（未实测）；
    /// CodeBuddy 本机装有，可直接验证。映射漂移 = 中止卡黄到判死复发，钉住。
    #[test]
    fn claude_style_abort_signals_are_wired() {
        for adapter in [claude_code(), codebuddy()] {
            assert_eq!(adapter.event_kind("SessionEnd"), Some(EventKind::RunAborted), "{}: SessionEnd 必须归一为中止（中止释放会话）", adapter.kind().id());
            assert_eq!(adapter.event_kind("StopFailure"), Some(EventKind::RunFailed), "{}: StopFailure 是回合真失败（API 错误）", adapter.kind().id());
            assert_eq!(adapter.event_kind("UserPromptSubmit"), Some(EventKind::Activity), "{}: 心跳缺失会让会话只有等待/失败时可见", adapter.kind().id());
            assert_eq!(adapter.event_kind("PreToolUse"), Some(EventKind::Activity), "{}: 心跳缺失会让会话只有等待/失败时可见", adapter.kind().id());
            assert_eq!(adapter.event_kind("Stop"), Some(EventKind::RunCompleted));
        }
    }

    #[test]
    fn permission_prompt_notification_maps_to_permission_required() {
        let dir = tmpdir();
        let adapter = test_adapter(vec![dir.join("settings.json")]);

        // Qoder 实测载荷：Notification 里带 notification_type=permission_prompt
        // project 名取 cwd 的最后一段，路径分隔符必须按平台给——反斜杠写法在 unix 上不是分隔符
        #[cfg(windows)]
        let cwd = r"D:\Workspace\proj";
        #[cfg(not(windows))]
        let cwd = "/tmp/Workspace/proj";
        let ev = adapter
            .normalize(
                "Notification",
                &json!({
                    "session_id": "s",
                    "cwd": cwd,
                    "notification_type": "permission_prompt",
                    "message": "Tool Bash requires confirmation"
                }),
            )
            .expect("test_adapter 注册了 Notification");
        assert_eq!(ev.kind, EventKind::PermissionRequired);
        assert_eq!(ev.kind.default_title(bark_core::Lang::Zh), "需要确认");
        assert_eq!(ev.message, "Tool Bash requires confirmation");
        assert_eq!(ev.project.as_deref(), Some("proj"));

        // 其它通知（空闲提醒等）仍按「等待输入」
        let ev = adapter
            .normalize("Notification", &json!({ "message": "waiting for your input" }))
            .unwrap();
        assert_eq!(ev.kind, EventKind::InputRequired);

        // 未注册的事件名不产生事件
        assert!(adapter.normalize("SessionEnd", &json!({})).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qoder_covers_both_intl_and_cn_config_paths() {
        // 一条 adapter 覆盖两个版本：国际版 ~/.qoder/settings.json + 国内版 ~/.qoder-cn/settings.json
        // （2026-09 实测：CN 的 IDE / 插件 / CLI 读的都是 ~/.qoder-cn；官方文档里的 ~/.lingma
        //   是灵码时代 VS Code 插件线的家，埋在那儿的探针一次都没被调起）
        let adapter = qoder();
        let paths: Vec<String> = adapter
            .config_paths()
            .iter()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(paths.len(), 2, "两个版本各一份配置：{paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("/.qoder/settings.json")), "{paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("/.qoder-cn/settings.json")), "{paths:?}");
        assert!(paths.iter().all(|p| !p.contains(".lingma")), "不得再指向灵码时代的旧家目录: {paths:?}");
        // 安装标记同理看两个目录（只装任一个版本都应被检测到）
        assert_eq!(adapter.spec.install_markers.len(), 2);
    }

    #[test]
    fn qoder_covers_permission_wait_and_interrupt() {
        let adapter = qoder();
        // 实测（国际版与国内版一致）：Notification 带着 permission_prompt 来 → 等待色（需要确认）
        let ev = adapter
            .normalize(
                "Notification",
                &json!({
                    "session_id": "s",
                    "notification_type": "permission_prompt",
                    "message": "Tool Bash requires confirmation"
                }),
            )
            .expect("两版实测都支持 Notification");
        assert_eq!(ev.kind, EventKind::PermissionRequired);
        assert_eq!(ev.kind.default_title(bark_core::Lang::Zh), "需要确认");

        // 实测：用户主动中断回合只有 SessionEnd（没有 Stop）→ 必须能清掉「运行中」。
        // 归一成 RunAborted（中止）而不是 RunFailed：用户自己按的停止不该亮失败色，
        // 也不该弹「任务失败」。
        let ev = adapter
            .normalize("SessionEnd", &json!({ "session_id": "s", "reason": "other" }))
            .expect("两版实测都支持 SessionEnd");
        assert_eq!(ev.kind, EventKind::RunAborted);
        assert_eq!(ev.kind.default_title(bark_core::Lang::Zh), "已终止");
        assert!(!ev.kind.should_notify(), "自己按的停止不通知");

        // 合并后的表只留两版交集：SessionStart（空操作）与 PermissionRequest（实测不触发）不注册
        assert!(adapter.normalize("SessionStart", &json!({})).is_none());
        assert!(adapter.normalize("PermissionRequest", &json!({})).is_none());
    }

    /// 2026-11-18 实测回归：Qoder 的 `qoder-memory` 插件在 `Stop` 之后约 1 分钟起跑
    /// memory-fork 回合，用 Read / Write / Edit / Glob 读写 `~/.qoder[-cn]` 下的记忆库。
    /// 这些工具 hook 带的是**父会话 id**、却没有任何终态事件；放行就会给刚完成的会话
    /// 建出一条永远收不掉的「思考中」行（用户实测症状：完成后过几分钟又变成思考中）。
    #[test]
    fn qoder_memory_maintenance_tool_events_are_dropped() {
        let adapter = qoder();
        let home = InstallEnv::detect().home;
        let global = home.join(".qoder-cn").join("memory").join("MEMORY.md");
        let project = home
            .join(".qoder-cn")
            .join("projects")
            .join("D--work-demo")
            .join("memory")
            .join("MEMORY.md");
        // 实测的三种事件名（PreToolUse / PostToolUse / PostToolUseFailure）+ 两种路径字段
        // （Read / Write / Edit 走 `file_path`，Glob 走 `path`）
        let project_memory_dir = home.join(".qoder-cn").join("projects").join("p").join("memory");
        for (event, tool, path) in [
            ("PreToolUse", "Read", global.to_string_lossy().into_owned()),
            ("PreToolUse", "Glob", project_memory_dir.to_string_lossy().into_owned()),
            ("PostToolUse", "Write", global.to_string_lossy().into_owned()),
            ("PostToolUse", "Edit", project.to_string_lossy().into_owned()),
            ("PostToolUseFailure", "Read", project.to_string_lossy().into_owned()),
        ] {
            let raw = json!({
                "session_id": "s1",
                "cwd": "D:/work/demo",
                "tool_name": tool,
                // Read/Write/Edit 用 file_path，Glob 用 path——两种都得被覆盖
                "tool_input": if tool == "Glob" {
                    json!({ "path": path, "pattern": "*.md" })
                } else {
                    json!({ "file_path": path })
                },
            });
            assert!(
                adapter.normalize(event, &raw).is_none(),
                "{event}/{tool} 指向 Qoder 自己的记忆库时不得进管道（否则建出收不掉的思考中行）"
            );
        }
        // 国际版家目录同样成立（一条 adapter 覆盖两个版本）
        let intl = home.join(".qoder").join("memory").join("MEMORY.md");
        let raw = json!({
            "session_id": "s1",
            "tool_name": "Write",
            "tool_input": { "file_path": intl.to_string_lossy() },
        });
        assert!(adapter.normalize("PreToolUse", &raw).is_none());
    }

    #[test]
    fn qoder_user_files_and_other_agents_are_unaffected() {
        let home = InstallEnv::detect().home;
        // 用户工程里恰好也有 memory 目录：名字一样、但不在 agent 家目录下 → 照常进管道
        let raw = json!({
            "session_id": "s1",
            "tool_name": "Write",
            "tool_input": { "file_path": "D:/work/demo/memory/MEMORY.md" },
        });
        let ev = qoder().normalize("PreToolUse", &raw).expect("用户工程的文件不能被过滤");
        assert_eq!(ev.kind, EventKind::Activity);
        assert_eq!(ev.tool_name.as_deref(), Some("Write"));

        // 家目录下但不是 Qoder 的目录（如 ~/.codex）→ 同样放行
        let raw = json!({
            "session_id": "s1",
            "tool_name": "Read",
            "tool_input": { "file_path": home.join(".codex").join("config.toml").to_string_lossy() },
        });
        assert!(qoder().normalize("PreToolUse", &raw).is_some());

        // 这条判据是 Qoder 专属：别的 agent 读写自己的目录不能被顺手过滤掉
        let raw = json!({
            "session_id": "s1",
            "tool_name": "Read",
            "tool_input": { "file_path": home.join(".qoder-cn").join("memory").join("MEMORY.md").to_string_lossy() },
        });
        assert!(claude_code().normalize("PreToolUse", &raw).is_some());
    }

    #[test]
    fn qoder_home_match_handles_both_separators_and_case() {
        // 载荷里的路径形态不可控（`C:\…` 与 `C:/…` 混用、盘符大小写不一），
        // 判据必须折叠分隔符与大小写，同时不能把同前缀目录 / 别的盘符算进去。
        let home = std::path::Path::new("C:/Users/Tester");
        let raw = |p: &str| json!({ "tool_name": "Read", "tool_input": { "file_path": p } });
        assert!(touches_qoder_home(&raw(r"C:\Users\Tester\.qoder-cn\memory\MEMORY.md"), home));
        assert!(touches_qoder_home(&raw("c:/users/tester/.qoder/memory/x.md"), home));
        assert!(!touches_qoder_home(&raw(r"D:\Users\Tester\.qoder-cn\memory\MEMORY.md"), home), "别的盘符");
        assert!(!touches_qoder_home(&raw(r"C:\Users\Tester2\.qoder-cn\memory\MEMORY.md"), home), "同前缀用户目录");
        assert!(!touches_qoder_home(&raw(r"C:\Users\Tester\project\memory\MEMORY.md"), home), "用户工程里的 memory");
        assert!(!touches_qoder_home(&json!({ "tool_name": "Bash", "tool_input": { "command": "ls" } }), home), "没有路径字段");
    }

    #[test]
    fn tool_event_match_covers_tool_name_suffix() {
        // Qoder 日志里 hook_name 记成 `PreToolUse:Read` 这种带工具名后缀的形态。
        // event_map 是精确匹配，normalize 层分不清「被过滤丢弃」和「未知事件」，
        // 前缀判定只能在 is_tool_event 这一层锁定。
        for name in [
            "PreToolUse", "PostToolUse", "PostToolUseFailure",
            "PreToolUse:Read", "PostToolUse:Write", "PostToolUseFailure:Edit",
        ] {
            assert!(is_tool_event(name), "{name} 应被认成工具事件");
        }
        // 非工具事件不得被认成工具事件，否则路径判据会误丢生命周期事件
        for name in ["UserPromptSubmit", "Notification", "Stop", "SessionEnd", "SessionStart"] {
            assert!(!is_tool_event(name), "{name} 不是工具事件");
        }
    }

    #[test]
    fn retired_id_entries_do_not_count_as_registered() {
        // 合并前的 hooks 用的是 `--agent qoder-cn`，该 id 已下线：bark-cli 会判未知
        // 直接退出，条目等于空转。这种条目不能算「已接入」，否则用户看不到问题、
        // 也拿不到「点开关重写」的提示。
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        std::fs::write(
            &cfg,
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "Stop": [
                        { "hooks": [ {
                            "type": "command",
                            "command": "\"C:/old/AgentBark.exe\" hook --agent qoder-cn --event Stop"
                        } ] }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let adapter = test_adapter(vec![cfg.clone()]);
        assert!(!adapter.is_registered(), "下线 id 的条目不算已接入");
        assert!(matches!(adapter.verify(&ctx()), VerifyReport::NotRegistered));

        // 点开关（register）后：旧条目被清掉，换成当前 id 的条目
        adapter.register(&ctx()).unwrap();
        let doc = jsonio::read_doc(&cfg).unwrap();
        let text = serde_json::to_string(&doc).unwrap();
        assert!(!text.contains("--agent qoder-cn"), "旧 id 条目必须被清掉: {text}");
        assert!(doc_has_active_entry(&doc), "应写入当前 id 的条目");
        assert!(adapter.is_registered());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_drops_entries_for_retired_agents() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        // 已下线 adapter 留下的死条目：一条独占事件（test_adapter 不注册 PostToolUse，
        // 所以整条事件键都该消失），一条与用户 hook 同组
        std::fs::write(
            &cfg,
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "PostToolUse": [
                        { "hooks": [ {
                            "type": "command",
                            "command": "\"C:/old/AgentBark.exe\" hook --agent qoder-cn-cli --event PostToolUse"
                        } ] }
                    ],
                    "Stop": [
                        { "hooks": [
                            { "type": "command", "command": "echo user-only" },
                            { "type": "command",
                              "command": "\"C:/old/AgentBark.exe\" hook --agent qoder-work --event Stop" }
                        ] }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let adapter = test_adapter(vec![cfg.clone()]);
        adapter.register(&ctx()).unwrap();

        let doc = jsonio::read_doc(&cfg).unwrap();
        assert!(doc["hooks"].get("PostToolUse").is_none(), "只剩死条目的事件键应被删掉");
        assert_eq!(count_foreign(&doc), 1, "用户自己的 hook 必须原样保留");
        assert!(doc_has_active_entry(&doc), "当前 adapter 的条目应已就位");
        // 死条目不得残留
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(!text.contains("qoder-work") && !text.contains("qoder-cn-cli") && !text.contains("--agent qoder-cn "));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- §1.11 PostToolUse → ToolFinished（四条 MAP 逐条钉死） ----------------

    /// ToolFinished 是**等待状态解除的唯一信号**（bark-core event.rs）：答完
    /// AskUserQuestion / 批完权限后到下一个 PreToolUse 之间没有别的事件，
    /// 不注册 PostToolUse 的 MAP 会让相位卡「等待中/执行工具」、等待色一直亮到
    /// 下一个工具开始。四条 MAP 逐条钉死（§1.11）。
    #[test]
    fn claude_code_map_has_post_tooluse_tool_finished() {
        assert_eq!(claude_code().event_kind("PostToolUse"), Some(EventKind::ToolFinished));
    }

    #[test]
    fn trae_code_map_has_post_tooluse_tool_finished() {
        // TraeCode 的官方 6 事件表就含 PostToolUse（本文件注释自列）
        assert_eq!(trae_code().event_kind("PostToolUse"), Some(EventKind::ToolFinished));
    }

    /// TraeCode 的 MAP 补上 PostToolUse 后恰好回到官方 6 事件（不多不少）——
    /// 未知事件名有让整份 hooks 配置被丢弃的风险，事件面必须钉死
    #[test]
    fn trae_code_map_covers_exactly_the_documented_six_events() {
        let mut events = trae_code().hook_events();
        events.sort_unstable();
        assert_eq!(
            events,
            vec!["Notification", "PostToolUse", "PreToolUse", "SessionStart", "Stop", "UserPromptSubmit"],
            "TraeCode 事件面 = 官方 6 事件"
        );
    }

    #[test]
    fn codebuddy_map_has_post_tooluse_tool_finished() {
        assert_eq!(codebuddy().event_kind("PostToolUse"), Some(EventKind::ToolFinished));
    }

    /// 卡片上的感叹号来自 `trust_hint`，它的语义是「有件事要你处理」。
    /// CodeBuddy 实测启用即生效（见 `codebuddy()` 的注释），所以中英文都必须是 None；
    /// 反过来钉住 TRAE 仍需那条提示，避免「顺手清理」把真有门槛的 agent 也一起静音。
    #[test]
    fn codebuddy_has_no_action_hint_but_trae_keeps_its() {
        let adapter = codebuddy();
        assert_eq!(adapter.trust_hint(bark_core::Lang::Zh), None);
        assert_eq!(adapter.trust_hint(bark_core::Lang::En), None);
        assert!(trae_code().trust_hint(bark_core::Lang::Zh).is_some());
        assert!(trae_code().trust_hint(bark_core::Lang::En).is_some());
    }

    /// 回归网：CodeBuddy 回合结束 60 秒必到的 `idle_prompt` 通知不得再建一条「等待输入」。
    ///
    /// 实测记录见 `normalize` 的注释（2026-12-14，`~/.codebuddy/logs` 的 Stop → Notification
    /// 相隔整 60 秒）。它晚于 `state::IDLE_ECHO_GRACE_MS`（10 秒），状态机无法把它判成回声，
    /// 只能在归一化阶段整条丢掉；同时**不能**连带丢掉真要授权的 permission_prompt
    /// （那条得继续升级成 PermissionRequired），也不能动 Claude Code 的同名正文通知。
    #[test]
    fn codebuddy_drops_idle_notification_but_keeps_permission_wait() {
        let adapter = codebuddy();
        assert!(adapter
            .normalize("Notification", &json!({"notification_type": "idle_prompt", "message": "CodeBuddy is waiting for your input"}))
            .is_none());
        // 类型大小写/变体同样认
        assert!(adapter
            .normalize("Notification", &json!({"notification_type": "Idle_Prompt"}))
            .is_none());
        // 无类型（旧版载荷）时退回正文判断
        assert!(adapter
            .normalize("Notification", &json!({"message": "CodeBuddy is waiting for your input"}))
            .is_none());
        assert!(adapter.normalize("Notification", &json!({"message": "等待你的输入"})).is_none());

        // 真要授权的通知照旧：升级成「需要确认」，不能跟着被吞
        let ev = adapter
            .normalize("Notification", &json!({"notification_type": "permission_prompt", "message": "CodeBuddy needs your permission to use Bash"}))
            .expect("permission_prompt 必须留下");
        assert_eq!(ev.kind, EventKind::PermissionRequired);
        // 未知/其它类型的通知仍按「等待输入」（elicitation 等未来类型不丢）
        let ev = adapter
            .normalize("Notification", &json!({"notification_type": "elicitation_dialog"}))
            .expect("未知通知类型不能被静默丢弃");
        assert_eq!(ev.kind, EventKind::InputRequired);

        // Claude Code 的空闲通知（无 notification_type、正文是 waiting for your input）
        // 行为保持不变：它的提问等待没有别的信号，靠这条兜底（见 §1.11）。
        let ev = claude_code()
            .normalize("Notification", &json!({"message": "Claude is waiting for your input"}))
            .expect("Claude Code 的空闲通知仍按等待输入");
        assert_eq!(ev.kind, EventKind::InputRequired);
    }

    #[test]
    fn qoder_map_has_post_tooluse_tool_finished() {
        assert_eq!(qoder().event_kind("PostToolUse"), Some(EventKind::ToolFinished));
    }

    #[test]
    fn post_tooluse_normalizes_to_tool_finished_not_waiting() {
        let ev = claude_code()
            .normalize("PostToolUse", &json!({ "session_id": "s", "tool_name": "AskUserQuestion" }))
            .expect("claude_code 注册了 PostToolUse");
        assert_eq!(ev.kind, EventKind::ToolFinished, "答完问题的收尾信号必须解除等待态");
        assert!(!ev.kind.should_notify(), "工具收尾是纯状态信号，不通知");
    }

    // ---- §1.9 跨组去重 / §2.18g verify / §2.18h 判定修正 ----------------------

    /// §1.9：`Stop: [{hooks:[我们的+用户的]}, {hooks:[我们的]}]` 只留一个我们的
    /// 条目（事件级去重）——否则每个事件起两个 hook 进程、双触发双通知
    #[test]
    fn cross_group_duplicate_ours_entries_are_deduped() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        std::fs::write(
            &cfg,
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "Stop": [
                        { "hooks": [
                            { "type": "command", "command": "echo user-mixed" },
                            { "type": "command", "command": "\"C:/old/AgentBark.exe\" hook --agent claude-code --event Stop" }
                        ] },
                        { "hooks": [
                            { "type": "command", "command": "\"C:/old/AgentBark.exe\" hook --agent claude-code --event Stop" }
                        ] }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let adapter = test_adapter(vec![cfg.clone()]);
        adapter.register(&ctx()).unwrap();

        let doc = jsonio::read_doc(&cfg).unwrap();
        let mut ours = 0;
        let mut foreign = 0;
        for g in doc["hooks"]["Stop"].as_array().unwrap() {
            for e in g.get("hooks").and_then(|h| h.as_array()).into_iter().flatten() {
                if jsonio::is_our_entry(e) {
                    ours += 1;
                } else {
                    foreign += 1;
                }
            }
        }
        assert_eq!(ours, 1, "事件级去重后只留一个我们的条目（§1.9）");
        assert_eq!(foreign, 1, "用户条目原样保留");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §2.18g：verify 不在首个漂移组提前 return——「一组旧路径残留 + 一组当前
    /// 路径」是有效接入，收齐所有组再判定，不得误报 StalePath
    #[test]
    fn verify_collects_all_groups_current_wins_over_stale_leftover() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        std::fs::write(
            &cfg,
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "Stop": [
                        // 第一个组就是漂移的旧路径条目——旧实现在这里提前 return
                        { "hooks": [ {
                            "type": "command",
                            "command": "\"C:/old/AgentBark/AgentBark.exe\" hook --agent claude-code --event Stop"
                        } ] },
                        { "hooks": [ {
                            "type": "command",
                            "command": "\"C:/Program Files/AgentBark/AgentBark.exe\" hook --agent claude-code --event Stop"
                        } ] }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let adapter = test_adapter(vec![cfg.clone()]);
        assert!(
            matches!(adapter.verify(&ctx()), VerifyReport::Ok),
            "存在当前路径的有效条目就是有效接入，不得被首个漂移组误报成 StalePath"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §2.18g 的对偶：所有组都漂移时仍报 StalePath（可由 register 就地修复）
    #[test]
    fn verify_reports_stale_path_when_all_groups_drifted() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        std::fs::write(
            &cfg,
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "Stop": [
                        { "hooks": [ {
                            "type": "command",
                            "command": "\"C:/old/a/AgentBark.exe\" hook --agent claude-code --event Stop"
                        } ] },
                        { "hooks": [ {
                            "type": "command",
                            "command": "\"C:/old/b/AgentBark.exe\" hook --agent claude-code --event Stop"
                        } ] }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let adapter = test_adapter(vec![cfg.clone()]);
        assert!(matches!(adapter.verify(&ctx()), VerifyReport::StalePath { .. }));
        // register 就地修复后回到 Ok（去重 + 改写路径）
        adapter.register(&ctx()).unwrap();
        assert!(matches!(adapter.verify(&ctx()), VerifyReport::Ok));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §2.18h：is_permission_prompt 大小写不敏感 contains("permission")，
    /// 各版本/各 agent 的变体不再退化成 InputRequired
    #[test]
    fn is_permission_prompt_matches_variants_case_insensitively() {
        for v in ["permission_prompt", "Permission_Prompt", "PERMISSION_PROMPT", "permission-request", "needs_permission"] {
            assert!(
                is_permission_prompt(&json!({ "notification_type": v })),
                "应识别为权限请求: {v}"
            );
        }
    }

    /// §2.18h：非权限通知不得被卷进 PermissionRequired
    #[test]
    fn is_permission_prompt_rejects_non_permission_notifications() {
        for v in ["idle_notice", "waiting_input", ""] {
            assert!(!is_permission_prompt(&json!({ "notification_type": v })), "非权限通知: {v}");
        }
        assert!(!is_permission_prompt(&json!({ "message": "hi" })), "无该字段不算");
    }

    /// §2.18h：is_retired_entry 识别 `--agent=<id>` 等值写法——死条目清不掉会
    /// 永远空转触发
    #[test]
    fn is_retired_entry_accepts_equals_form() {
        let entry = |cmd: &str| json!({ "type": "command", "command": cmd });
        // 等值写法
        assert!(is_retired_entry(&entry(
            r#""C:/old/AgentBark.exe" hook --agent=qoder-cn --event Stop"#
        )));
        assert!(is_retired_entry(&entry(
            r#""C:/old/AgentBark.exe" hook --agent=qoder-cn-cli --event PostToolUse"#
        )));
        // 当前 id 不算退役
        assert!(!is_retired_entry(&entry(
            r#""C:/x/AgentBark.exe" hook --agent=claude-code --event Stop"#
        )));
        // 非我们的条目永远不算退役（不碰用户 hook）
        assert!(!is_retired_entry(&entry("node hook --agent=qoder-cn")));
    }

    /// §2.18h：空格写法（原有行为）继续生效
    #[test]
    fn is_retired_entry_accepts_space_form() {
        let entry = |cmd: &str| json!({ "type": "command", "command": cmd });
        assert!(is_retired_entry(&entry(
            r#""C:/old/AgentBark.exe" hook --agent qoder-cn-cli --event Stop"#
        )));
        assert!(!is_retired_entry(&entry(
            r#""C:/x/AgentBark.exe" hook --agent claude-code --event Stop"#
        )));
    }

    /// §2.18g 变体：**同一组**里旧路径与当前路径并存时算有效接入（组内有当前条目）
    #[test]
    fn verify_mixed_group_with_current_entry_is_ok() {
        let dir = tmpdir();
        let cfg = dir.join("settings.json");
        std::fs::write(
            &cfg,
            serde_json::to_string_pretty(&json!({
                "hooks": {
                    "Stop": [
                        { "hooks": [
                            { "type": "command",
                              "command": "\"C:/old/AgentBark/AgentBark.exe\" hook --agent claude-code --event Stop" },
                            { "type": "command",
                              "command": "\"C:/Program Files/AgentBark/AgentBark.exe\" hook --agent claude-code --event Stop" }
                        ] }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let adapter = test_adapter(vec![cfg.clone()]);
        assert!(matches!(adapter.verify(&ctx()), VerifyReport::Ok));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_lifecycle_matches_official_hooks_contract() {
        let adapter = codex();
        for (name, kind) in [
            ("SessionStart", EventKind::SessionStart),
            ("UserPromptSubmit", EventKind::Activity),
            ("PreToolUse", EventKind::Activity),
            ("PostToolUse", EventKind::ToolFinished),
            ("PermissionRequest", EventKind::PermissionRequired),
            ("Stop", EventKind::RunCompleted),
            ("Interrupt", EventKind::RunAborted),
            ("SessionEnd", EventKind::RunAborted),
        ] {
            let ev = adapter.normalize(name, &json!({
                "session_id":"session-1", "turn_id":"turn-1", "cwd":"D:/demo",
                "hook_event_name":name,
            })).unwrap();
            assert_eq!(ev.kind, kind);
            assert_eq!(ev.session_id, "session-1");
        }
        let prompt = adapter.normalize("UserPromptSubmit", &json!({"session_id":"s", "prompt":"fix bug"})).unwrap();
        assert_eq!(prompt.message, "fix bug");
        let tool = adapter.normalize("PreToolUse", &json!({"session_id":"s", "tool_name":"Bash"})).unwrap();
        assert_eq!(tool.tool_name.as_deref(), Some("Bash"));
        assert_eq!(adapter.hook_events().len(), 8);
        assert!(adapter.normalize("agent-turn-complete", &json!({})).is_none());
    }

    #[test]
    fn codex_selection_tools_wait_for_confirmation() {
        let adapter = codex();
        for name in ["request_user_input", "functions.request_user_input", "request_user_input_async", "functions.request_user_input_async"] {
            let raw = json!({"session_id":"s1", "turn_id":"t1", "tool_name":name});
            let event = adapter.normalize("PreToolUse", &raw).unwrap();
            assert_eq!(event.kind, EventKind::PermissionRequired);
            assert_eq!(event.codex.unwrap().turn_id.as_deref(), Some("t1"));
            let post = adapter.normalize("PostToolUse", &raw);
            assert_eq!(post.as_ref().unwrap().kind, EventKind::ToolFinished);
            assert_eq!(post.unwrap().keepalive, name.ends_with("async"));
        }
        for name in ["request_user_input_extra", "exec", "AskUserQuestion"] {
            assert_eq!(adapter.normalize("PreToolUse", &json!({"tool_name":name})).unwrap().kind, EventKind::Activity);
        }
    }

    #[test]
    fn codex_async_post_requires_answer_or_error_to_release_wait() {
        for (response, resolved) in [
            (json!({"accepted":true}), false), (json!({}), false),
            (json!({"accepted":true,"error":null,"answers":null}), false),
            (json!({"answers":{"q":"yes"}}), true), (json!({"error":"unavailable"}), true),
        ] {
            for response in [response.clone(), json!(response.to_string())] {
                let raw = json!({"tool_name":"functions.request_user_input_async", "tool_response":response});
                let event = codex().normalize("PostToolUse", &raw).unwrap();
                assert_eq!(event.keepalive, !resolved);
                assert_eq!(event.tool_name.as_deref() == Some("__user_input_answered"), resolved);
                let other = claude_code().normalize("PostToolUse", &raw).unwrap();
                assert!(!other.keepalive);
                assert_eq!(other.tool_name.as_deref(), Some("functions.request_user_input_async"));
            }
        }
    }

    #[test]
    fn codex_preserves_turn_identity_and_marks_only_prediction_prompts() {
        let adapter = codex();
        let raw = json!({"session_id":"s1", "turn_id":"t1", "transcript_path":"C:/codex/rollout.jsonl",
            "prompt":"This is an app-generated request for a suggested next user message. The user did not write this message.\nPredict the next input."});
        let event = adapter.normalize("UserPromptSubmit", &raw).unwrap();
        let context = event.codex.unwrap();
        assert_eq!(context.turn_id.as_deref(), Some("t1"));
        assert_eq!(context.transcript_path.as_deref(), Some("C:/codex/rollout.jsonl"));
        assert!(context.is_background && context.is_user_prompt);
        assert!(!adapter.normalize("PostToolUse", &raw).unwrap().codex.unwrap().is_background);
        let normal = adapter.normalize("UserPromptSubmit", &json!({"prompt":"Explain composer_predictions"})).unwrap();
        assert!(!normal.codex.unwrap().is_background);
        assert!(claude_code().normalize("UserPromptSubmit", &raw).unwrap().codex.is_none());
    }

    #[test]
    fn terminal_payload_distinguishes_success_cancel_and_error() {
        for (adapter, event, field, cases) in [
            (cursor(), "stop", "status", vec![("completed", EventKind::RunCompleted), ("aborted", EventKind::RunAborted), ("error", EventKind::RunFailed)]),
            (cursor(), "sessionEnd", "reason", vec![("completed", EventKind::RunCompleted), ("aborted", EventKind::RunAborted), ("error", EventKind::RunFailed), ("window_close", EventKind::RunAborted), ("user_close", EventKind::RunAborted)]),
            (copilot_cli(), "sessionEnd", "reason", vec![("complete", EventKind::RunCompleted), ("abort", EventKind::RunAborted), ("error", EventKind::RunFailed), ("timeout", EventKind::RunFailed), ("user_exit", EventKind::RunAborted)]),
        ] {
            for (value, expected) in cases {
                let mut raw = json!({"session_id":"s1", "cwd":"D:/demo", "message":"ordinary reply"});
                raw[field] = json!(value);
                let event = adapter.normalize(event, &raw).unwrap();
                assert_eq!(event.kind, expected, "{} {field}={value}", adapter.kind().id());
                assert_eq!(event.session_id, "s1");
                assert_eq!(event.kind.should_notify(), expected != EventKind::RunAborted);
            }
        }
        assert!(cursor().normalize("stop", &json!({"status":"unknown"})).is_none());
        assert_eq!(cursor().normalize("stop", &json!({"message":"aborted"})).unwrap().kind, EventKind::RunCompleted);
        // 宿主字段不能跨协议套用：Claude Stop 的普通正文包含 aborted 不等于取消。
        assert_eq!(claude_code().normalize("Stop", &json!({"status":"aborted"})).unwrap().kind, EventKind::RunCompleted);
    }

    #[test]
    fn trae_notification_distinguishes_completion_from_waiting() {
        let adapter = trae_code();
        assert!(adapter.normalize("Notification", &json!({"notification_type":"idle_prompt"})).is_none());
        for (notification_type, expected) in [
            ("permission_prompt", EventKind::PermissionRequired),
            ("ask_user_question", EventKind::InputRequired),
            ("document_review", EventKind::InputRequired),
            ("browser_interaction", EventKind::InputRequired),
        ] {
            assert_eq!(adapter.normalize("Notification", &json!({"notification_type":notification_type})).unwrap().kind, expected);
        }
    }

    #[test]
    fn trae_agent_scope_fields_do_not_mark_the_session_as_subagent() {
        // 2026-11-23 实测（Trae CN 的 Modular/agent-hooks.log）：TRAE 每一条 hook 载荷都带
        // agent_id/agent_type，值恒为 `solo_agent`（SessionStart / UserPromptSubmit / Stop /
        // Notification 完全一致）。通用的「agent_id/agent_type 非空即子代理」启发式会把主会话
        // 整条判成子代理——通知被静默丢掉，悬浮窗还会把主会话的完成行标成「子代理 01」。
        let adapter = trae_code();
        let payload = json!({
            "session_id": "6b039ee1e0b35903403524b7",
            "cwd": "C:/Users/x/Documents/Trae-CN/temp_20261013_01",
            "hook_event_name": "Stop",
            "agent_id": "solo_agent",
            "agent_type": "solo_agent",
            "notification_type": "permission_prompt",
            "last_assistant_message": "done",
        });
        // 四个实测事件全过一遍：Notification 那条最要紧——被误判成子代理时通知会被直接丢掉
        for name in ["SessionStart", "UserPromptSubmit", "Stop", "Notification"] {
            let ev = adapter.normalize(name, &payload).expect("事件名都在官方 6 事件里");
            assert!(!ev.is_subagent, "{name} 带 agent_id/agent_type 也不能判子代理");
        }
        // 显式布尔字段仍然有效（将来 TRAE 若恢复子代理 hook，按它走）
        let explicit = adapter
            .normalize("Stop", &json!({"session_id": "s", "agent_id": "solo_agent", "is_subagent": true}))
            .unwrap();
        assert!(explicit.is_subagent);
        // 与 bark-core / zcode 同口径：首个布尔字段优先，不是「任一为 true」
        let first_wins = adapter
            .normalize("Stop", &json!({"session_id": "s", "is_subagent": false, "subagent": true}))
            .unwrap();
        assert!(!first_wins.is_subagent, "is_subagent 在前且为 false，subagent:true 不该翻案");
        // 其它 Claude 系 agent 的通用启发式不受影响（agent_id 只在子代理内部出现）
        let claude = claude_code().normalize("Stop", &json!({"session_id": "s", "agent_id": "abc"})).unwrap();
        assert!(claude.is_subagent);
    }

    // ---- 2026-09 广度扩展：事件表 ⊆ 官方事件表（未知事件名有让整份 hooks
    //      配置被丢弃的风险，每个新 adapter 都要钉住官方清单） ----------------

    #[test]
    fn new_agent_event_maps_stay_within_official_event_lists() {
        // 官方事件名逐字来源：各 agent hooks 官方文档（2026-09 调研，见各 adapter 注释）
        const GEMINI: [&str; 11] = [
            "SessionStart", "SessionEnd", "BeforeAgent", "AfterAgent", "BeforeModel",
            "AfterModel", "BeforeToolSelection", "BeforeTool", "AfterTool", "PreCompress", "Notification",
        ];
        const QWEN: [&str; 22] = [
            "PreToolUse", "PostToolUse", "PostToolUseFailure", "PostToolBatch", "UserPromptSubmit",
            "UserPromptExpansion", "SessionStart", "SessionEnd", "SessionDelete", "MessageDisplay",
            "Stop", "StopFailure", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact",
            "Notification", "PermissionRequest", "PermissionDenied", "TodoCreated", "TodoCompleted",
            "InstructionsLoaded",
        ];
        const DROID: [&str; 9] = [
            "PreToolUse", "PostToolUse", "UserPromptSubmit", "Notification", "Stop",
            "SubagentStop", "PreCompact", "SessionStart", "SessionEnd",
        ];
        const GROK: [&str; 15] = [
            "SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "PostToolUseFailure",
            "PermissionDenied", "Stop", "StopFailure", "StopCancelled", "Notification",
            "SubagentStart", "SubagentStop", "PreCompact", "PostCompact", "SessionEnd",
        ];
        const CURSOR: [&str; 21] = [
            "sessionStart", "sessionEnd", "preToolUse", "postToolUse", "postToolUseFailure",
            "subagentStart", "subagentStop", "beforeShellExecution", "afterShellExecution",
            "beforeMCPExecution", "afterMCPExecution", "beforeReadFile", "afterFileEdit",
            "beforeSubmitPrompt", "preCompact", "stop", "afterAgentResponse", "afterAgentThought",
            "beforeTabFileRead", "afterTabFileEdit", "workspaceOpen",
        ];
        const COPILOT: [&str; 14] = [
            "agentStop", "errorOccurred", "notification", "permissionRequest", "postToolUse",
            "postToolUseFailure", "preCompact", "preToolUse", "sessionEnd", "sessionStart",
            "subagentStart", "subagentStop", "userPromptSubmitted", "userPromptTransformed",
        ];
        let pairs: Vec<(ClaudeStyleAdapter, &[&str])> = vec![
            (gemini_cli(), &GEMINI),
            (qwen_code(), &QWEN),
            (droid(), &DROID),
            (grok(), &GROK),
            (cursor(), &CURSOR),
            (copilot_cli(), &COPILOT),
        ];
        for (adapter, official) in pairs {
            for event in adapter.hook_events() {
                assert!(
                    official.contains(&event),
                    "{} 注册了官方事件表之外的事件: {event}",
                    adapter.kind().id()
                );
            }
        }
    }

    /// 关键归一化口径钉死（防止后续重构漂移）：
    /// - Grok 的 StopCancelled 是显式用户取消 → 中止（多数宿主没有的干净信号）
    /// - Cursor 没有等待类事件 → 没有 Notification 映射
    /// - Copilot 用官方 camelCase 事件名（agentStop，不是 Stop）
    #[test]
    fn new_agent_key_normalizations_are_wired() {
        let grok = grok();
        assert_eq!(grok.event_kind("StopCancelled"), Some(EventKind::RunAborted), "StopCancelled 必须归一为中止");
        assert_eq!(grok.event_kind("PostToolUseFailure"), Some(EventKind::ToolFailed));
        let cursor = cursor();
        assert_eq!(cursor.event_kind("notification"), None, "Cursor 官方没有等待类钩子");
        assert_eq!(cursor.event_kind("stop"), Some(EventKind::RunCompleted));
        let copilot = copilot_cli();
        assert_eq!(copilot.event_kind("agentStop"), Some(EventKind::RunCompleted), "Copilot 官方事件是 agentStop");
        assert_eq!(copilot.event_kind("Stop"), None, "PascalCase 的 Stop 不是 CLI 官方事件名");
        assert_eq!(copilot.event_kind("permissionRequest"), Some(EventKind::PermissionRequired));
        let gemini = gemini_cli();
        assert_eq!(gemini.event_kind("AfterAgent"), Some(EventKind::RunCompleted));
        assert_eq!(gemini.event_kind("SessionEnd"), Some(EventKind::RunAborted), "会话级释放信号必须归一为中止");
    }

    // ---- 扁平形态（HookShape::Flat）的注册/去重/卸载回归网 --------------------

    #[test]
    fn flat_register_creates_file_with_version_key() {
        let dir = tmpdir();
        let cfg = dir.join("hooks.json"); // Cursor：hooks.json 可以不存在（用户没配过）
        let adapter = ClaudeStyleAdapter::new(ClaudeStyleSpec {
            kind: AgentKind::Cursor,
            install_markers: vec![],
            config_paths: ConfigPaths::Fixed(vec![cfg.clone()]),
            event_map: &[("stop", EventKind::RunCompleted), ("preToolUse", EventKind::Activity)],
            trust_hint: None,
            shape: HookShape::Flat { version: true },
            entry: command_entry,
            create_parent_dir: false,
        });
        adapter.register(&ctx()).unwrap();

        let doc = jsonio::read_doc(&cfg).unwrap();
        assert_eq!(doc["version"], 1, "Cursor 必须带顶层 version:1");
        assert_eq!(doc["hooks"]["stop"].as_array().unwrap().len(), 1);
        assert_eq!(doc["hooks"]["stop"][0]["type"], "command");
        assert!(doc["hooks"]["stop"][0]["command"].as_str().unwrap().contains("--event stop"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 扁平卸载：只摘我们的条目，用户条目与用户已有的 version 键原样保留
    #[test]
    fn flat_register_then_unregister_preserves_foreign_entries() {
        let dir = tmpdir();
        let cfg = dir.join("hooks.json");
        std::fs::write(
            &cfg,
            serde_json::to_string_pretty(&json!({
                "version": 1,
                "hooks": {
                    "stop": [
                        { "type": "command", "command": "echo user-only" },
                        { "type": "command", "command": "\"C:/old/AgentBark.exe\" hook --agent cursor --event stop" }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let adapter = ClaudeStyleAdapter::new(ClaudeStyleSpec {
            kind: AgentKind::Cursor,
            install_markers: vec![],
            config_paths: ConfigPaths::Fixed(vec![cfg.clone()]),
            event_map: &[("stop", EventKind::RunCompleted)],
            trust_hint: None,
            shape: HookShape::Flat { version: true },
            entry: command_entry,
            create_parent_dir: false,
        });
        adapter.register(&ctx()).unwrap();

        let doc = jsonio::read_doc(&cfg).unwrap();
        assert_eq!(doc["hooks"]["stop"].as_array().unwrap().len(), 2, "用户条目在，我们不重复新增组");
        assert_eq!(doc["version"], 1);

        let mut ictx = InstallCtx { exe_path: ctx().exe_path, dry_run: false, backup: true };
        adapter.unregister(&mut ictx).unwrap();
        let doc = jsonio::read_doc(&cfg).unwrap();
        let arr = doc["hooks"]["stop"].as_array().unwrap();
        assert_eq!(arr.len(), 1, "卸载后只剩用户条目");
        assert_eq!(arr[0]["command"], "echo user-only", "用户条目必须原样保留");
        assert_eq!(doc["version"], 1, "用户的 version 键不动");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 扁平跨条目去重（§1.9 扁平版）：重复的我们的条目只留一个
    #[test]
    fn flat_register_dedupes_duplicate_ours_entries() {
        let dir = tmpdir();
        let cfg = dir.join("hooks.json");
        std::fs::write(
            &cfg,
            serde_json::to_string_pretty(&json!({
                "version": 1,
                "hooks": { "stop": [
                    { "type": "command", "command": "\"C:/old/AgentBark.exe\" hook --agent cursor --event stop" },
                    { "type": "command", "command": "echo user-mixed" },
                    { "type": "command", "command": "\"C:/old/AgentBark.exe\" hook --agent cursor --event stop" }
                ] }
            }))
            .unwrap(),
        )
        .unwrap();
        let adapter = ClaudeStyleAdapter::new(ClaudeStyleSpec {
            kind: AgentKind::Cursor,
            install_markers: vec![],
            config_paths: ConfigPaths::Fixed(vec![cfg.clone()]),
            event_map: &[("stop", EventKind::RunCompleted)],
            trust_hint: None,
            shape: HookShape::Flat { version: true },
            entry: command_entry,
            create_parent_dir: false,
        });
        adapter.register(&ctx()).unwrap();
        let doc = jsonio::read_doc(&cfg).unwrap();
        let arr = doc["hooks"]["stop"].as_array().unwrap();
        assert_eq!(arr.len(), 2, "去重后只留一个我们的条目 + 用户条目");
        let ours: Vec<&Value> = arr.iter().filter(|e| jsonio::is_our_entry(e)).collect();
        assert_eq!(ours.len(), 1);
        assert!(
            ours[0]["command"].as_str().unwrap().contains("C:/Program Files/AgentBark"),
            "保留的就地修复为当前路径"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 专用文件（Copilot / Grok）：agent 根目录存在但 hooks/ 子目录没建时，
    /// register 允许补建最后一层目录
    #[test]
    fn dedicated_file_creates_last_level_dir_only() {
        let dir = tmpdir();
        let root = dir.join(".copilot");
        std::fs::create_dir_all(&root).unwrap(); // agent 根目录存在（已安装）
        let cfg = root.join("hooks").join("agent-bark.json"); // hooks/ 子目录不存在

        let adapter = ClaudeStyleAdapter::new(ClaudeStyleSpec {
            kind: AgentKind::CopilotCli,
            install_markers: vec![root.clone()],
            config_paths: ConfigPaths::Fixed(vec![cfg.clone()]),
            event_map: &[("agentStop", EventKind::RunCompleted)],
            trust_hint: None,
            shape: HookShape::Flat { version: true },
            entry: command_entry,
            create_parent_dir: true,
        });
        adapter.register(&ctx()).unwrap();
        let doc = jsonio::read_doc(&cfg).unwrap();
        assert_eq!(doc["hooks"]["agentStop"][0]["type"], "command");

        // 对偶：根目录都不存在（未安装）时不得凭空造整棵树
        let missing_root = dir.join(".nonexistent").join("hooks").join("agent-bark.json");
        let adapter2 = ClaudeStyleAdapter::new(ClaudeStyleSpec {
            kind: AgentKind::Grok,
            install_markers: vec![],
            config_paths: ConfigPaths::Fixed(vec![missing_root.clone()]),
            event_map: &[("Stop", EventKind::RunCompleted)],
            trust_hint: None,
            shape: HookShape::Nested,
            entry: command_entry,
            create_parent_dir: true,
        });
        assert!(adapter2.register(&ctx()).is_err(), "未安装必须报错");
        assert!(!dir.join(".nonexistent").exists(), "不得凭空创建配置树");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 扁平形态的 StalePath 检测与就地修复
    #[test]
    fn flat_verify_reports_stale_path_and_repairs() {
        let dir = tmpdir();
        let cfg = dir.join("hooks.json");
        std::fs::write(&cfg, "{}").unwrap();
        let adapter = ClaudeStyleAdapter::new(ClaudeStyleSpec {
            kind: AgentKind::Cursor,
            install_markers: vec![],
            config_paths: ConfigPaths::Fixed(vec![cfg.clone()]),
            event_map: &[("stop", EventKind::RunCompleted)],
            trust_hint: None,
            shape: HookShape::Flat { version: true },
            entry: command_entry,
            create_parent_dir: false,
        });
        adapter.register(&ctx()).unwrap();
        let moved = RegisterCtx { exe_path: r"D:\new\AgentBark.exe".into(), port: 1, token: "t".into(), lang: bark_core::Lang::Zh };
        assert!(matches!(adapter.verify(&moved), VerifyReport::StalePath { .. }));
        adapter.register(&moved).unwrap();
        assert!(matches!(adapter.verify(&moved), VerifyReport::Ok));
        let doc = jsonio::read_doc(&cfg).unwrap();
        assert_eq!(doc["hooks"]["stop"].as_array().unwrap().len(), 1, "就地修复不新增条目");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
