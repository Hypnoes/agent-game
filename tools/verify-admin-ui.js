// 管理页面的逻辑校验。
//
// 为什么需要这个脚本：`admin.html` 的 JS 没法用 `cargo test` 覆盖——它是
// 字符串资产，Rust 侧只能断言"文件里有没有某段文本"（见 `admin.rs` 的那几条
// 单元测试）。但页面真正做的三件事都必须验证：
//
// 1. **转义**：玩家名与叫数留言直接来自 Agent，注入等于泄露 `target` / `all_dice`。
// 2. **状态归类**：不靠硬编码的阶段名表，只看"有没有结束标记"。
// 3. **渲染**：真实 admin 视图能不能被渲染出来，且不残留未转义的 `<img onerror>`。
//
// 做法：把模板里的 `<script>` 抽出来，塞进一个最小 DOM 桩里执行，
// 直接调它的纯函数（`esc` / `isFinished` / `renderState` / `formatTime`）。
// 这比"用无头浏览器点一遍"轻得多，且不需要装任何依赖。
//
// 用法：
//     node tools/verify-admin-ui.js
//
// 退出码：全部通过为 0，任何一条失败为 1。

const fs = require("node:fs");
const path = require("node:path");

const TEMPLATE = path.join(
  __dirname,
  "..",
  "crates",
  "agent-game-server",
  "src",
  "templates",
  "admin.html",
);

const html = fs.readFileSync(TEMPLATE, "utf8");
const scriptMatch = html.match(/<script>([\s\S]*?)<\/script>/);
if (!scriptMatch) {
  console.error("模板里没有 <script> 块");
  process.exit(1);
}
const js = scriptMatch[1];

// ── 最小 DOM 桩 ──
//
// 只提供页面用到的那些成员。够让 `renderState` / `isFinished` 跑起来，
// 又不会真的发起网络请求。
const elements = new Map();
function element(id) {
  if (!elements.has(id)) {
    elements.set(id, {
      id,
      innerHTML: "",
      textContent: "",
      dataset: {},
      classList: { add() {}, remove() {} },
      querySelectorAll: () => [],
      addEventListener() {},
      offsetWidth: 0,
    });
  }
  return elements.get(id);
}
const documentStub = { getElementById: element, querySelectorAll: () => [] };
const windowStub = { ADMIN_TOKEN: "test-token" };
const locationStub = { protocol: "http:", host: "127.0.0.1:8800" };
const fetchStub = async () => ({ ok: true, status: 200, json: async () => ({ games: [] }) });
class WebSocketStub {
  addEventListener() {}
}

const sandbox = new Function(
  "document",
  "window",
  "location",
  "fetch",
  "WebSocket",
  "setInterval",
  `${js}\nreturn { esc, isFinished, renderState, renderRowDetail, formatTime, formatAgo,
    calibrateClock, describeHistoryEvent, describeCall, isChallengeEvent,
    setStartedAt: (value) => { processStartedAt = value; } };`,
);
const api = sandbox(documentStub, windowStub, locationStub, fetchStub, WebSocketStub, () => {});

// ── 断言 ──
let failures = 0;
function check(name, condition, detail) {
  if (condition) {
    console.log(`ok   ${name}`);
  } else {
    failures += 1;
    console.log(`FAIL ${name}${detail ? `\n     ${detail}` : ""}`);
  }
}

// 1. 转义
check("esc 转义尖括号", api.esc("<img onerror=alert(1)>") === "&lt;img onerror=alert(1)&gt;");
check("esc 转义引号", api.esc(`"'`) === "&quot;&#39;");
check("esc 处理 null", api.esc(null) === "");
check("esc 处理 undefined", api.esc(undefined) === "");

// 2. 状态归类：不依赖硬编码的阶段名表
check("finished 是终态", api.isFinished({ phase: "finished" }));
check("won 是终态", api.isFinished({ status: "won" }));
check("lost 是终态", api.isFinished({ status: "lost" }));
check("bidding 不是终态", !api.isFinished({ phase: "bidding" }));
check("自定义终态靠结束标记识别", api.isFinished({ phase: "draw", ended_at_ms: 5 }));
check("没有结束标记的 draw 不算终态", !api.isFinished({ phase: "draw" }));

// 3. 渲染真实的 admin 视图
const dice = {
  phase: "bidding",
  players: ["Alice", "Bob"],
  alive: [true, true],
  all_dice: [
    [1, 2, 3],
    [4, 5, 6],
  ],
  current_turn: 0,
  current_call: { player: 0, player_name: "Alice", quantity: 2, face: 3 },
  call_history: [
    { player: 0, player_name: "Alice", quantity: 2, face: 3, message: "你信吗" },
    { player: 1, player_name: "Bob", quantity: 0, face: 0, message: "开！(实际 2 个 3)" },
  ],
  winner: null,
  loser: null,
};
const rendered = api.renderState(dice);
check("渲染出所有座位", rendered.includes("Alice") && rendered.includes("Bob"));
check("渲染出叫数", rendered.includes("2×3"));
check("渲染出留言", rendered.includes("你信吗"));
check("渲染出对局摘要", rendered.includes("对局"), rendered.slice(0, 200));
check("骰子用 unicode 面", /[⚀⚁⚂⚃⚄⚅]/u.test(rendered));
check("出局标记", api.renderState({ ...dice, alive: [true, false] }).includes("已出局"));

// 4. 注入防护：玩家名带脚本
const hostile = { ...dice, players: ["<img src=x onerror=alert(1)>", "Bob"] };
const safe = api.renderState(hostile);
check("玩家名被转义", !safe.includes("<img src=x"), safe.slice(0, 200));
check("转义后仍可读", safe.includes("&lt;img"));

// 5. 空状态与缺字段
//
// 空状态也渲染了一行"对局 —"：至少让运维看到面板是活的，而不是一片空白。
const emptyRendered = api.renderState({});
check("空状态仍渲染对局行", emptyRendered.includes("对局") && emptyRendered.includes("—"), emptyRendered);
check(
  "未知字段被列出",
  api.renderState({ phase: "bidding", mysterious: 42 }).includes("mysterious"),
);

// 6. 时间：`created_at` 是**进程内毫秒数**，不是 Unix 时间戳
//
// 改前页面把它当 Unix 毫秒直接 `new Date()`，于是 8800 端口上所有对局都显示成
// `08:xx:xx`（那是"进程跑了多久"）。这里钉住三件事：没有校准就不显示假时间、
// 校准后换算成墙钟、相对时间按"现在 - 启动时刻 - 偏移"算。
const FIXED_NOW = new Date("2026-11-12T15:30:00+08:00").getTime();
check("未校准时不显示假时间", api.formatTime(1000) === "—", api.formatTime(1000));

// 一个跑了 90 秒的进程：进程内 90_000ms 的那一局是"刚刚"
api.setStartedAt(FIXED_NOW - 90_000);
check("校准后时钟是真实时刻", !api.formatTime(90_000).startsWith("00:0"), api.formatTime(90_000));
check("90 秒前开的局显示刚刚", api.formatAgo(90_000, FIXED_NOW) === "刚刚", api.formatAgo(90_000, FIXED_NOW));
check(
  "5 分钟前开的局显示分钟",
  api.formatAgo(90_000 - 300_000, FIXED_NOW) === "5 分钟前",
  api.formatAgo(90_000 - 300_000, FIXED_NOW),
);
check(
  "2 小时前开的局显示小时",
  api.formatAgo(90_000 - 2 * 3600_000, FIXED_NOW) === "2 小时前",
  api.formatAgo(90_000 - 2 * 3600_000, FIXED_NOW),
);
check("formatAgo 处理 null", api.formatAgo(null, FIXED_NOW) === "—");
check(
  "反推启动时刻取最新那一行",
  api.calibrateClock([{ created_at: 1000 }, { created_at: 5000 }], FIXED_NOW) === FIXED_NOW - 5000,
);
check("空列表不校准", api.calibrateClock([], FIXED_NOW) === null);

// 7. 列表的"详情"列：多人看对阵，单人看进度，都不写死 — 或 —
const multiRow = api.renderRowDetail(dice);
check("多人行显示对阵", multiRow.includes("Alice vs Bob"), multiRow);
check("多人行显示当前叫数", multiRow.includes("2×3"), multiRow);

const singleRow = api.renderRowDetail({
  status: "in_progress",
  min: 1,
  max: 100,
  guess_count: 3,
  max_attempts: 10,
  guesses: [
    { number: 50, result: "too_high" },
    { number: 25, result: "too_low" },
    { number: 37, result: "too_low" },
  ],
  target: 42,
});
check("单人行不再显示 | 叫: —", !singleRow.includes("叫:"), singleRow);
check("单人行显示进度", singleRow.includes("第 3/10 次"), singleRow);
check("单人行显示最近一次猜测", singleRow.includes("37") && singleRow.includes("太低"), singleRow);
check(
  "单人行没有 guesses 也能显示 guess_count",
  api.renderRowDetail({ guess_count: 2, max_attempts: 10 }).includes("第 2/10 次"),
);
check("未知结构退回占位", api.renderRowDetail({}).includes("—"));

// 8. 详情：当前叫数必须有渲染分支（改前它在 handled 里却没有分支）
const withCall = api.renderState({
  phase: "bidding",
  players: ["Alice", "Bob"],
  alive: [true, true],
  all_dice: [[1, 2], [3, 4]],
  current_turn: 1,
  current_call: { player: 0, player_name: "Alice", quantity: 2, face: 3 },
  call_history: [{ player: 0, player_name: "Alice", quantity: 2, face: 3, message: "" }],
  winner: null,
  loser: null,
  last_message: "",
});
check("详情显示当前叫数", withCall.includes("当前叫数"), withCall);
check("当前叫数带数量与面", withCall.includes("2×3"), withCall);
check("详情显示轮到谁", withCall.includes("轮到 1"), withCall);
check("恒空字段 loser 不出现", !withCall.includes("loser"), withCall.slice(0, 300));
check("恒空字段 last_message 不出现", !withCall.includes("last_message"), withCall.slice(0, 300));

// 9. 开盅记录：core 现在给出结构化字段，不再靠 `message` 猜类型
//
// 旧形状（`quantity: 0, face: 0` + `开！` 前缀）只留作**向后兼容**的兜底：
// 历史数据或旧版本引擎仍可能这样送来。
const legacyChallenge = { player: 1, player_name: "Bob", quantity: 0, face: 0, message: "开！(实际 2 个 3)" };
check(
  "旧形状：quantity/face 为 0 不算叫数",
  api.describeHistoryEvent(legacyChallenge) !== "0×0",
  api.describeHistoryEvent(legacyChallenge),
);
check(
  "旧形状：开盅行仍认得出",
  api.describeHistoryEvent(legacyChallenge).includes("开盅"),
  api.describeHistoryEvent(legacyChallenge),
);

// 新形状：`actual` 有值即开盅，`quantity/face` 是被开的那一手。
const challengeCall = { player: 0, player_name: "P0", quantity: 4, face: 6, actual: 2, message: "开！" };
const challengeText = api.describeHistoryEvent(challengeCall);
check("新形状：开盅行显示开盅", challengeText.includes("开盅"), challengeText);
check("新形状：开盅行显示被叫的那一手", challengeText.includes("4×6"), challengeText);
check("新形状：开盅行显示实际数量", challengeText.includes("实际 2 个"), challengeText);
check("新形状：开盅行显示判定", challengeText.includes("不成立"), challengeText);
check("新形状：开盅识别靠 actual 字段", api.isChallengeEvent(challengeCall));
check("叫数行不误判成开盅", !api.isChallengeEvent({ quantity: 4, face: 6, actual: null, message: "" }));
// 判定边界：actual 恰好等于 quantity 时叫数成立（开盅者输）。
const exact = api.describeHistoryEvent({ quantity: 4, face: 6, actual: 4, message: "开！" });
check("判定边界：恰好够数算成立", exact.includes("成立") && !exact.includes("不成立"), exact);
const short = api.describeHistoryEvent({ quantity: 4, face: 6, actual: 3, message: "开！" });
check("判定边界：差一个算不成立", short.includes("不成立"), short);
// 超时事件：带上被作废的那一手。
const timeoutText = api.describeHistoryEvent({ player: 0, quantity: 2, face: 3, message: "回合超时判负" });
check("超时行显示作废的叫数", timeoutText.includes("作废 2×3"), timeoutText);

const renderedHistory = api.renderState({ ...dice, call_history: [challengeCall] });
check(
  "详情里的开盅行不再显示 —",
  renderedHistory.includes("开盅") && !renderedHistory.includes("—"),
  renderedHistory.slice(0, 400),
);

// 10. 单人游戏的猜测历史
const single = api.renderState({
  status: "lost",
  min: 1,
  max: 100,
  guess_count: 2,
  max_attempts: 2,
  target: 42,
  ended_at_ms: 9000,
  guesses: [
    { number: 50, result: "too_high", at_ms: 100 },
    { number: 30, result: "too_low", at_ms: 200 },
  ],
});
check("单人详情有猜测历史", single.includes("猜测历史"), single.slice(0, 300));
check("猜测历史带方向", single.includes("50 太高") && single.includes("30 太低"), single);
check("单人详情没有重复的摘要串", !single.includes("摘要"), single.slice(0, 200));

// 11. 模板本身不该硬编码游戏名与阶段表（只看代码，注释除外）
const codeOnly = html
  .split("\n")
  .filter((line) => !line.trim().startsWith("//"))
  .join("\n");
for (const forbidden of ["TYPE_LABEL", "STATUS_ORDER", "猜数字", "大话骰", "🔢", "🎲"]) {
  check(`代码里无硬编码 ${forbidden}`, !codeOnly.includes(forbidden));
}

// 12. 模板不该有内联事件处理器
check("无内联 onclick", !codeOnly.includes("onclick="));
check("用事件委托", codeOnly.includes("addEventListener") && codeOnly.includes("dataset.id"));

console.log(failures === 0 ? "\nALL PASS" : `\n${failures} FAILURES`);
process.exit(failures === 0 ? 0 : 1);
