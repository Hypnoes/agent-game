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
// 回放左栏的卡片是"点一下就播"的入口。桩若只会返回空数组，那段监听器从未
// 被执行过——删掉它整套仍然全绿。这里把 `innerHTML` 里的 `data-replay` 认成
// 节点，节点上记着自己的处理器，测试可以真的"点"一下。
const railNodes = new Map();
// 倍速按钮来自模板里的静态骨架（不在脚本里生成），桩按页面用到的选择器造一组，
// 否则四个按钮从未被绑定过，"倍速可用"就只是 `stepReplay` 里的算术正确。
const speedNodes = new Map();
// document 级的监听器也要留下来：`visibilitychange` 里那半个条件
// （回放态不拉实时列表）决定"切回标签页会不会把回放舞台换成实时对局"。
const documentHandlers = {};
// `tick` 靠 `[data-ago]` / `[data-elapsed]` 这类属性去改屏幕上的时间文案。
// 桩默认返回空数组，于是"这些文案按虚拟时钟算"从未被执行——这里允许测试
// 按选择器装一组节点进去。
const selectorNodes = new Map();
function speedNode(speed) {
  if (!speedNodes.has(speed)) {
    const node = {
      dataset: { speed: String(speed) },
      handlers: {},
      classList: { add() {}, remove() {}, toggle() {} },
      addEventListener(type, fn) {
        node.handlers[type] = fn;
      },
    };
    speedNodes.set(speed, node);
  }
  return speedNodes.get(speed);
}
function element(id) {
  if (!elements.has(id)) {
    elements.set(id, {
      id,
      innerHTML: "",
      textContent: "",
      dataset: {},
      classList: { add() {}, remove() {}, toggle() {} },
      attributes: {},
      // 元素上的处理器也记下来：遮挡开关、跟随开关都只挂在 `click` 上，
      // 桩若吞掉它们，"点了会怎样"就永远测不到。
      handlers: {},
      addEventListener(type, fn) {
        this.handlers[type] = fn;
      },
      setAttribute(name, value) {
        this.attributes[name] = String(value);
      },
      getAttribute(name) {
        return Object.hasOwn(this.attributes, name) ? this.attributes[name] : null;
      },
      querySelectorAll(selector) {
        if (selector !== "[data-replay]") return [];
        return [...String(this.innerHTML).matchAll(/data-replay="([^"]+)"/g)].map((match) => {
          const node = {
            dataset: { replay: match[1] },
            handlers: {},
            classList: { add() {}, remove() {}, toggle() {} },
            addEventListener(type, fn) {
              node.handlers[type] = fn;
            },
          };
          railNodes.set(match[1], node);
          return node;
        });
      },
      offsetWidth: 0,
    });
  }
  return elements.get(id);
}
const documentStub = {
  getElementById: element,
  querySelector: () => element("conn-dot"),
  querySelectorAll(selector) {
    if (selectorNodes.has(selector)) return selectorNodes.get(selector);
    if (selector !== "#replay-speeds [data-speed]") return [];
    // 节点要像真 DOM 一样跨调用保持同一批：`updateReplayBar` 每帧都会按同一个
    // 选择器去同步高亮，若每次都换新节点，绑好的处理器就被换掉了。
    return [0.5, 1, 2, 4].map(speedNode);
  },
  addEventListener(type, fn) {
    documentHandlers[type] = fn;
  },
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
// 每个实例记一份自己的网络动作：回放模式"不碰实时接口"这条验收只能靠它证明。
function makeCalls() {
  return { fetch: [], ws: 0, wsUrls: [] };
}

// 每个实例带一份自己的 `location.search`：`?game=` 与 `?mask=1` 是页面级的
// 初始化行为，只能在建实例时观察，事后改不了。
function makeApi(search, token, respond) {
  const windowStub = token === null ? {} : { ADMIN_TOKEN: token || "test-token" };
  const storageStub = makeStorage();
  const calls = makeCalls();
  // 永不 resolve：页面启动时会 `refresh()` 一次，那份响应会把 `view` 改回
  // "没有对局"，地址参数的效果就被冲掉了。悬着它，`view` 停在初始化那一刻。
  // `respond(url)` 给出响应体就 resolve；返回 undefined 就永远悬着——后者让
  // `view` 停在初始化那一刻，前者用来测试"进入回放"这类需要真响应的路径。
  const fetchStub = (url) => {
    calls.fetch.push(String(url));
    const body = respond ? respond(String(url)) : undefined;
    if (body === undefined) return new Promise(() => {});
    // `{status, statusText}` 用来演失败响应：403 的文案与"没录过"必须能分得开。
    if (body !== null && typeof body === "object" && typeof body.status === "number") {
      return Promise.resolve({
        ok: false,
        status: body.status,
        statusText: body.statusText || "",
        json: async () => ({}),
      });
    }
    return Promise.resolve({ ok: true, status: 200, json: async () => body });
  };
  class WebSocketStub {
    constructor(url) {
      calls.ws += 1;
      calls.wsUrls.push(String(url));
    }

    addEventListener() {}
  }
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
      frameIndexAt, clockText, replayDuration, nowMs, applyReplayFrame, player,
      stepReplay, updateReplayBar, seekTo, rememberReplayLink, syncToggles, tick,
      view,
    };`,
  );
  const built = sandbox(
    documentStub,
    windowStub,
    locationStub,
    historyStub,
    storageStub,
    fetchStub,
    WebSocketStub,
    () => {},
    () => {},
  );
  built.written = written;
  built.storage = storageStub;
  built.calls = calls;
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

// ── 21. 回放：游标 → 帧、虚拟时钟、不污染地址栏 ──
//
// 回放不是另一套渲染，它是把同一个信封按时间轴喂给 `applyGames`。真正的风险
// 在两侧：游标找错帧（播出来是上一手），以及回放帧改写地址栏（把"实时看这一桌"
// 的链接换成了录制里的某一手）。
const FRAMES = [
  { t: 0, seq: 1, state: { phase: "waiting", players: ["A", "B"] } },
  { t: 500, seq: 2, state: { phase: "bidding", players: ["A", "B"], current_turn: 0 } },
  { t: 2000, seq: 3, state: { phase: "bidding", players: ["A", "B"], current_turn: 1 } },
];

check("游标在第一帧之前给第一帧", api.frameIndexAt(FRAMES, -5) === 0);
check("游标正好落在帧上", api.frameIndexAt(FRAMES, 500) === 1);
check("游标在两帧之间给前一帧", api.frameIndexAt(FRAMES, 1_999) === 1, String(api.frameIndexAt(FRAMES, 1_999)));
check("游标在最后一帧之后给最后一帧", api.frameIndexAt(FRAMES, 99_999) === 2);
check("没有帧时返回 -1", api.frameIndexAt([], 0) === -1);
check("空游标按 0 算", api.frameIndexAt(FRAMES, undefined) === 0);

check("时长格式化", api.clockText(0) === "0:00" && api.clockText(65_000) === "1:05", api.clockText(65_000));
check("负的时长不显示成负数", api.clockText(-1) === "0:00", api.clockText(-1));

// 虚拟时钟：回放里"现在"由游标决定，否则"已经过"显示的是录制到现在多久
const replayer = makeApi("");
replayer.player.id = "abc12345";
replayer.player.meta = { session_id: "abc12345", started_at_unix_ms: 1_700_000_000_000, game_type: "g", display_name: "G" };
replayer.player.frames = FRAMES;
replayer.player.cursor = 500;
check("回放的现在是锚点加游标", replayer.nowMs() === 1_700_000_000_500, String(replayer.nowMs()));
check("回放时长取最后一帧", replayer.replayDuration() === 2000, String(replayer.replayDuration()));
replayer.player.id = null;
check("实时模式用墙钟", Math.abs(replayer.nowMs() - Date.now()) < 1_000);

// 喂一帧：舞台显示的是那一帧的状态
replayer.player.id = "abc12345";
replayer.player.cursor = 2_000;
replayer.player.index = -1;
replayer.applyReplayFrame(true);
const replayedStage = elements.get("stage").innerHTML;
check("回放渲染的是游标所在那一帧", replayedStage.includes("轮到 B") || replayedStage.includes("bidding"), replayedStage.slice(0, 200));
check("回放舞台带开局时刻", replayedStage.includes("data-elapsed="), replayedStage.slice(0, 200));

// 遮挡开关在回放里同样生效：录制文件含全部秘密，那是最该遮的场景
const maskFrames = [
  {
    t: 0,
    seq: 1,
    state: {
      phase: "bidding",
      players: ["A", "B"],
      alive: [true, true],
      all_dice: [[1, 2], [3, 4]],
      current_turn: 0,
      current_call: null,
      call_history: [],
    },
  },
];
const maskedReplay = makeApi("?replay=mask0001&mask=1");
maskedReplay.player.id = "mask0001";
maskedReplay.player.meta = { session_id: "mask0001", started_at_unix_ms: 1_700_000_000_000, game_type: "dice", display_name: "D" };
maskedReplay.player.frames = maskFrames;
maskedReplay.player.cursor = 0;
maskedReplay.applyReplayFrame(true);
const maskedReplayStage = elements.get("stage").innerHTML;
check("回放里遮挡同样生效：骰面不出现", !maskedReplayStage.includes('class="die"'), maskedReplayStage.slice(0, 300));
check("回放里遮挡后仍画牌背", maskedReplayStage.includes("card back"), maskedReplayStage.slice(0, 300));

// 回放帧不许改写地址栏：`?game=` 是"实时看这一桌"的链接
const before = replayer.written.length;
replayer.rememberSelection("abc12345");
check("回放不写地址栏", replayer.written.length === before, replayer.written.join(" | "));

// ── 22. 回放模式不碰实时接口 ──
//
// 这条是验收项，也是"回放只是另一个数据源"的全部意义：实时链路（列表 + WS）
// 与录制链路互不干扰。把 `refresh(); connect();` 塞回回放入口，原先的断言
// 曾经全绿——因为桩不记网络动作。
const liveBoot = makeApi("");
check(
  "实时模式确实会拉列表",
  liveBoot.calls.fetch.some((url) => url.includes("/api/v1/admin/games")),
  liveBoot.calls.fetch.join(" | "),
);
check("实时模式会连 WS", liveBoot.calls.ws === 1, String(liveBoot.calls.ws));

const listBoot = makeApi("?replay=list");
check(
  "录制列表模式读的是集合而不是某一条",
  listBoot.calls.fetch.length === 1 &&
    listBoot.calls.fetch[0].endsWith("/api/v1/admin/replays") &&
    !listBoot.calls.fetch[0].includes("/replays/list"),
  listBoot.calls.fetch.join(" | "),
);
check("录制列表模式不连 WS、不拉实时列表", listBoot.calls.ws === 0, String(listBoot.calls.ws));

const replayBoot = makeApi("?replay=abc12345");
check(
  "回放模式不拉实时列表",
  !replayBoot.calls.fetch.some((url) => url.includes("/api/v1/admin/games")),
  replayBoot.calls.fetch.join(" | "),
);
check("回放模式不连 WS", replayBoot.calls.ws === 0, String(replayBoot.calls.ws));
check(
  "回放模式读的是录制接口",
  replayBoot.calls.fetch.some((url) => url.includes("/api/v1/admin/replays/abc12345")),
  replayBoot.calls.fetch.join(" | "),
);

// ── 23. 播放循环：推进量、倍速、播完即停、控制条文本 ──
//
// 验收写的是"播放 / 暂停 / 倍速 / 进度条可用"。把 `* player.speed` 删掉，
// 倍速就静默失效——而这四件事以前一条断言都没有。
const driving = makeApi("");
driving.player.id = "drive001";
driving.player.meta = { session_id: "drive001", started_at_unix_ms: 1_700_000_000_000, game_type: "g", display_name: "G" };
driving.player.frames = [
  { t: 0, seq: 1, state: { phase: "waiting" } },
  { t: 2_000, seq: 2, state: { phase: "bidding" } },
  { t: 4_000, seq: 3, state: { phase: "finished" } },
];
driving.player.cursor = 0;
driving.player.playing = true;
driving.player.speed = 2;
driving.stepReplay();
check("一步推进 100ms × 倍速", driving.player.cursor === 200, String(driving.player.cursor));
driving.stepReplay();
check("连推两步", driving.player.cursor === 400, String(driving.player.cursor));

driving.player.speed = 1;
driving.player.cursor = 3_950;
driving.stepReplay();
check("播到末帧就停在末尾", driving.player.cursor === 4_000, String(driving.player.cursor));
check("播完自动暂停", driving.player.playing === false);
driving.player.cursor = 500;
driving.stepReplay();
check("暂停时一步不动", driving.player.cursor === 500, String(driving.player.cursor));

driving.player.cursor = 2_000;
driving.updateReplayBar();
check(
  "控制条显示游标与总时长",
  elements.get("replay-time").textContent === "0:02 / 0:04",
  elements.get("replay-time").textContent,
);
check("暂停时按钮写「播放」", elements.get("replay-toggle").textContent === "播放", elements.get("replay-toggle").textContent);
driving.player.playing = true;
driving.updateReplayBar();
check("播放时按钮写「暂停」", elements.get("replay-toggle").textContent === "暂停", elements.get("replay-toggle").textContent);

// 没有帧时不显示控制条（`?replay=list` 那种"还没选"的状态）
driving.player.frames = [];
driving.updateReplayBar();
check("没有帧时收起控制条", elements.get("replay-bar").hidden === true);

// ── 24. 进度条：拖动真的换帧，且控件显示当前游标 ──
//
// "进度条可用"是验收项，而监听器在桩里点不到——所以拖动逻辑抽成了 `seekTo`。
// 从前只断言了时间文本，把"设游标"那行删掉整套仍然全绿。
const seeking = makeApi("");
seeking.player.id = "seek0001";
seeking.player.meta = { session_id: "seek0001", started_at_unix_ms: 1_700_000_000_000, game_type: "g", display_name: "G" };
seeking.player.frames = [
  { t: 0, seq: 1, state: { phase: "waiting" } },
  { t: 1_000, seq: 2, state: { phase: "bidding", players: ["A", "B"], current_turn: 0 } },
  { t: 2_000, seq: 3, state: { phase: "finished" } },
];
seeking.player.cursor = 0;
seeking.player.index = -1;
seeking.seekTo(1_500);
check("拖到 1500ms，游标停在 1500", seeking.player.cursor === 1_500, String(seeking.player.cursor));
check("拖到 1500ms，画的是第 2 帧", seeking.player.index === 1, String(seeking.player.index));
check(
  "进度条的最大值与当前值跟着游标走",
  elements.get("replay-seek").max === "2000" && elements.get("replay-seek").value === "1500",
  `${elements.get("replay-seek").max} / ${elements.get("replay-seek").value}`,
);
seeking.seekTo("not-a-number");
check("非法输入按 0 处理，不把游标弄成 NaN", seeking.player.cursor === 0, String(seeking.player.cursor));

// 从列表点进某一条之后，地址栏要能直接分享
const sharing = makeApi("?replay=list&token=t");
sharing.player.id = "share001";
sharing.player.frames = [{ t: 0, seq: 1, state: {} }];
sharing.player.cursor = 0;
sharing.rememberReplayLink("share001");
check(
  "回放地址回写成 ?replay=<id> 且不带 token",
  sharing.written.some((url) => url.includes("replay=share001") && !url.includes("token") && !url.includes("replay=list")),
  sharing.written.join(" | "),
);
check("录制列表本身不写回地址", (() => {
  const before = sharing.written.length;
  sharing.rememberReplayLink("list");
  return sharing.written.length === before;
})());

// ── 25. 虚拟时钟真的驱动了屏幕上的文案 ──
//
// `nowMs()` 单点测过不代表页面用它：把 `stageHead` 里的 `nowMs()` 换回
// `Date.now()`，"已经过"会变成"录制到现在多久"，而其它断言照样全绿。
const clocked = makeApi("");
clocked.player.id = "clock001";
clocked.player.meta = { session_id: "clock001", started_at_unix_ms: 1_700_000_000_000, game_type: "g", display_name: "G" };
clocked.player.frames = [
  { t: 0, seq: 1, state: { phase: "waiting" } },
  { t: 2_000, seq: 2, state: { phase: "bidding", players: ["A", "B"], current_turn: 0 } },
];
clocked.player.cursor = 0;
clocked.player.index = -1;
// 先落在第一帧，再跳到第二帧：`observe()` 只在"看到状态变了"之后才记时刻，
// 第一帧只有 firstSeen。
clocked.seekTo(0);
clocked.seekTo(2_000);
const clockedStage = elements.get("stage").innerHTML;
check("已经过按游标算，不是按墙钟", clockedStage.includes("已经过 2 秒"), clockedStage.slice(0, 300));
check(
  "「N 秒前有动作」的时间戳同样是虚拟时间",
  clockedStage.includes('data-ago="1700000002000"'),
  clockedStage.slice(0, 300),
);

// 遮挡状态要带进「回放 / 返回实时」这个链接：否则遮挡态点过去，
// 新页面把 mask 丢了，录制里的牌面直接摊开。
const hrefs = makeApi("?mask=1");
hrefs.player.id = null;
hrefs.player.frames = [];
hrefs.syncToggles();
check(
  "实时页在遮挡态下，「回放」链接带着 mask=1",
  elements.get("open-replays").getAttribute("href") === "?replay=list&mask=1",
  elements.get("open-replays").getAttribute("href"),
);
hrefs.player.id = "x";
hrefs.syncToggles();
check(
  "回放页在遮挡态下，「返回实时」链接带着 mask=1",
  elements.get("open-replays").getAttribute("href") === "?mask=1",
  elements.get("open-replays").getAttribute("href"),
);

// ── 26. 从链接进入一条录制：注入、自动播放、地址回写 ──
//
// 这是 `?replay=<id>` 的主路径。桩原先让 fetch 永不 resolve，于是整段
// `enterReplay` 都没被跑过——删掉 `player.meta = body.meta` 也照样全绿。
function flush() {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

(async () => {
  const REPLAY = {
    meta: {
      session_id: "abc12345",
      started_at_unix_ms: 1_700_000_000_000,
      game_type: "guess_number",
      display_name: "猜数字",
    },
    frames: [
      { t: 0, seq: 1, state: { status: "in_progress", min: 1, max: 100 } },
      { t: 2_000, seq: 2, state: { status: "won", min: 1, max: 100, ended_at_ms: 2_000 } },
    ],
  };
  // 起手带一个已经失效的 `game=`：进入回放后它必须被清掉，否则刷新一次
  // 会被当成"钉住了某局"，永远回不到实时。
  const entering = makeApi("?replay=abc12345&game=stale0001", undefined, (url) => {
    if (url.endsWith("/api/v1/admin/replays/abc12345")) return REPLAY;
    if (url.endsWith("/api/v1/admin/replays")) {
      return {
        recording: true,
        replays: [{
          id: "abc12345",
          game_type: "guess_number",
          display_name: "猜数字",
          started_at_unix_ms: 1_700_000_000_000,
          frame_count: 2,
          duration_ms: 2_000,
        }],
      };
    }
    return undefined;
  });
  await flush();

  check("进入回放后注入了 meta", entering.player.meta !== null && entering.player.meta.session_id === "abc12345");
  check("进入回放后注入了帧", entering.player.frames.length === 2, String(entering.player.frames.length));
  check("进入回放后自动播放", entering.player.playing === true);
  check("进入回放后落在第一帧", entering.player.index === 0, String(entering.player.index));
  check("舞台画出第一帧", elements.get("stage").innerHTML.includes("1–100"), elements.get("stage").innerHTML.slice(0, 200));
  check("控制条给出总时长", elements.get("replay-time").textContent === "0:00 / 0:02", elements.get("replay-time").textContent);
  const lastWrite = entering.written[entering.written.length - 1] || "";
  check(
    "地址回写成 ?replay=<id>，顺手清掉失效的 game",
    lastWrite === "/admin?replay=abc12345" &&
      !entering.written.some((url) => url.includes("game=")),
    entering.written.join(" | "),
  );
  check("左栏列出这条录制", elements.get("rail-list").innerHTML.includes("abc12345"));
  check("进入回放后左栏标题是「录制列表」", elements.get("rail-title").textContent === "录制列表", elements.get("rail-title").textContent);
  check("左栏计数是录制条数而不是在播局数", elements.get("rail-count").textContent === "1 条", elements.get("rail-count").textContent);
  check("回放入口变成「返回实时」", elements.get("open-replays").textContent === "返回实时");

  // 回放里切遮挡：地址必须跟着写。只写 `?replay=` 不写 `mask=1`，刷新回来就是
  // 不遮挡的，把地址贴出去，对方拿到的是摊开的底牌与骰面。
  const maskToggle = elements.get("toggle-secrets");
  check("遮挡开关挂着点击处理器", typeof maskToggle.handlers.click === "function");
  maskToggle.handlers.click();
  await flush();
  check(
    "回放里切遮挡会改写地址（带上 mask=1）",
    entering.written[entering.written.length - 1] === "/admin?replay=abc12345&mask=1",
    entering.written.join(" | "),
  );
  maskToggle.handlers.click();
  check(
    "再切回来会去掉 mask",
    entering.written[entering.written.length - 1] === "/admin?replay=abc12345",
    entering.written.join(" | "),
  );

  // 读列表失败时，左栏必须说"读失败"，而不是被空态盖成"还没有录制"——
  // `enterReplay` 在 `loadReplayList` 之后还会重画一次左栏，错误当场写进
  // DOM 就会被冲掉，于是 403 表现成"一局都没录过"，让人去等一局而不是去要 token。
  const denied = makeApi("?replay=abc12345", undefined, (url) => {
    if (url.endsWith("/api/v1/admin/replays/abc12345")) return REPLAY;
    if (url.endsWith("/api/v1/admin/replays")) return { status: 403, statusText: "Forbidden" };
    return undefined;
  });
  await flush();
  const deniedRail = elements.get("rail-list").innerHTML;
  check("列表读失败时左栏说失败，不说「还没有录制」", deniedRail.includes("读取录制列表失败"), deniedRail.slice(0, 200));
  check("失败文案带着原因（403 而不是空白）", deniedRail.includes("403"), deniedRail.slice(0, 200));
  check("列表读失败也不影响舞台播帧", elements.get("stage").innerHTML.includes("1–100"));

  // 回放的失败文案不能复用实时那句"读不到对局列表"：这屏根本没请求过对局，
  // 说成列表会把人送去查错接口。
  const missing = makeApi("?replay=gone0001", undefined, (url) => (url.endsWith("/api/v1/admin/replays/gone0001")
    ? { status: 404, statusText: "Not Found" }
    : undefined));
  await flush();
  const missingStage = elements.get("stage").innerHTML;
  check("读不到某条录制时说的是录制", missingStage.includes("读不到这条录制"), missingStage.slice(0, 200));
  check("不把回放失败说成对局列表", !missingStage.includes("对局列表"), missingStage.slice(0, 200));

  const listDown = makeApi("?replay=list", undefined, (url) => (url.endsWith("/api/v1/admin/replays")
    ? { status: 403, statusText: "Forbidden" }
    : undefined));
  await flush();
  const listDownStage = elements.get("stage").innerHTML;
  check("录制列表读不到时舞台说的是列表", listDownStage.includes("读取录制列表失败"), listDownStage.slice(0, 200));
  check("列表失败时舞台不再劝人「选一条录制」", !listDownStage.includes("选一条录制"), listDownStage.slice(0, 200));

  // `?replay=list` 是把左栏当"录制清单"用。这条断言钉住"清单来自录制接口"：
  // 从前左栏画什么全靠 `player.id` 分流，改错了也看不出来。
  const listing = makeApi("?replay=list", undefined, (url) => (url.endsWith("/api/v1/admin/replays")
    ? {
      recording: true,
      replays: [{
        id: "cat00001",
        game_type: "liars_dice",
        display_name: "大话骰",
        started_at_unix_ms: 1_700_000_000_000,
        frame_count: 7,
        duration_ms: 9_000,
      }],
    }
    : undefined));
  await flush();
  const listingRail = elements.get("rail-list").innerHTML;
  check("录制列表模式把录制画进左栏", listingRail.includes("cat00001"), listingRail.slice(0, 200));
  check("录制列表模式不画实时空态", !listingRail.includes("还没有对局"), listingRail.slice(0, 200));

  // 点卡片就进这一条：监听器挂在 `renderReplayRail` 里，桩不返回节点时
  // 整段路由（点 → `enterReplay` → 读详情）从未被执行。
  const card = railNodes.get("cat00001");
  check("左栏卡片挂着点击处理器", card != null && typeof card.handlers.click === "function");
  if (card != null && typeof card.handlers.click === "function") {
    card.handlers.click();
  }
  check("点一条录制就切到它", listing.player.id === "cat00001", String(listing.player.id));
  check(
    "点一条录制会去读它的详情",
    listing.calls.fetch.some((url) => url.endsWith("/api/v1/admin/replays/cat00001")),
    listing.calls.fetch.join(" | "),
  );

  // ── 控制条的三处接线 ──
  //
  // 只测 `stepReplay` / `seekTo` 的函数体是不够的：监听器才是"按钮能用"的载体，
  // 选择器写错、`dataset.speed` 拼错、忘了翻 `playing`，函数层照样全对。
  const wiring = makeApi("");
  wiring.player.id = "wire0001";
  wiring.player.meta = { session_id: "wire0001", started_at_unix_ms: 1_700_000_000_000, game_type: "g", display_name: "G" };
  wiring.player.frames = [
    { t: 0, seq: 1, state: { phase: "waiting" } },
    { t: 2_000, seq: 2, state: { phase: "finished" } },
  ];
  wiring.player.cursor = 1_000;
  wiring.player.index = 0;
  wiring.player.playing = false;

  const toggleBtn = elements.get("replay-toggle");
  check("播放按钮挂着点击处理器", typeof toggleBtn.handlers.click === "function");
  toggleBtn.handlers.click();
  check("点「播放」真的开始播", wiring.player.playing === true, String(wiring.player.playing));
  toggleBtn.handlers.click();
  check("再点一次是暂停", wiring.player.playing === false, String(wiring.player.playing));

  wiring.player.cursor = 2_000;
  toggleBtn.handlers.click();
  check(
    "播到末尾再点播放会从头重播",
    wiring.player.playing === true && wiring.player.cursor === 0,
    `${wiring.player.playing} / ${wiring.player.cursor}`,
  );

  const seekBar = elements.get("replay-seek");
  check("进度条挂着 input 处理器", typeof seekBar.handlers.input === "function");
  wiring.player.playing = true;
  seekBar.handlers.input({ target: { value: "1500" } });
  check("拖进度条把游标搬到目标毫秒", wiring.player.cursor === 1_500, String(wiring.player.cursor));
  check(
    "拖动时播放先停下来，不跟手指抢位置",
    wiring.player.playing === false,
    String(wiring.player.playing),
  );

  const doubleSpeed = speedNodes.get(2);
  check("倍速按钮被绑上了 handler", doubleSpeed != null && typeof doubleSpeed.handlers.click === "function");
  if (doubleSpeed != null) doubleSpeed.handlers.click();
  check("点 2× 真的换倍速", wiring.player.speed === 2, String(wiring.player.speed));

  // 切回标签页：实时该刷新，回放不该拉实时列表（拉了就会把回放舞台换成
  // 正在打的那一桌，"回放不发起 /games 请求"这条验收当场破）。
  const visLive = makeApi("", undefined, (url) => (url.endsWith("/api/v1/admin/games")
    ? { games: [], process_started_at: 1_700_000_000_000 }
    : undefined));
  await flush();
  const liveFetches = visLive.calls.fetch.length;
  check("visibilitychange 挂着监听器", typeof documentHandlers.visibilitychange === "function");
  if (typeof documentHandlers.visibilitychange === "function") documentHandlers.visibilitychange();
  check(
    "实时模式切回标签页会刷新",
    visLive.calls.fetch.length > liveFetches,
    visLive.calls.fetch.join(" | "),
  );

  const visReplay = makeApi("", undefined, (url) => (url.endsWith("/api/v1/admin/games")
    ? { games: [], process_started_at: 1_700_000_000_000 }
    : undefined));
  await flush();
  visReplay.player.id = "vis00001";
  visReplay.player.frames = [{ t: 0, seq: 1, state: {} }];
  const replayFetches = visReplay.calls.fetch.slice();
  if (typeof documentHandlers.visibilitychange === "function") documentHandlers.visibilitychange();
  check(
    "回放模式切回标签页不拉实时列表",
    visReplay.calls.fetch.length === replayFetches.length,
    visReplay.calls.fetch.join(" | "),
  );

  // `tick` 每秒跑一次，把屏幕上的时间文案改掉。它必须走 `nowMs()`：回放里
  // 用墙钟算，"已经过 45 秒"一秒后就会跳成"已经过 3 天"。
  const ticking = makeApi("");
  ticking.player.id = "tick0001";
  ticking.player.meta = {
    session_id: "tick0001",
    started_at_unix_ms: 1_700_000_000_000,
    game_type: "g",
    display_name: "G",
  };
  ticking.player.frames = [
    { t: 0, seq: 1, state: {} },
    { t: 60_000, seq: 2, state: {} },
  ];
  ticking.player.cursor = 45_000;
  const agoNode = { dataset: { ago: String(1_700_000_000_000 + 30_000) }, textContent: "" };
  const elapsedNode = { dataset: { elapsed: String(1_700_000_000_000) }, textContent: "" };
  selectorNodes.set("[data-ago]", [agoNode]);
  selectorNodes.set("[data-elapsed]", [elapsedNode]);
  ticking.tick();
  check("回放里「N 秒前」按播放游标算", agoNode.textContent === "15 秒前", agoNode.textContent);
  check("回放里「已经过」按播放游标算", elapsedNode.textContent === "已经过 45 秒", elapsedNode.textContent);
  selectorNodes.delete("[data-ago]");
  selectorNodes.delete("[data-elapsed]");

  // 回放的空态与连接指示：`?replay=list` 里点「上帝视角」会重画舞台，
  // 从前这里落进实时的"让 Agent 连上来开一局"，把真正的失败原因盖掉。
  const listMask = makeApi("?replay=list", undefined, (url) => (url.endsWith("/api/v1/admin/replays")
    ? { recording: true, replays: [] }
    : undefined));
  await flush();
  check("回放的空态是「选一条录制」", elements.get("stage").innerHTML.includes("选一条录制"));
  check("连接指示变成「回放中」", elements.get("conn-text").textContent === "回放中", elements.get("conn-text").textContent);
  elements.get("toggle-secrets").handlers.click();
  const listAfterToggle = elements.get("stage").innerHTML;
  check("回放里切遮挡不会把舞台换成实时空态", !listAfterToggle.includes("让 Agent 连上来开一局"), listAfterToggle.slice(0, 200));
  check("回放里切遮挡后仍是回放空态", listAfterToggle.includes("选一条录制"), listAfterToggle.slice(0, 200));

  // 有 meta 但没有帧：说的是"没有帧"，不是"选一条录制"。
  const empty = makeApi("?replay=empty001", undefined, (url) => (url.endsWith("/api/v1/admin/replays/empty001")
    ? { meta: { session_id: "empty001", started_at_unix_ms: 1, game_type: "g", display_name: "G" }, frames: [] }
    : undefined));
  await flush();
  check("空录制说的是「没有帧」", elements.get("stage").innerHTML.includes("没有帧"), elements.get("stage").innerHTML.slice(0, 200));

  // 没有凭证：回放也要 token，文案不能指向实时那一套。
  const noToken = makeApi("?replay=abc12345", null, (url) => (url.endsWith("/api/v1/admin/replays/abc12345")
    ? { status: 403, statusText: "Forbidden" }
    : undefined));
  await flush();
  const noTokenStage = elements.get("stage").innerHTML;
  check("没有凭证时回放说的是凭证", noTokenStage.includes("还没有凭证"), noTokenStage.slice(0, 200));
  check("凭证提示不指向实时列表", !noTokenStage.includes("才能拉到对局"), noTokenStage.slice(0, 200));

  console.log(failures === 0 ? "\nALL PASS" : `\n${failures} FAILURES`);
  process.exit(failures === 0 ? 0 : 1);
})();
