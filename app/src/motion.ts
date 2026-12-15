/**
 * 界面连续性动画的共用底座（FLIP + 淡入淡出 + 共享滑块 + 数字滚动）。
 *
 * 规矩来自「界面连续性动画规范」：只动 transform / opacity，先量首帧再改 DOM 再量末帧；
 * 旧内容在前 25%–35% 离场、新内容在 45%–55% 之后进场；动画中途的新操作从当前帧接管。
 * 桌面时长取手机的 2/3：展开/收起 260–300ms、菜单 200ms、选中条 260ms、列表错峰 25ms。
 *
 * 本文件被主窗口各页与悬浮窗共用，**不 import vue / @tauri-apps**：悬浮窗不该为它背上
 * vue 运行时；Vue 页自己在 nextTick 后调 playFlip，悬浮窗的 render 是同步 DOM 可直接调。
 * 模块顶层不碰 window / document，VM 沙箱直载页面脚本时不会炸。
 */

/** 展开/收起：快起慢收 */
export const EASE = "cubic-bezier(.32, .72, 0, 1)";
/** 屏内位移 */
export const EASE_INOUT = "cubic-bezier(.4, 0, .2, 1)";

export function reducedMotion(): boolean {
  return typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;
}

/** 系统开了「减少动态效果」就只剩状态切换 + 约 150ms 淡入淡出 */
export function motion(): boolean {
  return !reducedMotion();
}

export function dur(base: number): number {
  return reducedMotion() ? 150 : base;
}

/** 撤掉元素上正在跑的动画（id 缺省撤全部）。中途接管的第一步：先读当前画面再撤。 */
export function stopAnims(el: Element, id?: string): void {
  el.getAnimations().forEach((a) => {
    if (!id || a.id === id) a.cancel();
  });
}

/** 新状态的内容：位移过半后才淡入，避免新旧糊在一起 */
export function fadeIn(
  el: HTMLElement,
  opts: { d?: number; at?: number; from?: string; delay?: number } = {},
): Animation | null {
  if (!motion()) return null;
  const d = dur(opts.d ?? 240);
  const at = opts.at ?? 0.5;
  return el.animate(
    [{ opacity: 0, transform: opts.from ?? "none" }, { opacity: 1, transform: "none" }],
    { duration: d * (1 - at), delay: (opts.delay ?? 0) + d * at, easing: EASE, fill: "backwards", id: "bark-fade" },
  );
}

/** 只存在于旧状态的内容：在前 32% 内淡出。remove 为真时淡完摘掉节点并清掉钉位样式。 */
export function fadeOut(
  el: HTMLElement,
  opts: { d?: number; to?: string; remove?: boolean } = {},
): Promise<void> {
  if (!motion()) {
    if (opts.remove) {
      unpin(el);
      el.remove();
    }
    return Promise.resolve();
  }
  const a = el.animate(
    [{ opacity: 1, transform: "none" }, { opacity: 0, transform: opts.to ?? "none" }],
    { duration: dur(opts.d ?? 240) * 0.32, easing: "ease-out", fill: "forwards", id: "bark-fade" },
  );
  return a.finished
    .then(() => {
      if (opts.remove) {
        unpin(el);
        el.remove();
      }
    })
    .catch(() => {});
}

/** 量首帧：含正在跑的 transform，于是中途接管天然从当前画面出发 */
export function rects(root: ParentNode, sel: string): Map<Element, DOMRect> {
  const m = new Map<Element, DOMRect>();
  root.querySelectorAll(sel).forEach((el) => m.set(el, el.getBoundingClientRect()));
  return m;
}

/**
 * 量末帧并把位移用 transform 补回去。首帧里没有的节点＝新出现，交给淡入（带错峰）；
 * 首帧是 0 矩形（隐藏态）同理。带 data-leaving 的钉位残影不参与。
 */
export function playFlip(
  root: ParentNode,
  first: Map<Element, DOMRect>,
  opts: { d?: number; sel?: string; stagger?: number } = {},
): void {
  if (!motion()) return;
  const d = opts.d ?? 260;
  let entering = 0;
  root.querySelectorAll(opts.sel ?? FLIP_SEL).forEach((node) => {
    const el = node as HTMLElement;
    if (el.dataset.leaving) return;
    const f = first.get(node);
    stopAnims(el, "bark-flip");
    const l = el.getBoundingClientRect();
    if (!f || !f.width || !f.height) {
      if (l.width && l.height) {
        fadeIn(el, { d, at: 0.5, from: "translateY(-6px)", delay: Math.min(entering++, 12) * (opts.stagger ?? 25) });
      }
      return;
    }
    const dx = f.left - l.left;
    const dy = f.top - l.top;
    if (Math.abs(dx) < 0.5 && Math.abs(dy) < 0.5) return;
    el.style.zIndex = "3"; // 移动中压在邻居之上，落位归还
    const a = el.animate(
      [{ transform: `translate(${dx}px,${dy}px)` }, { transform: "none" }],
      { duration: dur(d), easing: EASE, id: "bark-flip" },
    );
    a.onfinish = a.oncancel = () => {
      el.style.zIndex = "";
    };
  });
}

export const FLIP_SEL = ".event-item, .card, .stat, .group-title, .warn-box, .ok-box, .empty, table.usage tbody tr";

/** 把节点钉在它当前的视觉位置上（摘出文档流），供离场淡出使用。
 *  隐含约束：container 必须自身就是定位上下文（position:relative/absolute），
 *  否则绝对定位的包含块是更上层的祖先，坐标会带偏移——调用方的容器见
 *  style.css 的 .stack / .group-cards / .card 与 widget.css 的 .session-list。 */
export function pin(el: HTMLElement, container: HTMLElement, rect?: DOMRect): void {
  // 克隆节点离文档时矩形全 0：调用方（ghost）必须传原节点量到的矩形
  const r = rect ?? el.getBoundingClientRect();
  const c = container.getBoundingClientRect();
  el.dataset.leaving = "1";
  el.style.position = "absolute";
  el.style.left = r.left - c.left + container.scrollLeft + "px";
  el.style.top = r.top - c.top + container.scrollTop + "px";
  el.style.width = r.width + "px";
  el.style.margin = "0";
  el.style.pointerEvents = "none";
  el.style.zIndex = "4";
  container.appendChild(el);
}

/** 清掉钉位时写的内联样式：节点若被复用，不能还停在绝对定位上 */
export function unpin(el: HTMLElement): void {
  stopAnims(el);
  delete el.dataset.leaving;
  ["position", "left", "top", "width", "margin", "pointer-events", "z-index", "opacity", "transform"].forEach((p) =>
    el.style.removeProperty(p),
  );
}

/**
 * 离场残影：克隆一份钉在原位淡出，真节点交给 Vue / 调用方正常移除。
 * 克隆是为了不和框架的 DOM 管理打架（v-for 删节点时按父节点 removeChild，挪走真节点会抛）。
 * container 缺省用父元素；若父元素本身即将被卸载（如整组切到 loading 空态），
 * 调用方须指定一个会活下来的定位容器，否则残影跟着父 subtree 一起被摘掉。
 */
export function ghost(el: HTMLElement, opts: { d?: number; to?: string; container?: HTMLElement | null } = {}): void {
  const parent = opts.container ?? el.parentElement;
  if (!parent || !motion()) return;
  const rect = el.getBoundingClientRect();
  // 隐藏态（折叠组 / display:none）量到 0 矩形：钉出去只会是原点的一块碎片，不留在场残影
  if (!rect.width || !rect.height) return;
  const g = el.cloneNode(true) as HTMLElement;
  pin(g, parent, rect);
  void fadeOut(g, { d: opts.d ?? 260, to: opts.to ?? "translateX(12px)", remove: true });
}

/** 数字滚动：等宽数字下字宽不跳；同时给一个轻微的缩放脉冲表示「换了一份数据」 */
export function tweenNumber(el: HTMLElement, to: number, fmt: (n: number) => string, d = 300): void {
  // 代际保护：刷新+切语言可能在 300ms 内连触发，旧 rAF 循环不许再写文本
  const gen = String(Number(el.dataset.gen ?? 0) + 1);
  el.dataset.gen = gen;
  const from = Number(el.dataset.v ?? to);
  el.dataset.v = String(to);
  if (!motion() || from === to) {
    el.textContent = fmt(to);
    return;
  }
  stopAnims(el, "bark-num");
  const D = dur(d);
  const t0 = performance.now();
  el.animate(
    [{ transform: "scale(.96)", opacity: 0.6 }, { transform: "none", opacity: 1 }],
    { duration: D, easing: EASE, id: "bark-num" },
  );
  const step = (t: number) => {
    if (el.dataset.gen !== gen) return;
    const p = Math.min(1, (t - t0) / D);
    const e = 1 - Math.pow(1 - p, 3);
    el.textContent = fmt(from + (to - from) * e);
    if (p < 1) requestAnimationFrame(step);
  };
  requestAnimationFrame(step);
}

/** 读滑块当前画面上的偏移（中途接管用），必须在 stopAnims 之前读 */
export function pillOffset(pill: HTMLElement, axis: "x" | "y"): number {
  const m = new DOMMatrixReadOnly(getComputedStyle(pill).transform);
  return axis === "x" ? m.m41 : m.m42;
}

/** 落位（不动画）：size 是滑块沿运动方向的自身长度（导航项高 / 分段宽） */
export function placePill(pill: HTMLElement, axis: "x" | "y", to: number, size: number): void {
  if (axis === "y") pill.style.height = size + "px";
  else pill.style.width = size + "px";
  pill.style.transform = axis === "y" ? `translateY(${to}px)` : `translateX(${to}px)`;
}

/**
 * 共享选中条：前缘先到、后缘跟上——途中沿运动方向拉长到覆盖新旧两格，
 * 垂直方向收窄（纵向导航 8% / 横向分段 15%），落位复原。
 */
export function stretchPill(pill: HTMLElement, axis: "x" | "y", to: number, size: number, d = 260): void {
  // 量不到几何（保活失活时 DOM 脱文档，矩形全 0）就别写：0 宽会毁掉选中底色，
  // 还会让 stretch 除出 Infinity 关键帧
  if (size <= 0) return;
  if (!motion()) {
    placePill(pill, axis, to, size);
    return;
  }
  const from = pillOffset(pill, axis);
  const oldSize = parseFloat(axis === "y" ? pill.style.height : pill.style.width) || size;
  stopAnims(pill, "bark-pill");
  // 尺寸先落新值，把新旧尺寸差纳入首帧缩放：段宽不等（英文文案）时末帧不再跳变
  placePill(pill, axis, to, size);
  const forward = to > from;
  const stretch = (Math.abs(to - from) + size) / size;
  const cross = axis === "y" ? 0.92 : 0.85;
  pill.style.transformOrigin =
    axis === "y" ? (forward ? "center top" : "center bottom") : forward ? "left center" : "right center";
  const tf = (v: number, along: number, across: number) =>
    axis === "y" ? `translateY(${v}px) scale(${across},${along})` : `translateX(${v}px) scale(${along},${across})`;
  pill.animate(
    [
      { transform: tf(from, oldSize / size, 1) },
      { transform: tf(from, stretch, cross), offset: 0.45 },
      { transform: tf(to, 1, 1) },
    ],
    { duration: dur(d), easing: EASE, id: "bark-pill" },
  );
}