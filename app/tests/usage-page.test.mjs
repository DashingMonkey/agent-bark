import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import ts from "typescript";
import * as vue from "vue";

function usagePage(api, exports) {
  const source = readFileSync(new URL("../src/pages/TokenUsagePage.vue", import.meta.url), "utf8");
  const script = source.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1];
  const compiled = ts.transpileModule(`${script}\nexport { ${exports.join(", ")} };`, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText;
  const result = {};
  const noop = () => {};
  const imports = {
    vue: { ...vue, nextTick: noop, onMounted: noop, onUnmounted: noop, onActivated: noop, onDeactivated: noop },
    "vue-i18n": { useI18n: () => ({ t: (key) => key, locale: vue.ref("zh") }) },
    "../api": { api, agentIcon: () => "" },
    "../motion": {
      dur: () => 0,
      EASE: "",
      fadeIn: noop,
      motion: () => false,
      playFlip: noop,
      rects: () => new Map(),
      stopAnims: noop,
      tweenNumber: noop,
    },
  };
  const storage = new Map();
  runInNewContext(compiled, {
    exports: result,
    require: (id) => {
      assert.ok(id in imports, `Unexpected import: ${id}`);
      return imports[id];
    },
    localStorage: {
      getItem: (k) => storage.get(k) ?? null,
      setItem: (k, v) => storage.set(k, String(v)),
    },
    window: {
      setInterval: () => 1,
      clearInterval: noop,
      addEventListener: noop,
      removeEventListener: noop,
    },
    document: {
      createElement: () => ({ getContext: () => null }),
      body: {},
    },
    getComputedStyle: () => ({ fontFamily: "sans-serif" }),
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
    Date,
    Intl,
    Math,
    Promise,
    Map,
    Set,
    Array,
    Number,
    String,
    Object,
    JSON,
  });
  return result;
}

test("d365 queries last 365 local days and anchors monthly chart at current month", () => {
  const view = usagePage(
    {
      usageByAgent: async () => [],
      usageDaily: async () => [],
      usageHourly: async () => [],
      usageCoverage: async () => [],
    },
    ["range", "bounds", "daily", "chart"],
  );

  view.range.value = "d365";
  const [from, to] = view.bounds();
  assert.notEqual(from, "2000-01-01", "近一年不能退化为 2000-01-01 全库查询");
  const fromDate = new Date(`${from}T00:00:00`);
  const toDate = new Date(`${to}T00:00:00`);
  const diffDays = Math.round((toDate.getTime() - fromDate.getTime()) / 86_400_000);
  assert.equal(diffDays, 364, "近一年必须覆盖本地当天及前 364 天");

  // 即使返回数据里混入了 2022-01 的异常历史月，图表也必须锚定到当前月且不截丢当月
  const now = new Date();
  const curMonth = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, "0")}`;
  const curDay = `${curMonth}-01`;
  view.daily.value = [
    { day: "2022-01-15", agent: "codex", requests: 10, input_new: 100, cache_read: 0, cache_write: 0, output: 50, reasoning: 0, credits: 0 },
    { day: curDay, agent: "codex", requests: 5, input_new: 200, cache_read: 0, cache_write: 0, output: 80, reasoning: 0, credits: 0 },
  ];
  const bars = view.chart.value.bars;
  const keys = bars.map((b) => b.key);
  assert.equal(keys.at(-1), curMonth, "月柱终点必须包含当前月份");
  assert.ok(!keys.includes("2022-01"), "多年前的异常月份不得挤占年度图表窗口");
  assert.equal(bars.at(-1).requests, 5, "当前月份的用量必须完整展示");

  // 若异常数据仅包含早于 12 个月前的月份，则不画出全 0 柱，直接返回 null
  view.daily.value = [
    { day: "2022-01-15", agent: "codex", requests: 10, input_new: 100, cache_read: 0, cache_write: 0, output: 50, reasoning: 0, credits: 0 },
  ];
  assert.equal(view.chart.value, null, "仅含超期历史月份时不应画出 13 根全 0 柱");
});

test("stale usage refresh cannot overwrite newer range on late success or late failure", async () => {
  const pending = [];
  const api = {
    usageByAgent: (from, to) =>
      new Promise((resolve, reject) => {
        pending.push({ kind: "byAgent", from, to, resolve, reject });
      }),
    usageDaily: (from, to) =>
      new Promise((resolve, reject) => {
        pending.push({ kind: "daily", from, to, resolve, reject });
      }),
    usageHourly: (from, to) =>
      new Promise((resolve, reject) => {
        pending.push({ kind: "hourly", from, to, resolve, reject });
      }),
    usageCoverage: async () => [],
  };
  const view = usagePage(api, [
    "range",
    "onRangeChange",
    "agents",
    "loadError",
    "loadingRange",
    "totals",
  ]);

  const flush = () => new Promise((r) => setImmediate(r));

  // 1) 先切近一年，再迅速切今天；今天先返回 1 次，近一年晚返回 365 次
  view.onRangeChange("d365");
  const d365Batch = pending.splice(0);
  view.onRangeChange("today");
  const todayBatch = pending.splice(0);

  for (const req of todayBatch) {
    if (req.kind === "byAgent") {
      req.resolve([{ agent: "codex", display_name: "Codex", requests: 1, input_new: 10, cache_read: 0, cache_write: 0, output: 5, reasoning: 0, credits: 0 }]);
    } else {
      req.resolve([]);
    }
  }
  await flush();
  assert.equal(view.range.value, "today");
  assert.equal(view.totals.value.requests, 1);
  assert.equal(view.loadingRange.value, false);

  for (const req of d365Batch) {
    if (req.kind === "byAgent") {
      req.resolve([{ agent: "codex", display_name: "Codex", requests: 365, input_new: 9999, cache_read: 0, cache_write: 0, output: 999, reasoning: 0, credits: 0 }]);
    } else {
      req.resolve([]);
    }
  }
  await flush();
  assert.equal(view.range.value, "today");
  assert.equal(view.totals.value.requests, 1, "晚返回的旧区间成功响应不得覆盖当前结果");

  // 2) 旧请求晚失败同样不得污染当前 loadError 或提前结束新请求的加载态
  view.onRangeChange("d30");
  const d30Batch = pending.splice(0);
  view.onRangeChange("d7");
  const d7Batch = pending.splice(0);

  d30Batch[0].reject(new Error("stale timeout"));
  d30Batch[1].resolve([]);
  await flush();
  assert.equal(view.loadError.value, "", "旧请求晚失败不得覆盖错误提示");
  assert.equal(view.loadingRange.value, true, "旧请求结束不得提前关闭新请求的 loadingRange");

  for (const req of d7Batch) {
    if (req.kind === "byAgent") {
      req.resolve([{ agent: "codex", display_name: "Codex", requests: 7, input_new: 70, cache_read: 0, cache_write: 0, output: 10, reasoning: 0, credits: 0 }]);
    } else {
      req.resolve([]);
    }
  }
  await flush();
  assert.equal(view.totals.value.requests, 7);
  assert.equal(view.loadError.value, "");
  assert.equal(view.loadingRange.value, false);
});
