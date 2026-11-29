# 011 德州扑克（2-8 人）游戏引擎

| 项 | 值 |
|---|---|
| 来源 | 用户需求：设计德州（2-8 人）游戏并加入 agent-game |
| GitHub Issue | [#24](https://github.com/Hypnoes/agent-game/issues/24) |
| 状态 | 已合并 |

---

## 一、问题陈述

框架把新增游戏的成本压在一次注册上：实现 `GameEngine`、声明 `GameMeta`（机器键 +
展示名 + 玩家模式 + 工具表），MCP 路由、REST 端点、admin 页面、提示词热重载全部
自动生效。这条路径目前只被两款形态简单的游戏验证过：

| 游戏 | 隐藏信息 | 状态推进 | 对局生命周期 |
|---|---|---|---|
| `guess_number` | 目标数字 | 单步反馈 | 一次猜中即结束 |
| `liars_dice` | 自己的骰子 | 轮流叫数 | 掉骰淘汰，单轮制 |

德州扑克同时引入五种新结构：

1. **隐藏信息会随时间公开**：底牌在手牌内只属于自己，摊牌时必须公开给全员。
2. **一手牌内多轮下注**：翻牌前、翻牌、转牌、河牌四个下注轮，公共牌逐步公开。
3. **一个对局多手牌**：盲注轮转、筹码淘汰、按手数收敛的终局。
4. **边池结算**：全下筹码不足时按投入分层收池，必须保证筹码守恒。
5. **2-8 人下注轮关闭判据**：所有可行动玩家都已行动，且下注额抹平或已全下。

这些结构如果压不进现有扩展点，应当在实现中暴露缺口；如果压得进，框架的"新增游戏
只注册一次"就从两款游戏的经验上升为一条被验证过的约束。

## 二、规则契约

### 2.1 建桌参数（`CreateParams`）

| 键 | 默认值 | 约束 | 说明 |
|---|---|---|---|
| `player_count` | 2 | 2-8 | 满员自动开局；第一人定桌 |
| `starting_stack_bb` | 100 | 20-100 | 每名玩家的初始筹码，按大盲倍数计；实际筹码 = 该值 × 2 |

盲注固定为小盲 1、大盲 2，筹码面额为 1/5/25，手数上限固定为 50。旧的
`starting_stack` / `small_blind` / `big_blind` / `hands_limit` 作为建桌参数会被
拒绝并给出迁移提示。`seed` 由服务端随机生成，普通建桌不接受客户端指定；
带 `X-Admin-Token` 的建桌请求可以传 `seed` 创建可复现对局，此时总是新建一局；
`admin_view` 以十进制字符串暴露本局 seed，供审查与复现。显式指定 `session_id`
的 `join` 若携带与目标桌冲突的 `player_count` / `starting_stack_bb`，返回错误而
不是静默忽略。

参数解析失败（类型错误、超出各自范围）时构造函数返回错误文本，由框架翻译成
客户端错误。第一人的建桌参数会物化进匹配配置：后来者不传参数可加入；传了不同的
`player_count` 或 `starting_stack_bb` 时另开一桌。

### 2.2 手牌流程

1. **入座**：玩家带 `player_name` 调用 `join`，得到座位号与 `player_token`；带已有
   token 的调用是重连，不新增座位。
2. **开局**：座位数达到 `player_count` 时发牌。第一手的庄家是 0 号座位，此后每手
   顺时针移到下一个未出局座位。
3. **发底牌**：从庄家左手边（小盲）开始，顺时针每人一张，两轮，共 2 张。2 人桌
   庄家即小盲。
4. **下盲注**：小盲、大盲分别投入 `min(stack, blind)`；筹码不足时投入全部筹码并
   标记全下。翻牌前的带入额始终是大盲：大盲全下不足额时，其他玩家仍按完整大盲
   跟注；高过他投入额的部分按 2.4 的退款规则处理。
5. **下注轮**：翻牌前 → 翻牌（3 张公共牌）→ 转牌（1 张）→ 河牌（1 张）。每轮
   发公共牌前烧一张牌。翻牌前从大盲左手边开始行动；翻牌后从庄家左手边开始行动。
6. **收池**：所有下注轮结束，或只剩一名未弃牌玩家时结算。
7. **下一手**：结算后若还有至少两名有筹码的玩家，且未达到手数上限，立即发下一手。

### 2.3 下注语义

每名玩家在当前下注轮有两个数值：

- `street_bet`：本轮已投入的筹码。
- `total_bet`：本手已投入的筹码（结算边池用）。

`current_bet` 是本轮的带入额：翻牌前恒为大盲，翻牌后是本轮最高下注。对某名玩家：

- `to_call = current_bet - street_bet`（非负）。
- `min_raise_to = current_bet + min_raise`，其中 `min_raise` 是上一次完整加注的增量，
  每轮开始时等于 `big_blind`。
- `max_raise_to = street_bet + stack`，即全下后的本轮投入。

动作契约：

| 动作 | 合法性 | 语义 |
|---|---|---|
| `fold` | 永远合法 | 弃牌，本手不再行动 |
| `check` | `to_call == 0` | 不下注，保留在手中 |
| `call` | 任意 | 投入 `min(to_call, stack)`；`to_call == 0` 时等同 `check` |
| `raise` | `amount` 在 `(current_bet, max_raise_to]` 内，且增量 ≥ `min_raise`；低于最小加注的金额只在恰好全下时合法；其他未弃牌玩家都已全下时不合法 | `amount` 表示本轮投入总额（raise-to）：必须大于 `current_bet` 且不超过 `max_raise_to`；普通加注还要求不低于 `min_raise_to` |
| `all_in` | `stack > 0` | 投入全部筹码，按结果视为跟注或短全下加注；其他未弃牌玩家都已全下时只跟注到 `current_bet`，超出跟注额的筹码留在手里 |

加注规则：

- 完整加注：加注额减去当前下注额不小于上次完整加注增量。它把 `min_raise` 更新为
  本次增量，并重开加注权——其他可行动玩家重新获得加注选项。
- 短全下：加注到低于 `min_raise_to`，且加注到恰好等于全下额。它不重开加注权，
  已经行动过的玩家只保留跟注或弃牌两个选项。
- 翻牌后的开注至少等于 `big_blind`，除非它是全下。
- 其他玩家还能行动时，筹码不够一次最小加注时没有普通加注：`legal_actions`
  只列 `fold`、`call` 与 `all_in`，提示词说明"只能全下到 X"。私有视图的
  `min_raise_to` 与 `max_raise_to` 是候选值，`legal_actions` 才是可用动作的
  权威清单。
- 只剩自己还能行动（对手都已全下）时没有下注对象：加注与全下加注都被拒绝。
  提示词说明"没有加注空间"：需要跟注时写"只能跟注或弃牌"，已抹平时写
  "只能过牌或弃牌"。`max_raise_to > current_bet`（筹码多于跟注额）时
  `legal_actions` 只列 `fold` 与 `check`/`call`
  （`to_call == 0` 时是 `check`，否则是 `call`）；`max_raise_to <= current_bet`
  时额外列 `all_in`（恰好跟满时与 `call` 等价，不足时按全下跟注结算）。任何
  情况下超出跟注额的筹码都留在手里，不进入池子。

下注轮关闭的判据：所有可行动玩家（未弃牌且有筹码）都已行动，且各自的
`street_bet == current_bet` 或已全下。只剩一名可行动玩家时不再开注：他若还欠
跟注，就先跟注或弃牌；投入抹平后直接发完公共牌摊牌。

### 2.4 边池与结算

- 每名玩家本手的 `total_bet` 决定他进入哪些池子。
- 分池算法：把投入额从低到高切成层级，每一层构成一个池，池额是该层所有玩家投入
  的增量之和；有资格争夺该池的玩家是未弃牌且 `total_bet` 不低于该层上限的玩家。
- 无人跟注的退还：只有一名玩家的投入高于其他所有人时，他超出第二名的部分原路
  退回；多人跟到同一额时，高过短码玩家的部分形成边池，不退还。
- 死钱层：某一层跨过去时若只剩弃牌者的投入，该层没有争夺者，它并入下方最近的、
  有争夺者的池，由那个池的赢家获得。
- 每名未弃牌玩家的手牌由 2 张底牌加 5 张公共牌共 7 张中取最好的 5 张决定。
- 每个池由有资格的最强手牌获胜；并列时均分，不能整除的零头从庄家左手边按座位顺序
  依次分配。
- 结算不变量：结算后筹码总和等于结算前筹码总和加结算前池额；一手结束时池额归零，
  全部筹码回到玩家手里。
- 只剩一名未弃牌玩家时，池额直接归他，不亮牌，不产生 `showdown` 记录。

### 2.5 淘汰、终局与手数上限

- 一手结算后筹码为 0 的玩家标记为出局，不参与后续手牌，仍保留在座位表里（对外
  可见 `out: true`）。
- 只剩一名有筹码的玩家时对局结束，该玩家是 `winner`。
- 完成的手数达到 `hands_limit` 时对局结束，筹码最高者为 `winner`；并列时
  `winner` 为 `null`，由公开视图的筹码表决定名次。
- 终态名是 `finished`，大厅态名是 `waiting`，其余阶段名依次是 `preflop`、
  `flop`、`turn`、`river`。

### 2.6 超时

| 超时 | 时限 | 行为 |
|---|---|---|
| 大厅匹配 | 120 秒 | 返回 `lobby_timeout`，由框架回收对局 |
| 回合 | `Config::turn_timeout`（默认 60 秒） | 无需跟注（`to_call == 0`）时自动过牌，否则自动弃牌；返回 `turn_timeout` |

回合超时是确定性动作：过牌或弃牌都必然合法，超时后对局一定向前推进。超时动作
写入本手动作记录，附带说明文本。任何一次动作都重置回合计时。

## 三、视图与隐私契约

### 3.1 公开视图（`public_view`）

下面的示例是两人桌翻牌前、盲注已经下完、0 号座位（庄家兼小盲）待行动时的视图：

```json
{
  "phase": "preflop",
  "hand_no": 1,
  "hands_played": 0,
  "dealer": 0,
  "table": {"seats": 2, "starting_stack": 200, "starting_stack_bb": 100,
            "small_blind": 1, "big_blind": 2,
            "chip_denominations": [1, 5, 25], "hands_limit": 50},
  "board": [],
  "pot": 3,
  "pots": [{"amount": 2, "eligible": [0, 1]}, {"amount": 1, "eligible": [1]}],
  "current_bet": 2,
  "min_raise_to": 4,
  "current_turn": 0,
  "players": [
    {"seat": 0, "name": "A", "stack": 199, "street_bet": 1, "total_bet": 1,
     "folded": false, "all_in": false, "out": false, "last_action": "座位 0 小盲 1"},
    {"seat": 1, "name": "B", "stack": 198, "street_bet": 2, "total_bet": 2,
     "folded": false, "all_in": false, "out": false, "last_action": "座位 1 大盲 2"}
  ],
  "action_log": [
    {"type": "blind", "seat": 0, "amount": 1, "label": "座位 0 小盲 1"},
    {"type": "blind", "seat": 1, "amount": 2, "label": "座位 1 大盲 2"}
  ],
  "last_hand": null,
  "winner": null
}
```

字段语义：

| 字段 | 说明 |
|---|---|
| `phase` | `waiting` / `preflop` / `flop` / `turn` / `river` / `finished` |
| `hand_no` | 当前手序号，从 1 开始；等待阶段是 0 |
| `hands_played` | 已完成的手数；一手结算后加一 |
| `dealer` | 庄家座位号；等待阶段是 `null` |
| `table` | 建桌参数与规则：`seats`、`starting_stack`、`starting_stack_bb`、`small_blind`、`big_blind`、`chip_denominations`、`hands_limit` |
| `board` | 已公开的公共牌，最多 5 张 |
| `pot` | 本手全部投入之和（不含已结算到筹码的金额） |
| `pots` | 当前投入分层出的池子结构；只剩弃牌者投入的死钱层已并入下方池 |
| `current_bet` | 本轮最高下注额 |
| `min_raise_to` | 下一次合法加注的最小总额 |
| `current_turn` | 待行动座位号；无人待行动时是 `null` |
| `players` | 每个座位的公开状态：筹码、本轮投入、本手投入、弃牌/全下/出局标记、最后一次动作 |
| `action_log` | 本手动作记录，新一手开始时清空 |
| `last_hand` | 上一手结算详情；开局前与第一手进行中为 `null`，之后进行中的一手仍显示上一手结果 |
| `winner` | 终局胜者座位号；未结束或无唯一胜者时为 `null` |

`last_hand` 的形态（示例是第一手：两人开始时筹码 200 / 200，各投入 2，
0 号收下 4 的池，所以结算后是 202 / 198）：

```json
{
  "hand_no": 1,
  "dealer": 0,
  "reason": "showdown",
  "board": ["🂡", "🃎", "🂷", "🃒", "🂩"],
  "showdown": [
    {"seat": 0, "hole": ["🂱", "🃁"], "hand": "三条 A"},
    {"seat": 1, "hole": ["🂮", "🃍"], "hand": "一对 K"}
  ],
  "pots": [
    {"amount": 4, "winners": [0], "eligible": [0, 1]}
  ],
  "awards": [{"seat": 0, "amount": 4}],
  "stacks": [202, 198]
}
```

| 字段 | 说明 |
|---|---|
| `hand_no` | 这一手的序号 |
| `dealer` | 这一手的庄家座位 |
| `reason` | `showdown`（摊牌）或 `fold`（只剩一人未弃牌） |
| `board` | 这一手已发出的公共牌，0–5 张 |
| `showdown` | 只在摊牌时存在：未弃牌玩家的底牌与牌型文字，例如"三条 A" |
| `pots` | 每个池的金额、争夺者与赢家 |
| `awards` | 实际到账的筹码；无人跟注退回的投入也在其中 |
| `stacks` | 结算后每名玩家的筹码 |

`reason` 为 `fold` 时省略 `showdown`。公开视图不包含任何未公开底牌。

### 3.2 玩家私有视图（`private`）

接 3.1 的牌桌（两人桌，0 号座位是庄家兼小盲，翻牌前轮到 0 号座位行动）：

```json
{
  "your_index": 0,
  "your_hole_cards": ["🂱", "🃁"],
  "your_stack": 199,
  "your_street_bet": 1,
  "your_total_bet": 1,
  "your_last_action": "座位 0 小盲 1",
  "to_call": 1,
  "min_raise_to": 4,
  "max_raise_to": 200,
  "legal_actions": ["fold", "call", "raise", "all_in"],
  "is_your_turn": true,
  "phase": "preflop"
}
```

等待阶段 `your_hole_cards` 是空数组、`legal_actions` 是空数组。
`min_raise_to` 与 `max_raise_to` 是加注目标的候选值；筹码不够一次最小加注时
`max_raise_to < min_raise_to`，此时没有普通加注。可用动作以 `legal_actions` 为准。

### 3.3 admin 视图

公开视图的全部字段，加：

| 字段 | 内容 |
|---|---|
| `hole_cards` | 每个座位的底牌（等待或未发牌时是空数组） |
| `deck` | 未发出的牌 |
| `seed` | 本局会话种子；配合 `hand_no` 可复现每一手牌 |

`sensitive_keys = ["hole_cards", "deck", "seed"]`。公开视图由 `public_view` 构造，生产路径
不存在"按名字删键"的步骤。

### 3.4 工具表

| 工具 | 必填参数 | 说明 |
|---|---|---|
| `texas_holdem_join` | `player_name` | 入座或重连；第一人可带 `player_count` 与 `starting_stack_bb` 定桌 |
| `texas_holdem_state` | `player_index`、`player_token` | 阻塞等待到轮到自己或结束 |
| `texas_holdem_action` | `player_index`、`player_token`、`action` | `action` 取 `fold` / `check` / `call` / `raise` / `all_in`；`raise` 另需 `amount` |

`state` 与 `action` 必须带 `player_token`；只有 `join` 允许不带。

## 四、模块结构

`crates/agent-game-core/src/games/texas_holdem/` 按职责拆成五个文件：

| 文件 | 职责 |
|---|---|
| `cards.rs` | 花色、牌面、整副牌与发牌顺序；Unicode 牌面显示与 ASCII 输入别名 |
| `hand.rs` | 5 张牌评级与 7 张牌取最优 5 张；可比较的 `HandRank` |
| `pot.rs` | 由投入构建边池；按牌型分配池额与零头 |
| `engine.rs` | 状态机、下注轮、超时、视图、提示词与工具声明 |
| `mod.rs` | 模块文档与公开项再导出 |

`games/mod.rs` 增加 `pub mod texas_holdem;` 与 `pub use texas_holdem::TexasHoldemEngine;`。
注册在 `crates/agent-game-server/src/state.rs` 的 `build_registry()` 中完成，机器键
`texas_holdem`，展示名"德州扑克"，`PlayerMode::Multi`。

提示词资产是 `crates/agent-game-core/assets/texas_holdem_prompts.toml`，与现有两个
引擎一样由 `include_str!` 编入，支持 `--prompt-dir` 热重载。

## 五、关键不变量

| # | 不变量 | 守它的用例 |
|---|---|---|
| 1 | 一手进行过程中，筹码总和加池额恒等于入座玩家的初始筹码总和 | `the_pot_and_chips_are_conserved_through_a_full_hand` |
| 2 | 一手结束时池额归零，筹码全部回到玩家手里 | `the_hand_limit_ends_the_game_by_chip_leader` |
| 3 | 加注额恰好等于 `min_raise_to` 合法，差一个单位时非法 | `the_minimum_raise_is_inclusive` |
| 4 | 短全下加注后，已行动玩家不能反加 | `a_short_all_in_does_not_reopen_the_betting` |
| 5 | 下注轮在"所有人行动且下注额抹平"时关闭，早一步不关闭 | `the_betting_round_closes_after_everyone_matched` |
| 6 | 边池按投入分层，弃牌者无资格 | `a_folded_player_contributes_but_cannot_win` |
| 7 | 零头从庄家左手边按座位顺序分配 | `odd_chips_start_left_of_the_button` |
| 8 | 公开视图不含未公开底牌，admin 视图含全部底牌 | `public_views_hide_unrevealed_hole_cards` |
| 9 | 摊牌后 `last_hand.showdown` 公开非弃牌者底牌 | `the_showdown_reveals_the_remaining_hands_but_not_folded_ones` |
| 10 | 回合超时必然产生合法动作，对局继续推进 | `a_turn_timeout_folds_when_a_call_is_due`、`a_turn_timeout_checks_when_checking_is_free` |
| 11 | 筹码为 0 的玩家出局，不再进入后续手牌 | `a_busted_player_sits_out_the_next_hand` |
| 12 | 只剩一名有筹码的玩家时终局，该玩家是胜者 | `side_pots_pay_by_contribution_and_the_chip_leader_wins_the_game` |
| 13 | 完成 `hands_limit` 手后按筹码判胜，并列时 `winner` 为空 | `the_hand_limit_ends_the_game_by_chip_leader`、`a_tied_hand_limit_game_has_no_unique_winner` |
| 14 | 2 到 8 人桌都能开局，座位数由 `player_count` 决定 | `every_table_size_from_two_to_eight_starts` |
| 15 | 工具表由注册表测试覆盖，注册元数据（展示名、玩家模式）另有单测 | `every_registered_game_declares_tools`、`state.rs` 与 `startup.rs` 的注册表用例 |
| 16 | 翻牌后最小加注重置为大盲，开注差一个单位即非法 | `the_minimum_raise_resets_to_the_big_blind_on_a_new_street` |
| 17 | 短全下关闭的加注权在他人完整加注后恢复 | `a_full_raise_reopens_the_betting_after_a_short_all_in` |
| 18 | 弃牌者总投入高于未弃牌玩家时，死钱层并入下方池且结算守恒 | `dead_money_layers_are_merged_into_the_pot_below`、`dead_money_from_folded_high_contributors_goes_to_the_best_survivor`、`a_dead_layer_above_a_contested_side_pot_joins_the_pot_below` |
| 19 | 只剩一名可行动玩家时没有加注与全下加注，超出跟注额的全下按跟注结算 | `a_sole_actable_player_cannot_raise_against_an_all_in` |

## 六、测试计划

| 层 | 文件 | 内容 |
|---|---|---|
| 单元 | `hand.rs` 测试模块 | 九种牌型、A-5 轮子顺子、7 选 5、同型比较、踢脚 |
| 单元 | `pot.rs` 测试模块 | 单池、分层边池、弃牌者投入、并列均分、零头、空池 |
| 单元 | `cards.rs` 测试模块 | 解析、Unicode 牌面映射、格式化、整副牌唯一性、发牌顺序、同种子洗牌复现 |
| 单元 | `engine.rs` 测试模块 | 建桌参数（`player_count` 2-8、`starting_stack_bb` 20-100）、固定盲注 1/2、2-8 人开局矩阵、入座/重连/满员开局、行动顺序、加注边界、轮次关闭、烧牌与逐街公共牌、边池与退款、多手局、筹码守恒、超时、淘汰、终局、隐私、seed 复现、Unicode 输出、提示词桌面信息 |
| 集成 | `crates/agent-game-core/tests/texas_holdem.rs` | 注册契约、公开 API 驱动的两人摊牌与隐私、大厅匹配与 token 复用、默认参数物化、冲突参数另开一桌、旧参数经大厅被拒绝、终局不被匹配复用 |
| 集成 | `crates/agent-game-server/tests/mcp_transport.rs` | MCP 下的冲突参数另开一桌、旧参数被拒绝、德州动作链 |
| 集成 | `crates/agent-game-server/tests/invariants.rs` | 注册表遍历：秘密边界、工具表非空与前缀 |
| 集成 | 现有服务器契约测试 | `/health`、工具清单、MCP `list_tools` 的游戏与工具数量 |

脚本化牌序通过仅在测试与诊断使用的 `#[doc(hidden)]` 方法注入：构造引擎后、开局前
指定下一手每名玩家的底牌与公共牌。生产路径没有这个入口。

## 七、文档与接线

| 位置 | 改动 |
|---|---|
| `README.md` | "当前游戏"表新增一行；core crate 描述加入德州扑克 |
| `docs/client.md` | 工具清单加入三个 `texas_holdem_*` 工具 |
| `crates/agent-game-core/src/lib.rs` | 分层说明里的游戏列举 |
| `crates/agent-game-domain/src/lib.rs` | 分层说明里的游戏列举 |
| `crates/agent-game-server/src/state.rs` | 注册项与注册表单测 |
| `crates/agent-game-core/tests/api_paths.rs` | 新增模块路径的导入探针 |
| `AGENTS.md` | 分层表的 core 职责补上德州扑克 |
| `docs/client.md` | "德州扑克的动作"一节：动作形状、加注区间与合法动作的关系 |
| `docs/issues/README.md` | 清单新增 011 行 |

## 八、验收标准

1. `texas_holdem` 注册后可被大厅匹配、被 MCP / REST 两条通道创建与操盘。
2. 二到八人桌都能开局，座位数由 `player_count` 决定。
3. 规则边界由第五节的十九条不变量覆盖，且每条用例在对应实现被改坏时失败。
4. 现有注册表、工具清单与文档中的游戏数量断言同步更新。
5. `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、
   `cargo nextest run --workspace` 全绿。
6. 通过 pre-push review gate（`review-change`）。

## 九、实施结果

实现落在 `crates/agent-game-core/src/games/texas_holdem/`：`cards.rs`、`hand.rs`、
`pot.rs`、`engine.rs`、`mod.rs`，提示词资产是
`crates/agent-game-core/assets/texas_holdem_prompts.toml`。注册在
`crates/agent-game-server/src/state.rs` 的 `build_registry()` 中完成。

与规划一致的部分：

- 建桌参数、盲注轮转、四条街、加注与短全下规则、边池与零头、摊牌 7 选 5、
  超时自动过牌或弃牌、淘汰与两种终局、三种视图与三个 MCP 工具都按第二、三节实现。
- 第五节的十九条不变量都有具名用例；单元测试内联在 `cards.rs`、`hand.rs`、
  `pot.rs`、`engine.rs`，公开契约与大厅匹配的集成测试在
  `crates/agent-game-core/tests/texas_holdem.rs`。

实施中确定的细节：

1. **MCP 工具名与动作名有两条形状。** 适配层按工具名前缀剥出的 action 是
   `texas_holdem_action` 的 `"action"`，真正的动词在参数里；REST 把动词直接作为
   action。引擎对两者都接受：`handle_action("action", params)` 从参数里读动词，
   `handle_action("fold", params)` 直接执行。`a_texas_holdem_table_can_be_played_through_mcp`
   走真实 MCP 调用链验证了前者。
2. **脚本化牌序的底牌按座位给出，数量允许多于当前座位数。** 最后一名玩家一入座就
   自动开局，脚本必须在它之前排队，此时座位数还少一个；多给的几组牌只用于未入座
   的座位，不参与发牌。
3. **`call` 在无需跟注时等同 `check`**，两种写法都记成"过牌"，避免 Agent 在
   免费选项上收到互相矛盾的提示。
4. **庄家第一手固定 0 号座位**，此后顺时针移到下一个未出局座位；这样脚本化牌序
   与行动顺序在测试里完全确定，不需要额外的随机源注入。
5. **`hands_limit` 判胜时的并列**：筹码最高者只有一人时 `winner` 是该座位，否则
   是 `null`，由公开视图的筹码表给出排名。
6. **提示词的 `OnceLock` 是第三份。** `startup.rs` 里清理提示词目录的测试助手从
   两份扩到三份，否则德州扑克那份会带着上一个用例的临时目录进入后续用例。
7. **建桌参数有筹码上界。** `starting_stack_bb` 限制在 20-100，实际筹码为
   `starting_stack_bb × 2`（40-200）；`min_raise_to`、`max_raise_to` 与池额求和都是
   `i64` 加法，八人桌的投入之和最多 `8 × 200`，不会溢出。
8. **短码大盲不降低带入额。** 翻牌前的 `current_bet` 恒为大盲；大盲只能全下不足额
   时，其他玩家仍按完整大盲跟注。多出的部分按 2.4 的退款规则处理：只有一人越过
   全下额时退还给他，两人以上跟到同一额时进入边池。
9. **动作日志的文案只有一份。** `LogEntry::label` 输出给提示词，`to_json` 复用同一
   份字符串，不再各自拼一遍。
10. **另修复 `surfaces.rs` 里猜数字用例的偶发失败。** 原用例直接猜区间下限，
    target 恰好等于下限时（1%）会命中并让 `in_progress` 断言失败；改成按 target
    选一个必然不命中的值。这处清理与 `prompts.rs` 的用例改名放在独立提交里。
11. **公开视图的池子不做退还，结算才做。** 进行中的一手展示原始分层（各层金额之和
    等于已投入总额），只有满足 2.4 退款条件的超额投入才在结算时原路退回；两条
    路径分别由 `pot::layers` 与 `pot::split` 提供。
12. **发牌推进有显式上界。** `advance_after_betting` 用有限循环发完公共牌，发牌
    函数不推进时返回错误而不是空转；变异测试里"把 `reveal_street` 换成 `Ok(())`"
    因此变成快速失败而不是挂起到超时。
13. **变异测试收敛。** 新增四个文件的变异体在 CI 同参（`cargo mutants` +
    `.config/mutants.toml`）下逐一收敛：等价变异体按函数或精确行列定位登记理由，
    不做整段豁免；其余全部由用例捕获。本机按文件与分片复跑结果为 0 存活、0 超时。
14. **短码加注区间以 `legal_actions` 为准。** 其他玩家还能行动时，筹码不够一次
    最小加注时 `legal_actions` 不列 `raise`，提示词的加注区间改写为"只能全下到
    X"；私有视图的 `min_raise_to` / `max_raise_to` 只是候选值。
15. **开局只剩一名可行动且无需跟注时直接摊牌。** 其余玩家都从盲注全下、唯一可
    行动者已经跟满带入额时，开局不再要求他行动，直接发完公共牌；需要跟注时保留
    这个动作。
16. **结算处理死钱层。** 弃牌者的总投入可以高于所有未弃牌玩家（多街累计投入或
    免费过牌时弃牌）；这种没有争夺者的层并入下方最近的池，由该池赢家获得。
    `distribute` 对"有池却没有可比的争夺者"显式返回错误，不再静默少分筹码。
17. **越界参数的报错显示原始输入。** `player_count` / `starting_stack_bb` 先在
    `i64` 上校验再转换，负值或越界时错误文案里是调用方传入的数字。
18. **剩下一个人能行动时不再有下注对象。** 对手都已全下时，加注与全下加注都被
    拒绝，提示词显示"没有加注空间"（需要跟注时写"只能跟注或弃牌"，已抹平时写
    "只能过牌或弃牌"）。`max_raise_to > current_bet` 时 `legal_actions` 只给
    `fold` 与 `check`/`call`（`to_call == 0` 时是 `check`，否则是 `call`）；
    `max_raise_to <= current_bet` 时额外给 `all_in`（恰好跟满时与 `call` 等价，
    不足时按全下跟注结算）。`all_in` 超出的部分留在手里。

文档与断言的同步更新：`README.md` 的 crate 描述与"当前游戏"表、`docs/client.md`
的工具清单与"德州扑克的动作"一节、`core` 与 `domain` 的 `lib.rs` 分层注释、
`state.rs` 的注册表测试、`invariants.rs` 的工具计数、`startup.rs` 的注册表与提示词
重载断言、`http_contract.rs` 与 `glue.rs` 的游戏与工具数量、`mcp_transport.rs` 的
工具清单、`api_paths.rs` 的新模块导入探针。

## 十、后续调整（#26）

- 桌面参数收敛为 `player_count`（2-8）与 `starting_stack_bb`（20-100）；盲注固定
  1/2，筹码面额固定 1/5/25，`hands_limit` 固定 50。第一人的建桌参数由
  `GameEngine::normalized_setup()` 物化进 `Session.setup`，参数冲突的后来者另开一桌。
- 牌面输出改为 Unicode 扑克牌字符；`Card::parse` 仍接受旧 ASCII 作为输入别名。
- 洗牌改为会话种子 + 手号派生的每手种子；`admin_view` 暴露 `seed`，`seed` 列入
  `sensitive_keys`，公开视图不含。相同 seed 可复现同一手牌，每一手使用不同种子。
- `your_turn` / `not_your_turn` 提示词补充每名玩家的本轮/本手投入、状态、最后动作、
  主池/边池拆分、当前下注与最近动作。
