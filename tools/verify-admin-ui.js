// 观战页面的逻辑校验。
//
// 为什么需要这个脚本：`admin.html` 的 JS 没法用 `cargo test` 覆盖——它是
// 字符串资产，Rust 侧只能断言"文件里有没有某段文本"（见 `admin.rs` 的那几条
// 单元测试）。但页面真正做的事都必须验证：
//
// 1. **转义**：玩家名、叫数留言、引擎日志文案直接来自 Agent，注入等于泄露
//    `target` / `hole_cards` / `all_dice`。
// 2. **状态归类**：不靠硬编码的阶段名表，只看"有没有结束标记"。
// 3. **按结构摆桌**：德州那种"带筹码的座位 + 公共牌 + 底池"、大话骰那种
//    "名字数组 + 骰面 + 叫数"、猜数字那种"没有座位只有进度"——三种形状都要
//    摆得出来，而页面里没有一处游戏名。
// 4. **秘密开关**：关掉上帝视角后底牌、骰面、目标值不能出现在任何一处（包括原始
//    JSON）。公共牌与上一手摊牌不遮——那是引擎已放进 `public_view` 的数据。
// 5. **大厅场景**：座位怎么摆、空位怎么画、镜头朝谁、入场动画收在 1 —— 这些都是
//    纯函数（`buildScene`）的输出，在没有 GPU 的环境里也能验。
//
// 做法：把模板里的 `<script>` 抽出来，塞进一个最小 DOM 桩里执行，直接调它的
// 纯函数（`esc` / `isFinished` / `buildScene` / `railSummary`…）。这比"用无头
// 浏览器点一遍"轻得多，且不需要装任何依赖。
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
// 只提供页面用到的那些成员。够让渲染函数跑起来，又不会真的发起网络请求，
// 也不会真的去要一块 GPU（`navigator.gpu` 缺席 → 页面应当自己退到 Canvas2D）。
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

// 2D 画布上下文桩。
//
// 大厅的降级后端（Canvas2D）会真的往画布上画：每个 item 一套 save/restore。
// 桩把调用记下来但不断言——"画了几笔"不是契约，"画了什么"由场景断言管。
function makeContext2d() {
  const calls = [];
  const record = (name) => (...args) => {
    calls.push([name, ...args]);
  };
  const gradient = { addColorStop() {} };
  const ctx = {
    calls,
    save: record("save"),
    restore: record("restore"),
    beginPath: record("beginPath"),
    closePath: record("closePath"),
    moveTo: record("moveTo"),
    lineTo: record("lineTo"),
    quadraticCurveTo: record("quadraticCurveTo"),
    arc: record("arc"),
    ellipse: record("ellipse"),
    rect: record("rect"),
    fill: record("fill"),
    stroke: record("stroke"),
    clip: record("clip"),
    fillRect: record("fillRect"),
    clearRect: record("clearRect"),
    drawImage: record("drawImage"),
    fillText: record("fillText"),
    setTransform: record("setTransform"),
    translate: record("translate"),
    scale: record("scale"),
    setLineDash: record("setLineDash"),
    createRadialGradient: () => gradient,
    createLinearGradient: () => gradient,
    measureText: (text) => ({ width: String(text ?? "").length * 7 }),
  };
  // `fillStyle` 是普通属性赋值，不记下来就断言不了"红桃画成红色"：牌面全涂成
  // 黑色时，调用过 `fillText` 仍然为真。
  let fillStyle = "";
  Object.defineProperty(ctx, "fillStyle", {
    get: () => fillStyle,
    set: (value) => {
      fillStyle = value;
      calls.push(["fillStyle", value]);
    },
  });
  return ctx;
}

function makeCanvas() {
  const ctx = makeContext2d();
  // 一块画布只能取到一种上下文：已经取过 `webgpu` 的画布再要 `2d` 会得到
  // null。桩不能对什么上下文都点头——否则"退回时换一块新画布"那条接线
  // (`switchToCpuCanvas`) 改回复用老画布也能照样全绿。
  let kind = null;
  let webgpuContext = null;
  const canvas = {
    width: 800,
    height: 400,
    attributes: {},
    getContext(wanted) {
      if (wanted === "2d") {
        if (kind != null && kind !== "2d") return null;
        kind = "2d";
        return ctx;
      }
      if (wanted === "webgpu") {
        if (kind != null && kind !== "webgpu") return null;
        kind = "webgpu";
        if (webgpuContext == null) {
          webgpuContext = {
            configuredWith: null,
            configure(options) {
              webgpuContext.configuredWith = options;
            },
            getCurrentTexture: () => ({ createView: () => ({}) }),
          };
        }
        return webgpuContext;
      }
      return null;
    },
    getBoundingClientRect: () => ({ width: 800, height: 400, left: 0, top: 0 }),
    addEventListener() {},
    setAttribute(name, value) {
      canvas.attributes[name] = String(value);
    },
    getAttribute(name) {
      return Object.hasOwn(canvas.attributes, name) ? canvas.attributes[name] : null;
    },
  };
  return canvas;
}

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
    const node = {
      id,
      innerHTML: "",
      textContent: "",
      hidden: false,
      style: {},
      dataset: {},
      className: "",
      classList: {
        add() {},
        remove() {},
        toggle() {},
      },
      attributes: {},
      // 元素上的处理器也记下来：遮挡开关、跟随开关都只挂在 `click` 上，
      // 桩若吞掉它们，"点了会怎样"就永远测不到。
      handlers: {},
      addEventListener(type, fn) {
        node.handlers[type] = fn;
      },
      setAttribute(name, value) {
        node.attributes[name] = String(value);
      },
      getAttribute(name) {
        return Object.hasOwn(node.attributes, name) ? node.attributes[name] : null;
      },
      querySelectorAll(selector) {
        if (selector !== "[data-replay]") return [];
        return [...String(node.innerHTML).matchAll(/data-replay="([^"]+)"/g)].map((match) => {
          const card = {
            dataset: { replay: match[1] },
            handlers: {},
            classList: { add() {}, remove() {}, toggle() {} },
            addEventListener(type, fn) {
              card.handlers[type] = fn;
            },
          };
          railNodes.set(match[1], card);
          return card;
        });
      },
      offsetWidth: 0,
    };
    if (id === "venue-canvas") Object.assign(node, makeCanvas());
    elements.set(id, node);
  }
  return elements.get(id);
}

const documentStub = {
  documentElement: { style: {}, className: "" },
  getElementById: element,
  createElement: (tag) => (tag === "canvas" ? makeCanvas() : element(`created-${tag}`)),
  querySelector(selector) {
    if (selector === ".topbar-stats") return element("topbar-stats");
    if (selector === "#conn .dot") return element("conn-dot");
    return element(selector);
  },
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
function makeApi(search, token, respond, options = {}) {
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
  // 大厅的头像走 `<img>` + `createImageBitmap`。默认让加载失败——页面的兜底是
  // "首字母章"，而"一枚坏图不该把整张桌子弄空"正是要验的东西。
  // `options.image = "ok"` 时改为加载成功，`createImageBitmap` 返回哨兵位图：
  // 成功路径要能证明真的画了 `drawImage`，而不是永远停在兜底上。
  const imageOk = options.image === "ok";
  const bitmap = options.bitmap ?? { sentinel: "bitmap" };
  const createBitmap = options.createImageBitmap ?? (async () => (imageOk ? bitmap : null));
  class ImageStub {
    constructor() {
      this.listeners = {};
      this.decoding = "sync";
    }

    addEventListener(type, fn) {
      this.listeners[type] = fn;
    }

    set src(_value) {
      setTimeout(() => {
        const type = imageOk ? "load" : "error";
        if (typeof this.listeners[type] === "function") this.listeners[type]();
      }, 0);
    }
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
    "Image",
    "createImageBitmap",
    "navigator",
    "getComputedStyle",
    "requestAnimationFrame",
    "setInterval",
    "setTimeout",
    `${js}\nreturn {
      esc, isFinished, phaseOf, seatsOf, feedOf, metricsOf, secretOf, secretCount,
      cardParts, cardChip, richText, pipsOf,
      formatClock, formatSpan, calibrateClock,
      describeHistoryEvent, isChallengeEvent, isTimeoutEvent, bidText,
      rosterOf, seatCard, seatLabel, avatarUri, slotCount, requestedSlotCount, seatLayout, seatEntrance, sceneScale,
      VENUE_MAX_SLOTS,
      buildScene, sceneSignature, changeSignature, rosterAt, venueHead, detailHtml, renderLegend,
      railSummary, railItem, observe, sortGames, pickDefault, applyGames,
      renderBlank, renderReplayBlank, rememberSelection,
      frameIndexAt, clockText, replayDuration, nowMs, applyReplayFrame, enterReplay, player,
      stepReplay, updateReplayBar, seekTo, rememberReplayLink, syncToggles, tick,
      view, venue, paintCpu, paintScene, bakeAtlas, startGpu, switchToCpuCanvas, cameraUniform, instancesOf, drawGpu,
      animateCamera,
      setStartedAt: (value) => { processStartedAt = value; },
      setSecrets: (value) => { view.secrets = value; },
      setObserved: (id, record) => { view.observed.set(id, record); },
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
    ImageStub,
    createBitmap,
    // 默认没有 GPU：页面必须自己退到 Canvas2D，而不是白屏或抛错。
    options.navigator ?? { gpu: undefined },
    () => ({ getPropertyValue: () => "#17604f" }),
    options.raf ?? (() => 1),
    () => {},
    () => {},
  );
  built.written = written;
  built.storage = storageStub;
  built.calls = calls;
  built.bitmap = bitmap;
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

// ── 场景查询小工具 ──
const textsOf = (scene) => scene.items.filter((item) => item.kind === "text").map((item) => item.text);
const idsOf = (scene) => scene.items.map((item) => item.id);
const countId = (scene, id) => idsOf(scene).filter((value) => value === id).length;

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

// ── 4. 座位几何：椭圆均分、起点在正下方 ──
const ring = api.seatLayout(4);
check("四个座位", ring.length === 4);
check("座位不重合", new Set(ring.map((seat) => `${seat.x.toFixed(1)},${seat.y.toFixed(1)}`)).size === 4);
check("0 号座位在正下方", ring[0].x === 500, String(ring[0].x));
check("0 号座位偏下（离观众最近）", ring[0].y > 280, String(ring[0].y));
check("对角两座左右对称", Math.abs(ring[0].x + ring[2].x - 1000) < 0.001);
check("前排比后排略大", ring[0].scale > ring[1].scale, `${ring[0].scale} / ${ring[1].scale}`);
check("没有座位时不摆位", api.seatLayout(0).length === 0);

// 镜头推近（zoom 1.06 + 朝行动者偏移）之后，**每个座位都要还在画面里**。
// 这条是"整张桌子都在视野内"的直接证据：只测 `sceneScale` 只管住了整体比例，
// 管不住"相机推近把边上的座位挤出画布"。
function seatsInFrame(count) {
  const game = {
    session_id: "frame000",
    capacity: count,
    state: {
      phase: "bidding",
      current_turn: count - 1,
      players: Array.from({ length: count }, (_, index) => `P${index}`),
    },
  };
  const scene = api.buildScene(game);
  const half = { x: 500, y: 280 };
  return scene.seats.every((seat) => {
    const x = half.x + (seat.x - scene.camera.x) * scene.camera.zoom;
    const y = half.y + (seat.y - scene.camera.y) * scene.camera.zoom;
    // 座位卡往上占 60、往下占 65，左右各占 60（见 `buildScene` 里的尺寸），
    // 但**推近之后边上的座位仍能整块看到**才是设计意图，所以连边距一起算。
    return x > 60 && x < 940 && y > 40 && y < 520;
  });
}
for (const count of [1, 2, 3, 4, 5, 6, 7, 8]) {
  check(`${count} 个座位在推近之后都还在画面里`, seatsInFrame(count));
}

// 场景要**等比**缩放进画布：只按宽度算，宽屏窗口会把下方两个座位裁出画面。
// 设计分辨率 1000×560，所以比例是 min(w/1000, h/560)。
check("宽画布时由高度决定比例", api.sceneScale(2000, 400) === 400 / 560, String(api.sceneScale(2000, 400)));
check("瘦画布时由宽度决定比例", api.sceneScale(500, 5600) === 0.5, String(api.sceneScale(500, 5600)));
check("两个方向都够时取较小者", api.sceneScale(2000, 2000) === 2, String(api.sceneScale(2000, 2000)));
check("尺寸为 0 时不返回 0 或 NaN", api.sceneScale(0, 0) > 0, String(api.sceneScale(0, 0)));

// ── 5. 座位数：引擎自报的 capacity 决定画几个空位 ──
check("座位数取 capacity", api.slotCount({ state: { players: ["A"] }, capacity: 4 }) === 4);
check("没有 capacity 时按已入场人数", api.slotCount({ state: { players: ["A", "B"] } }) === 2);
check(
  "座位卡比 players 多时按座位卡",
  api.slotCount({ state: {}, capacity: 0, roster: [{ nickname: "A" }, { nickname: "B" }] }) === 2,
);
check("单人局没有座位", api.slotCount({ state: { guesses: [] } }) === 0);
check(
  "超大容量被显示上限截断",
  api.VENUE_MAX_SLOTS > 0
    && api.slotCount({ state: {}, capacity: 1_000_000 }) === api.VENUE_MAX_SLOTS
    && api.requestedSlotCount({ state: {}, capacity: 1_000_000 }) === 1_000_000,
);
check("超大席位请求不会展开百万座位", api.seatLayout(1_000_000).length === api.VENUE_MAX_SLOTS);
const hugeGame = {
  session_id: "hugecap1",
  capacity: 1_000_000,
  state: { phase: "waiting", players: [], current_turn: null },
};
const cappedScene = api.buildScene(hugeGame);
check(
  "超大容量场景有界且显示提示",
  cappedScene.slots === api.VENUE_MAX_SLOTS
    && cappedScene.slotsCapped === true
    && cappedScene.items.length < 10000
    && api.renderLegend(hugeGame, cappedScene).includes("容量超过显示上限"),
  `${cappedScene.slots} 席 / ${cappedScene.items.length} 项`,
);
check(
  "容量恰好顶到上限时不算超限",
  api.buildScene({ ...hugeGame, capacity: api.VENUE_MAX_SLOTS }).slotsCapped === false,
);

// ── 6. 入场动画：起点 0、终点正好 1 ──
check("刚入场是 0", api.seatEntrance(0, 0) === 0);
check("延迟未到时是 0", api.seatEntrance(100, 200) === 0);
check("动画结束正好是 1（不会永远差一点）", api.seatEntrance(420, 0) === 1, String(api.seatEntrance(420, 0)));
check("动画远超时长也是 1", api.seatEntrance(99_999, 0) === 1);
check("动画中点不回弹成负数", api.seatEntrance(210, 0) >= 0);

// ── 7. 桌游形态：带筹码的座位 + 公共牌 + 底池 + 摊牌 ──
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

const pokerScene = api.buildScene(poker);
const pokerIds = idsOf(pokerScene);
const pokerTexts = textsOf(pokerScene);
const handPlateOverlap = (scene) => {
  const plates = scene.items.filter((item) => item.kind === "rect" && item.id.startsWith("plate:"));
  const hands = scene.items.filter((item) =>
    item.kind === "die"
    || (item.kind === "card" && (item.id.startsWith("card:hand:") || item.id === "card:back")));
  let overlaps = 0;
  for (const hand of hands) {
    const w = hand.w ?? hand.r * 2;
    const h = hand.h ?? hand.r * 2;
    for (const plate of plates) {
      if (Math.abs(hand.x - plate.x) < (w + plate.w) / 2 - 0.01
        && Math.abs(hand.y - plate.y) < (h + plate.h) / 2 - 0.01) overlaps += 1;
    }
  }
  return overlaps;
};

check("大厅摆出三个座位", pokerScene.slots === 3 && pokerScene.seats.length === 3, `${pokerScene.slots}/${pokerScene.seats.length}`);
check("手牌不压住昵称牌与副行", handPlateOverlap(pokerScene) === 0, String(handPlateOverlap(pokerScene)));
check("公共牌画成牌面", pokerIds.includes("card:board:A♠") && pokerIds.includes("card:board:K♥"), pokerIds.join(","));
check("没发的公共牌补成空槽", countId(pokerScene, "board-slot") === 2, String(countId(pokerScene, "board-slot")));
// 边池拆分的文案（`主池 30 · 边池 1 4`）也要守住：只写总数，观战方看不出池子里
// 有几份、谁有资格分。只有主池的桌不画拆分，免得每张桌都多一行"主池 34"。
const singlePotTexts = textsOf(api.buildScene({
  ...poker,
  state: { ...poker.state, pots: [{ amount: 34, eligible: [0, 1, 2] }] },
}));
check(
  "底池写数字，多池时标出边池、单池不拆分",
  pokerTexts.includes("底池 34")
    && pokerTexts.includes("主池 30 · 边池 1 4")
    && !singlePotTexts.some((text) => text.includes("主池")),
  pokerTexts.join(" | "),
);
// 座位副行是**一句**话（筹码 · 下注 · 张数 · 最近动作），不是四个独立元素：
// 同一行的信息读起来该是一句。
check(
  "座位副行写筹码、下注与最近动作",
  pokerTexts.some((text) => text.includes("180") && text.includes("注 8") && text.includes("跟注 8")),
  pokerTexts.join(" | "),
);
check(
  "庄家标在 dealer 那座",
  pokerTexts.some((text) => text.split(" ").includes("庄")),
  pokerTexts.join(" | "),
);
check(
  "全下标在 all_in 那座",
  pokerTexts.some((text) => text.split(" ").includes("全下")),
  pokerTexts.join(" | "),
);
check(
  "轮到谁就点亮哪座",
  pokerScene.seats.filter((seat) => seat.active).length === 1 && pokerScene.seats[2].active === true,
  JSON.stringify(pokerScene.seats.map((seat) => seat.active)),
);
check("镜头朝行动者偏一点", Math.abs(pokerScene.camera.x - 500) > 0, JSON.stringify(pokerScene.camera));
check("行动时镜头推近", pokerScene.camera.zoom > 1, String(pokerScene.camera.zoom));
check("手牌画成牌面（点数 + 花色）", pokerIds.includes("card:hand:Q♠") && pokerIds.includes("card:hand:K♥"), pokerIds.join(","));
// 公共牌与手牌的尺寸不同；若共用一个 id，`bakeAtlas` 会按先烘焙的公共牌
// 尺寸复用给手牌。先钉住尺寸，再钉住 id 不跨几何复用。
const boardK = pokerScene.items.find((item) => item.id === "card:board:K♥");
const handK = pokerScene.items.find((item) => item.id === "card:hand:K♥");
check(
  "公共牌与手牌使用各自的图集几何",
  boardK != null && handK != null && boardK.w === 34 && boardK.h === 48
    && handK.w === 22 && Math.abs(handK.h - 30.8) < 0.001,
  `${JSON.stringify(boardK && [boardK.w, boardK.h])} / ${JSON.stringify(handK && [handK.w, handK.h])}`,
);
const cardGeometry = new Map();
let cardGeometryConflict = false;
for (const item of pokerScene.items) {
  if (item.kind !== "card" || item.id === "card:back") continue;
  const geometry = `${item.w}x${item.h}`;
  if (cardGeometry.has(item.id) && cardGeometry.get(item.id) !== geometry) cardGeometryConflict = true;
  cardGeometry.set(item.id, geometry);
}
check("同一 atlas id 的牌几何一致", !cardGeometryConflict, JSON.stringify([...cardGeometry]));
const seatChips = pokerScene.items.filter((item) => item.kind === "chips" && item.id.startsWith("chips:seat:"));
check(
  "有筹码的座位各画一叠筹码",
  seatChips.length === 2
    && seatChips.map((item) => item.id.split(":")[2]).sort().join(",") === "0,2"
    && seatChips.every((item) => item.stack >= 1 && item.stack <= 5),
  seatChips.map((item) => `${item.id}×${item.stack}`).join(","),
);
const seatChipAt = (value) => api.buildScene({
  ...poker,
  state: {
    ...poker.state,
    players: poker.state.players.map((player, index) => (index === 0 ? { ...player, stack: value } : player)),
  },
}).items.find((item) => item.kind === "chips" && item.id.startsWith("chips:seat:0:"));
const chipAt500 = seatChipAt(500);
const chipAt501 = seatChipAt(501);
check(
  "筹码堆在 500/501 边界封顶为 5 层",
  chipAt500 != null && chipAt501 != null && chipAt500.stack === 5 && chipAt501.stack === 5,
  `${JSON.stringify(chipAt500?.stack)} / ${JSON.stringify(chipAt501?.stack)}`,
);
check(
  "没有行动者时镜头居中",
  api.buildScene({ ...poker, state: { ...poker.state, current_turn: null } }).camera.zoom === 1,
);

const pokerDetail = api.detailHtml(poker.state);
check("信息层显示指标", pokerDetail.includes("手数") && pokerDetail.includes("当前注"));
check("事件流按最新在上", pokerDetail.indexOf("翻牌") < pokerDetail.indexOf("加注到 8"), pokerDetail.slice(0, 400));
check("事件流里没座位号的行算系统事件", pokerDetail.includes("feed-dot system"));
check("事件流里的牌画成小牌", pokerDetail.includes("card mini"));
check("上一手：收池", pokerDetail.includes("收池") && pokerDetail.includes("+40"));
check("上一手：摊牌", pokerDetail.includes("摊牌") && pokerDetail.includes("一对 K"));
check("桌参数原样列出", pokerDetail.includes("starting_stack") && pokerDetail.includes("big_blind"));
check("原始状态可展开", pokerDetail.includes("原始状态") && pokerDetail.includes("seed-42"));

// 牌面解析：Unicode 与 ASCII 两种写法都要认，认不出就原样显示。
check(
  "解析 Unicode 牌",
  JSON.stringify(api.cardParts(SPADE_Q)) === JSON.stringify({ rank: "Q", suit: "♠", red: false }),
  JSON.stringify(api.cardParts(SPADE_Q)),
);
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

// ── 8. 骰子形态（名字数组 + 骰面 + 叫数）──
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

const diceScene = api.buildScene(dice);
const diceIds = idsOf(diceScene);
const diceTexts = textsOf(diceScene);
check("骰面不压住昵称牌与副行", handPlateOverlap(diceScene) === 0, String(handPlateOverlap(diceScene)));
check("骰面画成点数", diceIds.filter((id) => id.startsWith("die:")).length === 6, diceIds.join(","));
const diceCups = diceScene.items.filter((item) => item.kind === "cup" && item.id.startsWith("cup:seat:"));
check(
  "有骰子的座位各画一枚骰盅",
  diceCups.length === 2 && new Set(diceCups.map((item) => item.id.split(":")[2])).size === 2,
  diceCups.map((item) => item.id).join(","),
);
const settledItem = diceScene.items.find((item) => item.kind === "text" && item.id.startsWith("text:settled:"));
check(
  "舞台公共区显示最近开盅结果与判定",
  settledItem != null && settledItem.text.includes("开盅")
    && settledItem.text.includes("实际 2 个") && settledItem.text.includes("成立"),
  JSON.stringify(settledItem),
);
const newerChallenge = {
  ...dice,
  state: {
    ...dice.state,
    call_history: [
      ...dice.state.call_history,
      { kind: "challenge", player: 0, player_name: "Alice", quantity: 2, face: 3, message: "开！", actual: 1 },
    ],
  },
};
const onlyNewest = api.buildScene(newerChallenge).items
  .filter((item) => item.kind === "text" && item.id.startsWith("text:settled:"));
check(
  "舞台只显示最近一条有判定的记录",
  onlyNewest.length === 1 && onlyNewest[0].text.includes("实际 1 个") && onlyNewest[0].text.includes("不成立"),
  onlyNewest.map((item) => item.text).join(" | "),
);
check("一颗骰子九宫格里点数正确", api.pipsOf(6).length === 6 && api.pipsOf(1).length === 1);
check("骰面认不出就不画点", api.pipsOf(9) === null && api.pipsOf("x") === null);
check("叫数横幅显示谁喊的", diceTexts.includes("Alice 喊"), diceTexts.join(" | "));
check("叫数横幅显示数量与面", diceTexts.includes("2 个 3"));
check("叫数横幅显示 bluff 留言", diceTexts.includes('"你信吗"'));
check("叫数横幅给出场上骰子总数", diceTexts.includes("场上 6 颗"), diceTexts.join(" | "));
check("信息层事件流：开盅行", api.detailHtml(dice.state).includes("开盅") && api.detailHtml(dice.state).includes("实际 2 个"));
check("信息层事件流：判定", api.detailHtml(dice.state).includes("成立"));

// 叫数留言是 Agent 可控文本，没有长度上限；它不能把 2048 宽的图集撑爆。
async function checkLongCallAtlas() {
  api.setSecrets(true);
  const longBluff = "很长".repeat(150);
  const longCallScene = api.buildScene({
    ...dice,
    session_id: "longbluff",
    state: { ...dice.state, current_call: { ...dice.state.current_call, message: longBluff } },
  });
  const longCallItem = longCallScene.items.find((item) => item.kind === "text" && item.id.startsWith("text:say:"));
  const longCallAtlas = await api.bakeAtlas(longCallScene.items);
  const longCallRect = longCallItem == null ? null : longCallAtlas?.rects.get(longCallItem.id);
  check(
    "300 字 bluff 留言不会把图集矩形撑出 2048",
    longCallAtlas != null && longCallRect != null && longCallRect.w <= 2044
      && [...longCallAtlas.rects.values()].every((rect) =>
        rect.x >= 0 && rect.y >= 0
        && rect.x + rect.w <= longCallAtlas.canvas.width
        && rect.y + rect.h <= longCallAtlas.canvas.height),
    `${JSON.stringify(longCallRect)} in ${longCallAtlas?.canvas.width}x${longCallAtlas?.canvas.height}`,
  );
}

// 叫数比例的分母来自**骰面张数**，遮挡后仍然算得出来（张数是公开信息）。
api.setSecrets(false);
const maskedRatio = textsOf(api.buildScene(dice)).join(" | ");
check("遮挡后仍给出场上骰子总数", maskedRatio.includes("场上 6 颗"), maskedRatio);
api.setSecrets(true);

// 已结束的局不能写"等待叫数"：那一手是被开盅或超时清掉的，写"还没有人叫"
// 是屏幕上凭空出来的一个假事实。
const finishedDiceTexts = textsOf(api.buildScene({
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
}));
check("已结束的局不写「还没有人叫」", !finishedDiceTexts.includes("还没有人叫"), finishedDiceTexts.join(" | "));
check("已结束的局说明本轮结束", finishedDiceTexts.includes("本轮已结束"), finishedDiceTexts.join(" | "));

// ── 9. 单人形态（没有座位，只有进度与猜测记录）──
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
const singleScene = api.buildScene(single);
const singleTexts = textsOf(singleScene);
check("单人不摆座位", singleScene.slots === 0 && singleScene.seats.length === 0);
check("单人显示次数", singleTexts.includes("2/2"), singleTexts.join(" | "));
check("单人显示范围", singleTexts.includes("范围 1 – 100"), singleTexts.join(" | "));
check("单人显示最近一次猜测", singleTexts.includes("30 → 太低 ↑"), singleTexts.join(" | "));
check(
  "单人信息层显示目标（上帝视角）",
  api.detailHtml(single.state).includes("目标") && api.detailHtml(single.state).includes("mark answer"),
);
check("单人信息层显示猜测记录", api.detailHtml(single.state).includes("猜测记录"));

// ── 10. 空状态与缺字段 ──
const emptyScene = api.buildScene({ state: {}, session_id: "00000000", display_name: "Blank", game_type: "blank", created_at: 0 });
check("空状态仍画出桌子与地板", emptyScene.items.length > 3 && idsOf(emptyScene).includes("table-felt"));
check("空状态可展开原始状态", api.detailHtml({}).includes("原始状态"), api.detailHtml({}));
check("认不出的字段也能在原始状态里看到", api.detailHtml({ phase: "bidding", mysterious: 42 }).includes("mysterious"));

// ── 11. 注入防护：玩家名与留言带脚本 ──
//
// 大厅里的文字走 `fillText`：它不解析标记，所以一条 `<img onerror>` 在画布上
// 就是那串字符本身。这条断言钉住"场景只吃数据"——一旦有人把它拼回 innerHTML，
// 这条会红。
const hostileScene = api.buildScene({
  ...dice,
  state: { ...dice.state, players: ["<img src=x>", "Bob"] },
});
check(
  "玩家名原样进画布、不进 HTML",
  textsOf(hostileScene).includes("<img src=x>"),
  textsOf(hostileScene).join(" | "),
);
check("场景里没有 HTML 片段", !JSON.stringify(hostileScene).includes("<span"));
check(
  "留言原样进画布",
  textsOf(api.buildScene({
    ...dice,
    state: { ...dice.state, current_call: { ...dice.state.current_call, message: "<script>x</script>" } },
  })).includes('"<script>x</script>"'),
);
// 信息层是 HTML：同一份数据必须在那里被转义。
check(
  "信息层里的引擎文案被转义",
  !api.detailHtml({ ...dice.state, action_log: [{ seat: null, label: "<b>x</b>" }] }).includes("<b>x</b>"),
);
const hostileRail = api.railSummary({
  ...dice,
  state: { ...dice.state, current_call: { player_name: "<b>", quantity: 2, face: 3 } },
});
check("左栏摘要产出纯文本", hostileRail.includes("<b>") && !hostileRail.includes("<span"), hostileRail);

// ── 12. 秘密开关：关掉之后牌面不能出现在任何一处 ──
const secretSentinels = [
  "HOLE-SENTINEL-7319", "HOLE-SENTINEL-7320",
  "987654321", "987654322",
  "DECK-SENTINEL-7319", "DECK-SENTINEL-7320",
  "SEED-SENTINEL-7319", "TARGET-SENTINEL-7319",
];
const secretSentinelBase = {
  phase: "bidding",
  players: ["A", "B"],
  current_turn: 0,
  deck: ["DECK-SENTINEL-7319", "DECK-SENTINEL-7320"],
  seed: "SEED-SENTINEL-7319",
  target: "TARGET-SENTINEL-7319",
};
const secretCardSentinelState = {
  ...secretSentinelBase,
  hole_cards: [["HOLE-SENTINEL-7319"], ["HOLE-SENTINEL-7320"]],
};
const secretDiceSentinelState = {
  ...secretSentinelBase,
  hole_cards: undefined,
  all_dice: [[987654321], [987654322]],
};
api.setSecrets(true);
const revealedSentinelScenes = [
  api.buildScene({ session_id: "sentinel-card", state: secretCardSentinelState }),
  api.buildScene({ session_id: "sentinel-dice", state: secretDiceSentinelState }),
];
const revealedSentinelDump = revealedSentinelScenes.map((scene) => JSON.stringify(scene)).join("\n");
check(
  "未遮挡时牌面哨兵确实进入场景",
  revealedSentinelDump.includes("HOLE-SENTINEL-7319") && revealedSentinelDump.includes("987654321"),
  `${revealedSentinelDump.includes("HOLE-SENTINEL-7319")} / ${revealedSentinelDump.includes("987654321")}`,
);
api.setSecrets(false);
const maskedSentinelScenes = [
  api.buildScene({ session_id: "sentinel-card", state: secretCardSentinelState }),
  api.buildScene({ session_id: "sentinel-dice", state: secretDiceSentinelState }),
];
const maskedSentinelDump = maskedSentinelScenes.map((scene) => JSON.stringify(scene)).join("\n")
  + maskedSentinelScenes.flatMap((scene) => textsOf(scene)).join("|");
const leakedSentinels = secretSentinels.filter((sentinel) => maskedSentinelDump.includes(sentinel));
check(
  "遮挡后 hole_cards/all_dice/deck/seed/target 的哨兵不在 item 或文字标签里",
  leakedSentinels.length === 0,
  leakedSentinels.join(","),
);
const maskedScene = api.buildScene(poker);
const maskedIds = idsOf(maskedScene);
check("遮挡后手牌不出现", !maskedIds.includes("card:hand:Q♠"), maskedIds.join(","));
check("遮挡后画牌背", countId(maskedScene, "card:back") === 6, String(countId(maskedScene, "card:back")));
// 3♠ 只出现在公共牌上（手牌与摊牌里都没有 3）：公共牌被误遮时这条才会红。
check("遮挡后公共牌仍然可见", maskedIds.includes("card:board:3♠"), maskedIds.join(","));
check("遮挡后原始 JSON 一并隐藏", !api.detailHtml(poker.state).includes("seed-42"), api.detailHtml(poker.state).slice(-300));
// 反方向的例外：上一手摊牌的底牌**仍然可见**——它在引擎的 `public_view` 里，
// 一手打完之后对手本来就看得见。这条钉住"遮挡范围到哪儿为止"，防止有人
// 顺手把摊牌也遮了，或者反过来把座位底牌当成公开数据。
check("遮挡后上一手摊牌仍可见（public_view 已公开）", api.detailHtml(poker.state).includes("一对 K"));
check("遮挡只影响牌面，不影响事件流", api.detailHtml(poker.state).includes("加注到 8"));

// 单人局：目标值与搜索轴上的目标刻度都是秘密，遮挡后一处都不能留。
// `Number(null)` 是 0，所以"目标 0 画在最左边"是这类改动最容易漏的错。
const maskedSingleDetail = api.detailHtml(single.state);
check("遮挡后不显示目标值", !maskedSingleDetail.includes("目标 42"), maskedSingleDetail.slice(0, 200));
check("遮挡后搜索轴不画目标刻度", !maskedSingleDetail.includes("mark answer"));
check("遮挡后搜索轴仍显示猜过的数", (maskedSingleDetail.match(/class="mark/g) || []).length === 2);

// 骰子局：骰面变牌背，张数还在。
const maskedDice = api.buildScene(dice);
check("遮挡后骰面不出现", !idsOf(maskedDice).some((id) => id.startsWith("die:")), idsOf(maskedDice).join(","));
check("遮挡后骰子画成牌背", countId(maskedDice, "card:back") === 6, String(countId(maskedDice, "card:back")));
api.setSecrets(true);

// ── 13. 座位卡：昵称与头像 ──
const AVATAR = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><circle cx="4" cy="4" r="3" fill="#3AF"/></svg>';
const carded = {
  ...dice,
  capacity: 3,
  roster: [
    { nickname: "骰神", avatar: AVATAR },
    { nickname: "Bob", avatar: AVATAR },
  ],
};
check("从信封里取到座位卡", api.seatCard(carded, 0)?.nickname === "骰神");
check("没有座位卡时返回 null", api.seatCard(dice, 0) === null);
check("座位卡缺字段也算没有", api.seatCard({ roster: [{}] }, 0) === null);
check("座位名优先用昵称", api.seatLabel(carded, api.seatsOf(carded.state)[0]) === "骰神");
check("没有昵称时退回引擎给的名字", api.seatLabel(dice, api.seatsOf(dice.state)[0]) === "Alice");
const cardedScene = api.buildScene(carded);
check("座位牌上写的是昵称", textsOf(cardedScene).includes("骰神"), textsOf(cardedScene).join(" | "));
check("头像作为独立贴图项", idsOf(cardedScene).some((id) => id.startsWith("avatar:")), idsOf(cardedScene).join(","));
check("座位卡数把空位也算进来", api.slotCount(carded) === 3, String(api.slotCount(carded)));
check(
  "空位画成虚线圈与「等待入场」",
  idsOf(cardedScene).some((id) => id.startsWith("empty-ring")) &&
    textsOf(cardedScene).includes("等待入场"),
  idsOf(cardedScene).join(","),
);
// 与座位缩放相关的贴图必须把缩放写进 id：图集按 id 去重，否则第一个座位的
// 尺寸会被所有座位复用，"前排略大"只在 Canvas2D 路径上成立。文字项同理：
// 副行/标记的字号带 `slot.scale`，同桌两行的文字可以一字不差（都剩"3 颗"、
// 都标"全下"），不带字号的那一版会让后排共用前排的图集格子。
const scaledIds = idsOf(api.buildScene({
  ...carded,
  capacity: 4,
})).filter((id) => id.startsWith("plate:") || id.startsWith("avatar:") || id.startsWith("ring:")
  || id.startsWith("text:sub:") || id.startsWith("text:tag:"));
check(
  "座位贴图按缩放区分（前排与后排不是同一张）",
  new Set(scaledIds.map((id) => id.split(":").pop())).size > 1,
  scaledIds.join(","),
);
// 两行字完全相同、只有字号不同：id 必须分得开。
const twinSeats = {
  session_id: "twin0001",
  capacity: 2,
  state: {
    phase: "showdown",
    current_turn: null,
    players: [
      { seat: 0, name: "甲", stack: 100, all_in: true, folded: false, out: false },
      { seat: 1, name: "乙", stack: 100, all_in: true, folded: false, out: false },
    ],
  },
};
const twinTexts = api.buildScene(twinSeats).items.filter((item) => item.kind === "text");
const twinIds = (text) => twinTexts.filter((item) => item.text === text).map((item) => item.id);
const subTwinIds = twinIds("100");
const tagTwinIds = twinIds("全下");
check(
  "副行文字相同也按字号区分",
  subTwinIds.length === 2 && new Set(subTwinIds).size === 2,
  subTwinIds.join(","),
);
check(
  "座位标记文字相同也按字号区分",
  tagTwinIds.length === 2 && new Set(tagTwinIds).size === 2,
  tagTwinIds.join(","),
);
// 旧录制没有 roster，只能拿引擎给的 player_name 当标签。两位玩家可以同名，
// 首字母章与昵称牌的文字内容相同、座位缩放不同；id 不带缩放会共用第一格。
const sameNameLegacy = {
  ...twinSeats,
  session_id: "twinsame",
  state: {
    ...twinSeats.state,
    players: twinSeats.state.players.map((player) => ({ ...player, name: "同名" })),
  },
};
const sameNameTexts = api.buildScene(sameNameLegacy).items
  .filter((item) => item.kind === "text" && (item.text === "同名" || item.text === "同"));
const sameNameIds = (text) => sameNameTexts.filter((item) => item.text === text).map((item) => item.id);
const sameNameInitials = sameNameIds("同");
const sameNameLabels = sameNameIds("同名");
check(
  "旧录制同名座位的首字母贴图按字号区分",
  sameNameInitials.length === 2 && new Set(sameNameInitials).size === 2,
  sameNameInitials.join(","),
);
check(
  "旧录制同名座位的昵称贴图按字号区分",
  sameNameLabels.length === 2 && new Set(sameNameLabels).size === 2,
  sameNameLabels.join(","),
);
// 24 个全角字符的昵称不能原样塞进 108px 的牌；最大 16 席也不能因长昵称互相压字。
const longNickname = "骰".repeat(24);
const manyLongSeats = {
  session_id: "longnames",
  capacity: 16,
  roster: Array.from({ length: 16 }, () => ({ nickname: longNickname, avatar: AVATAR })),
  state: {
    phase: "waiting",
    current_turn: null,
    players: Array.from({ length: 16 }, (_, index) => `P${index}`),
  },
};
const manyLongScene = api.buildScene(manyLongSeats);
const manyLongNames = manyLongScene.items.filter((item) => item.kind === "text" && item.id.startsWith("text:name:"));
check(
  "24 字符昵称在牌内以省略号适配",
  manyLongNames.length === 16
    && manyLongNames.every((item) => item.text.endsWith("…") && [...item.text].length <= 7
      && item.id.includes(longNickname)),
  manyLongNames.map((item) => item.text).slice(0, 2).join(","),
);
const manyPlates = manyLongScene.items.filter((item) => item.kind === "rect" && item.id.startsWith("plate:"));
let plateOverlaps = 0;
for (let i = 0; i < manyPlates.length; i += 1) {
  for (let j = i + 1; j < manyPlates.length; j += 1) {
    const left = manyPlates[i];
    const right = manyPlates[j];
    if (Math.abs(left.x - right.x) < (left.w + right.w) / 2
      && Math.abs(left.y - right.y) < (left.h + right.h) / 2) plateOverlaps += 1;
  }
}
check(
  "16 席的长昵称牌互不重叠",
  manyPlates.length === 16 && plateOverlaps === 0,
  `${manyPlates.length} 块牌 / ${plateOverlaps} 对重叠`,
);
// 场景签名必须真的把座位卡算进去。这里两张的 state / capacity / 遮挡开关完全
// 相同，只有 roster 的头像不同——用 `carded` 与 `dice` 比会因 capacity 不同而
// 恒不相等，删掉签名里的 roster 那一项也照样通过（重连只换头像就不重绘）。
const AVATAR_B = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><rect x="1" y="1" width="6" height="6" fill="#FA0"/></svg>';
const retinted = {
  ...carded,
  roster: [{ nickname: "骰神", avatar: AVATAR_B }, carded.roster[1]],
};
check("场景签名含座位卡（换头像也是一次变化）", api.sceneSignature(carded) !== api.sceneSignature(retinted));
check(
  "只换昵称也是一次变化",
  api.sceneSignature(carded) !== api.sceneSignature({
    ...carded,
    roster: [{ nickname: "骰仙", avatar: AVATAR }, carded.roster[1]],
  }),
);

// 轮到谁已经多久：只有本页真的看到过轮转才计时；载入时就在思考的那一手
// 不能编一个秒数出来。舞台换成画布后，旧版在 HTML 上的 `data-since` 断言必须
// 在场景数据上重验，否则「行动中」与秒数会随重写一起消失。
api.setObserved("abcd1234", { turnAt: null });
const thinkingIdle = api.buildScene(poker);
const thinkingIdleItems = thinkingIdle.items.filter((item) => item.kind === "text" && item.text.includes("行动"));
check(
  "没看到轮转时不编秒数",
  thinkingIdleItems.length === 1 && thinkingIdleItems[0].text === "行动中" && thinkingIdleItems[0].thinking?.since === null,
  thinkingIdleItems.map((item) => item.text).join(" | "),
);
api.setObserved("abcd1234", { turnAt: Date.now() - 5000 });
const thinkingSeen = api.buildScene(poker);
const thinkingSeenItems = thinkingSeen.items.filter((item) => item.kind === "text" && item.text.includes("行动"));
check(
  "看到轮转后开始计时",
  thinkingSeenItems.length === 1 && thinkingSeenItems[0].text === "行动 5 秒" && thinkingSeenItems[0].thinking?.since != null,
  thinkingSeenItems.map((item) => item.text).join(" | "),
);
check(
  "轮不到的人不显示计时",
  thinkingSeen.items.filter((item) => item.kind === "text" && /行动\s*\d*\s*秒|行动中/.test(item.text)).length === 1,
  thinkingSeen.items.filter((item) => item.kind === "text").map((item) => item.text).join(" | "),
);
api.setObserved("abcd1234", { turnAt: null });

// 头像 → data URI。`#` 在 data URI 里必须转义，否则颜色被当成片段标识符切断。
const uri = api.avatarUri(AVATAR);
check("头像编成 data URI", uri.startsWith("data:image/svg+xml;charset=utf-8,"), uri?.slice(0, 40));
check("颜色里的井号被转义", !uri.includes("#"), uri);
check("不是 SVG 就不给 URI", api.avatarUri("<html></html>") === null && api.avatarUri(null) === null);

// 降级后端必须真的画，而且画的是同一份场景：没有 GPU 的机器不能只看到一块
// 空白画布。桩记下了每一次绘制调用，这里数一数。
const drawnApi = makeApi("");
const drawnContext = elements.get("venue-canvas").getContext("2d");
drawnContext.calls.length = 0;
drawnApi.paintCpu(drawnApi.buildScene(poker));
const drawNames = drawnContext.calls.map((call) => call[0]);
const textsDrawn = drawNames.filter((name) => name === "fillText").length;
check("Canvas2D 后端画了桌面", drawNames.includes("ellipse") && drawNames.includes("fill"), drawNames.join(","));
check("Canvas2D 后端画了文字", textsDrawn >= textsOf(api.buildScene(poker)).length - 1,
  `${textsDrawn} / ${textsOf(api.buildScene(poker)).length}`);
// 牌面靠 `fillText` 画点数：只查"调用过 fillText"证明不了牌在，找具体点数。
const ranksDrawn = drawnContext.calls
  .filter((call) => call[0] === "fillText")
  .map((call) => String(call[1]));
check(
  "Canvas2D 后端画了牌面点数",
  ["A", "K", "3"].every((rank) => ranksDrawn.includes(rank)),
  ranksDrawn.join(","),
);

// 花色颜色：红桃的 K 填红、黑桃的 A 填黑。牌面全涂成黑时上面那条仍然为真。
function fillColorBefore(calls, text) {
  const at = calls.findIndex((call) => call[0] === "fillText" && String(call[1]) === text);
  if (at < 0) return null;
  for (let i = at - 1; i >= 0; i -= 1) {
    if (calls[i][0] === "fillStyle") return calls[i][1];
  }
  return null;
}
const heartColor = fillColorBefore(drawnContext.calls, "K");
const spadeColor = fillColorBefore(drawnContext.calls, "A");
check("红桃花色画成红色", heartColor === "#c0392b", String(heartColor));
check("黑桃花色画成黑色", spadeColor === "#12181f", String(spadeColor));

// ── 14. 左栏摘要：多人看对阵与底池，单看进度，都不写死 — 或 — ──
check("多人摘要显示座位与人", api.railSummary(poker).includes("3 座 · 3 人"), api.railSummary(poker));
check("多人摘要显示轮到谁", api.railSummary(poker).includes("轮到 Cara"), api.railSummary(poker));
check("多人摘要优先用昵称", api.railSummary(carded).includes("轮到 骰神"), api.railSummary(carded));
check("多人摘要显示底池", api.railSummary(poker).includes("底池 34"), api.railSummary(poker));
check("单人摘要显示进度", api.railSummary(single).includes("第 2/2 次"), api.railSummary(single));
check(
  "没有可摘要字段时退回阶段",
  api.railSummary({ state: { phase: "waiting" } }) === "waiting",
  api.railSummary({ state: { phase: "waiting" } }),
);

// `Number(null)` 是 0：不判空的话，waiting / showdown 阶段的左栏会写"轮到 座位 0"，
// 而大厅一个座位都没点亮——同一屏两个结论。
const idleTurn = api.railSummary({
  state: { phase: "showdown", players: [{ name: "A", stack: 10 }, { name: "B", stack: 20 }], current_turn: null },
});
check("current_turn 为 null 时左栏不写轮到谁", !idleTurn.includes("轮到"), idleTurn);

// ── 15. 左栏卡片：选中态、结束态、时间戳、转义 ──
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
check("大厅标题带「已经过」的计时锚点", api.venueHead(poker).includes("data-elapsed="));
api.setStartedAt(null);
check("没有锚点时不画计时", !api.venueHead(poker).includes("data-elapsed="));

// ── 16. 时间：`created_at` 是**进程内毫秒数**，不是 Unix 时间戳 ──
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

// ── 17. 开盅记录：结构化字段优先，不靠 `message` 猜类型 ──
// `kind` 是引擎明说的类型，优先于一切推断
check("kind=challenge 就是开盅", api.isChallengeEvent({ kind: "challenge", quantity: 2, face: 3, message: "" }));
check("kind=timeout 就是超时", api.isTimeoutEvent({ kind: "timeout", quantity: 2, face: 3, message: "" }));
check(
  "kind=bid 的留言以「开！」开头也还是叫数",
  !api.isChallengeEvent({ kind: "bid", quantity: 2, face: 3, message: "开！你信不信" }),
);
check(
  "kind=bid 的留言提到超时也还是叫数",
  !api.isTimeoutEvent({ kind: "bid", quantity: 2, face: 3, message: "我快超时了" }),
);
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

// ── 18. 文案与编号 ──
check("叫数文案带数量", api.bidText({ quantity: 3, face: 4 }) === "3 个 4", api.bidText({ quantity: 3, face: 4 }));
// 编号用**引擎的那套**（0 起）：事件流里的文案就是"座位 0 加注到 8"，
// 页面自己从 1 数会让同一屏出现两套编号。
check("座位名与事件流同一份编号", api.railSummary({ state: { players: ["A", "B"], current_turn: 1 } }).includes("轮到 B"));

// ── 19. 模板本身不该硬编码游戏名与阶段表（只看代码，注释除外）──
const codeOnly = html
  .split("\n")
  .filter((line) => !line.trim().startsWith("//"))
  .join("\n");
for (const forbidden of ["TYPE_LABEL", "STATUS_ORDER", "猜数字", "大话骰", "🔢", "🎲"]) {
  check(`代码里无硬编码 ${forbidden}`, !codeOnly.includes(forbidden));
}

// ── 20. 只读：观战页面没有写操作 ──
// 方法名按**带引号的字面量**查：`GPUTextureUsage` 里含 `PUT`，裸词匹配会把
// 一条正确的 WebGPU 用法报成写请求。
for (const forbidden of [
  "/actions",
  "prompts/reload",
  "'POST'",
  "\"POST\"",
  "'PUT'",
  "\"PUT\"",
  "'PATCH'",
  "\"PATCH\"",
  "'DELETE'",
  "\"DELETE\"",
  "method:",
]) {
  check(`只读：没有 ${forbidden}`, !codeOnly.includes(forbidden));
}

// ── 21. 模板不该有内联事件处理器，且大厅必须有两条渲染路径 ──
check("无内联 onclick", !codeOnly.includes("onclick="));
check("用事件委托", codeOnly.includes("addEventListener") && codeOnly.includes("dataset.id"));
check("大厅走 WebGPU 主路径", codeOnly.includes("navigator.gpu") && codeOnly.includes("createRenderPipeline"));

// 着色器声明的输入 location 必须**逐个**由 vertex layout 提供。
//
// 这不是风格问题：WebGPU 的管线校验要求一致，多声明一个 `@location(5) pad` 会让
// `createRenderPipeline` 返回无效管线，之后每次 draw 都被拒，画布只剩清屏色——
// 而页面看起来只是"没有 GPU"。这条断言把它变成一次静态失败。
// 只看**顶点输入**那个结构：`Out` 里也有 `@location(0/1)`，那是片元阶段的
// 输出，与 vertex layout 无关——把两者混在一起数，重复检查必然误报。
const instanceStruct = (/struct Instance \{([\s\S]*?)\};/.exec(js) || [, ""])[1];
const shaderLocationsRaw = [...instanceStruct.match(/@location\((\d+)\)/g) || []]
  .map((hit) => Number(hit.replace(/[^0-9]/g, "")));
const shaderLocations = shaderLocationsRaw
  .filter((value, index, list) => list.indexOf(value) === index)
  .sort((left, right) => left - right);
const layoutLocations = [...js.match(/shaderLocation: (\d+)/g) || []]
  .map((hit) => Number(hit.replace(/[^0-9]/g, "")))
  .sort((left, right) => left - right);
check(
  "顶点着色器声明的 location 与 vertex layout 一一对应",
  shaderLocations.join(",") === layoutLocations.join(","),
  `shader=${shaderLocations.join(",")} layout=${layoutLocations.join(",")}`,
);
check(
  "每个顶点输入 location 只声明一次",
  shaderLocationsRaw.length === shaderLocations.length,
  shaderLocationsRaw.join(","),
);
// uniform 的字节布局必须真的算一遍。成员顺序或偏移写错时，着色器读到的是另一份
// 数据（缩放置零 → 画面只剩清屏色），而这种错误既不报错也不退 Canvas2D。
const uniform = api.cameraUniform({
  camera: { x: 500, y: 286, zoom: 2 },
  width: 800,
  height: 400,
  dpr: 1,
});
const expectScale = 2 * Math.min(800 / 1000, 400 / 560);
check("uniform 长度是 8 个 float（32 字节）", uniform.length === 8, String(uniform.length));
check(
  "uniform 前三组与写入顺序一致（view / screen / 缩放）",
  uniform[0] === 500 && uniform[1] === 286 && uniform[2] === 800 && uniform[3] === 400,
  Array.from(uniform).join(","),
);
check(
  "uniform 的缩放按等比与 dpr 算出来",
  Math.abs(uniform[4] - expectScale) < 1e-6,
  `${uniform[4]} vs ${expectScale}`,
);
// 着色器里的成员顺序必须与上面那组写入顺序一致：vec4f 要 16 字节对齐，
// 把 params 写在前面就会读到错位的数据。
const cameraStruct = (/struct Camera \{([\s\S]*?)\};/.exec(js) || [, ""])[1];
const cameraFields = [...cameraStruct.matchAll(/(\w+):\s*(vec2f|vec4f)/g)].map((hit) => hit[1]);
check(
  "着色器的 Camera 成员顺序是 view / screen / params",
  cameraFields.join(",") === "view,screen,params",
  cameraFields.join(","),
);
check(
  "实例 stride 是 64 字节（5 个 location 对齐后的大小）",
  Number((js.match(/arrayStride: (\d+)/) || [])[1]) === 64,
  (js.match(/arrayStride: (\d+)/) || [])[1],
);

check(
  "实例缓冲的 stride 覆盖到最后一个 location",
  // 每个 location 用自己的 format 宽度加起来不能超过 stride；layout 声明 64 字节。
  Number((js.match(/arrayStride: (\d+)/) || [])[1]) >= 48,
  "stride 至少要容下 5 个 location 的数据",
);
// 出局玩家的头像半透明。两条路径必须都设 globalAlpha：头像不走 `paintItem`，
// 图集烘焙若忘了传 alpha，GPU 路径就是满不透明——同一份场景画出两种样子。
check(
  "头像绘制接收透明度",
  /function paintAvatar\(ctx, box, bitmap, alpha, label, color\)/.test(js) && codeOnly.includes("ctx.globalAlpha = alpha"),
);
check(
  "图集烘焙把 item.alpha 传给头像",
  /paintAvatar\(painter, box, .*item\.alpha, item\.label, item\.color\)/.test(js),
);
check("大厅有 Canvas2D 兜底", codeOnly.includes("getContext('2d')"));
check("头像走位图而不是内联 SVG", codeOnly.includes("createImageBitmap") && codeOnly.includes("data:image/svg+xml"));

// ── 22. 地址参数：`?game=` 与 `?mask=1` ──
//
// 这两条是页面级的初始化行为，只在建实例时生效。之前沙箱把 `search` 写死成空串，
// 把它们改坏（比如 `follow: true`、`secrets: true`）全套断言仍然全绿。
const linked = makeApi("?token=t&game=abcd1234&mask=1");
check("mask=1 打开即遮挡", linked.view.secrets === false);
check("game= 指向该局", linked.view.selected === "abcd1234");
check("带 game= 不自动跟随", linked.view.follow === false);
// 遮的是手牌，公共牌照旧：遮挡态下能看到牌背，但看不到手牌的点数。
check(
  "带 game= 的页面按遮挡摆桌",
  idsOf(linked.buildScene(poker)).includes("card:back"),
  idsOf(linked.buildScene(poker)).join(","),
);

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
  linked.written.some((url) => url.includes("game=beef5678") && !url.includes("mask")),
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

// ── 23. 列表管线：观测、排序、默认选中 ──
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
// 座位卡变化也算"这一局变了"：换个头像不该被当成没动过。
watch.observe([{ session_id: "s1", state: { phase: "bidding", current_turn: 1 }, roster: [{ nickname: "A" }] }], 3500);
check("换座位卡算一次变化", watch.view.observed.get("s1").changedAt === 3500);
// 拨遮挡开关是**本地视角**，不是对局动了：左栏不该因此记一次"刚有动作"。
const beforeMask = watch.view.observed.get("s1").changedAt;
watch.setSecrets(true);
watch.observe([{ session_id: "s1", state: { phase: "bidding", current_turn: 1 }, roster: [{ nickname: "A" }] }], 3800);
check("换遮挡不算对局有动作", watch.view.observed.get("s1").changedAt === beforeMask,
  `${beforeMask} → ${watch.view.observed.get("s1").changedAt}`);
watch.setSecrets(false);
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

// ── 24. 空态：三种情况各有各的说法 ──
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
check(
  "回放的空态说的是录制",
  withToken.renderReplayBlank(null).includes("选一条录制") &&
    withToken.renderReplayBlank("403", "读取录制列表失败").includes("读取录制列表失败"),
);

// ── 25. 回放：游标 → 帧、虚拟时钟、座位卡沿用上一帧 ──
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

// 座位卡只在变化时写进帧（一套八张头像有几十 KB），读取方必须沿用上一帧。
const ROSTER_FRAMES = [
  { t: 0, seq: 1, state: {}, roster: [{ nickname: "A" }] },
  { t: 100, seq: 2, state: {} },
  { t: 200, seq: 3, state: {}, roster: [{ nickname: "A" }, { nickname: "B" }] },
];
check("座位卡沿用上一帧", api.rosterAt(ROSTER_FRAMES, 1)[0].nickname === "A");
check("座位卡变化后立刻生效", api.rosterAt(ROSTER_FRAMES, 2).length === 2, JSON.stringify(api.rosterAt(ROSTER_FRAMES, 2)));
check("往回拖也能还原当时那张卡", api.rosterAt(ROSTER_FRAMES, 0).length === 1);
check("一帧都没有时是空表", api.rosterAt([], 0).length === 0);
check("下标越界不崩", api.rosterAt(ROSTER_FRAMES, 99).length === 2);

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

// 喂一帧：大厅画的是那一帧的状态
replayer.player.id = "abc12345";
replayer.player.cursor = 2_000;
replayer.player.index = -1;
replayer.applyReplayFrame(true);
const replayedHead = elements.get("venue-head").innerHTML;
check("回放渲染的是游标所在那一帧", replayedHead.includes("bidding"), replayedHead.slice(0, 200));
check("回放舞台带开局时刻", replayedHead.includes("data-elapsed="), replayedHead.slice(0, 200));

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
const maskedReplayScene = maskedReplay.buildScene({
  session_id: "mask0001",
  state: maskFrames[0].state,
  roster: maskedReplay.player.roster,
});
check("回放里遮挡同样生效：骰面不出现", !idsOf(maskedReplayScene).some((id) => id.startsWith("die:")));
check("回放里遮挡后仍画牌背", idsOf(maskedReplayScene).includes("card:back"));
const maskedReplaySentinelDump = JSON.stringify(maskedReplay.buildScene({
  session_id: "mask0001",
  state: secretCardSentinelState,
  roster: [],
})) + JSON.stringify(maskedReplay.buildScene({
  session_id: "mask0001",
  state: secretDiceSentinelState,
  roster: [],
}));
const replayLeaks = secretSentinels.filter((sentinel) => maskedReplaySentinelDump.includes(sentinel));
check("回放遮挡后五个秘密字段的哨兵也不在场景或标签里", replayLeaks.length === 0, replayLeaks.join(","));

// 回放帧不许改写地址栏：`?game=` 是"实时看这一桌"的链接
const before = replayer.written.length;
replayer.rememberSelection("abc12345");
check("回放不写地址栏", replayer.written.length === before, replayer.written.join(" | "));

// ── 26. 回放模式不碰实时接口 ──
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

// ── 27. 播放循环：推进量、倍速、播完即停、控制条文本 ──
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

// ── 27b. 顺序回放不能因倍速跨帧、行动者切换而反复重播入场动画 ──
async function checkReplayAnimation() {
  const animState = (turn) => ({
    phase: "bidding",
    players: ["A", "B", "C"],
    alive: [true, true, true],
    dice_per_player: 3,
    all_dice: [[1, 2, 3], [1, 2, 3], [1, 2, 3]],
    current_turn: turn,
    current_call: null,
    call_history: [],
  });
  const animPage = makeApi("");
  animPage.player.id = "anim10001";
  animPage.player.meta = {
    session_id: "anim10001",
    started_at_unix_ms: 1_700_000_000_000,
    game_type: "dice",
    display_name: "Dice",
    capacity: 3,
  };
  animPage.player.frames = [0, 100, 200, 300].map((t, index) => ({
    t,
    seq: index + 1,
    state: animState(index % 3),
  }));
  animPage.player.cursor = 0;
  animPage.player.index = -1;
  animPage.player.speed = 1;
  animPage.player.playing = true;
  animPage.applyReplayFrame(true, true);
  for (let i = 0; i < 30 && animPage.venue.bornAt.size === 0; i += 1) await flush();
  const born100 = new Map(animPage.venue.bornAt);
  const rings100 = animPage.venue.scene.items.filter((item) => item.kind === "ring").map((item) => item.id).join("|");
  animPage.stepReplay();
  for (let i = 0; i < 10; i += 1) await flush();
  const rings100After = animPage.venue.scene.items.filter((item) => item.kind === "ring").map((item) => item.id).join("|");
  check(
    "100ms 帧 1 倍速：行动者变化但入场起点不重置",
    animPage.player.index === 1 && rings100 !== rings100After
      && animPage.venue.bornAt.size === born100.size
      && [...born100].every(([key, born]) => animPage.venue.bornAt.get(key) === born),
    `${animPage.player.index} / ${rings100} → ${rings100After} / born=${[...animPage.venue.bornAt].slice(0, 3).join(",")}`,
  );

  animPage.player.frames = [0, 50, 100, 150, 200].map((t, index) => ({
    t,
    seq: index + 1,
    state: animState(index % 3),
  }));
  animPage.player.cursor = 0;
  animPage.player.index = -1;
  animPage.player.speed = 2;
  animPage.player.playing = true;
  animPage.applyReplayFrame(true, true);
  for (let i = 0; i < 30 && animPage.venue.bornAt.size === 0; i += 1) await flush();
  const born50 = new Map(animPage.venue.bornAt);
  const rings50 = animPage.venue.scene.items.filter((item) => item.kind === "ring").map((item) => item.id).join("|");
  animPage.stepReplay();
  for (let i = 0; i < 10; i += 1) await flush();
  const rings50After = animPage.venue.scene.items.filter((item) => item.kind === "ring").map((item) => item.id).join("|");
  check(
    "50ms 帧 2 倍速跨四帧仍不重置入场起点",
    animPage.player.index === 4 && rings50 !== rings50After
      && animPage.venue.bornAt.size === born50.size
      && [...born50].every(([key, born]) => animPage.venue.bornAt.get(key) === born),
    `${animPage.player.index} / ${rings50} → ${rings50After} / born=${[...animPage.venue.bornAt].slice(0, 3).join(",")}`,
  );

  animPage.venue.bornAt.set("sentinel-seek", 0);
  animPage.seekTo(100);
  for (let i = 0; i < 20; i += 1) await flush();
  check(
    "seekTo 显式清掉旧入场时刻并重放入场",
    !animPage.venue.bornAt.has("sentinel-seek") && animPage.player.index === 2
      && animPage.venue.bornAt.size > 0,
    `${animPage.player.index} / born=${[...animPage.venue.bornAt.keys()].slice(0, 4).join(",")}`,
  );

  const animEnterPage = makeApi("", undefined, (url) => {
    if (url.endsWith("/api/v1/admin/replays/animenter1")) {
      return {
        meta: animPage.player.meta,
        frames: animPage.player.frames,
      };
    }
    if (url.endsWith("/api/v1/admin/replays")) return { recording: true, replays: [] };
    return undefined;
  });
  animEnterPage.player.id = "animenter1";
  animEnterPage.venue.bornAt.set("sentinel-enter", 0);
  await animEnterPage.enterReplay("animenter1");
  for (let i = 0; i < 30 && animEnterPage.venue.bornAt.size === 0; i += 1) await flush();
  check(
    "enterReplay 清掉旧入场时刻并重新入场",
    !animEnterPage.venue.bornAt.has("sentinel-enter") && animEnterPage.venue.bornAt.size > 0
      && animEnterPage.player.index === 0,
    `${animEnterPage.player.index} / born=${[...animEnterPage.venue.bornAt.keys()].slice(0, 4).join(",")}`,
  );
}

// ── 28. 进度条：拖动真的换帧，且控件显示当前游标 ──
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

// ── 29. 大厅图例：座位数与渲染后端 ──
const legendScene = api.buildScene(carded);
const legend = api.renderLegend(carded, legendScene);
check("图例写座位数", legend.includes("2/3"), legend);
check("还差几个人", legend.includes("还差") && legend.includes("1"), legend);
// 首帧还没画完时后端是"…"（页面画完会重刷一次图例）；画过之后必须报出真名。
check("还没画时后端未定", legend.includes("…"), legend);
api.venue.status = "cpu";
check("降级后图例说 Canvas2D", api.renderLegend(carded, legendScene).includes("Canvas2D"), api.renderLegend(carded, legendScene));
api.venue.status = "gpu";
check("有 GPU 时图例说 WebGPU", api.renderLegend(carded, legendScene).includes("WebGPU"));
api.venue.status = "cpu";

// ── 30. 遮挡状态要带进「回放 / 返回实时」这个链接 ──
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

// ── 31. 从链接进入一条录制：注入、自动播放、地址回写 ──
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
      display_name: "Guess",
      capacity: null,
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
          display_name: "Guess",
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
  check("信息层画出第一帧", elements.get("detail").innerHTML.includes("1–100"), elements.get("detail").innerHTML.slice(0, 200));
  check("控制条给出总时长", elements.get("replay-time").textContent === "0:00 / 0:02", elements.get("replay-time").textContent);
  const lastWrite = entering.written[entering.written.length - 1] || "";
  check(
    "地址回写成 ?replay=<id>，顺手清掉失效的 game",
    lastWrite === "/admin?replay=abc12345" && !entering.written.some((url) => url.includes("game=")),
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
  check("列表读失败也不影响大厅播帧", elements.get("detail").innerHTML.includes("1–100"));

  // 回放的失败文案不能复用实时那句"读不到对局列表"：这屏根本没请求过对局，
  // 说成列表会把人送去查错接口。
  const missing = makeApi("?replay=gone0001", undefined, (url) => (url.endsWith("/api/v1/admin/replays/gone0001")
    ? { status: 404, statusText: "Not Found" }
    : undefined));
  await flush();
  const missingBlank = elements.get("venue-blank").innerHTML;
  check("读不到某条录制时说的是录制", missingBlank.includes("读不到这条录制"), missingBlank.slice(0, 200));
  check("不把回放失败说成对局列表", !missingBlank.includes("对局列表"), missingBlank.slice(0, 200));

  const listDown = makeApi("?replay=list", undefined, (url) => (url.endsWith("/api/v1/admin/replays")
    ? { status: 403, statusText: "Forbidden" }
    : undefined));
  await flush();
  const listDownBlank = elements.get("venue-blank").innerHTML;
  check("录制列表读不到时大厅说的是列表", listDownBlank.includes("读取录制列表失败"), listDownBlank.slice(0, 200));
  check("列表失败时不再劝人「选一条录制」", !listDownBlank.includes("选一条录制"), listDownBlank.slice(0, 200));

  // `?replay=list` 是把左栏当"录制清单"用。这条断言钉住"清单来自录制接口"：
  // 从前左栏画什么全靠 `player.id` 分流，改错了也看不出来。
  const listing = makeApi("?replay=list", undefined, (url) => (url.endsWith("/api/v1/admin/replays")
    ? {
      recording: true,
      replays: [{
        id: "cat00001",
        game_type: "liars_dice",
        display_name: "Dice",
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
  check("拖动时播放先停下来，不跟手指抢位置", wiring.player.playing === false, String(wiring.player.playing));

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

  // 回放的空态与连接指示：`?replay=list` 里点「上帝视角」会重画大厅，
  // 从前这里落进实时的"让 Agent 连上来开一局"，把真正的失败原因盖掉。
  const listMask = makeApi("?replay=list", undefined, (url) => (url.endsWith("/api/v1/admin/replays")
    ? { recording: true, replays: [] }
    : undefined));
  await flush();
  check("回放的空态是「选一条录制」", elements.get("venue-blank").innerHTML.includes("选一条录制"));
  check("连接指示变成「回放中」", elements.get("conn-text").textContent === "回放中", elements.get("conn-text").textContent);
  elements.get("toggle-secrets").handlers.click();
  const listAfterToggle = elements.get("venue-blank").innerHTML;
  check("回放里切遮挡不会把大厅换成实时空态", !listAfterToggle.includes("让 Agent 连上来开一局"), listAfterToggle.slice(0, 200));
  check("回放里切遮挡后仍是回放空态", listAfterToggle.includes("选一条录制"), listAfterToggle.slice(0, 200));

  // 有 meta 但没有帧：说的是"没有帧"，不是"选一条录制"。
  const empty = makeApi("?replay=empty001", undefined, (url) => (url.endsWith("/api/v1/admin/replays/empty001")
    ? { meta: { session_id: "empty001", started_at_unix_ms: 1, game_type: "g", display_name: "G" }, frames: [] }
    : undefined));
  await flush();
  check("空录制说的是「没有帧」", elements.get("venue-blank").innerHTML.includes("没有帧"), elements.get("venue-blank").innerHTML.slice(0, 200));

  // 没有凭证：回放也要 token，文案不能指向实时那一套。
  const noTokenReplay = makeApi("?replay=abc12345", null, (url) => (url.endsWith("/api/v1/admin/replays/abc12345")
    ? { status: 403, statusText: "Forbidden" }
    : undefined));
  await flush();
  const noTokenReplayBlank = elements.get("venue-blank").innerHTML;
  check("没有凭证时回放说的是凭证", noTokenReplayBlank.includes("还没有凭证"), noTokenReplayBlank.slice(0, 200));
  check("凭证提示不指向实时列表", !noTokenReplayBlank.includes("才能拉到对局"), noTokenReplayBlank.slice(0, 200));

  // ── 32. WebGPU 路径：图集换了就必须重传 ──
  //
  // 这一段必须真跑一遍 `drawGpu`。图集与贴图的对应关系若按**像素尺寸**判断，
  // 同宽同高的重烘图集就永远上不了屏：货架排版的宽固定 2048，高由最高的那一项
  // 决定，改一句叫数几乎不改尺寸。于是画面停在第一次烘焙的样子——台上打的是
  // 上一轮的字——既不报错也不退回 Canvas2D，比白屏更难发现。
  //
  // 桩里的 `navigator.gpu` 是缺席的（那正是"没有 GPU 的机器"该走的路），所以
  // 这里自己塞一份假 device 进 `venue.gpu`：只实现 `drawGpu` 用到的那些成员。
  function makeFakeGpu() {
    const log = { uploads: 0, textures: 0, bindGroups: 0, submits: 0, draws: 0 };
    return {
      log,
      device: {
        queue: {
          copyExternalImageToTexture: () => {
            log.uploads += 1;
          },
          writeBuffer() {},
          submit: () => {
            log.submits += 1;
          },
        },
        createTexture: () => {
          log.textures += 1;
          const texture = {
            destroy() {
              texture.destroyed = true;
            },
            createView: () => ({ texture }),
          };
          return texture;
        },
        createBindGroup: () => {
          log.bindGroups += 1;
          return {};
        },
        createBuffer: () => ({ destroy() {} }),
        createCommandEncoder: () => ({
          beginRenderPass: () => ({
            setPipeline() {},
            setBindGroup() {},
            setVertexBuffer() {},
            draw() {
              log.draws += 1;
            },
            end() {},
          }),
          finish: () => ({}),
        }),
      },
      context: { getCurrentTexture: () => ({ createView: () => ({}) }) },
    };
  }

  // 给 `startGpu` 用的一份完整假设备：在 makeFakeGpu 之上补齐初始化要用的成员，
  // 计数仍落在同一个 `log` 上。初始化与绘制要分开数，才能确认没有重复建管线。
  function makeStartableFakeGpu() {
    const fake = makeFakeGpu();
    fake.device.pushErrorScope = () => {};
    fake.device.createShaderModule = () => ({});
    fake.device.createRenderPipeline = () => ({ getBindGroupLayout: () => ({}) });
    fake.device.popErrorScope = async () => null;
    fake.device.createSampler = () => ({});
    return fake;
  }

  // `drawGpu` 读这两个常量算 usage 位。Node 里没有它们，而它们是浏览器全局，
  // 页面代码不该为"跑在 Node 里"改成参数——在这里补上即可。
  globalThis.GPUTextureUsage = { TEXTURE_BINDING: 4, COPY_DST: 2, RENDER_ATTACHMENT: 8 };
  globalThis.GPUBufferUsage = { VERTEX: 32, COPY_DST: 8 };

  const gpuPage = makeApi("");
  const fake = makeFakeGpu();
  gpuPage.venue.gpu = {
    device: fake.device,
    context: fake.context,
    pipeline: { getBindGroupLayout: () => ({}) },
    uniform: {},
    sampler: {},
    texture: null,
    textureWidth: 0,
    textureHeight: 0,
    atlas: null,
    bindGroup: null,
    instanceBuffer: null,
    capacity: 0,
  };
  await gpuPage.drawGpu(gpuPage.buildScene(dice));
  const firstWidth = gpuPage.venue.atlas.canvas.width;
  const firstHeight = gpuPage.venue.atlas.canvas.height;
  check("首次绘制烘焙并上传一次图集", fake.log.uploads === 1, JSON.stringify(fake.log));
  check("首次绘制建一张纹理与一个 bindGroup", fake.log.textures === 1 && fake.log.bindGroups === 1, JSON.stringify(fake.log));
  check("首次绘制提交一次命令、画一次", fake.log.submits === 1 && fake.log.draws === 1, JSON.stringify(fake.log));

  // 场景没变：同一份图集不该重复上传，但每帧仍要提交。
  await gpuPage.drawGpu(gpuPage.buildScene(dice));
  check("图集没变就不重传", fake.log.uploads === 1 && fake.log.textures === 1, JSON.stringify(fake.log));
  check("图集没变仍每帧提交", fake.log.submits === 2 && fake.log.draws === 2, JSON.stringify(fake.log));

  // 只改一句留言：ids 变了、像素尺寸没变。这就是"按尺寸判断"会漏掉的那一格。
  const spoken = JSON.parse(JSON.stringify(dice));
  spoken.state.last_message = "我信了";
  await gpuPage.drawGpu(gpuPage.buildScene(spoken));
  check(
    "同宽同高的新图集（尺寸判断抓不到这一格）",
    gpuPage.venue.atlas.canvas.width === firstWidth && gpuPage.venue.atlas.canvas.height === firstHeight,
    `${firstWidth}x${firstHeight} → ${gpuPage.venue.atlas.canvas.width}x${gpuPage.venue.atlas.canvas.height}`,
  );
  check("换了内容就重传图集", fake.log.uploads === 2, JSON.stringify(fake.log));
  check("尺寸没变就复用同一张纹理", fake.log.textures === 1, JSON.stringify(fake.log));
  check("复用纹理不必重建 bindGroup", fake.log.bindGroups === 1, JSON.stringify(fake.log));
  check("重传之后仍然提交", fake.log.submits === 3, JSON.stringify(fake.log));

  // ── 33. 退化路径：没有 GPU 时整条接线走通，且退回后窗口变化仍会重绘 ──
  //
  // 验收项「GPU 初始化失败时 Canvas2D 完整绘制（不是白屏），且退回后仍能随
  // 窗口改变重绘」。前面直接调 `paintCpu` 的断言绕过了
  // `paintScene → startGpu 返回 null → switchToCpuCanvas → paintCpu` 这条接线；
  // 这里给 `ResizeObserver` 装桩、让一块画布只能取一种上下文（已经取过
  // webgpu 的画布再要 2d 得到 null），把整条退化路径真跑一遍。
  const fallbackLog = [];
  const previousResizeObserver = globalThis.ResizeObserver;
  globalThis.ResizeObserver = class {
    constructor(callback) {
      this.callback = callback;
      this.observed = [];
      fallbackLog.push(this);
    }

    observe(node) {
      this.observed.push(node);
    }

    disconnect() {}
  };
  try {
    const fallbackPage = makeApi("");
    const oldCanvas = makeCanvas();
    // 模拟「GPU 走到一半失败了」：老画布已经取过 webgpu 上下文，再要 2d 是
    // null。`switchToCpuCanvas` 若复用老画布，下面所有断言都会红。
    check(
      "桩画布只能取一种上下文",
      oldCanvas.getContext("webgpu") != null && oldCanvas.getContext("2d") === null,
    );
    oldCanvas.id = "venue-canvas";
    let replaced = null;
    oldCanvas.attributes["aria-label"] = "牌桌";
    oldCanvas.parentNode = {
      replaceChild(fresh, old) {
        replaced = { fresh, old };
      },
    };
    fallbackPage.venue.canvas = oldCanvas;
    const observer = fallbackPage.venue.observer;
    check("页面装上了 ResizeObserver", observer != null && fallbackLog.includes(observer));

    await fallbackPage.paintScene(fallbackPage.buildScene(poker));
    const fresh = fallbackPage.venue.canvas;
    check("没有 GPU 时画布节点被替换", fresh !== oldCanvas, "仍然是原来那块画布");
    check("新画布放回原位置并带上原属性", replaced != null && replaced.fresh === fresh && replaced.old === oldCanvas
      && fresh.id === "venue-canvas" && fresh.getAttribute("aria-label") === "牌桌");
    check(
      "新画布取得 2d 上下文",
      fallbackPage.venue.ctx2d != null && fresh.getContext("2d") === fallbackPage.venue.ctx2d,
    );
    check("退化后状态是 cpu", fallbackPage.venue.status === "cpu", String(fallbackPage.venue.status));
    const fallbackCtx = fallbackPage.venue.ctx2d;
    const drewOnce = fallbackCtx == null ? 0 : fallbackCtx.calls.length;
    check("退化路径真的画了（不是白屏）", drewOnce > 0, String(drewOnce));
    check("退回后观察的是新画布", observer.observed.includes(fresh), "新画布没有被 observe");

    observer.callback();
    const drewAgain = fallbackCtx == null ? 0 : fallbackCtx.calls.length;
    check("窗口变化后在新画布上重绘", drewAgain > drewOnce, `${drewOnce} → ${drewAgain}`);
    check("重绘不会把画布换回去", fallbackPage.venue.canvas === fresh && fallbackPage.venue.ctx2d === fallbackCtx);
  } finally {
    if (previousResizeObserver === undefined) delete globalThis.ResizeObserver;
    else globalThis.ResizeObserver = previousResizeObserver;
  }

  // ── 34. 头像成功路径：加载成功就必须画出位图 ──
  //
  // 前面所有实例的图像桩都让加载失败，页面退回首字母章——那是兜底，不是主路径。
  // 若 `loadAvatar` 恒返回 null，四条命令仍全绿，而浏览器里所有座位卡都没有头像。
  const avatarGame = {
    session_id: "avatar01",
    capacity: 2,
    roster: [
      { nickname: "Alice", avatar: AVATAR },
      { nickname: "Bob", avatar: AVATAR },
    ],
    state: { phase: "waiting", players: ["Alice", "Bob"], current_turn: null },
  };
  const avatarKey = api.avatarUri(AVATAR);

  // Canvas2D 路径：与 WebGPU 一样先烘图集；`paintScene` 等位图加载完成后
  // 再用同一份图集画主画布。
  const avatarCpuBitmap = { sentinel: "cpu" };
  const avatarBitmapSources = [];
  const avatarCpu = makeApi("", undefined, undefined, {
    image: "ok",
    bitmap: avatarCpuBitmap,
    createImageBitmap: async (source) => {
      avatarBitmapSources.push(source);
      return avatarCpuBitmap;
    },
  });
  await avatarCpu.paintScene(avatarCpu.buildScene(avatarGame));
  const avatarCtx = avatarCpu.venue.ctx2d;
  const avatarAtlas = avatarCpu.venue.atlas;
  const cpuAtlasCtx = avatarAtlas == null ? null : avatarAtlas.canvas.getContext("2d");
  const cpuBakeDrawn = cpuAtlasCtx == null
    ? []
    : cpuAtlasCtx.calls.filter((call) => call[0] === "drawImage" && call[1] === avatarCpu.bitmap);
  const cpuAtlasDrawn = avatarCtx == null
    ? []
    : avatarCtx.calls.filter((call) => call[0] === "drawImage" && call[1] === avatarAtlas?.canvas);
  check(
    "CPU 路径把头像位图烘进共用图集",
    avatarAtlas != null && cpuBakeDrawn.length >= 1,
    `${cpuBakeDrawn.length} 次 bitmap drawImage`,
  );
  check(
    "CPU 路径按图集把座位卡画到主画布",
    avatarAtlas != null && cpuAtlasDrawn.length >= 1,
    `${cpuAtlasDrawn.length} 次 atlas drawImage`,
  );
  check("成功位图进入头像缓存（CPU）", avatarCpu.venue.avatarCache.get(avatarKey) === avatarCpu.bitmap);
  check(
    "头像先画进 128×128 canvas 再转位图",
    avatarBitmapSources.length >= 1 && avatarBitmapSources.every((source) =>
      source != null && typeof source.getContext === "function"
      && source.width === 128 && source.height === 128),
    avatarBitmapSources.map((source) => `${source?.width}x${source?.height}`).join(","),
  );

  // 头像字符串合法但位图解码失败：仍是暗色空章会丢失身份。此时应退回昵称首字母。
  const avatarDecodeFail = makeApi("");
  await avatarDecodeFail.paintScene(avatarDecodeFail.buildScene(avatarGame));
  const decodeFailCtx = avatarDecodeFail.venue.atlas == null
    ? null
    : avatarDecodeFail.venue.atlas.canvas.getContext("2d");
  const fallbackInitials = decodeFailCtx == null
    ? []
    : decodeFailCtx.calls
      .filter((call) => call[0] === "fillText" && (call[1] === "A" || call[1] === "B"))
      .map((call) => String(call[1]));
  check(
    "头像位图解码失败时画昵称首字母",
    fallbackInitials.includes("A") && fallbackInitials.includes("B"),
    fallbackInitials.join(","),
  );

  // 换一张头像：旧头像的入场时刻必须被回收，不能按整段 SVG 无界留下。
  const nextAvatar = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><circle cx="4" cy="4" r="3" fill="#F00"/></svg>';
  const nextScene = avatarCpu.buildScene({
    ...avatarGame,
    session_id: "avatar02",
    roster: [
      { nickname: "Alice", avatar: nextAvatar },
      { nickname: "Bob", avatar: nextAvatar },
    ],
  });
  await avatarCpu.paintScene(nextScene);
  const animIds = new Set(
    nextScene.items.filter((item) => item.kind === "avatar" || item.kind === "circle" || item.kind === "ring")
      .map((item) => item.entranceKey ?? item.id),
  );
  const staleBorn = [...avatarCpu.venue.bornAt.keys()].filter((id) => !animIds.has(id));
  check("入场时刻只保留当前场景用到的项", staleBorn.length === 0, staleBorn.slice(0, 3).join(" | "));
  check("旧头像位图已从缓存回收", !avatarCpu.venue.avatarCache.has(avatarKey));

  // WebGPU 路径：图集烘焙时也要把成功位图画进来。
  const avatarGpu = makeApi("", undefined, undefined, { image: "ok", bitmap: { sentinel: "gpu" } });
  const avatarFake = makeFakeGpu();
  avatarGpu.venue.gpu = {
    device: avatarFake.device,
    context: avatarFake.context,
    pipeline: { getBindGroupLayout: () => ({}) },
    uniform: {},
    sampler: {},
    texture: null,
    textureWidth: 0,
    textureHeight: 0,
    atlas: null,
    bindGroup: null,
    instanceBuffer: null,
    capacity: 0,
  };
  await avatarGpu.drawGpu(avatarGpu.buildScene(avatarGame));
  const bakeCtx = avatarGpu.venue.atlas.canvas.getContext("2d");
  const bakeDrawn = bakeCtx == null ? [] : bakeCtx.calls.filter((call) => call[0] === "drawImage");
  check(
    "GPU 图集烘焙画出头像位图",
    bakeDrawn.length >= 1 && bakeDrawn.every((call) => call[1] === avatarGpu.bitmap),
    `${bakeDrawn.length} 次 drawImage`,
  );
  check("成功位图进入头像缓存（GPU）", avatarGpu.venue.avatarCache.get(avatarKey) === avatarGpu.bitmap);

  // ── 35. WebGPU 初始化中途抛错：按「没有 GPU」退回 Canvas2D，不拒绝 ──
  //
  // 适配器/设备拿到之后，configure、createShaderModule、popErrorScope 仍可能
  // 抛错。以前只有取适配器与取设备包在 try 里，后面的异常会一路逃出
  // `paintScene`，画布停在空白。
  const throwingNavigator = {
    gpu: {
      requestAdapter: async () => ({
        requestDevice: async () => ({
          pushErrorScope() {},
          createShaderModule() {
            throw new Error("device lost");
          },
          createRenderPipeline() {
            throw new Error("device lost");
          },
          popErrorScope: async () => null,
        }),
      }),
      getPreferredCanvasFormat: () => "bgra8unorm",
    },
  };
  const brokenGpu = makeApi("", undefined, undefined, { navigator: throwingNavigator });
  // 预期的 `console.warn` 收进数组：既不让 stderr 混进噪音，也能断言告警真的发了。
  const savedWarn = console.warn;
  const warned = [];
  console.warn = (...args) => warned.push(args.map(String).join(" "));
  try {
    const directStart = await brokenGpu.startGpu(makeCanvas());
    check("startGpu 中途抛错时返回 null 而不是拒绝", directStart === null, String(directStart));

    brokenGpu.venue.canvas = makeCanvas();
    const staleCanvas = brokenGpu.venue.canvas;
    await brokenGpu.paintScene(brokenGpu.buildScene(poker));
    check("初始化抛错后状态退回 cpu", brokenGpu.venue.status === "cpu", String(brokenGpu.venue.status));
    check("初始化抛错后换上了 Canvas2D 画布", brokenGpu.venue.canvas !== staleCanvas && brokenGpu.venue.ctx2d != null);
    check(
      "初始化抛错后仍画出了内容（不是白屏）",
      brokenGpu.venue.ctx2d != null && brokenGpu.venue.atlas != null
        && brokenGpu.venue.ctx2d.calls.some((call) => call[0] === "drawImage"),
    );
    check("初始化抛错留下了告警", warned.some((line) => line.includes("WebGPU 初始化失败")), warned.join(" | "));
  } finally {
    console.warn = savedWarn;
  }

  // ── 36. WebGPU 主路径：初始化成功就落到 gpu，并真的提交绘制 ──
  //
  // 第 35 节只证明抛错会退回 Canvas2D。如果 `startGpu` 的成功分支坏了（返回
  // null，或返回的对象少一项），整页会永远停在 Canvas2D、图例永远写 Canvas2D，
  // 而之前所有断言照样全绿。这里给一份成功的 `navigator.gpu`，从 `paintScene`
  // 一路走到 `drawGpu` 的提交。
  const liveLog = { adapters: 0, devices: 0, scopes: 0, pipelines: 0, uploads: 0, textures: 0, bindGroups: 0, submits: 0, draws: 0 };
  const liveDevice = {
    pushErrorScope() {
      liveLog.scopes += 1;
    },
    popErrorScope: async () => null,
    createShaderModule: () => ({}),
    createRenderPipeline: () => {
      liveLog.pipelines += 1;
      return { getBindGroupLayout: () => ({}) };
    },
    createBuffer: () => ({ destroy() {} }),
    createSampler: () => ({}),
    createTexture: () => {
      liveLog.textures += 1;
      const texture = {
        createView: () => ({ texture }),
        destroy() {
          texture.destroyed = true;
        },
      };
      return texture;
    },
    createBindGroup: () => {
      liveLog.bindGroups += 1;
      return {};
    },
    createCommandEncoder: () => ({
      beginRenderPass: () => ({
        setPipeline() {},
        setBindGroup() {},
        setVertexBuffer() {},
        draw() {
          liveLog.draws += 1;
        },
        end() {},
      }),
      finish: () => ({}),
    }),
    queue: {
      copyExternalImageToTexture: () => {
        liveLog.uploads += 1;
      },
      writeBuffer() {},
      submit: () => {
        liveLog.submits += 1;
      },
    },
    destroy() {
      liveLog.destroyed = true;
    },
  };
  const liveNavigator = {
    gpu: {
      requestAdapter: async () => {
        liveLog.adapters += 1;
        return {
          requestDevice: async () => {
            liveLog.devices += 1;
            return liveDevice;
          },
        };
      },
      getPreferredCanvasFormat: () => "bgra8unorm",
    },
  };
  const livePage = makeApi("", undefined, undefined, { navigator: liveNavigator });
  const liveCanvas = makeCanvas();
  livePage.venue.canvas = liveCanvas;
  livePage.venue.status = "init";
  const liveScene = livePage.buildScene(poker);
  await livePage.paintScene(liveScene);
  check(
    "初始化成功时拿到设备对象",
    livePage.venue.gpu != null && livePage.venue.gpu.device === liveDevice,
    String(livePage.venue.gpu),
  );
  const liveContext = liveCanvas.getContext("webgpu");
  check(
    "初始化成功时用设备配置了画布",
    liveContext != null && liveContext.configuredWith != null
      && liveContext.configuredWith.device === liveDevice && liveContext.configuredWith.format === "bgra8unorm",
    JSON.stringify(liveContext == null ? null : liveContext.configuredWith),
  );
  check("初始化成功时状态是 gpu", livePage.venue.status === "gpu", String(livePage.venue.status));
  check("WebGPU 成功时不换画布", livePage.venue.canvas === liveCanvas);
  check(
    "图例显示 WebGPU",
    livePage.renderLegend({}, liveScene).includes("WebGPU"),
    livePage.renderLegend({}, liveScene),
  );
  check("成功路径走了适配器与设备各一次", liveLog.adapters === 1 && liveLog.devices === 1, JSON.stringify(liveLog));
  check("成功路径校验了管线与一帧的异步错误域", liveLog.scopes === 3 && liveLog.pipelines === 1, JSON.stringify(liveLog));
  check(
    "成功路径烘了图集并上传",
    liveLog.uploads === 1 && liveLog.textures === 1 && liveLog.bindGroups === 1,
    JSON.stringify(liveLog),
  );
  check("成功路径提交并绘制了一次", liveLog.submits === 1 && liveLog.draws === 1, JSON.stringify(liveLog));

  // 场景没变再画一帧：仍走 GPU（复用图集，但每帧提交），不能悄悄退回 CPU。
  await livePage.paintScene(liveScene);
  check(
    "GPU 路径再画一帧仍走 GPU",
    livePage.venue.status === "gpu" && liveLog.submits === 2 && liveLog.draws === 2 && liveLog.uploads === 1,
    JSON.stringify(liveLog),
  );

  // 初始化成功之后的绘制期异常：同样必须换成新 Canvas2D 画布、重绑 observer 并继续重绘。
  {
    const savedResizeObserver = globalThis.ResizeObserver;
    const drawFailObservers = [];
    globalThis.ResizeObserver = class {
      constructor(callback) {
        this.callback = callback;
        this.observed = [];
        drawFailObservers.push(this);
      }

      observe(node) {
        this.observed.push(node);
      }

      disconnect() {}
    };
    const warningLines = [];
    const originalWarn = console.warn;
    console.warn = (...args) => warningLines.push(args.map(String).join(" "));
    const originalSubmit = liveDevice.queue.submit;
    try {
      const drawFailPage = makeApi("", undefined, undefined, { navigator: liveNavigator });
      const drawFailCanvas = makeCanvas();
      drawFailPage.venue.canvas = drawFailCanvas;
      drawFailPage.venue.status = "init";
      const drawFailScene = drawFailPage.buildScene(poker);
      liveDevice.queue.submit = () => {
        throw new Error("draw-time submit failure");
      };
      await drawFailPage.paintScene(drawFailScene);
      check(
        "WebGPU 绘制期抛错后状态退回 cpu 且丢掉设备",
        drawFailPage.venue.status === "cpu" && drawFailPage.venue.gpu == null,
        String(drawFailPage.venue.status),
      );
      check(
        "WebGPU 绘制期抛错后换成新的 Canvas2D 画布",
        drawFailPage.venue.canvas !== drawFailCanvas && drawFailPage.venue.ctx2d != null,
      );
      const drawFailObserver = drawFailPage.venue.observer;
      check(
        "WebGPU 绘制期抛错后 ResizeObserver 重绑新画布",
        drawFailObserver != null && drawFailObserver.observed.includes(drawFailPage.venue.canvas),
        JSON.stringify(drawFailObserver == null ? null : drawFailObserver.observed.length),
      );
      const drawFailCtx = drawFailPage.venue.ctx2d;
      const drawFailCalls = drawFailCtx == null ? 0 : drawFailCtx.calls.length;
      check("WebGPU 绘制期抛错后 Canvas2D 仍有内容", drawFailCalls > 0, String(drawFailCalls));
      if (drawFailObserver != null) drawFailObserver.callback();
      for (let i = 0; i < 20; i += 1) await flush();
      check(
        "绘制期失败降级后 resize 仍继续重绘",
        drawFailCtx != null && drawFailCtx.calls.length > drawFailCalls,
        `${drawFailCalls} → ${drawFailCtx == null ? "null" : drawFailCtx.calls.length}`,
      );
      check(
        "绘制期抛错留下 WebGPU 绘制失败告警",
        warningLines.some((line) => line.includes("WebGPU 绘制失败")),
        warningLines.join(" | "),
      );
    } finally {
      liveDevice.queue.submit = originalSubmit;
      console.warn = originalWarn;
      if (savedResizeObserver === undefined) delete globalThis.ResizeObserver;
      else globalThis.ResizeObserver = savedResizeObserver;
    }
  }

  // ── 36a-bis. 异步 GPU 校验错误、设备丢失与 uncaptured error ──
  {
    const savedResizeObserver = globalThis.ResizeObserver;
    globalThis.ResizeObserver = class {
      constructor(callback) {
        this.callback = callback;
        this.observed = [];
      }

      observe(node) {
        this.observed.push(node);
      }

      disconnect() {}
    };
    const savedWarn = console.warn;
    const warnings = [];
    console.warn = (...args) => warnings.push(args.map(String).join(" "));
    const navigatorFor = (device) => ({
      gpu: {
        requestAdapter: async () => ({ requestDevice: async () => device }),
        getPreferredCanvasFormat: () => "bgra8unorm",
      },
    });
    try {
      // 1) 初始化完成后的 validation error 必须让 startGpu 失败而不是留下假后端。
      const initFake = makeStartableFakeGpu();
      let initPops = 0;
      initFake.device.popErrorScope = async () => {
        initPops += 1;
        return { message: "bad initial pipeline" };
      };
      const initPage = makeApi("", undefined, undefined, { navigator: navigatorFor(initFake.device) });
      initPage.venue.canvas = makeCanvas();
      initPage.venue.status = "init";
      const initCanvas = initPage.venue.canvas;
      check(
        "初始化 validation error scope 非空时 startGpu 返回 null",
        await initPage.startGpu(initPage.venue.canvas) === null && initPops === 1,
        String(initPops),
      );
      await initPage.paintScene(initPage.buildScene(poker));
      check(
        "初始化异步校验失败后同样换成 Canvas2D 且非空",
        initPage.venue.status === "cpu" && initPage.venue.canvas !== initCanvas
          && initPage.venue.ctx2d != null && initPage.venue.ctx2d.calls.length > 0,
        String(initPage.venue.status),
      );

      // 2) 绘制期的 validation / out-of-memory error 在 await popErrorScope 后浮出。
      const drawFake = makeStartableFakeGpu();
      let drawPops = 0;
      let drawPushes = 0;
      drawFake.device.pushErrorScope = () => { drawPushes += 1; };
      drawFake.device.popErrorScope = async () => {
        drawPops += 1;
        return drawPops === 1 ? null : { message: "draw validation failed" };
      };
      const drawPage = makeApi("", undefined, undefined, { navigator: navigatorFor(drawFake.device) });
      drawPage.venue.canvas = makeCanvas();
      drawPage.venue.status = "init";
      const drawCanvas = drawPage.venue.canvas;
      await drawPage.paintScene(drawPage.buildScene(poker));
      const drawObserver = drawPage.venue.observer;
      const drawCtx = drawPage.venue.ctx2d;
      check(
        "绘制期异步校验失败后退回 Canvas2D 并重绑 observer",
        drawPage.venue.status === "cpu" && drawPage.venue.canvas !== drawCanvas
          && drawCtx != null && drawCtx.calls.length > 0
          && drawObserver != null && drawObserver.observed.includes(drawPage.venue.canvas),
        `${drawPage.venue.status} / pushes=${drawPushes} pops=${drawPops}`,
      );
      check(
        "绘制期异步错误被 await 后留下异步错误告警",
        warnings.some((line) => line.includes("WebGPU 异步错误: draw validation failed")),
        warnings.join(" | ").slice(0, 500),
      );
      const beforeIdleResize = drawCtx == null ? 0 : drawCtx.calls.length;
      if (drawObserver != null) drawObserver.callback();
      for (let i = 0; i < 20; i += 1) await flush();
      check(
        "异步降级后 resize 继续画在 Canvas2D 上",
        drawCtx != null && drawCtx.calls.length > beforeIdleResize,
        `${beforeIdleResize} → ${drawCtx == null ? "null" : drawCtx.calls.length}`,
      );

      // 3) device.lost 是 Promise，不抛同步异常；仍要触发同一条降级路径。
      const lostFake = makeStartableFakeGpu();
      let loseDevice;
      lostFake.device.lost = new Promise((resolve) => { loseDevice = resolve; });
      const lostPage = makeApi("", undefined, undefined, { navigator: navigatorFor(lostFake.device) });
      lostPage.venue.canvas = makeCanvas();
      lostPage.venue.status = "init";
      const lostGame = { ...poker, session_id: "lostlegend" };
      await lostPage.paintScene(lostPage.buildScene(lostGame));
      lostPage.view.games = [lostGame];
      lostPage.view.selected = lostGame.session_id;
      elements.get("venue-legend").innerHTML = lostPage.renderLegend(lostGame, lostPage.venue.scene);
      const lostCanvas = lostPage.venue.canvas;
      const lostObserver = lostPage.venue.observer;
      check("设备未丢失前仍在 GPU 后端", lostPage.venue.status === "gpu", String(lostPage.venue.status));
      check("设备丢失前图例写 WebGPU", elements.get("venue-legend").innerHTML.includes("WebGPU"));
      loseDevice({ message: "device lost test" });
      for (let i = 0; i < 20; i += 1) await flush();
      check(
        "device.lost 后换成 Canvas2D 并重绑 observer",
        lostPage.venue.status === "cpu" && lostPage.venue.canvas !== lostCanvas
          && lostPage.venue.ctx2d != null && lostPage.venue.ctx2d.calls.length > 0
          && lostObserver != null && lostObserver.observed.includes(lostPage.venue.canvas),
        `${lostPage.venue.status} / ${lostPage.venue.ctx2d == null ? "no ctx" : lostPage.venue.ctx2d.calls.length}`,
      );
      check(
        "device.lost 走了同一个 WebGPU 绘制失败告警",
        warnings.some((line) => line.includes("WebGPU 绘制失败") && line.includes("设备丢失")),
        warnings.join(" | ").slice(0, 500),
      );
      check(
        "device.lost 降级后图例立即写 Canvas2D",
        elements.get("venue-legend").innerHTML.includes("Canvas2D"),
        elements.get("venue-legend").innerHTML,
      );

      // 4) uncapturederror 事件同样汇入 failOverFromGpu（即使没有被 error scope 捕获）。
      const uncapturedFake = makeStartableFakeGpu();
      const uncapturedHandlers = {};
      uncapturedFake.device.addEventListener = (type, handler) => {
        uncapturedHandlers[type] = handler;
      };
      const uncapturedPage = makeApi("", undefined, undefined, { navigator: navigatorFor(uncapturedFake.device) });
      uncapturedPage.venue.canvas = makeCanvas();
      uncapturedPage.venue.status = "init";
      const uncapturedGame = { ...poker, session_id: "uncleaker" };
      await uncapturedPage.paintScene(uncapturedPage.buildScene(uncapturedGame));
      uncapturedPage.view.games = [uncapturedGame];
      uncapturedPage.view.selected = uncapturedGame.session_id;
      elements.get("venue-legend").innerHTML = uncapturedPage.renderLegend(uncapturedGame, uncapturedPage.venue.scene);
      const uncapturedCanvas = uncapturedPage.venue.canvas;
      const uncapturedObserver = uncapturedPage.venue.observer;
      let prevented = false;
      check("startGpu 注册了 uncapturederror 监听", typeof uncapturedHandlers.uncapturederror === "function");
      if (typeof uncapturedHandlers.uncapturederror === "function") {
        uncapturedHandlers.uncapturederror({
          error: { message: "uncaptured boom" },
          preventDefault() { prevented = true; },
        });
      }
      for (let i = 0; i < 20; i += 1) await flush();
      check(
        "uncapturederror 后换成 Canvas2D、重绑 observer 并 preventDefault",
        prevented && uncapturedPage.venue.status === "cpu"
          && uncapturedPage.venue.canvas !== uncapturedCanvas
          && uncapturedPage.venue.ctx2d != null && uncapturedPage.venue.ctx2d.calls.length > 0
          && uncapturedObserver != null && uncapturedObserver.observed.includes(uncapturedPage.venue.canvas),
        `${uncapturedPage.venue.status} / ${uncapturedPage.venue.ctx2d == null ? "no ctx" : uncapturedPage.venue.ctx2d.calls.length}`,
      );
      check(
        "uncapturederror 降级后图例立即写 Canvas2D",
        elements.get("venue-legend").innerHTML.includes("Canvas2D"),
        elements.get("venue-legend").innerHTML,
      );
    } finally {
      console.warn = savedWarn;
      if (savedResizeObserver === undefined) delete globalThis.ResizeObserver;
      else globalThis.ResizeObserver = savedResizeObserver;
    }
  }

  // ── 36b. 并发重绘：GPU 初始化 single-flight，并且只让最新 scene 上屏 ──
  //
  // 刷新/WS 推送与初始化重叠时，两个未 await 的 paintScene 都曾穿过 status
  // 守卫，各调一次 requestAdapter、各建一套 device 与 pipeline。这里把 adapter
  // 卡在一个手动释放的 Promise 上，让第二次调用必然发生在第一次等待期间。
  const overlapStart = { adapters: 0, devices: 0 };
  const overlapFake = makeStartableFakeGpu();
  let releaseOverlapAdapter;
  const overlapGate = new Promise((resolve) => { releaseOverlapAdapter = resolve; });
  const overlapNavigator = {
    gpu: {
      requestAdapter: async () => {
        overlapStart.adapters += 1;
        await overlapGate;
        return {
          requestDevice: async () => {
            overlapStart.devices += 1;
            return overlapFake.device;
          },
        };
      },
      getPreferredCanvasFormat: () => "bgra8unorm",
    },
  };
  const overlapPage = makeApi("", undefined, undefined, { navigator: overlapNavigator });
  overlapPage.venue.canvas = makeCanvas();
  overlapPage.venue.status = "init";
  const overlapA = overlapPage.buildScene(dice);
  const overlapDice = JSON.parse(JSON.stringify(dice));
  overlapDice.state.last_message = "最晚到的那一帧";
  const overlapB = overlapPage.buildScene(overlapDice);
  const overlapFirst = overlapPage.paintScene(overlapA);
  const overlapSecond = overlapPage.paintScene(overlapB);
  await Promise.resolve();
  check(
    "GPU 初始化等待期间第二次 paintScene 不重入初始化",
    overlapStart.adapters === 1,
    JSON.stringify(overlapStart),
  );
  releaseOverlapAdapter();
  await Promise.all([overlapFirst, overlapSecond]);
  check(
    "重叠 paintScene 只初始化一套 GPU",
    overlapStart.adapters === 1 && overlapStart.devices === 1
      && overlapFake.log.textures === 1 && overlapFake.log.bindGroups === 1,
    JSON.stringify({ overlapStart, ...overlapFake.log }),
  );
  check(
    "重叠 paintScene 只提交最新 scene 一次",
    overlapFake.log.submits === 1 && overlapFake.log.draws === 1 && overlapFake.log.uploads === 1
      && overlapPage.venue.scene === overlapB,
    JSON.stringify(overlapFake.log),
  );
  check(
    "旧 scene 的图集没有覆盖最新 scene",
    overlapPage.venue.atlasKey === overlapB.items.map((item) => item.id).join("|"),
    overlapPage.venue.atlasKey,
  );

  // ── 36c. 初始化之后、图集烘焙的 await 也可以被新 scene 抢先 ──
  //
  // 光有初始化 single-flight 还不够：旧 scene 可能在等头像位图，回来后再上传
  // 并提交，把已画出的新 scene 盖掉。用一个手动闸门让 `createImageBitmap`
  // 悬住，期间送来第二份 scene；只允许最新一份上传和绘制。
  const atlasStart = { adapters: 0, devices: 0 };
  const atlasFake = makeStartableFakeGpu();
  let releaseAtlasBitmap;
  const atlasGate = new Promise((resolve) => { releaseAtlasBitmap = resolve; });
  let atlasBitmapCalls = 0;
  const atlasNavigator = {
    gpu: {
      requestAdapter: async () => {
        atlasStart.adapters += 1;
        return {
          requestDevice: async () => {
            atlasStart.devices += 1;
            return atlasFake.device;
          },
        };
      },
      getPreferredCanvasFormat: () => "bgra8unorm",
    },
  };
  const atlasPage = makeApi("", undefined, undefined, {
    navigator: atlasNavigator,
    image: "ok",
    createImageBitmap: async () => {
      atlasBitmapCalls += 1;
      await atlasGate;
      return { sentinel: "atlas-bitmap" };
    },
  });
  atlasPage.venue.canvas = makeCanvas();
  atlasPage.venue.status = "init";
  const atlasOld = atlasPage.buildScene(avatarGame);
  const atlasNewGame = {
    ...avatarGame,
    session_id: "avatar02",
    roster: [
      { nickname: "Alice 新", avatar: AVATAR },
      { nickname: "Bob 新", avatar: AVATAR },
    ],
  };
  const atlasNew = atlasPage.buildScene(atlasNewGame);
  const atlasOldPaint = atlasPage.paintScene(atlasOld);
  for (let i = 0; i < 20 && atlasBitmapCalls === 0; i += 1) await flush();
  check("图集烘焙已经进入等待头像的 await", atlasBitmapCalls === 1, String(atlasBitmapCalls));
  const atlasNewPaint = atlasPage.paintScene(atlasNew);
  releaseAtlasBitmap();
  await Promise.all([atlasOldPaint, atlasNewPaint]);
  check(
    "图集等待期间的新 scene 顶掉旧 scene 的提交",
    atlasFake.log.submits === 1 && atlasFake.log.draws === 1 && atlasFake.log.uploads === 1
      && atlasPage.venue.scene === atlasNew,
    JSON.stringify(atlasFake.log),
  );
  check(
    "图集等待返回后使用的是最新 scene 的 atlasKey",
    atlasPage.venue.atlasKey === atlasNew.items.map((item) => item.id).join("|"),
    atlasPage.venue.atlasKey,
  );
  check(
    "图集等待期间只初始化一次 GPU",
    atlasStart.adapters === 1 && atlasStart.devices === 1,
    JSON.stringify(atlasStart),
  );

  // ── 36d. CPU 图集烘焙的 await 同样受 generation 守卫 ──
  //
  // 旧 scene 的位图加载回来时，如果 `paintCpuAtlas` 不检查 generation，
  // 它会先用旧 atlas 覆盖 `venue.atlasKey` 并把旧画面画到最新场景上。
  // 依次闸住旧、新两份位图：旧闸先放，第二轮必须已经进入新位图等待，
  // 此时 atlasKey 还不能是旧场景的。
  const cpuAtlasCalls = [];
  let releaseCpuAtlasOld;
  let releaseCpuAtlasNew;
  const cpuAtlasOldGate = new Promise((resolve) => { releaseCpuAtlasOld = resolve; });
  const cpuAtlasNewGate = new Promise((resolve) => { releaseCpuAtlasNew = resolve; });
  const cpuAtlasPage = makeApi("", undefined, undefined, {
    image: "ok",
    createImageBitmap: async () => {
      const call = cpuAtlasCalls.length;
      cpuAtlasCalls.push(call);
      await (call === 0 ? cpuAtlasOldGate : cpuAtlasNewGate);
      return { sentinel: `cpu-atlas-${call}` };
    },
  });
  cpuAtlasPage.venue.status = "cpu";
  cpuAtlasPage.venue.gpu = null;
  const cpuAtlasOldScene = cpuAtlasPage.buildScene(avatarGame);
  const cpuAtlasNewScene = cpuAtlasPage.buildScene({
    ...avatarGame,
    session_id: "avatar03",
    roster: [
      { nickname: "新甲", avatar: nextAvatar },
      { nickname: "新乙", avatar: nextAvatar },
    ],
  });
  const cpuAtlasOldKey = cpuAtlasOldScene.items.map((item) => item.id).join("|");
  const cpuAtlasNewKey = cpuAtlasNewScene.items.map((item) => item.id).join("|");
  const cpuAtlasOldPaint = cpuAtlasPage.paintScene(cpuAtlasOldScene);
  for (let i = 0; i < 50 && cpuAtlasCalls.length === 0; i += 1) await flush();
  check("CPU 图集烘焙进入等待头像的 await", cpuAtlasCalls.length === 1, String(cpuAtlasCalls.length));
  const cpuAtlasNewPaint = cpuAtlasPage.paintScene(cpuAtlasNewScene);
  releaseCpuAtlasOld();
  for (let i = 0; i < 100 && cpuAtlasCalls.length < 2; i += 1) await flush();
  check(
    "CPU 旧图集返回后不覆盖最新 scene 的 atlasKey",
    cpuAtlasCalls.length === 2 && cpuAtlasPage.venue.atlasKey !== cpuAtlasOldKey,
    `${cpuAtlasCalls.length} 次烘焙 / key=${cpuAtlasPage.venue.atlasKey === cpuAtlasOldKey ? "old" : String(cpuAtlasPage.venue.atlasKey)}`,
  );
  releaseCpuAtlasNew();
  await Promise.all([cpuAtlasOldPaint, cpuAtlasNewPaint]);
  check(
    "CPU 图集等待期间的最新 scene 最终胜出",
    cpuAtlasPage.venue.atlasKey === cpuAtlasNewKey
      && cpuAtlasPage.venue.ctx2d != null
      && cpuAtlasPage.venue.ctx2d.calls.some((call) => call[0] === "drawImage" && call[1] === cpuAtlasPage.venue.atlas.canvas),
    cpuAtlasPage.venue.atlasKey,
  );

  // ── 37. 行动者的思考秒数：tick 改场景项并重绘 ──
  //
  // 上面的场景断言只证明 buildScene 写了「行动 N 秒」。若 `tick()` 仍去改早已
  // 不存在的 `[data-since]` 元素，画布上的秒数会永远停在第一次构建的那一刻。
  const thinkTickPage = makeApi("");
  thinkTickPage.venue.canvas = makeCanvas();
  thinkTickPage.venue.status = "cpu";
  thinkTickPage.venue.gpu = null;
  thinkTickPage.setObserved("abcd1234", { turnAt: Date.now() - 3000 });
  await thinkTickPage.paintScene(thinkTickPage.buildScene(poker));
  const tickCtx = thinkTickPage.venue.ctx2d;
  const thinkingItem = () => thinkTickPage.venue.scene.items.find((item) => item.thinking != null);
  const thinkingStart = thinkingItem();
  check(
    "场景里带着行动者的思考项",
    thinkingStart != null && thinkingStart.text === "行动 3 秒",
    thinkingStart == null ? "缺失" : thinkingStart.text,
  );
  const callsBeforeTick = tickCtx == null ? 0 : tickCtx.calls.length;
  if (thinkingStart != null) thinkingStart.thinking.since = Date.now() - 6000;
  thinkTickPage.tick();
  for (let i = 0; i < 3; i += 1) await flush();
  const thinkingEnd = thinkingItem();
  check(
    "tick 把思考秒数刷新到新值",
    thinkingEnd != null && thinkingEnd.text === "行动 6 秒" && thinkingEnd.id.includes("行动 6 秒"),
    thinkingEnd == null ? "缺失" : thinkingEnd.text,
  );
  check(
    "tick 之后重绘了画布",
    tickCtx != null && tickCtx.calls.length > callsBeforeTick,
    `${callsBeforeTick} → ${tickCtx == null ? "null" : tickCtx.calls.length}`,
  );

  // ── 38. 回放切到读不出来的录制：舞台与状态必须清干净 ──
  //
  // 先播上一条，再点一条 404 的录制。若失败分支只贴遮罩，上一份的标题、图例与
  // 详情（可能含秘密）仍留在屏幕上；再点遮挡开关，`renderStage(true)` 会拿残留
  // 的 `view.games` / `view.selected` 把旧录制按新遮挡态重画并盖住错误。
  const GOOD_REPLAY = {
    meta: {
      session_id: "good0001",
      started_at_unix_ms: 1_700_000_000_000,
      game_type: "poker",
      display_name: "Poker",
      capacity: 3,
    },
    frames: [
      { t: 0, seq: 1, state: JSON.parse(JSON.stringify(poker.state)) },
      { t: 1_000, seq: 2, state: JSON.parse(JSON.stringify(poker.state)) },
    ],
  };
  const switchReplay = makeApi("?replay=list", undefined, (url) => {
    if (url.endsWith("/api/v1/admin/replays")) {
      return {
        recording: true,
        replays: [
          { id: "good0001", game_type: "poker", display_name: "Poker", started_at_unix_ms: 1_700_000_000_000, frame_count: 2, duration_ms: 1_000 },
          { id: "bad0001", game_type: "poker", display_name: "Poker", started_at_unix_ms: 1_700_000_000_000, frame_count: 2, duration_ms: 1_000 },
        ],
      };
    }
    if (url.endsWith("/api/v1/admin/replays/good0001")) return GOOD_REPLAY;
    if (url.endsWith("/api/v1/admin/replays/bad0001")) return { status: 404, statusText: "Not Found" };
    return undefined;
  });
  for (let i = 0; i < 4; i += 1) await flush();
  check("录制列表挂在两张卡片上", railNodes.has("good0001") && railNodes.has("bad0001"));
  if (railNodes.has("good0001")) railNodes.get("good0001").handlers.click();
  for (let i = 0; i < 6; i += 1) await flush();
  const staleHead = elements.get("venue-head").innerHTML;
  const staleLegend = elements.get("venue-legend").innerHTML;
  const staleDetail = elements.get("detail").innerHTML;
  check(
    "切到坏录制前确实在播上一条",
    switchReplay.view.games.length === 1 && switchReplay.view.selected === "good0001"
      && staleHead.length > 0 && staleLegend.length > 0 && staleDetail.length > 0,
    `${switchReplay.view.games.length} / ${switchReplay.view.selected} / ${staleHead.length} / ${staleLegend.length} / ${staleDetail.length}`,
  );
  if (railNodes.has("bad0001")) railNodes.get("bad0001").handlers.click();
  for (let i = 0; i < 4; i += 1) await flush();
  check(
    "读不出的录制显示错误遮罩",
    elements.get("venue-blank").innerHTML.includes("读不到这条录制"),
    elements.get("venue-blank").innerHTML.slice(0, 200),
  );
  check(
    "失败后清掉标题与图例",
    elements.get("venue-head").innerHTML === "" && elements.get("venue-legend").innerHTML === "",
    `${elements.get("venue-head").innerHTML.slice(0, 80)} | ${elements.get("venue-legend").innerHTML.slice(0, 80)}`,
  );
  check(
    "失败后清掉信息层与旧对局状态",
    elements.get("detail").innerHTML === ""
      && switchReplay.view.games.length === 0 && switchReplay.view.selected === null
      && switchReplay.view.renderedSig === null,
    `${elements.get("detail").innerHTML.slice(0, 120)} / ${switchReplay.view.games.length} / ${switchReplay.view.selected} / ${switchReplay.view.renderedSig}`,
  );
  elements.get("toggle-secrets").handlers.click();
  await flush();
  check(
    "失败后切遮挡不重画旧录制，仍显示失败原因",
    elements.get("detail").innerHTML === ""
      && elements.get("venue-blank").innerHTML.includes("读不到这条录制")
      && switchReplay.view.games.length === 0,
    `${elements.get("detail").innerHTML.slice(0, 80)} / ${elements.get("venue-blank").innerHTML.slice(0, 120)}`,
  );

  // ── 39. 镜头缓动：目标变了要真的逐帧靠过去 ──
  //
  // `buildScene` 的相机只是目标值。删掉 `animateCamera` 的循环或 `renderStage`
  // 里的 `nudgeCamera()`，屏幕会永远停在初始机位，而所有场景断言照样全绿。
  const rafCalls = [];
  const rafPage = makeApi("", undefined, undefined, {
    raf: (callback) => {
      rafCalls.push(callback);
      return rafCalls.length;
    },
  });
  const rafCanvas = makeCanvas();
  rafPage.venue.canvas = rafCanvas;
  rafPage.venue.status = "cpu";
  rafPage.venue.gpu = null;
  rafPage.venue.ctx2d = rafCanvas.getContext("2d");
  rafPage.venue.camera = { x: 500, y: 280, zoom: 1 };
  const camTarget = { x: 540, y: 300, zoom: 1.06 };
  rafPage.venue.scene = { items: [], camera: camTarget, seats: [], slots: 0, finished: false };
  rafPage.venue.target = camTarget;
  rafPage.venue.bornAt.clear();
  rafPage.venue.frame = null;
  const rafCtx = rafPage.venue.ctx2d;
  const rafCallsBefore = rafCtx == null ? 0 : rafCtx.calls.length;
  let camSteps = 0;
  do {
    rafPage.animateCamera();
    camSteps += 1;
  } while (rafPage.venue.frame != null && camSteps < 400);
  // 第一次烘焙图集要等一个 async 往返；真实浏览器在每个 rAF 之间会排空
  // microtask，这里同步循环结束后补一次同样的排空，再数最终画了几次。
  for (let i = 0; i < 5; i += 1) await flush();
  const settled = rafPage.venue.camera;
  check(
    "镜头缓动逐帧收敛到目标机位",
    camSteps < 400 && rafPage.venue.frame === null
      && Math.abs(settled.x - camTarget.x) <= 0.4 && Math.abs(settled.y - camTarget.y) <= 0.4
      && Math.abs(settled.zoom - camTarget.zoom) <= 0.001,
    `${camSteps} 步 → ${JSON.stringify(settled)} / frame=${rafPage.venue.frame}`,
  );
  check(
    "缓动期间每帧都重绘",
    rafCtx != null && rafCtx.calls.length > rafCallsBefore && rafCalls.length >= 1,
    `${rafCallsBefore} → ${rafCtx == null ? "null" : rafCtx.calls.length} / raf=${rafCalls.length}`,
  );

  // `renderStage` 画完一帧后必须启动缓动：只调 `animateCamera` 证明不了它会被
  // 调度。给一份挂起的对局列表，`applyGames` 走真实的 renderStage 接线。
  let wiredRaf = 0;
  const wiredPage = makeApi("", undefined, undefined, {
    raf: () => {
      wiredRaf += 1;
      return wiredRaf;
    },
  });
  const wiredGame = { ...poker, session_id: "wirecam1" };
  const wiredScene = wiredPage.buildScene(wiredGame);
  wiredPage.venue.status = "cpu";
  wiredPage.venue.gpu = null;
  wiredPage.applyGames([wiredGame], Date.now());
  for (let i = 0; i < 4; i += 1) await flush();
  check(
    "renderStage 画完后启动镜头缓动",
    wiredRaf >= 1 && wiredPage.venue.frame != null,
    `raf=${wiredRaf} / frame=${wiredPage.venue.frame}`,
  );
  check(
    "场景目标机位来自 buildScene",
    wiredPage.venue.scene != null && wiredPage.venue.target != null
      && wiredPage.venue.target.x === wiredScene.camera.x
      && wiredPage.venue.target.y === wiredScene.camera.y
      && wiredPage.venue.target.zoom === wiredScene.camera.zoom,
    `${JSON.stringify(wiredPage.venue.target)} vs ${JSON.stringify(wiredScene.camera)}`,
  );

  // ── 40. 遮挡开关必须真的重画；只改 URL/布尔量不算 ──
  {
    const liveMaskPage = makeApi("");
    liveMaskPage.applyGames([{ ...dice, session_id: "masklive", capacity: 2, created_at: 1_000 }], 1_000);
    for (let i = 0; i < 20 && liveMaskPage.venue.scene == null; i += 1) await flush();
    const liveBeforeScene = liveMaskPage.venue.scene;
    const liveToggle = elements.get("toggle-secrets");
    check(
      "直播未遮挡时场景含骰面且明细含 all_dice",
      liveMaskPage.view.secrets === true && liveBeforeScene != null
        && idsOf(liveBeforeScene).some((id) => id.startsWith("die:"))
        && elements.get("detail").innerHTML.includes("all_dice"),
      elements.get("detail").innerHTML.slice(0, 200),
    );
    liveToggle.handlers.click();
    await flush();
    await flush();
    const liveAfterScene = liveMaskPage.venue.scene;
    check(
      "直播点击遮挡后场景/明细/地址立即更新",
      liveMaskPage.view.secrets === false && liveAfterScene !== liveBeforeScene
        && !idsOf(liveAfterScene).some((id) => id.startsWith("die:"))
        && !elements.get("detail").innerHTML.includes("all_dice")
        && (liveMaskPage.written.at(-1) ?? "").includes("mask=1"),
      (liveMaskPage.written.at(-1) ?? ""),
    );
    liveToggle.handlers.click();
    await flush();
    await flush();
    check(
      "直播再切回遮挡后场景/明细/地址恢复",
      liveMaskPage.view.secrets === true
        && idsOf(liveMaskPage.venue.scene).some((id) => id.startsWith("die:"))
        && elements.get("detail").innerHTML.includes("all_dice")
        && !(liveMaskPage.written.at(-1) ?? "").includes("mask=1"),
      `${liveMaskPage.written.at(-1) ?? ""} / ${elements.get("detail").innerHTML.slice(0, 100)}`,
    );

    const replayMaskPage = makeApi("?replay=toggmask", undefined, (url) => {
      if (url.endsWith("/api/v1/admin/replays/toggmask")) {
        return {
          meta: {
            session_id: "toggmask",
            started_at_unix_ms: 1_700_000_000_000,
            game_type: "dice",
            display_name: "D",
            capacity: 2,
          },
          frames: maskFrames,
        };
      }
      if (url.endsWith("/api/v1/admin/replays")) return { recording: true, replays: [] };
      return undefined;
    });
    for (let i = 0; i < 20 && replayMaskPage.venue.scene == null; i += 1) await flush();
    const replayBeforeScene = replayMaskPage.venue.scene;
    const replayToggle = elements.get("toggle-secrets");
    check(
      "回放未遮挡时场景含骰面且明细含 all_dice",
      replayMaskPage.view.secrets === true && replayBeforeScene != null
        && idsOf(replayBeforeScene).some((id) => id.startsWith("die:"))
        && elements.get("detail").innerHTML.includes("all_dice"),
      `${replayMaskPage.view.secrets} / ${elements.get("detail").innerHTML.slice(0, 200)}`,
    );
    replayToggle.handlers.click();
    await flush();
    await flush();
    const replayAfterScene = replayMaskPage.venue.scene;
    check(
      "回放点击遮挡后场景/明细/地址立即更新",
      replayMaskPage.view.secrets === false && replayAfterScene !== replayBeforeScene
        && !idsOf(replayAfterScene).some((id) => id.startsWith("die:"))
        && !elements.get("detail").innerHTML.includes("all_dice")
        && (replayMaskPage.written.at(-1) ?? "").includes("mask=1"),
      `${replayMaskPage.written.at(-1) ?? ""} / ${elements.get("detail").innerHTML.slice(0, 200)}`,
    );
    replayToggle.handlers.click();
    await flush();
    await flush();
    check(
      "回放再切回遮挡后场景/明细/地址恢复",
      replayMaskPage.view.secrets === true
        && idsOf(replayMaskPage.venue.scene).some((id) => id.startsWith("die:"))
        && elements.get("detail").innerHTML.includes("all_dice")
        && !(replayMaskPage.written.at(-1) ?? "").includes("mask=1"),
      `${replayMaskPage.written.at(-1) ?? ""} / ${elements.get("detail").innerHTML.slice(0, 200)}`,
    );
  }

  // ── 41. 回放选择：旧请求迟到不得覆盖新选择；失败项允许重试 ──
  {
    const replayFrame = JSON.parse(JSON.stringify(maskFrames[0]));
    const replayMeta = (id) => ({
      session_id: id,
      started_at_unix_ms: 1_700_000_000_000,
      game_type: "dice",
      display_name: id,
      capacity: 2,
    });
    const raceList = {
      recording: true,
      replays: [
        { id: "race-a", game_type: "dice", display_name: "A", started_at_unix_ms: 1_700_000_000_000, frame_count: 1, duration_ms: 0 },
        { id: "race-b", game_type: "dice", display_name: "B", started_at_unix_ms: 1_700_000_000_000, frame_count: 1, duration_ms: 0 },
      ],
    };
    let releaseA;
    const gateA = new Promise((resolve) => { releaseA = resolve; });
    const race = makeApi("?replay=list", undefined, (url) => {
      if (url.endsWith("/api/v1/admin/replays")) return raceList;
      if (url.endsWith("/api/v1/admin/replays/race-a")) return gateA;
      if (url.endsWith("/api/v1/admin/replays/race-b")) return { meta: replayMeta("race-b"), frames: [replayFrame] };
      return undefined;
    });
    for (let i = 0; i < 10; i += 1) await flush();
    const firstReplay = race.enterReplay("race-a");
    await flush();
    const secondReplay = race.enterReplay("race-b");
    await flush();
    releaseA({ meta: replayMeta("race-a"), frames: [replayFrame] });
    await Promise.all([firstReplay, secondReplay]);
    for (let i = 0; i < 3; i += 1) await flush();
    check(
      "回放快速切换时旧响应不覆盖新选择",
      race.player.id === "race-b" && race.player.meta?.session_id === "race-b"
        && race.player.frames.length === 1
        && (race.written.at(-1) ?? "").includes("replay=race-b"),
      `${race.player.id} / ${race.player.meta?.session_id} / ${race.written.at(-1)} / frames=${race.player.frames.length}`,
    );

    let retryAttempts = 0;
    const retryList = {
      recording: true,
      replays: [{
        id: "retry-next",
        game_type: "dice",
        display_name: "Retry",
        started_at_unix_ms: 1_700_000_000_000,
        frame_count: 1,
        duration_ms: 0,
      }],
    };
    const retry = makeApi("?replay=list", undefined, (url) => {
      if (url.endsWith("/api/v1/admin/replays")) return retryList;
      if (url.endsWith("/api/v1/admin/replays/retry-next")) {
        retryAttempts += 1;
        if (retryAttempts === 1) return { status: 500, statusText: "Server Error" };
        return { meta: replayMeta("retry-next"), frames: [replayFrame] };
      }
      return undefined;
    });
    for (let i = 0; i < 10; i += 1) await flush();
    const retryNode = railNodes.get("retry-next");
    check("失败重试前列表里有该录制入口", retryNode != null && typeof retryNode.handlers.click === "function");
    retryNode.handlers.click();
    await flush();
    await flush();
    check(
      "录制读失败后记录的是失败而不是已加载",
      retryAttempts === 1 && retry.view.replayFailure != null
        && retry.player.meta == null && retry.player.frames.length === 0,
      `attempts=${retryAttempts} / failure=${JSON.stringify(retry.view.replayFailure)} / frames=${retry.player.frames.length}`,
    );
    retryNode.handlers.click();
    await flush();
    await flush();
    check(
      "同一条录制失败后再次点击可以重新加载",
      retryAttempts === 2 && retry.view.replayFailure == null
        && retry.player.meta?.session_id === "retry-next" && retry.player.frames.length === 1,
      `attempts=${retryAttempts} / failure=${JSON.stringify(retry.view.replayFailure)} / meta=${retry.player.meta?.session_id} / frames=${retry.player.frames.length}`,
    );
  }

  await checkReplayAnimation();
  await checkLongCallAtlas();
  console.log(failures === 0 ? "\nALL PASS" : `\n${failures} FAILURES`);
  process.exit(failures === 0 ? 0 : 1);
})();
