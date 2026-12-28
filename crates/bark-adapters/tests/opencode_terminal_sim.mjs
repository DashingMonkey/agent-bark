import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

let now = 100000;
Date.now = () => now;

// 受控定时器：立即推进并验证退避重试与取消逻辑，不真实等待数十秒
let nextTimerId = 1;
const timers = new Map();
globalThis.setTimeout = (fn, delay) => {
  const id = nextTimerId++;
  timers.set(id, { fn, delay });
  return { id, unref() {} };
};
globalThis.clearTimeout = (handle) => {
  if (handle && typeof handle === "object") timers.delete(handle.id);
};

async function flushNextTimer() {
  const first = timers.entries().next().value;
  if (!first) return null;
  const [id, entry] = first;
  timers.delete(id);
  await entry.fn();
  return entry.delay;
}

const sent = [];
let nextStatuses = [];
let cancelledBodies = 0;
globalThis.fetch = async (_url, options) => {
  const body = JSON.parse(options.body);
  sent.push(body);
  const status = nextStatuses.length ? nextStatuses.shift() : 200;
  if (status === "throw") throw new Error("ECONNREFUSED");
  return {
    status,
    body: {
      cancel() {
        cancelledBodies += 1;
        return Promise.resolve();
      },
    },
  };
};

const source = readFileSync(process.argv[2], "utf8");
const { Plugin } = await import(`data:text/javascript;base64,${Buffer.from(source).toString("base64")}`);
const plugin = await Plugin();
async function event(type, properties, advance = 300) {
  now += advance;
  await plugin.event({ event: { type, properties: { sessionID: "s1", ...properties } } });
}

await event("session.status", { status: { type: "busy" } });
await event("session.error", { error: { name: "MessageAbortedError" } });
await event("session.idle", {});
await event("session.idle", {}, 11000);
assert.deepEqual(sent.map(e => e.type), ["activity", "run_aborted"]);

// 取消后的快速重开不能被旧的 10 秒冷却吞掉正常完成。
await event("session.status", { status: { type: "busy" } });
await event("session.idle", {});
assert.deepEqual(sent.slice(-2).map(e => e.type), ["activity", "run_completed"]);

// 回归 #04：取消 → session.status(idle) → session.idle → 在 50/199/200/300ms 后重开，
// 每一档都不能吞掉下一轮的 activity 和 run_completed。
for (const gap of [50, 199, 200, 300]) {
  const before = sent.length;
  const sid = `fast-${gap}`;
  await event("session.status", { sessionID: sid, status: { type: "busy" } }, 300);
  await event("session.error", { sessionID: sid, error: { name: "MessageAbortedError" } }, 20);
  await event("session.status", { sessionID: sid, status: { type: "idle" } }, 20);
  await event("session.idle", { sessionID: sid }, 10);
  await event("session.status", { sessionID: sid, status: { type: "busy" } }, gap);
  await event("session.idle", { sessionID: sid }, gap);
  assert.deepEqual(
    sent.slice(before).map(e => e.type),
    ["activity", "run_aborted", "activity", "run_completed"],
    `gap=${gap}ms 时快速重开不应吞掉第二轮`,
  );
}

// 同一事件双通道上报（通用 event + 逐事件键）仍只通知一次
{
  const before = sent.length;
  now += 300;
  await plugin.event({ event: { type: "session.idle", properties: { sessionID: "dual" } } });
  now += 10;
  await plugin["session.idle"]({ sessionID: "dual" });
  assert.deepEqual(sent.slice(before).map(e => e.type), ["run_completed"]);
}

// 另一会话不受取消标记影响；同一会话连续两轮取消仍能上报。
await event("session.status", { status: { type: "busy" } });
await event("session.error", { error: { name: "MessageAbortedError" } });
await event("session.idle", { sessionID: "s2" });
assert.deepEqual(sent.slice(-3).map(e => e.type), ["activity", "run_aborted", "run_completed"]);
assert.equal(sent.at(-1).session_id, "s2");
await event("session.status", { status: { type: "busy" } });
await event("session.idle", {});
assert.deepEqual(sent.slice(-2).map(e => e.type), ["activity", "run_completed"]);

// 回归 #05：终态遇到 503 后按指数退避重试，复用同一事件 id，收到 200 后停止。
{
  const before = sent.length;
  nextStatuses = [200, 503, 503, 200];
  await event("session.status", { sessionID: "retry-ok", status: { type: "busy" } }, 300);
  await event("session.idle", { sessionID: "retry-ok" }, 50);
  assert.equal(timers.size, 1, "503 后必须安排终态重试");
  const d1 = await flushNextTimer();
  assert.equal(d1, 1000);
  assert.equal(timers.size, 1, "再次 503 应继续按退避重排");
  const d2 = await flushNextTimer();
  assert.equal(d2, 2000);
  assert.equal(timers.size, 0, "收到 200 后必须停止重试");
  const batch = sent.slice(before);
  assert.deepEqual(batch.map(e => e.type), ["activity", "run_completed", "run_completed", "run_completed"]);
  assert.equal(batch[1].id, batch[2].id, "重投必须复用同一个事件 id");
  assert.equal(batch[2].id, batch[3].id, "重投必须复用同一个事件 id");
}

// 回归 #05：有上限的重试（连续失败后停止，不无限重排）
{
  const before = sent.length;
  nextStatuses = [503, 503, 503, 503, 503, 503];
  await event("session.error", { sessionID: "retry-cap", error: { message: "boom" } }, 300);
  const delays = [];
  while (timers.size > 0) {
    delays.push(await flushNextTimer());
  }
  assert.deepEqual(delays, [1000, 2000, 4000, 8000, 16000]);
  assert.equal(sent.slice(before).length, 6, "首次 1 次 + 最多 5 次重试");
}

// 回归 #05：新回合到来（busy 或 retry）时取消上一回合挂起的终态重试
{
  const before = sent.length;
  nextStatuses = [200, "throw", 200];
  await event("session.status", { sessionID: "retry-cancel", status: { type: "busy" } }, 300);
  await event("session.idle", { sessionID: "retry-cancel" }, 50);
  assert.equal(timers.size, 1, "网络失败后应安排重试");
  await event("session.status", { sessionID: "retry-cancel", status: { type: "busy" } }, 50);
  assert.equal(timers.size, 0, "新回合开始必须取消旧回合的重试定时器");
  assert.deepEqual(sent.slice(before).map(e => e.type), ["activity", "run_completed", "activity"]);
}
{
  const before = sent.length;
  nextStatuses = [200, 503, 200, 200];
  await event("session.status", { sessionID: "retry-cancel-on-retry", status: { type: "busy" } }, 300);
  await event("session.idle", { sessionID: "retry-cancel-on-retry" }, 50);
  assert.equal(timers.size, 1, "503 后应安排重试");
  await event("session.status", { sessionID: "retry-cancel-on-retry", status: { type: "retry" } }, 50);
  assert.equal(timers.size, 0, "进入 retry 时同样必须取消挂起的旧终态重试");
  await event("session.idle", { sessionID: "retry-cancel-on-retry" }, 50);
  assert.deepEqual(
    sent.slice(before).map(e => e.type),
    ["activity", "run_completed", "tool_failed", "run_completed"],
  );
}
assert.ok(cancelledBodies > 0, "fetch 响应体应主动 cancel 释放连接资源");

console.log("OpenCode cancellation & retry lifecycle passed");
