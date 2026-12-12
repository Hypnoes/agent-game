//! 德州扑克（无限注，2-8 人）引擎。
//!
//! # 职责
//!
//! 这个模块实现一款完整的多人牌局：入座与满员开局、盲注、四个下注轮、边池结算、
//! 筹码淘汰、超时自动行动，以及给传输层的公开/私有/admin 三种视图。它只依赖
//! `domain` 的引擎协议与 `infra` 的基础设施，不碰网络与存储。
//!
//! # 机制与结构
//!
//! ```text
//! engine.rs   状态机：入座、发牌、下注轮、结算、超时、视图
//!    ├─ cards.rs   牌与牌堆：解析、整副牌、抽牌顺序、洗牌
//!    ├─ hand.rs    牌型：5 张评级、7 选 5、可比较的 HandRank
//!    └─ pot.rs     边池：按投入分层、退款、按牌力分配与零头
//! ```
//!
//! 一手牌的数据流：`join` 满员 → `start_hand` 发底牌与盲注 → 玩家动作修改
//! `street_bet`/`current_bet` 与待行动集合 → 下注轮关闭时发下一条街 → 河牌结束
//! 或只剩一人未弃牌时结算 → `finish_or_next_hand` 淘汰输光者、判定终局或发下一手。
//!
//! 身份校验由 `infra::identity` 完成，等待语义由框架的 `wait_for` 完成；引擎只回答
//! "现在轮到他了吗"与"变了就叫我"。
//!
//! # 公开面
//!
//! - [`TexasHoldemEngine`]：引擎实现，注册在 `agent-game-server` 的 `build_registry()`。
//! - [`TableConfig`]：建桌参数（座位数、按大盲计的初始筹码、固定盲注与手数上限）
//!   的只读形式。
//! - [`tools`]：三个 MCP 工具声明。
//! - [`validate_create_params`]：注册表在匹配前调用的建桌参数校验入口。
//! - [`validate_create_params_admin`]：管理/诊断建桌的校验入口，允许显式 `seed`。
//! - [`cards`] / [`hand`] / [`pot`]：牌、牌型与边池的纯函数，供引擎与测试使用。
//!
//! # 模块级约束
//!
//! - 盲注固定为 1/2，筹码面额为 1/5/25；建桌只接受座位数（2-8）与初始筹码
//!   （20-100 个大盲）。第一人的参数会物化进大厅匹配配置。
//! - 牌面对外使用 Unicode 扑克牌字符；洗牌由会话种子与手号派生，可复现且每手不同。
//! - 私有信息只经 `player_view` 与 `admin_view` 出口；`public_view` 不包含任何未公开
//!   底牌，摊牌后公开的部分写在 `last_hand.showdown` 里。
//! - 筹码守恒贯穿每一手：发牌与结算之间，玩家筹码总和加池额等于入座玩家的初始筹码
//!   总和；结算后池额归零。
//! - 所有状态变更路径都会 `notify`，否则阻塞在 `state` 上的玩家要等满整个预算。
//! - 回合超时执行过牌或弃牌，两者都必然合法，对局不会停在一名不行动的玩家身上。

pub mod cards;
pub mod engine;
pub mod hand;
pub mod pot;

pub use cards::{Card, Deck, Suit};
pub use engine::{
    TableConfig, TexasHoldemEngine, tools, validate_create_params, validate_create_params_admin,
};
pub use hand::{HandCategory, HandRank, evaluate_best, evaluate_five};
pub use pot::{Contribution, Pot, PotSplit, distribute, layers, split};
