import { test } from "node:test";
import assert from "node:assert/strict";
import { loadApi } from "./api-loader.mjs";

/**
 * 前端展示名表的完整性兜底。
 *
 * 事件流与悬浮窗只拿得到 agent id（后端事件与快照都不带 display_name），名字全靠
 * `AGENT_NAMES` 查；漏一个就回落到原始 id，界面上直接显示成小写 `antigravity` /
 * `cursor`（实测被点名过）。所以这份 id 清单必须与 Rust `AgentKind::ALL` 对齐。
 */
const api = loadApi();

/** Rust `AgentKind::ALL` 的 id 顺序（crates/bark-core/src/agent.rs） */
const AGENT_IDS = [
  "claude-code",
  "trae-code",
  "codebuddy",
  "qoder",
  "codex",
  "zcode",
  "opencode",
  "dsh",
  "workbuddy",
  "gemini-cli",
  "qwen-code",
  "droid",
  "grok",
  "cursor",
  "copilot-cli",
  "antigravity",
  "kimi-code",
  "kimi-work",
  "doubao-work",
];

test("each agent shows a brand name, never the raw id", () => {
  for (const id of AGENT_IDS) {
    assert.notEqual(api.agentName(id), id, `${id} 缺展示名，界面会显示原始 id`);
  }
});

test("brand names start with an uppercase letter", () => {
  // doubao-work 走词表（「豆包工作」/ "Doubao Work"），这里只校验语言无关的品牌名
  for (const id of AGENT_IDS.filter((x) => x !== "doubao-work")) {
    assert.match(api.agentName(id), /^[A-Z]/, `${id} 的展示名应以大写字母开头`);
  }
});

test("antigravity is spelled Antigravity", () => {
  assert.equal(api.agentName("antigravity"), "Antigravity");
});
