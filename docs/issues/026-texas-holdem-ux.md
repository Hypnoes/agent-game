# 026 德州扑克：桌面信息、Unicode 牌面、可复现洗牌与固定桌参数

GitHub Issue：[#26](https://github.com/Hypnoes/agent-game/issues/26)

## 背景

德州扑克引擎上线后，Agent 在 `your_turn` 阶段拿到的桌面信息不足以做决策；牌面使用
自定义 ASCII 文本；洗牌没有可复现种子；建桌参数允许客户端任意设置盲注与筹码。

## 目标

1. `your_turn` / `not_your_turn` 展示每名玩家的本轮投入、本手累计投入、状态、
   最后动作，以及主池/边池拆分、当前下注与最近动作。
2. 牌面输出改为 Unicode 扑克牌字符；旧 ASCII 只作为 `Card::parse` 的输入别名。
3. 每个对局生成会话种子，每一手从“会话种子 + 手号”派生独立洗牌种子；
   `admin_view` 暴露 `seed`，公开视图不暴露；同一 seed 可复现同一手牌。
4. 盲注固定 1/2，筹码面额 1/5/25；建桌只接受 `player_count`（2-8）与
   `starting_stack_bb`（20-100）。第一人的参数物化进匹配配置，参数冲突的后来者
   另开一桌。

## 验收

- 提示词字段、Unicode 映射、同 seed 复现与每手不同 seed 都有可证伪用例。
- `admin_view` 含 `seed`，`sensitive_keys` 含 `seed`，公开视图不含。
- 第一人省略参数时默认 100BB 被物化；显式 20BB 不能并进默认桌。
- `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、
  `cargo test --workspace` 全部通过。

## 实施结果

- `cards.rs`：Unicode 牌面与 ChaCha8 seeded shuffle。
- `engine.rs`：固定盲注/筹码面额、`starting_stack_bb`、会话种子与每手派生种子、
  桌面文本与提示词字段、`normalized_setup()`、匹配前参数校验。
- `domain/game.rs`：`GameEngine::normalized_setup()` 协议。
- `domain/registry.rs`：`GameMeta::with_validator()` 与匹配前校验入口。
- `lobby.rs`：匹配前运行建桌参数校验；新建 session 时采用引擎的规范化建桌参数。
- `mcp/lib.rs`：`join` 经过大厅匹配，不使用连接缓存绕过参数冲突。
- `server/state.rs`：注册德州扑克的建桌参数校验器。
- `texas_holdem_prompts.toml`、`README.md`、`docs/client.md`、
  `docs/issues/011-texas-holdem.md`：同步新参数、牌面与种子说明。
