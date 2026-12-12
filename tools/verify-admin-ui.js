// 观战页面的逻辑校验。
//
// 为什么需要这个脚本：`admin.html` 的 JS 没法用 `cargo test` 覆盖——它是
// 字符串资产，Rust 侧只能断言"文件里有没有某段文本"（见 `admin.rs` 的那几条
// 单元测试）。但页面真正做的事都必须验证：
//
// 1. **转义**：玩家名、叫数留言、引擎日志文案直接来自 Agent，注入等于泄露
//    `target` / `hole_cards` / `all_dice`。
// 2. **状态归类**：不靠硬编码的阶段名表，只看"有没有结束标记"。
// 3. **按结构渲染**：德州那种"带筹码的座位 + 公共牌 + 底池"、大话骰那种
//    "名字数组 + 骰面 + 叫数"、猜数字那种"没有座位只有进度"——三种形状都要
//    画得出来，而页面里没有一处游戏名。
// 4. **秘密开关**：关掉上帝视角后底牌、骰面、目标值不能出现在任何一处（包括原始
//    JSON）。公共牌与上一手摊牌不遮——那是引擎已放进 public_view 的数据。
//
// 做法：把模板里的 `<script>` 抽出来，塞进一个最小 DOM 桩里执行，
// 直接调它的纯函数（`esc` / `isFinished` / `stageHtml` / `railSummary`…）。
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
// 只提供页面用到的那些成员。够让渲染函数跑起来，又不会真的发起网络请求。
const elements = new Map();
function element(id) {
  if (!elements.has(id)) {
    elements.set(id, {
      id,
      innerHTML: "",
      textContent: "",
      dataset: {},
      classList: { add() {}, remove() {}, toggle() {} },
      setAttribute() {},
      querySelectorAll: () => [],
      addEventListener() {},
      offsetWidth: 0,
    });
  }
  return elements.get(id);
}
const documentStub = {
  getElementById: element,
  querySelector: () => element("conn-dot"),
  querySelectorAll: () => [],
  addEventListener() {},
  hidden: false,
};
// 凭证存在会话存储里（地址栏不再带 token），所以桩里得有它，否则每个实例
// 都退化成"没有凭证"，那条分支就成了唯一会走的路。
function makeStorage() {
  const map = new Map();
  return {
    getItem: (key) => (map.has(key) ? map.get(key) : null),
    setItem: (key, value) => {
      map.set(key, String(value));
    },
    removeItem: (key) => {
      map.delete(key);
    },
  };
}
// 永不 resolve：页面启动时会 `refresh()` 一次，那份响应会把 `view` 改回"没有对局"，
// 于是地址参数的效果被冲掉。这里让它悬着，`view` 就停在被参数初始化后的那一刻。
const pendingFetch = () => new Promise(() => {});
class WebSocketStub {
  addEventListener() {}
}

// 每个实例带一份自己的 `location.search`：`?game=` 与 `?mask=1` 是页面级的
// 初始化行为，只能在建实例时观察，事后改不了。
function makeApi(search, token) {
  const windowStub = token === null ? {} : { ADMIN_TOKEN: token || "test-token" };
  const storageStub = makeStorage();
  const locationStub = {
    protocol: "http:",
    host: "127.0.0.1:8800",
    search: search || "",
    pathname: "/admin",
  };
  // 记下每一次回写：`rememberSelection` 的效果只在地址栏里体现。
  const written = [];
  const historyStub = {
    replaceState(_state, _title, url) {
      written.push(String(url));
      // 真实浏览器会同时改掉 `location`：不跟这一步，"地址没变就别写"永远测不到。
      const at = String(url).indexOf("?");
      locationStub.search = at >= 0 ? String(url).slice(at) : "";
    },
  };
  const sandbox = new Function(
    "document",
    "window",
    "location",
    "history",
    "sessionStorage",
    "fetch",
    "WebSocket",
    "setInterval",
    "setTimeout",
    `${js}\nreturn {
      esc, isFinished, phaseOf, stageHtml, railSummary, railItem,
      seatsOf, feedOf, metricsOf, secretOf, secretCount, cardParts, cardChip, diceChip, richText,
      formatClock, formatSpan, calibrateClock,
      describeHistoryEvent, isChallengeEvent, isTimeoutEvent, bidText,
      setStartedAt: (value) => { processStartedAt = value; },
      setSecrets: (value) => { view.secrets = value; },
      setObserved: (id, record) => { view.observed.set(id, record); },
      rememberSelection, observe, sortGames, pickDefault, applyGames, renderBlank,
      view,
    };`,
  );
  const built = sandbox(
    documentStub,
    windowStub,
    locationStub,
    historyStub,
    storageStub,
    pendingFetch,
    WebSocketStub,
    () => {},
    () => {},
  );
  built.written = written;
  built.storage = storageStub;
  return built;
}

const api = makeApi("");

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

// ── 牌面常量（Unicode 扑克牌区段，引擎就是这个编码）──
const SPADE_A = "\u{1F0A1}";
const HEART_K = "\u{1F0BE}";
const CLUB_5 = "\u{1F0D5}";
// 只在手牌里出现的点数：遮挡断言靠它区分"牌面藏住了"与"公共牌还在"。
const SPADE_Q = "\u{1F0AD}";
const SPADE_J = "\u{1F0AB}";
const SPADE_T = "\u{1F0AA}";
const SPADE_3 = "\u{1F0A3}";

// ── 1. 转义 ──
check("esc 转义尖括号", api.esc("<img onerror=alert(1)>") === "&lt;img onerror=alert(1)&gt;");
check("esc 转义引号", api.esc(`"'`) === "&quot;&#39;");
check("esc 处理 null", api.esc(null) === "");
check("esc 处理 undefined", api.esc(undefined) === "");

// ── 2. 状态归类：不依赖硬编码的阶段名表 ──
check("finished 是终态", api.isFinished({ phase: "finished" }));
check("won 是终态", api.isFinished({ status: "won" }));
check("lost 是终态", api.isFinished({ status: "lost" }));
check("bidding 不是终态", !api.isFinished({ phase: "bidding" }));
check("自定义终态靠结束标记识别", api.isFinished({ phase: "draw", ended_at_ms: 5 }));
check("没有结束标记的 draw 不算终态", !api.isFinished({ phase: "draw" }));

// ── 3. 座位归一化：两种 players 形状 ──
const diceSeats = api.seatsOf({
  players: ["Alice", "Bob"],
  alive: [true, false],
  all_dice: [[1, 2, 3], [4, 5]],
});
check("字符串 players 取到名字", diceSeats[0].name === "Alice" && diceSeats[1].name === "Bob");
check("字符串 players 取到存活", diceSeats[0].out === false && diceSeats[1].out === true);
check("字符串 players 取到骰面", diceSeats[0].dice.length === 3 && diceSeats[1].dice.length === 2);

const chipSeats = api.seatsOf({
  players: [
    { seat: 0, name: "Alice", stack: 180, street_bet: 8, folded: false, all_in: false, out: false, last_action: "跟注 8" },
    { seat: 1, name: "Bob", stack: 0, street_bet: 0, folded: true, all_in: true, out: false },
  ],
});
check("对象 players 取到筹码", chipSeats[0].stack === 180 && chipSeats[0].bet === 8);
check("对象 players 取到弃牌与全下", chipSeats[1].folded === true && chipSeats[1].allIn === true);
check("对象 players 取到最近动作", chipSeats[0].last === "跟注 8");

// ── 4. 桌游形态（带筹码的座位 + 公共牌 + 底池 + 摊牌）──
const poker = {
  state: {
    phase: "flop",
    hand_no: 3,
    hands_played: 2,
    dealer: 1,
    table: { seats: 3, starting_stack: 200, small_blind: 1, big_blind: 2 },
    board: [SPADE_A, HEART_K, SPADE_3],
    pot: 34,
    pots: [
      { amount: 30, eligible: [0, 2] },
      { amount: 4, eligible: [0] },
    ],
    current_bet: 8,
    min_raise_to: 16,
    current_turn: 2,
    players: [
      { seat: 0, name: "Alice", stack: 180, street_bet: 8, total_bet: 12, folded: false, all_in: false, out: false, last_action: "跟注 8" },
      { seat: 1, name: "Bob", stack: 0, street_bet: 0, total_bet: 40, folded: false, all_in: true, out: false, last_action: "全下 40" },
      { seat: 2, name: "Cara", stack: 160, street_bet: 8, total_bet: 12, folded: false, all_in: false, out: false, last_action: "" },
    ],
    action_log: [
      { type: "blind", seat: 1, amount: 1, label: "座位 2 小盲 1" },
      { type: "raise", seat: 2, amount: 8, label: "座位 3 加注到 8" },
      { type: "street", seat: null, street: "flop", label: "翻牌: " + [SPADE_A, HEART_K, CLUB_5].join("") },
    ],
    hole_cards: [[SPADE_Q, HEART_K], [SPADE_A, SPADE_J], [CLUB_5, SPADE_T]],
    deck: Array.from({ length: 46 }, () => SPADE_A),
    seed: "seed-42",
    last_hand: {
      hand_no: 2,
      reason: "showdown",
      board: [],
      pots: [],
      awards: [{ seat: 0, amount: 40 }],
      stacks: [180, 0, 160],
      dealer: 0,
      showdown: [{ seat: 0, hole: [SPADE_A, HEART_K], hand: "一对 K" }],
    },
    winner: null,
  },
  session_id: "abcd1234",
  display_name: "Poker",
  game_type: "poker",
  created_at: 60_000,
};

const pokerHtml = api.stageHtml(poker);
check("舞台显示公共牌", pokerHtml.includes("公共牌") && pokerHtml.includes('class="card'));
check("空位补成虚线槽", (pokerHtml.match(/empty-slot/g) || []).length === 2);
check("舞台显示底池", pokerHtml.includes("底池") && pokerHtml.includes("34"));
check("多池时标出边池", pokerHtml.includes("主池 30") && pokerHtml.includes("边池 1 4"), pokerHtml.slice(0, 400));
check("指标条显示手数", pokerHtml.includes("手数") && pokerHtml.includes("当前注"));
check("座位显示筹码", pokerHtml.includes("180"));
check("庄家标在 dealer 那座", pokerHtml.includes("tag dealer"));
check("全下标在 all_in 那座", pokerHtml.includes("tag allin"));
check("轮到谁就亮哪座", pokerHtml.includes("seat acting"), pokerHtml.slice(0, 300));
check("手牌画成牌面（点数 + 花色）", pokerHtml.includes('<span class="rank">Q</span>') && pokerHtml.includes("♥"));
check("红色花色标红", pokerHtml.includes("card red"));
check("事件流按最新在上", pokerHtml.indexOf("翻牌") < pokerHtml.indexOf("加注到 8"), pokerHtml);
check("事件流里没座位号的行算系统事件", pokerHtml.includes("feed-dot system"));
check("事件流里的牌画成小牌", pokerHtml.includes("card mini"), pokerHtml.slice(0, 200));
check("上一手：收池", pokerHtml.includes("收池") && pokerHtml.includes("+40"));
check("上一手：摊牌", pokerHtml.includes("摊牌") && pokerHtml.includes("一对 K"));
check("桌参数原样列出", pokerHtml.includes("starting_stack") && pokerHtml.includes("big_blind"));
check("原始状态可展开", pokerHtml.includes("原始状态") && pokerHtml.includes("seed-42"));

// 牌面解析：Unicode 与 ASCII 两种写法都要认，认不出就原样显示。
check("解析 Unicode 牌", JSON.stringify(api.cardParts(SPADE_Q)) === JSON.stringify({ rank: "Q", suit: "♠", red: false }),
  JSON.stringify(api.cardParts(SPADE_Q)));
check("解析红色花色", api.cardParts(HEART_K).red === true && api.cardParts(HEART_K).rank === "K");
check("解析 10 点", api.cardParts("\u{1F0CA}").rank === "10", JSON.stringify(api.cardParts("\u{1F0CA}")));
check("解析 ASCII 牌", api.cardParts("As").rank === "A" && api.cardParts("As").suit === "♠");
check("解析 ASCII 10", api.cardParts("10h").rank === "10" && api.cardParts("10h").red === true);
check("认不出的牌不崩", api.cardParts("??") === null && api.cardParts(null) === null);
check(
  "文本里的牌换成小牌",
  api.richText("翻牌: " + SPADE_A + HEART_K).includes("card mini") &&
    !api.richText("翻牌: " + SPADE_A).includes(SPADE_A),
  api.richText("翻牌: " + SPADE_A),
);
check("小牌也要转义周围的文本", api.richText("<b>" + SPADE_A).includes("&lt;b&gt;"));

// ── 5. 骰子形态（名字数组 + 骰面 + 叫数）──
const dice = {
  state: {
    phase: "bidding",
    players: ["Alice", "Bob"],
    alive: [true, true],
    dice_per_player: 3,
    all_dice: [[1, 2, 3], [4, 5, 6]],
    current_turn: 0,
    current_call: { player: 0, player_name: "Alice", quantity: 2, face: 3 },
    last_message: "你信吗",
    call_history: [
      { kind: "bid", player: 0, player_name: "Alice", quantity: 2, face: 3, message: "你信吗", actual: null },
      { kind: "challenge", player: 1, player_name: "Bob", quantity: 2, face: 3, message: "开！(实际 2 个 3)", actual: 2 },
    ],
    winner: null,
    loser: null,
  },
  session_id: "beef5678",
  display_name: "Dice",
  game_type: "dice",
  created_at: 30_000,
};

const diceHtml = api.stageHtml(dice);
check("骰面画成点数", (diceHtml.match(/class="die"/g) || []).length === 6, diceHtml.slice(0, 200));
check("一颗骰子九宫格里点数正确", (api.diceChip(6).match(/i class="on"/g) || []).length === 6, api.diceChip(6));
check("骰面认不出就原样显示", api.diceChip(9).includes("plain"));
check("叫数横幅显示数量与面", diceHtml.includes("2 个 3"));
check("叫数横幅显示 bluff 留言", diceHtml.includes("你信吗"));
check("叫数横幅给出场上骰子总数", diceHtml.includes("场上 6 颗骰子"), diceHtml);
check("事件流：开盅行", diceHtml.includes("开盅") && diceHtml.includes("实际 2 个"));
check("事件流：判定", diceHtml.includes("成立"));

// 已结束的局不能写"还没有人叫"：那一手是被开盅或超时清掉的，写"还没有人叫"
// 是屏幕上凭空出来的一个假事实。
const finishedDice = api.stageHtml({
  session_id: "done0001",
  display_name: "Dice",
  game_type: "dice",
  created_at: 0,
  state: {
    phase: "finished",
    players: ["A", "B"],
    alive: [true, false],
    all_dice: [[1], [2]],
    current_call: null,
    call_history: [{ kind: "bid", player: 0, player_name: "A", quantity: 2, face: 3, message: "" }],
  },
});
check("已结束的局不写「还没有人叫」", !finishedDice.includes("还没有人叫"), finishedDice.slice(0, 300));
check("已结束的局说明本轮结束", finishedDice.includes("本轮已结束"));

// ── 6. 单人形态（没有座位，只有进度与猜测记录）──
const single = {
  state: {
    status: "lost",
    min: 1,
    max: 100,
    guess_count: 2,
    max_attempts: 2,
    target: 42,
    ended_at_ms: 9000,
    guesses: [
      { number: 50, result: "too_high" },
      { number: 30, result: "too_low" },
    ],
  },
  session_id: "cafe9012",
  display_name: "Number",
  game_type: "number",
  created_at: 10_000,
};
const singleHtml = api.stageHtml(single);
check("单人不画座位区", !singleHtml.includes('class="seats"'));
check("单人显示范围与次数", singleHtml.includes("1–100") && singleHtml.includes("2/2"));
check("单人显示目标（上帝视角）", singleHtml.includes("42") && singleHtml.includes("mark answer"));
check("单人显示猜测记录", singleHtml.includes("猜测记录") && singleHtml.includes("50 → 太高 ↓"));

// ── 7. 空状态与缺字段 ──
const emptyHtml = api.stageHtml({ state: {}, session_id: "00000000", display_name: "Blank", game_type: "blank", created_at: 0 });
check("空状态不崩且给出原始状态出口", emptyHtml.includes("原始状态"), emptyHtml);

check(
  "认不出的字段也能在原始状态里看到",
  api.stageHtml({ state: { phase: "bidding", mysterious: 42 }, session_id: "x", display_name: "X", game_type: "x", created_at: 0 })
    .includes("mysterious"),
);

// ── 8. 注入防护：玩家名与留言带脚本 ──
const hostileName = api.stageHtml({
  ...dice,
  state: { ...dice.state, players: ["<img src=x onerror=alert(1)>", "Bob"] },
});
check("玩家名被转义", !hostileName.includes("<img src=x"), hostileName.slice(0, 300));
check("转义后仍可读", hostileName.includes("&lt;img"));
const hostileNote = api.stageHtml({
  ...dice,
  state: { ...dice.state, current_call: { ...dice.state.current_call, message: "<script>x</script>" } },
});
check("留言被转义", !hostileNote.includes("<script>x"), hostileNote.slice(0, 300));

// ── 9. 秘密开关：关掉之后牌面不能出现在任何一处 ──
api.setSecrets(false);
const masked = api.stageHtml(poker);
check("遮挡后手牌不出现", !masked.includes('>Q</span>'), masked.slice(0, 400));
check("遮挡后画牌背", (masked.match(/card back/g) || []).length === 6, masked.slice(0, 400));
// 3♠ 只出现在公共牌上（手牌与摊牌里都没有 3）：公共牌被误遮时这条才会红。
check("遮挡后公共牌仍然可见", masked.includes('<span class="rank">3</span>'), masked.slice(0, 400));
check("遮挡后原始 JSON 一并隐藏", !masked.includes("seed-42"), masked.slice(-500));
// 反方向的例外：上一手摊牌的底牌**仍然可见**——它在引擎的 `public_view` 里，
// 一手打完之后对手本来就看得见。这条钉住"遮挡范围到哪儿为止"，防止有人
// 顺手把摊牌也遮了，或者反过来把座位底牌当成公开数据。
check("遮挡后上一手摊牌仍可见（public_view 已公开）", masked.includes("一对 K"), masked.slice(-700));
check("遮挡只影响牌面，不影响事件流", masked.includes("加注到 8"));

// 单人局：目标值与搜索轴上的目标刻度都是秘密，遮挡后一处都不能留。
// `Number(null)` 是 0，所以"目标 0 画在最左边"是这类改动最容易漏的错。
const maskedSingle = api.stageHtml(single);
check("遮挡后不显示目标值", !maskedSingle.includes("目标 42"), maskedSingle.slice(0, 300));
check("遮挡后搜索轴不画目标刻度", !maskedSingle.includes("mark answer"));
check("遮挡后搜索轴仍显示猜过的数", (maskedSingle.match(/class="mark/g) || []).length === 2);

// 骰子局：骰面变牌背，张数还在。
const maskedDice = api.stageHtml(dice);
check("遮挡后骰面不出现", !maskedDice.includes('class="die"'), maskedDice.slice(0, 300));
check("遮挡后骰子画成牌背", (maskedDice.match(/card back/g) || []).length === 6, maskedDice.slice(0, 300));
api.setSecrets(true);

// ── 10. 左栏摘要：多人看对阵与底池，单看进度，都不写死 — 或 — ──
check("多人摘要显示座位与人", api.railSummary(poker).includes("3 座 · 3 人"), api.railSummary(poker));
check("多人摘要显示轮到谁", api.railSummary(poker).includes("轮到 Cara"), api.railSummary(poker));
check("多人摘要显示底池", api.railSummary(poker).includes("底池 34"), api.railSummary(poker));
check("单人摘要显示进度", api.railSummary(single).includes("第 2/2 次"), api.railSummary(single));
check("没有可摘要字段时退回阶段", api.railSummary({ state: { phase: "waiting" } }) === "waiting",
  api.railSummary({ state: { phase: "waiting" } }));

// `Number(null)` 是 0：不判空的话，waiting / showdown 阶段的左栏会写"轮到 座位 0"，
// 而舞台一个座位都没点亮——同一屏两个结论。
const idleTurn = api.railSummary({
  state: { phase: "showdown", players: [{ name: "A", stack: 10 }, { name: "B", stack: 20 }], current_turn: null },
});
check("current_turn 为 null 时左栏不写轮到谁", !idleTurn.includes("轮到"), idleTurn);

// ── 10b. 左栏卡片：选中态、结束态、时间戳、转义 ──
//
// 左栏是验收项"在播列表"的实体。卡片本体（active / done / 阶段药丸 / 时间戳）
// 之前没有任何断言：把 `done` 取反、把 active 条件写死，套件照样全绿。
const railApi = makeApi("");
const railGame = {
  session_id: "rail0001",
  display_name: "Table",
  game_type: "table",
  created_at: 0,
  state: { phase: "bidding", players: ["A", "B"], current_turn: 0 },
};
check("选中的卡片带 active", railApi.railItem(railGame, "rail0001").includes("game-card active"));
check("没选中时不带 active", !railApi.railItem(railGame, "other").includes(" active"));
check(
  "进行中的卡片带 live 药丸、不带 done",
  railApi.railItem(railGame, "x").includes("phase live") && !railApi.railItem(railGame, "x").includes("game-card done"),
);
const railFinished = { ...railGame, state: { ...railGame.state, phase: "finished" } };
check("已结束的卡片变暗", railApi.railItem(railFinished, "x").includes("game-card done"));
check("已结束的药丸不再是 live", !railApi.railItem(railFinished, "x").includes("phase live"));
check(
  "session id 转义后进 data-id",
  railApi.railItem({ ...railGame, session_id: 'a"b' }, "x").includes('data-id="a&quot;b"'),
  railApi.railItem({ ...railGame, session_id: 'a"b' }, "x"),
);
// 三种时间戳：完全没有观测记录 / 看到过但没动作 / 看到过动作
check("没有观测记录时写「未观察到动作」", railApi.railItem(railGame, "x").includes("未观察到动作"));
railApi.setObserved("rail0001", { firstSeen: 1000, changedAt: null });
check("看到过这一局但还没动作", railApi.railItem(railGame, "x").includes("本页载入后暂无动作"));
railApi.setObserved("rail0001", { changedAt: 1234 });
check("看到过动作时带时间戳", railApi.railItem(railGame, "x").includes('data-ago="1234"'));

// 「已经过」需要一个锚点才有意义：没有校准就不该有计时元素。
api.setStartedAt(Date.now() - 90_000);
check("舞台标题带「已经过」的计时锚点", api.stageHtml(poker).includes("data-elapsed="));
api.setStartedAt(null);
check("没有锚点时不画计时", !api.stageHtml(poker).includes("data-elapsed="));

// ── 11. "轮到谁已经多久"：只有本页真的看到过轮转才计时 ──
//
// 载入时就在思考的那一手没有起始时刻，编一个数字出来就是假信息。
api.setObserved("abcd1234", { turnAt: null });
check("没看到轮转时不编秒数", !api.stageHtml(poker).includes("data-since="), api.stageHtml(poker).slice(0, 300));
api.setObserved("abcd1234", { turnAt: Date.now() - 5000 });
check("看到轮转后开始计时", api.stageHtml(poker).includes("data-since="));
check("轮不到的人不显示计时", (api.stageHtml(poker).match(/data-since=/g) || []).length === 1);
api.setObserved("abcd1234", { turnAt: null });

// ── 12. 时间：`created_at` 是**进程内毫秒数**，不是 Unix 时间戳 ──
// 旧版把它当 Unix 毫秒直接 `new Date()`，于是所有对局都显示成 `08:xx:xx`
// （那是"进程跑了多久"）。这里钉住三件事：没有校准就不显示假时间、
// 校准后换算成墙钟、时长格式化在边界上不四舍五入成下一档。
const FIXED_NOW = new Date("2026-11-12T15:30:00+08:00").getTime();
check("未校准时不显示假时间", api.formatClock(1000) === "—", api.formatClock(1000));

api.setStartedAt(FIXED_NOW - 90_000);
check("校准后时钟是真实时刻", !api.formatClock(90_000).startsWith("00:0"), api.formatClock(90_000));
// 锚点只有一个来源：服务端下发的 `process_started_at`。
// 页面不再"拿最新一局的 created_at 反推"——那等于假设最新那局刚刚开局。
const calibration = makeApi("");
check(
  "按服务端锚点校准",
  calibration.calibrateClock(1_700_000_000_000) === 1_700_000_000_000,
  String(calibration.calibrateClock(1_700_000_000_000)),
);
check(
  "响应里没有锚点时不抹掉上一次的",
  calibration.calibrateClock(undefined) === 1_700_000_000_000,
  String(calibration.calibrateClock(undefined)),
);
check("没有锚点时不编一个出来", makeApi("").calibrateClock(undefined) === null);
check("formatSpan 秒级", api.formatSpan(59_000) === "59 秒", api.formatSpan(59_000));
check("formatSpan 边界进位", api.formatSpan(60_000) === "1 分 0 秒", api.formatSpan(60_000));
check("formatSpan 分钟级", api.formatSpan(187_000) === "3 分 7 秒", api.formatSpan(187_000));
check("formatSpan 小时级", api.formatSpan(3 * 3600_000 + 60_000) === "3 时 1 分", api.formatSpan(3 * 3600_000 + 60_000));

// ── 13. 开盅记录：结构化字段优先，不靠 `message` 猜类型 ──
// `kind` 是引擎明说的类型，优先于一切推断
check("kind=challenge 就是开盅", api.isChallengeEvent({ kind: "challenge", quantity: 2, face: 3, message: "" }));
check("kind=timeout 就是超时", api.isTimeoutEvent({ kind: "timeout", quantity: 2, face: 3, message: "" }));
check("kind=bid 的留言以「开！」开头也还是叫数",
  !api.isChallengeEvent({ kind: "bid", quantity: 2, face: 3, message: "开！你信不信" }));
check("kind=bid 的留言提到超时也还是叫数",
  !api.isTimeoutEvent({ kind: "bid", quantity: 2, face: 3, message: "我快超时了" }));
// 「开！」开头的一次叫数不能被渲染成开盅，留言也不能被吞掉（agent 可写任意 message）
const spoof = api.feedOf({
  call_history: [{ kind: "bid", player: 0, player_name: "P", quantity: 2, face: 3, message: "开！你猜" }],
});
check("伪造文案的叫数仍按叫数渲染", spoof.items[0].text === "2 个 3", spoof.items[0].text);
check("伪造文案的留言照登", spoof.items[0].note === "开！你猜", spoof.items[0].note);

const legacyChallenge = { player: 1, player_name: "Bob", quantity: 0, face: 0, message: "开！(实际 2 个 3)" };
check(
  "旧形状：quantity/face 为 0 不算叫数",
  api.describeHistoryEvent(legacyChallenge) !== "0 个 0",
  api.describeHistoryEvent(legacyChallenge),
);
check("旧形状：开盅行仍认得出", api.describeHistoryEvent(legacyChallenge).includes("开盅"));

const challengeCall = { player: 0, player_name: "P0", quantity: 4, face: 6, actual: 2, message: "开！" };
const challengeText = api.describeHistoryEvent(challengeCall);
check("新形状：开盅行显示被叫的那一手", challengeText.includes("4 个 6"), challengeText);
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
const timeoutText = api.describeHistoryEvent({ kind: "timeout", player: 0, quantity: 2, face: 3, message: "回合超时" });
check("超时行显示作废的叫数", timeoutText.includes("作废 2 个 3"), timeoutText);
check("超时识别", api.isTimeoutEvent({ kind: "timeout" }));

// ── 14. 文案与编号 ──
check("叫数文案带数量", api.bidText({ quantity: 3, face: 4 }) === "3 个 4", api.bidText({ quantity: 3, face: 4 }));
check("座位编号与事件流一致（0 起）", api.stageHtml(poker).includes('<span class="seat-no">0</span>'));

// ── 15. 模板本身不该硬编码游戏名与阶段表（只看代码，注释除外）──
const codeOnly = html
  .split("\n")
  .filter((line) => !line.trim().startsWith("//"))
  .join("\n");
for (const forbidden of ["TYPE_LABEL", "STATUS_ORDER", "猜数字", "大话骰", "🔢", "🎲"]) {
  check(`代码里无硬编码 ${forbidden}`, !codeOnly.includes(forbidden));
}

// ── 16. 只读：观战页面没有写操作 ──
for (const forbidden of ["/actions", "prompts/reload", "POST", "PUT", "PATCH", "DELETE"]) {
  check(`只读：没有 ${forbidden}`, !codeOnly.includes(forbidden));
}

// ── 17. 模板不该有内联事件处理器 ──
check("无内联 onclick", !codeOnly.includes("onclick="));
check("用事件委托", codeOnly.includes("addEventListener") && codeOnly.includes("dataset.id"));

// ── 18. 地址参数：`?game=` 与 `?mask=1` ──
//
// 这两条是页面级的初始化行为，只在建实例时生效。之前沙箱把 `search` 写死成空串，
// 把它们改坏（比如 `follow: true`、`secrets: true`）全套断言仍然全绿。
const linked = makeApi("?token=t&game=abcd1234&mask=1");
check("mask=1 打开即遮挡", linked.view.secrets === false);
check("game= 指向该局", linked.view.selected === "abcd1234");
check("带 game= 不自动跟随", linked.view.follow === false);
// 遮的是手牌，公共牌照旧：遮挡态下能看到牌背，但看不到手牌的点数。
check("带 game= 的页面按遮挡渲染", linked.stageHtml(poker).includes("card back"), linked.stageHtml(poker).slice(0, 300));

const plain = makeApi("?token=t");
check("默认全开", plain.view.secrets === true);
check("默认自动跟随", plain.view.follow === true && plain.view.selected === null);

// 地址栏回写：选中的局与遮挡状态都要进 URL，否则"发出去的链接"和"你看到的"
// 不是同一屏。
linked.rememberSelection("beef5678");
check(
  "选中一局后地址带 game= 与 mask=1",
  linked.written.some((url) => url.includes("game=beef5678") && url.includes("mask=1")),
  linked.written.join(" | "),
);
linked.setSecrets(true);
linked.rememberSelection("beef5678");
check(
  "打开上帝视角后地址里的 mask 被移除",
  linked.written.some(
    (url) => url.includes("game=beef5678") && !url.includes("mask"),
  ),
  linked.written.join(" | "),
);
check(
  "回写的地址不带 token",
  linked.written.every((url) => !url.includes("token")),
  linked.written.join(" | "),
);
check(
  "注入的 token 落到会话存储，刷新后还能用",
  linked.storage.getItem("agent-game.admin-token") === "test-token",
  String(linked.storage.getItem("agent-game.admin-token")),
);
check(
  "地址没变化时不写历史",
  (() => {
    const before = linked.written.length;
    linked.rememberSelection("beef5678");
    return linked.written.length === before;
  })(),
  linked.written.join(" | "),
);

// ── 19. 列表管线：观测、排序、默认选中 ──
//
// README 承诺"在播的在前、同组按最近有动作排序"，这三件事全发生在这里。
// 没有用例的时候，把 `weight` 写成常量、让 `pickDefault` 返回最后一局，页面
// 照样跑，排序会悄悄退化成"后端返回顺序"。
const watch = makeApi("");
watch.observe([{ session_id: "s1", state: { phase: "bidding", current_turn: 0 } }], 1000);
check(
  "首次看到只记时刻，不算动作",
  watch.view.observed.get("s1").changedAt === null && watch.view.observed.get("s1").firstSeen === 1000,
);
watch.observe([{ session_id: "s1", state: { phase: "bidding", current_turn: 0 } }], 2000);
check("状态没变不算动作", watch.view.observed.get("s1").changedAt === null);
watch.observe([{ session_id: "s1", state: { phase: "bidding", current_turn: 1 } }], 3000);
check("状态变了记下时刻", watch.view.observed.get("s1").changedAt === 3000);
check("轮转记下起始时刻", watch.view.observed.get("s1").turnAt === 3000);
watch.observe([], 4000);
check("被回收的局不再占位", !watch.view.observed.has("s1"));

const ranked = makeApi("");
ranked.setObserved("old", { changedAt: 100 });
ranked.setObserved("freshTable", { changedAt: 900 });
const order = (games) => ranked.sortGames(games).map((game) => game.session_id).join(",");
const twoLive = [
  { session_id: "old", state: { phase: "bidding" }, created_at: 0 },
  { session_id: "freshTable", state: { phase: "bidding" }, created_at: 0 },
];
check("最近有动作的排前面", order(twoLive) === "freshTable,old", order(twoLive));
const mixed = [
  { session_id: "done", state: { phase: "finished" }, created_at: 99 },
  { session_id: "live", state: { phase: "bidding" }, created_at: 0 },
];
check("已结束的排在在播之后", order(mixed) === "live,done", order(mixed));
const bothIdle = [
  { session_id: "openedFirst", state: { phase: "bidding" }, created_at: 10 },
  { session_id: "openedLater", state: { phase: "bidding" }, created_at: 20 },
];
check("都没动作时按开局时间倒序", order(bothIdle) === "openedLater,openedFirst", order(bothIdle));

const chooser = makeApi("");
chooser.view.games = [
  { session_id: "over", state: { phase: "finished" } },
  { session_id: "playing", state: { phase: "bidding" } },
];
check("默认选在播的那一局", chooser.pickDefault() === "playing", chooser.pickDefault());
chooser.view.games = [{ session_id: "over", state: { phase: "finished" } }];
check("全结束了也选一局", chooser.pickDefault() === "over");
chooser.view.games = [];
check("没有对局时返回 null", chooser.pickDefault() === null);

const deep = makeApi("?game=zzzz9999");
deep.applyGames(
  [
    { session_id: "zzzz9999", state: { phase: "bidding" }, created_at: 10 },
    { session_id: "newer000", state: { phase: "bidding" }, created_at: 20 },
  ],
  1000,
);
check("深链指向的局即使不是最新也留在选中", deep.view.selected === "zzzz9999", deep.view.selected);

const follows = makeApi("");
follows.applyGames([{ session_id: "g1", state: { phase: "bidding" }, created_at: 10 }], 1000);
check("首份列表自动选一局", follows.view.selected === "g1", follows.view.selected);
follows.applyGames(
  [
    { session_id: "g1", state: { phase: "bidding" }, created_at: 10 },
    { session_id: "g2", state: { phase: "bidding" }, created_at: 20 },
  ],
  2000,
);
check("自动跟随切到新局", follows.view.selected === "g2", follows.view.selected);
check(
  "在播 / 已结束计数跟着更新",
  elements.get("count-live").textContent === "2" && elements.get("count-done").textContent === "0",
  `${elements.get("count-live").textContent}/${elements.get("count-done").textContent}`,
);
// 跟随态一旦把当前这桌写进 `?game=`，重新载入就会把它当成"你选的"，
// 自动跟随从此回不来。顺带确认 token 也不在地址里。
const following = makeApi("?token=t");
following.applyGames([{ session_id: "g1", state: { phase: "bidding" }, created_at: 10 }], 1000);
check(
  "跟随态不回写 game=，地址里也不留 token",
  following.written.length > 0 &&
    following.written.every((url) => !url.includes("game=") && !url.includes("token")),
  following.written.join(" | "),
);




// ── 20. 空态：三种情况各有各的说法 ──
//
// 403 与"还没有人开局"是两件事，下一步动作也不同（去要 token / 等 Agent）。
const noToken = makeApi("", null);
check("没有凭证时提示去要 token", noToken.renderBlank(null).includes("还没有凭证"));
check("没有凭证时也带上失败原因", noToken.renderBlank("403：token 缺失").includes("403"));
const withToken = makeApi("");
check(
  "有凭证但读不到列表时说明原因",
  withToken.renderBlank("500 boom").includes("500 boom") && withToken.renderBlank("500 boom").includes("读不到"),
);
check("有凭证且没有对局时是空态", withToken.renderBlank(null).includes("暂无对局"));

console.log(failures === 0 ? "\nALL PASS" : `\n${failures} FAILURES`);
process.exit(failures === 0 ? 0 : 1);
