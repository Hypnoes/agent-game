# AGENTS.md

改动本仓库时必须遵守的硬约束。每一条都来自实测中暴露的问题。

Rust 重写（见 `docs/issues/004-riir.md`）保留了全部旧约束的意图，但多数约束
的形态变了：旧版依赖文档纪律与 `except Exception` 维持的限制，现在由类型与结构表达。
下文逐条列出当前约束及其验证依据。

---

## 1. `/mcp` 不能重定向到 `/mcp/`

MCP 的 Streamable HTTP 客户端不会跟随 307。旧版用 `Mount("/mcp", ...)` 会 307 到
`/mcp/`，裸 HTTP 客户端直接失败；旧版因此强制用 `Route` + `session_manager.asgi_app`。

现在：`axum::routing::any_service(StreamableHttpService)` 挂在 `/mcp` 上，
`nest_service` 不加尾斜杠重定向。

对应测试：`crates/agent-game-server/tests/mcp_transport.rs::initialize_returns_a_session_id_without_redirecting`
（真实 `POST initialize`，断言 200 且带 `Mcp-Session-Id`）。

---

## 2. 消费端超时必须大于服务端的等待预算

服务端预算 55 秒（`Config::block_budget`），README 中配置的 MCP 客户端超时是 70 秒。
客户端超时小于服务端预算时，客户端会在服务端返回之前先超时，Agent 收到的是传输层
错误，无法获得对局状态。

对应测试：`crates/agent-game-infra/src/config.rs::client_timeout_leaves_room_for_the_server`
（断言 70 > 55 且余量 ≥ 10）。

---

## 3. 身份来自 `player_token`，`Mcp-Session-Id` 仅是连接缓存键

`Mcp-Session-Id` 标识连接，玩家身份由 `player_token` 决定。带 `player_token` 的
请求先在所有活动对局里按 token 查找，找到即复用；找不到才进入匹配/新建流程。

违反这条的后果是可复现的：每个 MCP 连接各持一局，两名玩家被分进两局。

对应测试：
- `mcp_transport.rs::the_same_token_returns_to_the_same_game_across_connections`
- `crates/agent-game-server/src/state.rs::two_states_do_not_share_sessions`

新增多人游戏时，引擎必须实现 `find_player_by_token()`——身份复用依赖该实现。

---

## 4. 多人引擎的 `bid` / `challenge` / `state` 必须强制要求 `player_token`

`player_token` 在这些动作上是必填项。缺少 token 的请求会被直接拒绝。

症状：缺 token 曾被当作“跳过校验”，任何人传入一个 `player_index` 就能读到对手的
骰子，还能替对手叫数。大话骰的全部玩法建立在私有信息上；缺少这项校验后，游戏
失去意义。

现在：校验在 `infra::identity::check_player_identity()`，REST 与 MCP 共用。
多人引擎通过 `player_tokens()` 暴露 token 列表，`PlayerMode::Multi` 决定是否强制。

`join` 是唯一允许不带 token 的动作（新玩家入场）。

对应测试：
- `crates/agent-game-core/src/games/liars_dice.rs::actions_require_player_token`
- `crates/agent-game-server/tests/http_contract.rs::the_player_view_needs_the_token_header`

---

## 5. 校验必须在等待之前完成

`state` 分支的顺序是固定的：解析入参 → 校验玩家身份 → 进入等待。

症状：校验位于等待之后时，一个越界的 `player_index` 或错误的 `player_token`
会等待完整的 55 秒预算才报错；Agent 在此期间认为“对手在思考”。

旧版只有 REST 分支遵守这条，MCP 分支相反：同一个使用错误 token 的调用在一条通道
立即报错，在另一条通道等待 55 秒。

对应测试：
- `http_contract.rs::a_bad_token_fails_fast_instead_of_waiting`
- `mcp_transport.rs::a_bad_token_fails_fast_over_mcp`
  （两者均断言 < 500ms，远小于一个预算）

---

## 6. 等待唤醒后必须重新判定行动条件

3 人以上时，任何一名玩家叫数都会广播。被唤醒后立即返回会让 Agent 误以为自己
可以行动，继而发出一个必然被 `check_turn` 拒绝的动作。

`infra::wait::wait_for` 是唯一实现：每轮先判条件、再等剩余预算；被唤醒后仅回到
循环顶部。引擎只需提供 `is_ready_for()`。

顺序同样必须固定：先订阅、再判条件、再等。顺序相反时，“检查”与“订阅”之间发生的
变更会丢失唤醒，调用方等待完整预算。

对应测试：
- `crates/agent-game-infra/src/wait.rs::a_spurious_wakeup_keeps_waiting`
- `crates/agent-game-infra/src/wait.rs::no_lost_wakeup_when_notified_before_the_first_check`
- `crates/agent-game-infra/src/signal.rs::no_lost_wakeup_between_subscribe_and_wait`

---

## 7. `timeout` 解析只有一份实现：`infra::budget::resolve_budget`

| 传入 | 语义 |
|---|---|
| 省略 / `null` | 使用当前 `Config::block_budget` |
| 数值 | 限制到 `[0, cap]`；`0` 表示本次不等待，立即返回 |
| `bool` / 字符串 / `NaN` / `inf` | 错误 |

症状：两条传输曾各有一份解析实现，语义相反：MCP 侧的
`float(args.pop("timeout", None) or BLOCK_BUDGET)` 在 `timeout=0` 时，`or`
表达式取值为 `BLOCK_BUDGET`，等待 55 秒；REST 侧的 `min(float(...), BLOCK_BUDGET)`
对 `0` 返回 `0`。同一个客户端在两条通道上得到的等待时长不同。

现在：解析器只有一个公开入口，其它位置只接收 `f64` 预算。

对应测试：`crates/agent-game-infra/src/budget.rs` 全部用例，加
`http_contract.rs::a_non_numeric_timeout_is_rejected` 与
`mcp_transport.rs::timeout_zero_does_not_block_over_mcp`。

---

## 8. 秘密信息通过分别构造的视图隔离

`public_view()` 与 `admin_view()` 由引擎分别构造。公开视图只包含构造时选定的字段。

症状：旧版使用 `{k: v for k, v in state.items() if k not in secrets}`。秘密名单拼错
一个字母（`all_dices`）时，秘密仍会原样下发给 Agent，编译期与运行期均无法发现。

只有 `/api/v1/admin/*` 能看到秘密。新增带秘密字段的引擎必须同时编写 `public_view()`，
并在 `sensitive_keys()` 中声明这些字段——后者是测试的期望清单，生产路径不读取它。

对应测试：`crates/agent-game-server/tests/invariants.rs::every_registered_engine_keeps_its_secrets_out_of_the_public_view`
（遍历注册表中的全部引擎）。

---

## 9. 回合超时与开盅对“输掉本轮”的处理必须一致

`check_timeout` 的回合超时分支与 `challenge` 都必须 `self.current_call = None`。

症状：超时分支只扣除骰子、切换回合，未清空本轮叫数。下家面对一个无法再加码的
残留叫数（数量可能已超过扣除骰子后的总数），既不能加码也不能弃权，只能替超时者
开盅——胜负由他人的超时决定。3 人局可稳定复现。

对应测试：
- `crates/agent-game-core/src/games/liars_dice.rs::turn_timeout_clears_the_round_bid`
- `invariants.rs::a_timeout_clears_the_round_bid_like_a_challenge_does`
- `crates/agent-game-core/tests/full_game.rs::a_timeout_in_the_middle_does_not_lock_the_next_player`

---

## 10. `check_timeouts` 必须按引擎隔离异常

per-session 循环必须隔离错误，记录日志后继续处理下一个。

症状：一个引擎的 `check_timeout` 抛异常会中断整轮结算，其余对局得不到超时处理。
REST 的 `state` 分支在请求内直接调用 `check_timeouts()`，所以一个出错的引擎会使
无关对局也返回 500。

现在：`check_timeout` 返回 `Result<Option<TimeoutEvent>, EngineError>`，
`Err` 分支只记 `warn!` 并继续。返回类型表明此处可能失败且错误必须隔离。

对应测试：`crates/agent-game-domain/src/supervisor.rs::a_broken_engine_does_not_stop_the_others`。

---

## 11. Admin token 始终存在，仅下发给已出示正确 token 的请求方

token 在启动时解析一次：设置 `AGENT_GAME_ADMIN_TOKEN` 时使用该值，未设置时随机
生成；管理员校验始终启用。

请求方已出示正确 token 时，`GET /admin` 才把它注入页面；未提供或提供错误 token 时，
仍返回页面骨架，但页面发起的 admin API 调用返回 403。

症状：把 token 注入给匿名访问者，会让任何能连上端口的人获得 `/api/v1/admin/games`
的全部秘密信息。若退化为“未配置 token 就不校验”，配置错误也无法被发现，后果更
严重。

token 以 UTF-8 字节序列做恒定时间比较（`subtle::ConstantTimeEq`）。旧版专门处理过
非 ASCII 的 `TypeError`；Rust 直接比较字节序列。

`/api/v1/admin/ws` 同样需要鉴权：浏览器 WebSocket 不能设置自定义头，token 通过
`?token=` 传递，不匹配时返回 403 / `close(1008)`。

对应测试：
- `http_contract.rs::every_admin_endpoint_requires_a_token`
- `mcp_transport.rs::the_admin_websocket_rejects_missing_and_wrong_tokens`
- `crates/agent-game-server/src/state.rs::token_comparison_is_exact`

---

## 12. 身份校验必须与传输无关，且在等待之前

校验逻辑在 `infra::identity::check_player_identity()`。REST 与 MCP 共用同一份判断，
两条传输各写一个翻译函数（`ApiError::from_engine` 与 `engine_error_text`），
错误分类只在 `EngineError::is_client_error()` 中定义。

症状：两条传输各自实现一遍时，语义出现分叉：REST 先校验再等待，MCP 先等待再校验。

对应测试：
- `crates/agent-game-server/tests/http_contract.rs::a_bad_token_fails_fast_instead_of_waiting`
- `crates/agent-game-server/tests/mcp_transport.rs::a_bad_token_fails_fast_over_mcp`

---

## 13. 测试不得用 `skip` 掩盖能力缺失

核心能力被删除时，相关测试必须失败。

Rust 通过 `#[ignore]` 标记不执行的用例，该属性只用于慢测试。因此这条约束从“禁止
某种写法”转为“不得用 `#[ignore]` 掩盖失败”。CI 运行 `cargo test` 时，带
`#[ignore]` 的用例不执行；给能力验收用例加上 `#[ignore]` 等同于删除该用例。

验证条件：CI 不传 `--ignored`，且 `crates/agent-game-server/tests/` 下没有
`#[ignore]`。

---

## 14. 每条约束都要有对应的测试或验证方式

一条约束若没有对应的测试或验证步骤，在文档里只是一段说明。

验证方式：逐条检查每条约束所列的「对应测试」「验证条件」或「自检」。新增约束时
同步补上对应测试与说明。

---

## 15. 规则须通过边界值测试验证

第一轮变异测试在 `core` 上发现 144 个存活变异体，其中绝大多数出自同一个原因：
既有用例只验证正常路径可达，未验证边界值两侧的结果不同。

具体形态：

| 变异 | 为什么最初的测试集未能发现 |
|---|---|
| `>` 改成 `>=`（超时判定） | 用例只覆盖明显超时与完全未超时，未覆盖恰好等于时限 |
| `*` 改成 `+`（跨 1 的叫数换算） | 用例只覆盖明显超过与明显不足，未覆盖下界值本身 |
| `public_view` 返回 `Default` | 用例只断言秘密字段不存在，未断言其余字段仍然存在 |
| `session_ids` 返回 `vec![]` | 用例只覆盖新建后能找到会话，未覆盖空表输入返回空 |
| `signal()` 返回新 `Arc` | 用例只覆盖通知能唤醒，未覆盖两次调用返回同一实例 |

因此补充了三类用例，现位于 `crates/agent-game-core/tests/`：

| 文件 | 覆盖内容 |
|---|---|
| `crates/agent-game-core/tests/boundaries.rs` | 每个比较符的两侧：下界成立、下界外不成立 |
| `crates/agent-game-core/tests/params.rs` | 参数访问器的契约：缺键、`null`、`bool`、浮点、覆盖、不变的副本 |
| `crates/agent-game-core/tests/routing.rs` | 管理器访问器返回同一实例、身份复用的类型匹配、保留期差一个单位 |

新增规则时的自检：写下断言之后，检查“把对应的比较符改一个单位，这条测试是否会
失败”。测试仍然通过，说明覆盖不足。

---

## 16. 分层边界由 crate 依赖关系强制

五个 crate，依赖只能向上：

| crate | 放什么 | 不得依赖 |
|---|---|---|
| `agent-game-server-infra` | 预算、配置、错误、信号、等待、提示词、身份、参数解析 | `domain`、`core` |
| `agent-game-server-domain` | 引擎协议（`GameAbstraction`）、大厅匹配（`Lobby`）、会话生命周期、注册表、测试替身 | `core` |
| `agent-game-server-core` | 具体规则（`GameImpl`：德州扑克、大话骰、猜数字） | — |
| `agent-game-server-mcp` / `-server` | 传输层 | 只依赖上面 |

每条反向依赖都会让 cargo 在循环依赖检查处失败：

```
error: cyclic package dependency: package `agent-game-server-core` depends on itself
```

这条约束曾由源码扫描守卫，四代实现均被绕过。每一代都能通过编译，却未被扫描器
检出：

| 代 | 写法 | 为什么扫描器未检出 |
|---|---|---|
| 1 | `pub(crate) use crate::domain::X;` | 不以 `use ` 开头 |
| 1 | `use crate::domain as dom;` | 使用别名，未使用 `::` 后缀 |
| 1 | `use crate::{domain::X};` | 分组导入 |
| 2 | `pub(in crate::infra) use crate::domain::X;` | 可见性修饰更复杂 |
| 2 | `use crate::{infra::X, domain};` | 分组里的裸模块项 |
| 3 | `use super::super::domain::game::X;` | 相对路径，不含 `crate::` |
| 3 | `use crate :: domain :: game :: X;` | token 间空格 |
| 3 | `fn f(_: crate::domain::game::X) {}` | 不使用 `use` 语句 |
| 4 | `use crate as root; use root::games::X;` | 别名后引用，前缀完全不匹配 |

第四代说明：只要任意别名仍可到达上层，任何文本前缀检查都存在下一代绕过写法。
字符串匹配无法穷尽一种语言的模块引用语法。

现在的结论：`infra`、`domain`、`core` 各自独立成 crate，方向由编译器执行，
绕过写法会在编译期失败。`use crate as root` 在 `domain` crate 里只能到达
`domain` 自己，`root::games` 不存在，编译期报
`cannot find 'games' in 'root'`。

对应测试（`crates/agent-game-core/tests/layering.rs`）：
- `infra_does_not_depend_on_domain` / `infra_does_not_depend_on_core` /
  `domain_does_not_depend_on_core`——断言 manifest 里没有反向依赖
- `the_dependency_chain_is_core_to_domain_to_infra`——正向断言，防止各 crate 拆开
  后未建立依赖时测试仍全部通过
- `cargo_really_rejects_a_cyclic_dependency`——实际调用 cargo：在临时目录建立
  两个互相依赖的最小 crate workspace，断言 cargo 报告 `cyclic`。前四条只读文本，
  这一条由 cargo 实际执行依赖检查。
  （第一版直接修改仓库的 `infra/Cargo.toml`、运行后恢复，CI 因此失败：nextest
  让每个测试运行在独立进程里，另一个用例读到了注入的中间状态。这是测试竞态。）

新增规则时的自检：往 `crates/agent-game-infra/Cargo.toml` 的
`[dependencies]` 加一行 `agent-game-server-domain = { path = "../agent-game-domain" }`，
`cargo build -p agent-game-server-infra` 必须报 `cyclic package dependency`。

---

## 17. 目录重排不得破坏公开导入路径

重排是“纯内部”的改动，但编译错误只在调用方出现。core 自己的测试会随重排调整，
因此测试全部通过时，外部使用者仍可能已经被破坏：目录重排的第一版把 `manager.rs`
拆成四个文件后，`core::manager::{GameManager, Session, ...}` 整条路径消失，而
518 条测试全部通过，因为没有用例从外部位置导入它。

现在：`lib.rs` 用 `pub mod <旧名> { pub use <新位置>::*; }` 保留全部 12 个
历史模块路径，并显式转发通配导入无法覆盖的类型（`ActionParams` / `CreateParams`
曾是 `engine` 下的公开名字，而它们实际是 `infra::params` 的类型，
`pub use domain::game::*` 不导出它们）。

对应测试：`crates/agent-game-core/tests/api_paths.rs`
- `every_public_module_path_still_resolves`——12 个模块路径与各模块内的历史
  公开符号逐个导入
- `nested_public_symbols_still_resolve`——子模块路径上的符号
- `version_is_still_exported`——`VERSION` 未归入任何模块，容易遗漏
- `top_level_reexports_still_resolve`——逐个检查顶层 `pub use` 导出的名称

对照重排前的 51 个公开符号，检查其中 50 个；未检查的是
`games::state_machine::Transitions`，该符号是死代码，已在 006（#8）中删除。

该文件验证的是模块路径仍然存在：删除 `manager` 兼容模块后，该测试文件编译失败。

新增规则时的自检：删除 `lib.rs` 里任意一个兼容模块，`cargo test -p
agent-game-server-core --test api_paths` 必须编译失败。

---

## 18. 删除代码前先确认没有调用方

006（#8）删除了两处看起来有用、实际无调用的代码，其方法可以复用。

仅凭 `grep` 无输出不足以证明无人使用；证据由以下三层组成：

1. **调用点**：`grep -rnE` 搜索符号名。注意 `-E`：POSIX `grep` 默认使用 BRE，
   `"A|B"` 中的 `|` 是普通字符，搜索返回空，看似没有任何匹配（006 的规划第一版
   曾出现此误判）。
2. **`dead_code` 警告**：删除唯一的读取方之后，`cargo build` 会报告
   `field 'setup' is never read`。这个信号比 `grep` 可靠，因为它来自编译器。
3. **删除后的编译**：删除 trait 方法后，所有 impl 都会缺少该方法。workspace 内
   若有调用，编译期会失败。

`setup_params()` 的案例说明第 2 层的必要性：删除它之后，编译器立即指出
`LiarsDiceEngine::setup` 与 `GuessNumberEngine::setup` 两个字段从未被读取。
`setup_params()` 是这两个字段唯一的读取方；仅靠 `grep` 无法发现这层关系，
会留下两个未被读取的字段。

新增规则时的自检：删除任何 `pub` 项前，先运行一次 `cargo build` 查看 `dead_code`，
确认没有仅由它使用的字段或函数残留。

---

## 19. 测试替身不得进入发布产物

`domain::testing::DummyEngine` 的 `admin_view()` 返回 `{"phase": ..., "secret": "admin-only"}`。
该测试数据如果出现在发布产物中，说明整个模块未被移除。

在 007（#9）之前，它无条件编译。模块注释写着“只在 `cfg(test)` 与
`feature = "testing"` 下编译”，但全 workspace `grep "cfg(feature"` 无命中——
该 cfg 从未存在。实测 `libagent_game_server_domain.rlib`（646,090 字节）中
可以通过字符串扫描找到 `DummyEngine` 与 `admin-only`。

现在需要以下四处同时成立：

| # | 位置 | 做法 |
|---|---|---|
| 1 | `domain/src/lib.rs` | `#[cfg(any(test, feature = "testing"))] pub mod testing;` |
| 2 | `core/src/lib.rs` | 兼容模块 `pub mod testing` 同样加 cfg——domain 上的门控不会传递到 core 的再导出 |
| 3 | `core/Cargo.toml` | `testing = ["agent-game-server-domain/testing"]`——必须转发到 domain，空的 `testing = []` 不起作用 |
| 4 | 各 crate 的 `[dependencies]` | 不得启用 `testing`。workspace 的 feature 以 union 合并，一处启用会把测试替身带进 release |

第 4 条最隐蔽：`server` 曾在生产 `[dependencies]` 中写入
`features = ["testing"]`。表面上只多编译一个模块，但 feature union 会打开整条
依赖链。

集成测试获取测试替身的方式：`crates/*/tests/*.rs` 是独立 crate，`cfg(test)` 对
它们不生效。使用自引用 dev-dependency：

```toml
[dev-dependencies]
agent-game-server-core = { path = ".", features = ["testing"] }
```

对应测试：
- `crates/agent-game-core/tests/testing_gate.rs`——五条：domain 门控存在、
  core 再导出门控存在、core 的 feature 实际转发、生产依赖未启用 `testing`、
  反向验证（输入一个明确违规的依赖段时必须检出）
- `.github/workflows/ci.yml` 的「产物里无测试替身」——实际构建 release，
  并对每个 rlib 做字符串扫描

两类需要避免的做法：

- **不要加 `--all-features`**：这会主动启用 `testing`，把测试替身重新带入产物
  （实测 643,286 字节的 rlib，其中包含 `DummyEngine`）
- **不要只构建单个 crate**：`-p core` 会遗漏 domain，`-p domain` 会遗漏经 core
  再导出的路径。必须使用 `--workspace`

新增规则时的自检：往 `crates/agent-game-server/Cargo.toml` 的
`[dependencies]` 加一行 `agent-game-server-core = { workspace = true, features = ["testing"] }`，
`cargo test -p agent-game-server-core --test testing_gate` 必须失败。

### 验证产物必须使用全新的 target 目录

这条来自 009（#11）的一次实际误判：在同一个 `target/` 中反复进行手工变异实验
（修改源文件 → 构建 → 恢复）后，扫描到 `DummyEngine`，便断定“新代码导致泄露”，
将一项能力从 PR 中回退，并写入 issue。

后来在干净目录中复核：那些改动均未泄露。当时扫描到的是上一次包含 `testing`
feature 的旧 rlib；`cargo clean -p <crate>` 并不保证删除并重新编译该 rlib。

正确做法：

```bash
CARGO_TARGET_DIR=$(mktemp -d) cargo build --release --workspace
strings "$CARGO_TARGET_DIR"/release/libagent_game*.rlib | grep -E 'DummyEngine|admin-only'
```

或者 PowerShell：

```powershell
$env:CARGO_TARGET_DIR = "D:\tmp\target-fresh"
Remove-Item -Recurse -Force $env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
cargo build --release --workspace
Get-ChildItem "$env:CARGO_TARGET_DIR\release\libagent_game*.rlib" | ForEach-Object {
  $t = [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes($_.FullName))
  if ($t -match 'DummyEngine|admin-only') { "LEAK: $($_.Name)" }
}
```

判据：产物类问题只在全新的 target 目录中下结论。复用做过手工变异实验的目录时，
任何“泄露”结论都应先排查是否来自旧产物。

---

## 20. 入场的昵称与头像由框架层校验，座位卡按入场顺序记录

五条约束：

- 多人游戏的 `join` 必须带 `nickname` 与 `avatar_svg`，两项解析成一张座位卡
  （`PlayerCard`：座位上的昵称加头像）。
- `profile::PROFILE_KEYS` 是建桌匹配前过滤这两个字段的唯一清单：`crates/agent-game-domain/src/supervisor.rs`
  的 `admit`、`crates/agent-game-domain/src/lobby.rs`、`crates/agent-game-server/src/games.rs`，以及
  `crates/agent-game-mcp/src/lib.rs` 的三个入口，均从该清单读取，不得硬编码这两个键名。
  该清单只统管建桌过滤；工具 schema 的 `required` / `properties` 仍由各引擎的 `tools()`
  显式声明。
- 显式传的 `player_name`（省略或 `null` 视同未提供）必须与去掉首尾空白后的昵称相同；不一致
  或非字符串值即拒绝。
- 重连的唯一判据是请求携带的已认 `player_token` 命中该桌已有座位：重连必须沿用原昵称，
  头像可以换。没有已认 token（或 token 不命中该桌）的同名入场按昵称占用拒绝，不视为重连。
- 引擎必须按入场顺序分配座位号：观战侧 `roster[n]` 与 `players[n]` 一一对应依赖这一条。

REST 与 MCP 两条通道都在进入等待前拒绝缺 `nickname` / `avatar_svg` 或类型错误的 `join`，
并点明对应字段。昵称去掉首尾空白后按字符计数，范围为 1–24；纯空白视同未提供 `nickname`，按缺字段点名该字段；
中间只允许半角空格；拒绝控制字符、Unicode `General_Category::Format`、完整的
`Default_Ignorable_Code_Point` 范围与 Mn/Mc/Me 组合标记（只接受预组合写法）。头像只接受
带 `viewBox` 的 `<svg>` 根、8 种白名单绘图元素及其白名单属性；拒绝 `script`、`on*`、
`foreignObject`、`use`、`style`、`image`、实体引用、外链、超长输入与非 `<svg>` 根，规范化幂等。

症状：引擎各自接收一个 `player_name` 字符串，屏幕上也只显示该名称，缺少头像，
同名玩家无法区分。

现在：校验在 `admit` 里执行，引擎只接收填好的 `player_name`：

1. `infra::profile::PlayerCard::from_params` 解析两项：昵称由 `Nickname::parse`
   校验长度与禁用字符，其中组合标记按 Unicode General_Category 的 Mn/Mc/Me 判定，
   只接受预组合写法；头像由 `Avatar::parse` 按白名单重建成一份规范化 SVG；
2. 依次检查重连改名、昵称占用、`player_name` 与昵称不一致；
3. 通过后将 `nickname` 写入引擎使用的 `player_name`。

`act` 在调用 `admit` 之前获取 `Session.join_gate`，直到座位卡记录完成才释放。
缺少 `join_gate` 时，这段逻辑是 check-then-act：两个并发 `join` 使用同一昵称会同时
通过检查，引擎安排两人落座，而 `roster` 只能保存一张卡。

座位卡在引擎返回成功之后记录：`act` 在 `session.engine` 锁内写入——新入场追加到
`Session.roster` 末尾，同一已认 token 所属座位的卡（换头像的重连）就地替换，下标保持不变。写入与
引擎分配座位号在同一次临界区中完成，两张卡不会争同一顺序。运行时随
`SessionSnapshot` 的 `roster` 下发。

校验放在 `admit` 的三条理由：

- 头像留在框架侧：进入提示词只会增加几十个 token 的噪声。让引擎了解玩家的显示
  形态，等于把展示层资产放入规则层；白名单构造的原则见第 8 条。
- 只有一份实现：REST 与 MCP 都经过 `act`，新增一款多人游戏时无需重写同样的校验
  （与第 12 条同源）；校验放在引擎中会多出一处可能遗漏的校验入口。
- 昵称只有一个来源：引擎按 token 将玩家放回原座位并忽略新名字；允许改名会使座位卡
  与事件流上的名字分叉。

对应测试：
- `crates/agent-game-infra/src/profile.rs` 全部用例（昵称边界、组合标记判定、头像
  白名单、拒绝脚本与实体、规范化幂等）
- `crates/agent-game-core/tests/table_matching.rs::every_profile_key_stays_out_of_the_setup`
  （遍历 `PROFILE_KEYS`：建桌这条路径若改成硬编码字面量，新增字段时就会遗漏它，该用例失败）
- `crates/agent-game-server/tests/http_contract.rs::a_hostile_avatar_is_refused_at_the_door`
  / `::a_taken_nickname_cannot_be_claimed_by_someone_else`（含“重连改名被拒”步骤）
  / `::concurrent_joins_with_one_nickname_leave_exactly_one_seat`（同时发送八份同名 `join`）
  / `::a_conflicting_player_name_is_rejected`
  / `::joining_without_a_profile_is_rejected`（REST 缺任一项均在等待前拒绝，拒绝理由指出缺少的字段）
  / `::the_admin_envelope_carries_the_roster_and_the_capacity`（三次入场后 `roster`
    的顺序与引擎 `players` 顺序一致）
- `crates/agent-game-server/tests/mcp_transport.rs::a_join_without_a_profile_fails_fast_over_mcp`（MCP 在等待前失败）
  / `::the_join_tool_no_longer_offers_player_name`

新增一款多人游戏时的自检：`join` 的 `tools()` schema 要把 `nickname` 与
`avatar_svg` 声明为必填（两个内置引擎均已声明为必填）。之后按三处分别删除一段代码，
核对对应用例是否失败——每次只删一处，才能确定每条用例对应哪条约束：

| 删除哪一段 | 应失败的用例 |
|---|---|
| `admit` 里 `PlayerCard::from_params` 这一步（解析两字段） | `a_hostile_avatar_is_refused_at_the_door`：恶意头像被接受；`a_join_without_a_profile_fails_fast_over_mcp` 与 `joining_without_a_profile_is_rejected`：拒绝理由不再指出所缺字段 |
| 重连改名与昵称占用两段判定 | `a_taken_nickname_cannot_be_claimed_by_someone_else`：第二个人也能落座；`concurrent_joins_with_one_nickname_leave_exactly_one_seat`：八份同名 `join` 全部进入同一对局 |
| 返回座位卡的步骤（改成 `Ok((None, params))`） | `the_admin_envelope_carries_the_roster_and_the_capacity`：`roster` 为空 |

三处均删除（`admit` 直接放行）时，`player_name` 也无人填写，引擎对第一个 `join`
返回 400，表内用例均在第一次入场时失败。该删除方式无法说明任何一条约束，不能用作自检。

---

## 21. 座位数由引擎报告

多人引擎必须实现 `GameEngine::seat_capacity()`；默认实现返回 `None`，单人局因此
不绘制空位。框架不推测 `player_count` 这类建桌参数：新引擎修改参数名后，大厅会
无提示地绘制错误的座位布局。

症状：等待中的桌子只绘制已入场玩家的名字，观战方无法判断还缺少多少座位。

对应测试：`crates/agent-game-server/tests/invariants.rs::every_multiplayer_engine_reports_its_seat_count`
（遍历注册表中的每一款多人引擎，遗漏覆盖即失败）。

建桌参数也需要有界：大话骰 `player_count` 只接受 2–16，德州扑克为 2–8；观战页的
容量驱动席位另设 `VENUE_MAX_SLOTS = 32` 的显示上限，超过时截断到 32 席并在图例
给出提示，不能按恶意 `capacity` 无界展开。对应测试：
`crates/agent-game-core/tests/table_matching.rs::builtin_multiplayer_engines_report_the_configured_seat_capacity`、
`crates/agent-game-server/tests/http_contract.rs::admin_capacity_matches_the_configured_table_size_for_both_games`
与 `tools/verify-admin-ui.js` 的超大容量边界断言。

---

## 22. 观战舞台由纯场景数据驱动，并共用同一份图集

`/admin` 的舞台是 `<canvas>`；场景由 `buildScene(game)` 生成纯数据（`items`、`camera`、
`seats`、`slots`），不得读取 DOM 或访问 GPU 上下文。舞台必须显示椭圆桌面与环绕座位：
每席有头像章或首字母章、昵称牌，存在正筹码时画带层数上限的筹码堆，有骰子时画骰盅，
并画手牌、骰面或对应的牌背；公共区按 `state` 显示公共牌、底池、当前叫数，以及最近一条
开盅或超时事件的判定文本；空位写「等待入场」。镜头随当前行动者缓动并夹在可见范围内；
遮挡打开时秘密字段不进入场景项或标签。座位沿椭圆按人数均分角度；页面其余既有能力
（左栏、指标条、事件流、侧栏、回放控制条、深链与断线轮询）必须保留；不引入 glTF 或
贴图文件，牌桌与座位装饰几何由页面代码生成。

两条渲染路径由同一份 `items` 与同一份 `venue.atlas` 驱动：WebGPU 使用实例化四边形，
Canvas2D 用同一 atlas 的 canvas 与 rects 逐项 `drawImage`；线段项不入图集，只由
Canvas2D 直接绘制。`navigator.gpu` 缺失或 GPU 初始化、绘制失败时必须改用一块新的
canvas 并以 Canvas2D 渲染，重绑 `ResizeObserver` 并保持重绘，不得留下空白舞台。页面脚本
只出现 `/api/v1/admin/games`、`/api/v1/admin/ws`、`/api/v1/admin/replays` 三个接口
字面量（回放详情拼接 `replays` 前缀）；页面只读，不发起写请求。

`paintScene` 使用单一绘制链与 `generation`：每次重绘请求递增序号，同一时刻只运行一条
链；每个 `await` 后比较 `generation`，过期结果不得上传图集或提交。GPU 初始化只执行一次，
`drawGpu` / `paintCpuAtlas`、镜头缓动、`ResizeObserver` 与回放重置均遵守该规则。

对应测试：`tools/verify-admin-ui.js`（第 7–8、11–13、17、20、25、32–39 节的场景、遮挡、
图集、并发与两条后端断言）、`crates/agent-game-server/src/admin.rs::the_spectator_page_never_writes`
/ `::the_venue_renders_on_the_gpu_and_falls_back_to_the_cpu`。

---

## 23. CI 收尾约束（#34）

Rust 1.100.1 下 `cargo fmt --all -- --check` 与 `cargo clippy --all-targets -- -D warnings`
必须通过。CI 报出的 29 个 core missed 变异体必须全部被新增断言捕获，或在
`.config/mutants.toml` 中登记等价并写明理由。收尾只允许补测试、精确既有断言、修复
Clippy 告警与登记真正等价的变异体，不得用放宽断言替代校验；这些 CI 收尾不得改变
产品行为，§20–§22 中作为 #34 验收一部分的输入边界与显示加固不在此限制内。
`the_state_action_reads_as_a_snapshot_not_as_a_fresh_guess` 的随机目标可能直接命中；
允许它在直接命中时最多重开 5 局（仅测试改动），其余情况下仍断言 `state` 与 `guess` 的
快照语义。

---

## 附：写作与编码约定

| 项 | 约定 |
|---|---|
| 语言 | 注释、文档、错误消息、提示词一律中文 |
| `unsafe` | workspace 级 `forbid` |
| `unwrap` / `expect` | 非测试代码禁止（`clippy.toml` 里对测试放行） |
| 行尾 | 一律 LF（`.gitattributes` 里 `* text=auto eol=lf`）。提示词模板按字节比较，CRLF 检出会使 `prompts_show_every_seat_contribution_last_action_and_side_pots` 在本机始终失败，即使代码未改动 |
| 行宽 | 交给 `rustfmt`；中文注释按显示宽度算会误报，因此不设 `max_width` |
| 错误 | 请求路径上的所有失败都通过 `Result` 返回，不 `panic` |
| 时间 | 代码里用 `Instant`；只有跨进程的展示值才转成毫秒 |
| 测试替身 | `domain::testing::DummyEngine`，由 `feature = "testing"` 门控，默认不编译；各 crate 的测试通过自己的 `[dev-dependencies]` 启用。见第 19 条 |
