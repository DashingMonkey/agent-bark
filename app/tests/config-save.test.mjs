import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import ts from "typescript";
import * as vue from "vue";

// Execute the actual page scripts with IPC/lifecycle mocks, keeping Vue reactivity.
function page(name, api, exports) {
  const source = readFileSync(new URL(`../src/pages/${name}.vue`, import.meta.url), "utf8");
  const script = source.match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1];
  const compiled = ts.transpileModule(`${script}\nexport { ${exports.join(", ")} };`, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText;
  const result = {};
  const noop = () => {};
  const imports = {
    vue: { ...vue, onMounted: noop, onUnmounted: noop, onActivated: noop, onDeactivated: noop },
    // 页面脚本 setup 里的 useI18n()：这些用例只关心提交的配置分片，翻译按 key 原样返回即可
    "vue-i18n": { useI18n: () => ({ t: (key) => key, locale: { value: "zh" } }) },
    "../api": { api, SOUND_EFFECTS: [], EDGE_EFFECTS: [], BURST_EFFECTS: [] },
    "../toast": { toast: noop },
    // 分段控件共享滑块：沙箱里没有 DOM 可量，落位/滑动都是空操作
    "../motion": { placePill: noop, stretchPill: noop },
    "@tauri-apps/api/event": { listen: async () => noop },
    "@tauri-apps/plugin-autostart": { isEnabled: async () => false },
  };
  runInNewContext(compiled, { exports: result, require: (id) => {
    assert.ok(id in imports, `Unexpected import: ${id}`);
    return imports[id];
  } });
  return result;
}

test("cached settings pages only submit their own sections", async () => {
  let saved = {
    server: { port: 36573, token: "unchanged" }, agents: [{ kind: "kimi-code", enabled: true }],
    channels: { bark: { enabled: true, url: "old" }, webhook: null },
    rules: { aggregate_window_ms: 1500, quiet_hours: [] },
    widget: { enabled: true, x: 10, y: 20, pinned: true },
    notify: { enabled: true, ...Object.fromEntries(["thinking", "waiting", "completed", "failed"].map((k) => [k, { effect: "", plays: 1 }])) },
    glow: { enabled: true, monitors: "all" },
    token_monitor: { enabled: true },
  };
  const submitted = [];
  const api = {
    getConfig: async () => structuredClone(saved), diagnostics: async () => ({}), monitors: async () => [],
    saveConfig: async (value) => {
      const patch = JSON.parse(JSON.stringify(value));
      submitted.push(patch);
      saved = { ...saved, ...patch, widget: { ...saved.widget, ...patch.widget } };
    },
  };
  const channels = page("ChannelsPage", api, ["load", "save", "config"]);
  const widget = page("WidgetPage", api, ["load", "toggle", "config"]);
  const settings = page("SettingsPage", api, ["load", "save", "config", "toggleTokenMonitor"]);
  const notify = page("NotifyPage", api, ["load", "persist", "config"]);
  for (const view of [channels, widget, settings, notify]) await view.load();
  await widget.toggle("enabled", false);
  channels.config.value.channels.bark.url = "new";
  await channels.save();
  settings.config.value.rules.aggregate_window_ms = 2000;
  await settings.save();
  notify.config.value.notify.enabled = false;
  await notify.persist();
  assert.deepEqual(submitted.map((patch) => Object.keys(patch).sort()), [["widget"], ["channels"], ["rules"], ["glow", "notify"]]);
  // 用量统计开关：即时落盘、只提交自己的分区
  await settings.toggleTokenMonitor(false);
  assert.deepEqual(submitted.at(-1), { token_monitor: { enabled: false } });
  assert.equal(saved.token_monitor.enabled, false);
  await settings.toggleTokenMonitor(true);
  assert.deepEqual(submitted.at(-1), { token_monitor: { enabled: true } });
  assert.equal(saved.widget.enabled, false);
  assert.equal(saved.channels.bark.url, "new");
  assert.equal(saved.rules.aggregate_window_ms, 2000);
  assert.equal(saved.notify.enabled, false);
  assert.equal(saved.server.token, "unchanged");
  assert.equal(saved.agents[0].enabled, true);
  // Enabling from a cached page must not restore old position/pinning fields.
  saved.widget.x = 35;
  saved.widget.pinned = false;
  await widget.toggle("enabled", true);
  assert.deepEqual(submitted.at(-1), { widget: { enabled: true } });
  assert.equal(saved.widget.x, 35);
  assert.equal(saved.widget.pinned, false);
});

test("webhook test sends unsaved method and ignores stale response after edit", async () => {
  const testCalls = [];
  const resolvers = {};
  const api = {
    getConfig: async () => ({
      channels: {
        bark: { enabled: true, url: "https://bark.example/key" },
        webhook: { enabled: true, url: "https://a.example/hook", method: "POST", template: '{"event":"{event}"}' },
      },
    }),
    testChannel: (channel, url, template, method) => {
      testCalls.push({ channel, url, template, method });
      return new Promise((resolve) => {
        resolvers[channel] = resolve;
      });
    },
  };
  const view = page("ChannelsPage", api, [
    "load",
    "test",
    "setWebhookMethod",
    "setWebhookUrl",
    "testResult",
    "testing",
  ]);
  await view.load();

  // Bark 与 Webhook 并发测试：两路 testing 状态互不干扰
  const barkPending = view.test("bark");
  assert.equal(view.testing.bark, true);

  // 未保存切换为 GET 后直接测试：必须把当前 GET 方法传给后端
  view.setWebhookMethod("GET");
  const webhookPending = view.test("webhook");
  assert.equal(view.testing.bark, true, "发起 Webhook 测试不得解除 Bark 的禁用态");
  assert.equal(view.testing.webhook, true);
  assert.equal(testCalls.length, 2);
  assert.equal(testCalls[1].method, "GET");
  assert.equal(testCalls[1].url, "https://a.example/hook");

  // 请求仍在途时把 URL 从 A 改为 B：旧响应稍后返回不得显示在 B 下方
  view.setWebhookUrl("https://b.example/hook");
  assert.equal(view.testing.webhook, false);
  assert.equal(view.testing.bark, true, "修改 Webhook 不得影响在途 Bark 测试状态");
  resolvers.webhook();
  await webhookPending;
  assert.equal(view.testResult.webhook, undefined, "旧地址的测试结果不得覆盖新地址");

  resolvers.bark();
  await barkPending;
  assert.equal(view.testing.bark, false);
  assert.equal(view.testResult.bark?.ok, true);
});

test("edits made while save is in flight keep dirty=true on ChannelsPage and SettingsPage", async () => {
  let resolveChannelsSave;
  const channelsSubmitted = [];
  const channelsView = page(
    "ChannelsPage",
    {
      getConfig: async () => ({
        channels: { bark: { enabled: true, url: "https://a.example" }, webhook: null },
      }),
      saveConfig: (patch) => {
        channelsSubmitted.push(JSON.parse(JSON.stringify(patch)));
        return new Promise((resolve) => {
          resolveChannelsSave = resolve;
        });
      },
    },
    ["load", "save", "setBarkUrl", "dirty", "config"],
  );
  await channelsView.load();
  channelsView.setBarkUrl("https://b.example");
  assert.equal(channelsView.dirty.value, true);
  const channelsSaving = channelsView.save();
  // 保存尚未返回前继续编辑成 C
  channelsView.setBarkUrl("https://c.example");
  resolveChannelsSave();
  await channelsSaving;
  assert.equal(channelsSubmitted[0].channels.bark.url, "https://b.example");
  assert.equal(channelsView.config.value.channels.bark.url, "https://c.example");
  assert.equal(channelsView.dirty.value, true, "保存期间的新编辑必须继续标记未保存");

  let resolveSettingsSave;
  const settingsSubmitted = [];
  const settingsView = page(
    "SettingsPage",
    {
      getConfig: async () => ({
        rules: { aggregate_window_ms: 1500, quiet_hours: [] },
        language: "zh",
        token_monitor: { enabled: true },
      }),
      diagnostics: async () => ({}),
      saveConfig: (patch) => {
        settingsSubmitted.push(JSON.parse(JSON.stringify(patch)));
        return new Promise((resolve) => {
          resolveSettingsSave = resolve;
        });
      },
    },
    ["load", "save", "dirty", "config"],
  );
  await settingsView.load();
  settingsView.config.value.rules.aggregate_window_ms = 2000;
  const settingsSaving = settingsView.save();
  // 保存期间继续改为 3000
  settingsView.config.value.rules.aggregate_window_ms = 3000;
  resolveSettingsSave();
  await settingsSaving;
  assert.equal(settingsSubmitted[0].rules.aggregate_window_ms, 2000);
  assert.equal(settingsView.dirty.value, true, "通知规则页保存期间的新编辑必须继续标记未保存");
});
