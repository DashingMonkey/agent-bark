<script setup lang="ts">
import { computed, nextTick, onMounted, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { api, agentIcon, type AgentStatus, type Diagnostics } from "../api";
import { locale } from "../i18n";
import { dur, EASE, fadeIn, ghost, motion, playFlip, rects, stopAnims } from "../motion";

const { t } = useI18n();

const statuses = ref<AgentStatus[]>([]);
const diag = ref<Diagnostics | null>(null);
const loading = ref(true);
const loadError = ref("");
const busy = ref<string | null>(null);
// 接入成功后的提示（如 TRAE 需在设置里切「本地自动运行」、Qoder 需重启）
const messages = ref<Record<string, string>>({});
// 一键开启/关闭：进行中标志与结果汇总
const bulkBusy = ref(false);
const bulkMsg = ref("");
const bulkFailed = ref(false);

/// silent：开关翻转后的回读。静默模式下不切 loading，
/// 否则每次点开关列表都会先变成「扫描中…」再回来，闪一下很难受。
///
/// 请求代际：慢的旧扫描落地前先核对代号，过期即弃——旧响应不得覆盖新响应
/// （连点「重新扫描」或开关回读插队时会出现反向倒退）。
/// 用户主动刷新（非静默）时顺带清掉上一轮的操作提示（messages），它描述的是
/// 已经过去的那次操作，对着新扫出来的状态继续挂着会误导。
let refreshGen = 0;

async function refresh(silent = false) {
  const gen = ++refreshGen;
  if (!silent) {
    loading.value = true;
    messages.value = {}; // 刷新即清：过期的操作提示不带到新状态上
  }
  loadError.value = "";
  try {
    const [list, d] = await Promise.all([api.agentStatuses(), api.diagnostics()]);
    if (gen !== refreshGen) return; // 有更新的扫描在途/已完成：丢弃这份旧响应
    statuses.value = list;
    diag.value = d;
  } catch (e) {
    if (gen !== refreshGen) return;
    statuses.value = [];
    loadError.value = t("agents.scanFailed", { error: String(e) });
  } finally {
    if (!silent) loading.value = false;
  }
}

async function toggle(s: AgentStatus, enabled: boolean) {
  busy.value = s.kind;
  bulkMsg.value = ""; // 手动改过开关后，上一次一键操作的结果就不准了
  delete messages.value[s.kind]; // 输入变化即清：上一次操作提示先作废，下面用新结果覆盖
  try {
    const hint = await api.setAgentEnabled(s.kind, enabled);
    if (hint) {
      messages.value[s.kind] = hint;
    } else {
      delete messages.value[s.kind];
    }
    await refresh(true);
  } catch (e) {
    messages.value[s.kind] = t("agents.actionFailed", { error: String(e) });
    await refresh(true);
  } finally {
    busy.value = null;
  }
}

function statusBadge(s: AgentStatus): { textKey: string; cls: string } {
  if (!s.installed) return { textKey: "agents.status.notInstalled", cls: "badge" };
  if (s.mode === "planned") return { textKey: "agents.status.inDevelopment", cls: "badge" };
  if (s.verify?.state === "config_unreadable") return { textKey: "agents.status.configBroken", cls: "badge err" };
  if (s.verify?.state === "stale_path") return { textKey: "agents.status.hookStale", cls: "badge err" };
  if (s.registered) return { textKey: s.mode === "watch" ? "agents.status.monitoring" : "agents.status.connected", cls: "badge ok" };
  if (s.enabled) return { textKey: s.mode === "watch" ? "agents.status.watchNotRunning" : "agents.status.hookLost", cls: "badge warn" };
  return { textKey: "agents.status.installed", cls: "badge on" };
}

/// 开关的显示状态 = **实际接上了**（配置里开着 + 校验通过）。
///
/// 不直接用配置里的 `enabled`：目标应用重写配置时会把我们写的 hook 冲掉
/// （实测 Qoder CN 桌面应用启动时整份重写 `~/.qoder-cn/settings.json`），
/// 这时若开关仍显示"开"，用户得点两下（关→开）才能重写；显示成"关"则点一下即可。
function isOn(s: AgentStatus): boolean {
  return s.enabled && s.registered;
}

/// 需要用户处理的具体问题（优先于 trust_hint 展示）
function problem(s: AgentStatus): string | null {
  if (s.last_error) return s.last_error;
  if (s.verify?.state === "config_unreadable") {
    return t("agents.problem.configUnreadable", { path: s.verify.path, reason: s.verify.reason });
  }
  if (s.verify?.state === "stale_path") {
    return t("agents.problem.hookStale", { path: s.verify.path });
  }
  return null;
}

/// 「配置里开着但校验没过」时的操作提示（不是错误，只是告诉用户点哪里恢复）
function actionHint(s: AgentStatus): string | null {
  if (!s.installed || s.mode === "planned" || !s.enabled || s.registered) return null;
  // 上面 problem() 已经给出处理方式，这里不抢
  if (s.verify?.state === "config_unreadable" || s.verify?.state === "stale_path") return null;
  return s.mode === "watch" ? t("agents.actionHint.watch") : t("agents.actionHint.hook");
}

// ---- 排序与分组 ----
// 分组规则：本机检测到的（installed）排最前，没检测到的统一置底；
// 两组内部都按软件名首字母排序。
//
// 比较用 Intl.Collator 而非裸 localeCompare：显式钉死中文排序规则，
// 免得跟随系统区域设置出现同一份列表在两台机器上顺序不同。
const collator = new Intl.Collator(["zh-Hans-CN", "en"], { sensitivity: "base" });

/// 软件首字母：取显示名里第一个拉丁字母（现在每个显示名都以拉丁字母开头，
/// 这么写是为了将来万一有带中文前缀的名字也能排对）。
/// 整个名字里没有拉丁字母时用 \uffff 兜底，统一落到 A–Z 之后，不会插进字母中间。
function initial(name: string): string {
  const m = /[A-Za-z]/.exec(name);
  return m ? m[0].toUpperCase() : "\uffff";
}

/// 同首字母时的次级排序键：从第一个拉丁字母开始截断，丢掉可能的中文前缀
/// —— 否则前缀会被 collator 排到同组最前，出现「前缀名」压在同组其它名字上面的怪顺序。
function sortName(name: string): string {
  const m = /[A-Za-z]/.exec(name);
  return m ? name.slice(m.index) : name;
}

function byName(a: AgentStatus, b: AgentStatus): number {
  const ia = initial(a.display_name);
  const ib = initial(b.display_name);
  if (ia !== ib) return ia < ib ? -1 : 1;
  return collator.compare(sortName(a.display_name), sortName(b.display_name));
}

const groups = computed(() => {
  // filter 已产出新数组，再 sort 不会动到 statuses 本身
  const detected = statuses.value.filter((s) => s.installed).sort(byName);
  const missing = statuses.value.filter((s) => !s.installed).sort(byName);
  return [
    { key: "detected", titleKey: "agents.group.detected", items: detected },
    { key: "missing", titleKey: "agents.group.missing", items: missing },
  ].filter((g) => g.items.length > 0);
});

// ---- 「未检测到」组折叠 ----
// 未安装的 agent 占清单的大多数，而它们的卡片全是禁用态（开关不可用、没有
// 配置路径与校验信息），展开的信息量为零、只会把页面拉出长滚动条——默认
// 折叠成一行标题，点开才渲染卡片。展开偏好记在 localStorage，下次进页保持。
const MISSING_OPEN_KEY = "agents.missing-open";
const missingOpen = ref((() => {
  try {
    return localStorage.getItem(MISSING_OPEN_KEY) === "1";
  } catch {
    return false; // 个别隐私模式 localStorage 不可用：按默认折叠
  }
})());

function toggleMissing() {
  missingOpen.value = !missingOpen.value;
  try {
    localStorage.setItem(MISSING_OPEN_KEY, missingOpen.value ? "1" : "0");
  } catch {
    // 存不进去就算了，本次会话内折叠状态仍然生效
  }
  animateMissing(missingOpen.value);
}

// ---- 折叠/展开过渡（模式 h / f）：容器高度过渡 + 卡片 25ms 错峰 ----
const pageEl = ref<HTMLElement | null>(null);
// 收起动画期间强制保持可见：否则 :hidden 绑定会在 nextTick 当场 display:none，高度动画没人看见
const missingHeld = ref(false);
const AG_FLIP_SEL = ".card, .group-title, .group-body, .warn-box, .ok-box, .hint, .empty";

function animateMissing(open: boolean) {
  const root = pageEl.value;
  // 不用模板 ref：容器在 v-for 作用域内，Vue 会把 ref 收集成数组（ref_for 语义），
  // 拿到的不是元素。直接按类名取，与 flipAgents 同口径
  const body = root?.querySelector<HTMLElement>(".group-body") ?? null;
  if (!body || !root || !motion()) return;
  const cards = Array.from(body.children) as HTMLElement[];
  const first = rects(root, AG_FLIP_SEL);
  // 连点折叠/展开：撤掉上一轮还没落地的高度与淡入淡出，从当前帧接管
  stopAnims(body, "bark-h");
  cards.forEach((c) => stopAnims(c, "bark-fade"));
  if (open) {
    body.hidden = false;
    body.style.height = "auto";
    const target = body.scrollHeight;
    body.style.height = "0px";
    void nextTick(() => {
      playFlip(root, first, { sel: AG_FLIP_SEL, d: 300 });
      const a = body.animate([{ height: "0px" }, { height: target + "px" }], { duration: dur(300), easing: EASE, id: "bark-h" });
      a.onfinish = () => { body.style.height = "auto"; };
      cards.forEach((c, i) => fadeIn(c, { d: 300, at: 0.45, from: "translateY(-6px)", delay: i * 25 }));
    });
  } else {
    missingHeld.value = true;
    const h = body.scrollHeight;
    cards.forEach((c, i) => {
      stopAnims(c, "bark-fade");
      c.animate([{ opacity: 1, transform: "none" }, { opacity: 0, transform: "translateY(-4px)" }],
        { duration: dur(300) * 0.32, delay: i * 20, easing: "ease-out", fill: "forwards", id: "bark-fade" });
    });
    const a = body.animate([{ height: h + "px" }, { height: "0px" }],
      { duration: dur(300), delay: dur(300) * 0.18, easing: EASE, id: "bark-h" });
    a.onfinish = () => {
      missingHeld.value = false;
      body.style.height = "auto";
      cards.forEach((c) => stopAnims(c, "bark-fade"));
    };
    void nextTick(() => playFlip(root, first, { sel: AG_FLIP_SEL, d: 300 }));
  }
}

// ---- 开关提示条 / 列表刷新重排（模式 f / h）----
function hintKinds(): Set<string> {
  return new Set(statuses.value.filter((s) => messages.value[s.kind] || problem(s) || actionHint(s)).map((s) => s.kind));
}
function flipAgents() {
  const root = pageEl.value;
  if (!root || !motion()) return;
  const first = rects(root, AG_FLIP_SEL);
  if (loading.value) {
    // 整表换成「扫描中…」：卡片留残影淡出。父容器 .group-cards 会随整组卸载，
    // 残影必须钉在活下来的 .stack 上，否则一帧都淡不出来
    const stack = root.querySelector<HTMLElement>(".stack");
    root.querySelectorAll<HTMLElement>(".card").forEach((c) => ghost(c, { container: stack }));
  } else {
    const live = hintKinds();
    root.querySelectorAll<HTMLElement>("[data-hint]").forEach((el) => {
      if (!live.has(el.dataset.hint!) && !el.dataset.leaving) ghost(el, { to: "translateY(-4px)" });
    });
  }
  void nextTick(() => playFlip(root, first, { sel: AG_FLIP_SEL, d: 260 }));
}
// 合并成一个 watch：同轮多个 watch 各调一次 flipAgents 会叠出双份残影
watch(
  () =>
    `${loading.value}|` +
    statuses.value
      .map((s) => `${s.kind}:${messages.value[s.kind] ? "m" : problem(s) ? "p" : actionHint(s) ? "h" : ""}`)
      .join("|"),
  flipAgents,
);

// ---- 一键开启 / 关闭 ----

/// 参与批量操作的 agent：未安装、开发中的开关本身不可用，这里同样跳过
const toggleable = computed(() =>
  statuses.value.filter((s) => s.installed && s.mode !== "planned"),
);

/// 需要「开」的：实际没接上的（含「配置里开着但 hook 被应用重写掉了」和
/// 「hook 指向的程序被移动过」这两种——重新开一次即重写/就地修复）
const pendingEnable = computed(() => toggleable.value.filter((s) => !isOn(s)));
const bulkTarget = computed(() => pendingEnable.value.length > 0);
/// 「全部关闭」只按配置里的开关算：hook 已丢失的也在内（顺手把陈旧的 enabled 关掉）
const bulkDisable = computed(() => toggleable.value.filter((s) => s.enabled));

async function bulkToggle() {
  const target = bulkTarget.value;
  const targets = target ? pendingEnable.value : bulkDisable.value;
  if (!targets.length) return;

  bulkBusy.value = true;
  bulkMsg.value = "";
  bulkFailed.value = false;
  messages.value = {}; // 输入变化即清：整表即将重写，上一轮的操作提示全部作废
  const failed: string[] = [];
  // 串行下发：每步都要改写 agent 配置文件与 config.json，并发容易在
  // 「写 hook / 失败回滚」之间交错，慢一点但结果确定
  for (const s of targets) {
    try {
      const hint = await api.setAgentEnabled(s.kind, target);
      if (hint) {
        messages.value[s.kind] = hint;
      } else {
        delete messages.value[s.kind];
      }
    } catch (e) {
      messages.value[s.kind] = t("agents.actionFailed", { error: String(e) });
      failed.push(s.display_name);
    }
  }
  bulkBusy.value = false;
  await refresh(true);

  const action = target ? t("agents.verbEnable") : t("agents.verbDisable");
  const ok = targets.length - failed.length;
  bulkFailed.value = failed.length > 0;
  // 枚举名列表的连接符随语言：中文顿号、英文逗号
  const names = failed.join(locale() === "en" ? ", " : "、");
  bulkMsg.value = failed.length
    ? t("agents.bulkFailed", { action, n: ok, failed: failed.length, names })
    : t("agents.bulkDone", { action, n: ok });
}

onMounted(refresh);
</script>

<template>
  <div ref="pageEl">
    <div class="page-head">
      <div class="page-head-left"><h1 class="page-title">{{ $t("agents.title") }}</h1></div>
      <div class="page-actions">
        <button class="ghost" :disabled="loading || bulkBusy || !!busy" @click="refresh()">{{ $t("agents.rescan") }}</button>
        <!-- 一键总开关：开 = 全部开启（顺带修复 hook 失效的接入），关 = 全部关闭。
             显示态与 agent 开关同口径：只要还有没接上的就显示为关，翻开即全部开启。
             任意 setAgentEnabled 在途（单个 busy / 批量 bulkBusy）时整个开关区禁用：
             每步都要改写 agent 配置与 config.json，并发会互相交错（与 bulkToggle 的串行假设对齐） -->
        <label
          v-tooltip="
            toggleable.length
              ? $t('agents.bulkTip')
              : $t('agents.bulkTipEmpty')
          "
          class="switch"
        >
          <input
            type="checkbox"
            :checked="toggleable.length > 0 && !bulkTarget"
            :disabled="loading || bulkBusy || !!busy || !toggleable.length"
            :aria-label="$t('agents.bulkToggleLabel')"
            @change="bulkToggle"
          />
          <span class="track"></span>
        </label>
      </div>
    </div>

    <div class="stack">
      <div v-if="bulkMsg" :class="[bulkFailed ? 'warn-box' : 'ok-box']">{{ bulkMsg }}</div>

      <div v-if="diag?.startup_warnings?.length" class="warn-box">
        {{ $t("agents.startupWarnings") }}
        <div v-for="(w, i) in diag.startup_warnings" :key="i" class="mt-4">· {{ w }}</div>
      </div>

      <div v-if="diag?.config_error" class="warn-box">
        {{ $t("agents.configError", { error: diag.config_error }) }}<br />
        {{ $t("agents.configErrorFile", { path: diag.config_path }) }}
      </div>

      <div v-if="loading" class="empty">{{ $t("agents.scanning") }}</div>

      <div v-else-if="loadError" class="empty">
        {{ loadError }}
        <div class="mt-12"><button class="ghost" @click="refresh()">{{ $t("agents.rescan") }}</button></div>
      </div>

      <div v-else-if="!statuses.length" class="empty">{{ $t("agents.noneFound") }}</div>

      <template v-else>
        <template v-for="g in groups" :key="g.key">
          <!-- 未检测到组：标题整行可点，展开/收起（chevron 指向随状态翻转） -->
          <div
            v-if="g.key === 'missing'"
            class="group-title group-toggle"
            role="button"
            tabindex="0"
            :aria-expanded="missingOpen"
            @click="toggleMissing"
            @keydown.enter.prevent="toggleMissing"
            @keydown.space.prevent="toggleMissing"
          >
            <svg class="chev" :class="{ open: missingOpen }" viewBox="0 0 16 16" aria-hidden="true">
              <path d="M4.25 6.5 8 10.25 11.75 6.5" />
            </svg>
            {{ $t(g.titleKey, { n: g.items.length }) }}
          </div>
          <div v-else class="group-title">{{ $t(g.titleKey, { n: g.items.length }) }}</div>

          <!-- 卡片容器：未检测到组走 .group-body（高度过渡 + 错峰），已检测到组只是普通排布 -->
          <div
            :class="g.key === 'missing' ? 'group-body' : 'group-cards'"
            :hidden="g.key === 'missing' && !missingOpen && !missingHeld"
          >
            <div
              v-for="s in g.items"
              :key="s.kind"
              class="card"
              :class="{ disabled: !s.installed || s.mode === 'planned' }"
            >
              <div class="between">
                <div class="col grow">
                  <div class="row">
                    <span class="agent-icon" v-html="agentIcon(s.kind)"></span>
                    <span class="agent-name">{{ s.display_name }}</span>
                    <span :class="statusBadge(s).cls">{{ $t(statusBadge(s).textKey) }}</span>
                    <span v-if="s.mode === 'watch' && s.installed" class="badge warn">{{ $t("agents.watchBadge") }}</span>
                  </div>
                  <!-- 多路径（如 DeepseekHarness/OpenCode 的配置+插件）各占一行：
                       用 · 拼一行时路径会在中途折断，哪段是哪个文件读不出来 -->
                  <span v-if="s.config_paths.length" class="agent-path">
                    <span v-for="(p, i) in s.config_paths" :key="i">{{ p }}</span>
                  </span>
                </div>

                <!-- 接入说明改为悬停显示的感叹号，不再常驻占一版面 -->
                <span
                  v-if="s.trust_hint"
                  v-tooltip="s.trust_hint"
                  class="help-mark"
                  role="img"
                  :aria-label="s.trust_hint"
                >
                  <svg viewBox="0 0 16 16" aria-hidden="true">
                    <circle cx="8" cy="8" r="6.1" />
                    <path d="M8 4.9v4" />
                    <circle class="dot" cx="8" cy="11.1" r="0.9" />
                  </svg>
                </span>

                <label
                  v-tooltip="
                    !s.installed
                      ? $t('agents.status.notInstalled')
                      : s.mode === 'planned'
                        ? $t('agents.status.inDevelopment')
                        : isOn(s)
                          ? $t('agents.switchTip.connected')
                          : $t('agents.switchTip.disconnected')
                  "
                  class="switch"
                >
                  <input
                    type="checkbox"
                    :checked="isOn(s)"
                    :disabled="!s.installed || s.mode === 'planned' || !!busy || bulkBusy"
                    :aria-label="$t('agents.switchAria', { name: s.display_name })"
                    @change="toggle(s, ($event.target as HTMLInputElement).checked)"
                  />
                  <span class="track"></span>
                </label>
              </div>

              <div v-if="messages[s.kind]" class="warn-box mt-8" :data-hint="s.kind">{{ messages[s.kind] }}</div>
              <div v-else-if="problem(s)" class="warn-box mt-8" :data-hint="s.kind">{{ problem(s) }}</div>
              <div v-else-if="actionHint(s)" class="hint mt-8" :data-hint="s.kind">{{ actionHint(s) }}</div>
            </div>
          </div>
        </template>
      </template>
    </div>
  </div>
</template>
