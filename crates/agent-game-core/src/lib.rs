//! agent-game 的纯逻辑内核。
//!
//! 这个 crate 不依赖 axum、不碰网络：只有规则、游戏注册表、大厅匹配、
//! 对局生命周期与引擎协议。
//!
//! # 分层
//!
//! ```text
//! agent-game-server-core（本 crate）
//!   games/    GameImpl：具体规则（德州扑克、大话骰、猜数字）
//!      ↓     可以用 domain
//!   domain/   GameAbstraction 与 Lobby：引擎协议、匹配、对局生命周期
//!      ↓     可以用 infra
//! agent-game-server-infra（独立 crate）
//!   budget / config / error / identity / params / prompt / signal / wait
//! ```
//!
//! # 为什么 infra 是独立 crate
//!
//! 依赖方向**由编译器强制**，不是靠源码扫描。`infra` 不依赖本 crate，
//! 任何反向依赖都会让 cargo 在循环依赖检查处直接失败（`cyclic package
//! dependency`），不存在"某种写法漏检"的余地。
//!
//! 这条约束最初由 `tests/layering.rs` 读源码文本来守，但 review 连续三轮各找到
//! 新的绕过写法（相对路径 `super::super::`、token 间空格 `crate :: domain`、
//! 非 `use` 的表达式路径），每次都合法可编译却漏检。字符串匹配无法穷尽一种
//! 语言的模块引用语法，所以改用 crate 边界。
//!
//! `domain` 也抽成了独立 crate（`agent-game-server-domain`），它同样不依赖本
//! crate。于是 `domain → games` 的方向也由编译器强制，不再需要源码扫描器。
//!
//! 本 crate 只剩 `games/`：具体规则实现。

pub mod games;

// ── 兼容路径 ──
// 重排前 `lib.rs` 有 12 个 `pub mod`，每一个都必须仍可导入。缺一个就是一次
// 公开 API 破坏，而编译期只在**调用方**那里才报错——所以 `tests/api_paths.rs`
// 会逐个把它们 import 一遍。
pub use agent_game_server_infra::{budget, config, error, identity, prompt, signal, wait};

/// 名片（昵称 + 头像）。
///
/// 这不是历史兼容路径，而是**有意的对外出口**：`server` 与 `mcp` 两个传输层
/// 只依赖本 crate，不直接依赖 `infra`；它们要读 `PROFILE_KEYS` 只能从这里拿。
/// 领域层自己仍从 `agent_game_server_infra::profile` 读，别在那边绕一圈。
pub use agent_game_server_infra::profile;

/// 旧路径 `core::engine` 的别名。引擎协议现在住在 `domain::game`。
pub mod engine {
    pub use agent_game_server_domain::game::*;
    // `ActionParams` / `CreateParams` 曾被公开在 `core::engine` 下，但它们是
    // `infra` crate 的类型，不是 `domain::game` 的。通配再导出带不出它们
    // （`use` 进来的名字不是 `pub`），必须显式转发。
    pub use agent_game_server_infra::params::{ActionParams, CreateParams};
    pub use agent_game_server_infra::profile::PlayerCard;
}

/// 旧路径 `core::domain`（若曾有人引用）。已在 `agent-game-server-domain` crate。
pub use agent_game_server_domain as domain;

/// 旧路径 `core::testing` 的别名。测试替身现在住在 `domain::testing`。
///
/// 门控与 domain 一致：默认**不编译**，只有测试构建或显式开 `testing`
/// feature 时才存在。上一版是无条件 `pub mod`，于是 `DummyEngine` 与它返回的
/// 假"秘密" `admin-only` 都进了 release rlib（实测 646KB 的 rlib 里能串扫到）。
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    pub use agent_game_server_domain::testing::*;
}

/// 旧路径 `core::registry` 的别名。注册表现在住在 `domain::registry`。
pub mod registry {
    pub use agent_game_server_domain::registry::*;
}

/// 旧路径 `core::manager` 的别名。现在拆成 `domain::supervisor` 与
/// `domain::session` / `domain::snapshot`。
pub mod manager {
    pub use agent_game_server_domain::session::{Session, SessionId};
    pub use agent_game_server_domain::snapshot::{SessionSnapshot, TimeoutRecord};
    pub use agent_game_server_domain::supervisor::GameManager;
}

// ── 顶层再导出 ──
pub use agent_game_server_domain::game::{
    BoxedEngine, GameEngine, PlayerMode, PlayerView, TimeoutEvent, ToolSpec,
};
pub use agent_game_server_domain::registry::{GameMeta, Registry};
pub use agent_game_server_domain::session::{Session, SessionId};
pub use agent_game_server_domain::snapshot::{SessionSnapshot, TimeoutRecord};
pub use agent_game_server_domain::supervisor::GameManager;
pub use agent_game_server_infra::config::Config;
pub use agent_game_server_infra::error::{EngineError, SessionNotFound};
pub use agent_game_server_infra::params::{ActionParams, CreateParams};
pub use agent_game_server_infra::profile::PlayerCard;
pub use agent_game_server_infra::prompt::{Ctx, PromptStore};
pub use agent_game_server_infra::signal::{ChangeSignal, WaitOutcome};

/// 版本号的权威来源：`Cargo.toml` 一个地方写，运行期读它。
///
/// 旧版在 `config.py` 与 `pyproject.toml` 各写一份，还专门写了一条测试
/// 断言两者一致——Rust 用 `CARGO_PKG_VERSION` 让那条测试失去存在意义。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
