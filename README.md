# agent-game

AI Agent 游戏框架（Rust 实现）— 新游戏实现 `GameEngine` 并注册 `GameMeta` 后，MCP 工具、REST 路由、Admin 页面自动生效。

## 架构

```mermaid
flowchart TB
    subgraph Agent["Agent 运行时"]
        LLM[LLM]
        MC["MCP 客户端<br/>streamable-http"]
    end

    subgraph Server["agent-game-server :8800"]
        direction TB
        MCP["/mcp<br/>rmcp StreamableHttpService"]
        REST["/api/v1/games/*"]
        Admin["/api/v1/admin/*<br/>WS /api/v1/admin/ws"]
        GM["GameManager<br/>session 路由 + 生命周期"]
        subgraph Games["Games"]
            GN[GuessNumberEngine]
            LD[LiarsDiceEngine]
            TH[TexasHoldemEngine]
        end
        Poller["poller<br/>唯一超时结算点"]
    end

    LLM <--> MC
    MC <-->|"JSON-RPC over Streamable HTTP"| MCP
    MCP --> GM
    REST --> GM
    Admin --> GM
    GM --> GN
    GM --> LD
    GM --> TH
    Poller --> GM

    style Agent fill:#1f6feb22,stroke:#58a6ff
    style Server fill:#d2991d22,stroke:#d2991d
```

五个 crate，职责单一，依赖方向单向：

| crate | 职责 | 依赖 |
|---|---|---|
| `agent-game-server-infra` | 预算、配置、错误、身份、等待原语、提示词、参数解析 | 无网络、无 axum |
| `agent-game-server-domain` | 引擎协议、大厅匹配、会话生命周期、注册表、监督者 | infra |
| `agent-game-server-core` | 具体规则（德州扑克、大话骰、猜数字） | domain + infra |
| `agent-game-server-mcp` | `rmcp::ServerHandler` 适配：工具定义 + 一次调用 | core + rmcp |
| `agent-game-server-server` | axum app：REST + Admin + WS + `/mcp` 挂载 + 轮询 | core + mcp + axum |

分层由 crate 边界强制：每层都不依赖它上面那层，反向依赖会让 cargo 在循环依赖检查处
直接失败。这条约束原先靠字符串匹配校验，四代写法都被绕过（`super::super::`、`crate ::`、
表达式里的类型路径、`use crate as root`），因为文本匹配无法穷尽 Rust 的模块引用语法。
见 `AGENTS.md` 第 16 条。

三条入口共用同一份 `AppState`（注册表、manager、配置、admin token），因此身份与会话
判断不会在三条路径上分叉。

新增游戏时，新引擎实现 `GameEngine` trait，注册一个 `GameMeta`（机器键 + 展示名 +
玩家模式 + 构造函数），MCP 工具面与 admin 展示名全部自动生效。

## 端点

| 端点 | 用途 |
|---|---|
| `GET /health` | `{ok, version, games, sessions}` |
| `GET /api/v1/games/tools` | 工具定义，按游戏分组，带 `display_name` 与 `player_mode` |
| `GET /api/v1/games/tools/{id}` | 单个游戏的工具面 |
| `POST /api/v1/games/{id}` | 创建/加入 session（`id` 此时是游戏类型） |
| `POST /api/v1/games/{id}/actions` | 执行动作；`action=state` 走阻塞等待 |
| `GET /api/v1/games/{id}` | 公开视图，不含秘密字段 |
| `GET /api/v1/games/{id}/players/{idx}` | 玩家视角；多人游戏需 `X-Player-Token` 头；立即返回 |
| `GET /api/v1/admin/games` | 对局列表，每局带 `state`（含秘密；需 `X-Admin-Token`） |
| `GET /api/v1/admin/games/{id}` | 单局详情（同样含秘密，供脚本与人工排查） |
| `GET /api/v1/admin/replays` | 录制列表（需 `X-Admin-Token`；未开启录制时 `recording: false`） |
| `GET /api/v1/admin/replays/{id}` | 一条录制的 meta 与全部帧（需 `X-Admin-Token`） |
| `POST /api/v1/admin/prompts/reload` | 提示词热重载 |
| `GET /admin?token=` | 观战大厅；只在已出示正确 token 时注入 `window.ADMIN_TOKEN` |
| `WS /api/v1/admin/ws?token=` | 实时推送；浏览器无法设置自定义头，token 走查询参数 |
| `POST /mcp` | MCP over Streamable HTTP |

资源 id 的路径参数统一命名为 `{id}`，玩家索引写作 `{idx}`。axum 0.8 把
`/games/{game_type}` 与 `/games/{session_id}` 视为同一个匹配形状，不同参数名会让其中
一条注册失败；语义由 HTTP 方法区分。

多人游戏的 `join`（REST 的 `action=join` 与 MCP 的 `<game>_join`）必须带 `nickname` 与
`avatar_svg`。任一字段缺失、类型不对或校验失败都会在进入等待前直接返回错误，并点名
相应字段。完整的字段规则见 [docs/client.md](docs/client.md) 的「入场的两个字段」。

旧版端点与新版的完整映射见 [`docs/legacy/migration.md`](docs/legacy/migration.md)。

## 快速开始

```bash
# 构建
cargo build --release

# 启动（默认 0.0.0.0:8800）
cargo run --release

# 自定义端口与时限
cargo run --release -- --port 9000 --block-budget 30 --turn-timeout 45

# 开启观战录制（每局一个 <session_id>.jsonl，供回放读取）
cargo run --release -- --record-dir ./replays
```

启动时会打印 admin token（未设置 `AGENT_GAME_ADMIN_TOKEN` 时为本次运行随机生成）：

```
🎮 agent-game starting...
   Game API:   http://localhost:8800
   Admin:      http://localhost:8800/admin?token=<TOKEN>
   Admin 查询头: X-Admin-Token: <TOKEN>
   MCP:        http://localhost:8800/mcp
```

MCP 端点由服务端自身提供：`http://127.0.0.1:8800/mcp`（Streamable HTTP），Agent 直接连接，本地无需任何可执行产物。

### Agent MCP 配置

```yaml
- id: mcp-agent-game
  name: '@deepseek-ai/dsh-mcp-client'
  config:
    serverName: agent_game
    transport: streamable-http
    url: http://127.0.0.1:8800/mcp
    toolCallTimeoutMs: 70000
```

工具名带 `mcp__agent_game__` 前缀（`serverName: agent_game` 决定的），例如
`mcp__agent_game__liars_dice_join`、`mcp__agent_game__guess_number_guess`。

`toolCallTimeoutMs` 应比服务端的等待预算至少多 10 秒，为协议往返留出余量。服务端预算默认 55 秒，可用 `--block-budget` 或 `Config::block_budget` 调整；上面的示例据此取 70000。把该值设为 60000 时，相对默认的 55 秒只剩 5 秒余量，低于 `AGENTS.md` 第 2 条要求的 10 秒。

完整的接入说明见 [docs/client.md](docs/client.md)：MCP 与 REST 两种方式、入场的
`nickname` 与 `avatar_svg`、身份与会话的区别、`timeout` 语义、常见误解。

`state` 工具接受可选参数 `timeout`（秒）：省略或传 `null` 时用满当前等待预算；数值被夹到 `[0, 当前预算]`，`0` 表示本次不等待、立即返回；非数值（含 `bool`、字符串）以及 `NaN`、`±Inf` 都会报错。解析与等待原语分别位于 `agent_game_server_infra::budget::resolve_budget()` 与 `agent_game_server_infra::wait::wait_for()`，MCP 与 REST 两条传输共用同一份实现。

### 环境变量

| 变量 | 说明 |
|---|---|
| `AGENT_GAME_ADMIN_TOKEN` | Admin 鉴权令牌。未设置时在启动时随机生成，并由启动横幅输出 |
| `AGENT_GAME_PROMPT_DIR` | 提示词目录（可选）。设置后覆盖内置模板，`prompts/reload` 重新从磁盘读取 |
| `RUST_LOG` | 日志级别，默认 `agent_game=info,warn` |

## 引擎协议

```rust
pub trait GameEngine: std::fmt::Debug + Send {
    fn game_type(&self) -> &'static str;              // 机器键：URL、工具名前缀、匹配键
    fn player_mode(&self) -> PlayerMode;              // Single | Multi
    fn finished_states(&self) -> &'static [&'static str];  // 有默认值
    fn sensitive_keys(&self) -> &'static [&'static str];   // 仅供测试当期望清单
    fn phase(&self) -> &'static str;
    fn admin_view(&self) -> Value;                    // 含秘密
    fn public_view(&self) -> Value;                   // 由构造保证不含秘密
    fn player_view(&self, idx: Option<usize>) -> Result<PlayerView, EngineError>;
    fn handle_action(&mut self, action: &str, params: ActionParams) -> Result<PlayerView, EngineError>;
    fn check_timeout(&mut self, now: Instant) -> Result<Option<TimeoutEvent>, EngineError>;
    fn signal(&self) -> Arc<ChangeSignal>;            // 等待原语
    fn is_ready_for(&self, idx: usize) -> bool;       // 有默认值：单人游戏永不等待
    fn prompts(&self) -> &PromptStore;
    // …还有 find_player_by_token / player_tokens / normalized_setup / seat_capacity
}
```

三个设计要点分别对应旧实现中的一个问题：

1. `admin_view` 与 `public_view` 分别构造。旧实现先返回全量 JSON 再按名字删键，
   `secret_keys` 拼错一个字母会静默泄密；改为分别构造后，漏写字段会让对应测试
   失败。
2. 全同步，等待由框架处理。引擎只提供就绪判断（`is_ready_for`）与变化通知原语
   （`signal`）；等待循环在 `agent_game_server_infra::wait::wait_for`。因此
   `dyn GameEngine` 可直接使用。
3. `check_timeout` 返回 `Result`。布尔返回值无法区分没有超时与引擎出错；manager
   逐 session 隔离错误，单个引擎出错不影响其余对局。

## 测试与验收

```bash
cargo fmt --all -- --check          # 格式
cargo clippy --all-targets -- -D warnings   # 静态检查
cargo test                          # 单元 + 集成
node tools/verify-admin-ui.js       # Admin 页面场景与渲染逻辑（Node）
cargo llvm-cov --workspace --summary-only   # 覆盖率
cargo mutants -p agent-game-server-core --config .config/mutants.toml \
  --test-package agent-game-server-core --test-package agent-game-server-mcp \
  --test-package agent-game-server-server       # 变异测试
```

每条命令的作用见代码块注释。`node tools/verify-admin-ui.js` 需要 Node.js，全部断言
通过时打印 `ALL PASS` 并以退出码 0 结束。

覆盖率只说明某行被执行过，不说明这条规则有测试保障；`cargo mutants` 回答的是后一个问题。

测试分四层：

| 层 | 位置 | 判据 |
|---|---|---|
| 规则层 | `core` 的 `#[cfg(test)]` 模块 | 给定骰子与动作序列，结果必须确定 |
| 整局层 | `crates/agent-game-core/tests/full_game.rs` | 固定种子跑到底，每手都合法 |
| 契约层 | `crates/agent-game-server/tests/http_contract.rs`、`mcp_transport.rs` | 调用方得到的结果：状态码、错误类别、秘密边界、鉴权 |
| 不变量层 | `crates/agent-game-server/tests/invariants.rs` | 必须永远成立的规则（百搭、通知、秘密、终态） |

## 当前游戏

| 游戏 | 类型 | 说明 |
|------|------|------|
| 猜数字 | 单人 | 1-100 范围内猜目标数字 |
| 大话骰 | 多人 | 2–16 人；吹牛/撒谎骰子，轮流叫数，1 百搭；3 人及以上时每输一轮掉一颗骰子，骰子全部失去后出局 |
| 德州扑克 | 多人 | 无限注德州扑克，2-8 人；固定盲注 1/2，筹码面额 1/5/25；首位玩家用 `player_count` 与 `starting_stack_bb`（20-100 个大盲）定桌，盲注轮转、四个下注轮、边池结算、筹码淘汰，完成 50 手后按筹码判胜 |

## 观战大厅（管理后台）

http://localhost:8800/admin?token=&lt;ADMIN_TOKEN&gt;

页面是一个只读观战大厅：左栏列出在播对局（进行中的排在前面，同组内按「最近有动作」
排序）；右侧上半部是每帧重绘的牌桌——椭圆桌面、环绕座位、座位卡（昵称 + 头像）、空位、
公共牌与底池、当前叫数，镜头随当前行动者缓动推近；下半部是这一局的文字信息：
指标条、事件流、上一手的摊牌明细与原始状态。地址栏中的 `?game=<id>` 是该桌的链接，
可以分享（`?mask=1` 打开时为遮挡态）。页面加载时会把凭证存入本标签页的
`sessionStorage` 并从地址栏移除 token，因此之后复制或分享的链接不含 token；对方需要
自己的 token 才能获取数据。

- **按数据结构渲染**：页面按 `state` 内部字段的形态渲染；顶层 `capacity` 与 `roster` 另供空位数和座位卡。`players` 为数组时渲染座位（对象数组带筹码，字符串
  数组仅显示昵称），`board` 为数组时渲染公共牌，`hole_cards` / `all_dice` 是秘密牌面，
  `action_log` / `call_history` / `guesses` 是事件流。新引擎接入后无需改动即可显示，
  无法识别的字段进入页面底部的「原始状态」
- **空位**：座位数由引擎通过 `GameEngine::seat_capacity()` 自报，随
  `GET /api/v1/admin/games` 每局条目的 `capacity` 下发。`null` 表示该游戏没有座位
  概念；等待中的牌桌按 `capacity` 渲染空位，可看出尚缺的座位数
- **座位卡**：昵称与头像由框架层校验后放进该条目的 `roster`（字段规则见
  [docs/client.md](./docs/client.md) 的「入场的两个字段」）。`roster[n]` 对应引擎
  `players[n]`（按入场顺序编号，见 `AGENTS.md` 第 20 条）。昵称拒绝控制字符、不可见
  字符与组合附加符号（按 Unicode General_Category 的 Mn/Mc/Me 判定）；头像按白名单
  重建为规范化 SVG
- **只读**：页面只发起读请求（`/actions` 是 Agent 的入口）。实时模式调用
  `GET /api/v1/admin/games` 与 `WS /api/v1/admin/ws`；回放模式调用
  `GET /api/v1/admin/replays` 与 `GET /api/v1/admin/replays/{id}`
- **遮挡开关**：关闭「上帝视角」后，底牌、骰面、目标值与原始状态一并遮挡（用于转播
  或截图），座位仍显示牌背张数——张数是桌面公开信息，牌面不是公开信息。公共牌与
  上一手的摊牌不遮挡：这些数据已由引擎放入 `public_view`，观众可见
- **实时推送**：WebSocket 推送状态变化信号，页面随后重新拉取全量数据；断线后自动
  退回 3 秒轮询

`target` / `all_dice` / `seed` 这类秘密信息仅通过 `/api/v1/admin/*` 可见，
`GET /api/v1/games/{id}` 只返回公开视图。

`GET /admin` 的凭证是可选的：携带正确的 `?token=` 或 `X-Admin-Token` 时才注入
`window.ADMIN_TOKEN`，否则只返回页面骨架。

### 牌桌渲染

牌桌画在 `<canvas>` 上。两条渲染路径共用 `buildScene` 产出的场景数据与 `bakeAtlas`
烘焙的同一份图集（`venue.atlas` 的 canvas 与 rects）：

- **WebGPU**（`navigator.gpu` 可用，且 adapter、device 与管线都初始化成功）：场景项
  （桌面、座位、文字、牌、骰子、头像、筹码）先由 `bakeAtlas` 烘进一张图集（把各场景项
  画进同一张位图并记录矩形），再由 instanced quad（同一个四边形实例批量绘制多次）管线
  把图集里的场景项画到画布
- **Canvas2D**（GPU 后端初始化失败时：没有 `navigator.gpu`、没有 adapter 或 device、
  取不到 webgpu 上下文，或管线校验失败）：按同一份 `venue.atlas` 的 canvas 与 rects，
  用 `drawImage` 逐项取用

桌面下方的地面网格线以线段绘制，不进图集，只在 Canvas2D 路径出现；文字、牌面、
骰子、头像与筹码则都取自同一份烘焙图集。

`paintScene` 通过 `requestPaint` 驱动重绘，同一时刻只运行一条重绘链：每次
请求递增 `generation`，每个 `await` 返回后比对 `generation`，过期结果被丢弃，随后按
最新场景重绘。GPU 初始化只由一条链执行；镜头缓动与窗口变化触发的重绘进入同一队列，
回放重置则递增 `generation` 使在途结果失效。

### 回放

回放要求服务端以 `--record-dir <dir>` 启动，并且目录中至少有一条录制。

观战大厅右上角的「回放」按钮（或直接打开 `/admin?replay=list`）进入录制列表，点击
一条记录即可播放。单局链接为 `/admin?replay=<id>`，其中 `<id>` 是录制文件名去掉
`.jsonl`。播放时顶部提供播放、暂停、倍速与进度条，「已经过 N 秒」与「N 秒前有动作」
跟随播放进度。回放与实时模式共用同一套渲染，「上帝视角」的遮挡在回放中同样生效。

录制文件由一行 `meta` 与若干帧组成：

```
{"kind":"meta","session_id":"455844bb","game_type":"texas_holdem","display_name":"德州扑克","started_at_unix_ms":1797085514123,"capacity":3}
{"t":187,"seq":1,"state":{...},"roster":[{"nickname":"Alice","avatar":"<svg …>"}]}
{"t":1500,"seq":2,"state":{...}}
```

首行以 `kind: "meta"` 标识，带 `session_id`、`game_type`、`display_name`、
`started_at_unix_ms`（该局开局的绝对时刻）与 `capacity`（这张桌的座位数）。每帧带
`seq`（本局内的序号，从 1 递增）、`t`（距本局开局的毫秒）与 `state`（那一刻含秘密的
状态快照），座位卡变化时还带 `roster`；`started_at_unix_ms + t` 得到那一帧的墙钟
时间。

座位数整局不变，只写在 `meta` 里。单人局的 `capacity` 是 `null`；`capacity` 字段加入
之前录下的文件没有这个键，页面按「没有声明座位数」处理——只画已入场的座位，不画空位。

读取录制时，座位卡沿用从当前帧向前回溯找到的最近一条 `roster`（一套八张头像有
几十 KB，逐帧重复写入会把录制从几百 KB 变成几十 MB）；没有 `roster` 的旧录制退回
引擎提供的名字，头像位置显示首字母。

录制目录包含全部秘密（底牌、骰面、`target`、`seed`），不应作为静态文件目录
对外发布。
