//! 引擎：状态机、下注轮、结算、超时与三种视图。
//!
//! 状态机的推进只有两条入口：玩家动作 [`TexasHoldemEngine::handle_action`] 与
//! 框架驱动的超时 [`TexasHoldemEngine::check_timeout`]。两者最终都走
//! `after_action` → 「只剩一人未弃牌就收池 / 有人待行动就轮转 / 无人待行动就关闭
//! 本轮」，因此"何时发下一条街、何时摊牌、何时发下一手"只在这一处决定。
//!
//! 下注轮的待行动状态由三组标记表达：`pending`（该他行动）、`acted`（本轮已经
//! 行动过）、`can_raise`（本轮还有加注权）。短全下把 `can_raise` 关掉而保留
//! `pending`，于是"补跟注但不能再加"这一条由数据结构直接表达，不需要在每次
//! 判断里重算历史。

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use rand::RngExt as _;

use agent_game_server_domain::game::{GameEngine, PlayerMode, PlayerView, TimeoutEvent, ToolSpec};
use agent_game_server_infra::config::Config;
use agent_game_server_infra::error::EngineError;
use agent_game_server_infra::identity::{PlayerIdentity, check_player_identity};
use agent_game_server_infra::params::{ActionParams, CreateParams};
use agent_game_server_infra::prompt::{Ctx, PromptStore};
use agent_game_server_infra::signal::ChangeSignal;

use super::cards::{Card, Deck};
use super::hand::{HandRank, evaluate_best};
use super::pot::{self, Contribution};

const PROMPT_TOML: &str = include_str!("../../../assets/texas_holdem_prompts.toml");

/// 大厅匹配超时。与回合时限是两条独立的时间轴。
const LOBBY_TIMEOUT: Duration = Duration::from_secs(120);

const DEFAULT_PLAYER_COUNT: usize = 2;
const MIN_PLAYERS: usize = 2;
const MAX_PLAYERS: usize = 8;

/// 固定小盲。
pub const SMALL_BLIND: i64 = 1;
/// 固定大盲；同时是翻牌后的最小下注额。
pub const BIG_BLIND: i64 = 2;
/// 桌面筹码面额。
pub const CHIP_DENOMINATIONS: [i64; 3] = [1, 5, 25];

const MIN_STARTING_STACK_BB: u32 = 20;
const MAX_STARTING_STACK_BB: u32 = 100;
const DEFAULT_STARTING_STACK_BB: u32 = 100;

/// 一局固定打多少手后按筹码判胜。不作为客户端建桌参数。
const DEFAULT_HANDS_LIMIT: u32 = 50;

fn shared_prompts() -> &'static PromptStore {
    static PROMPTS: OnceLock<PromptStore> = OnceLock::new();
    PROMPTS.get_or_init(|| PromptStore::new(PROMPT_TOML))
}

/// 校验普通建桌参数。大厅在匹配之前调用它。
///
/// `seed` 不是普通建桌参数：显式 seed 能让调用方预先算出整局牌序，因此普通
/// 请求带 `seed` 会被拒绝；只有已鉴权的管理创建入口使用
/// [`validate_create_params_admin`]。
///
/// # Errors
/// 建桌参数类型/范围非法、使用了已删除的旧参数，或尝试指定 `seed`。
pub fn validate_create_params(params: &CreateParams) -> Result<(), String> {
    TableConfig::from_create_params(params)?;
    if params.raw.contains_key("seed") {
        return Err("seed 仅用于已鉴权的管理/诊断建桌，普通建桌使用服务端随机种子".to_owned());
    }
    Ok(())
}

/// 校验管理/诊断建桌参数：允许显式 `seed`，其余规则与普通建桌一致。
///
/// # Errors
/// 建桌参数类型/范围非法、使用了已删除的旧参数，或 `seed` 不是 u64。
pub fn validate_create_params_admin(params: &CreateParams) -> Result<(), String> {
    TableConfig::from_create_params(params)?;
    seed_value(params)?;
    Ok(())
}

/// 解析可选的会话种子。
fn seed_value(params: &CreateParams) -> Result<Option<u64>, String> {
    match params.get("seed") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("seed 必须是 0 到 {} 的整数，收到: {number}", u64::MAX)),
        Some(other) => Err(format!(
            "seed 必须是 0 到 {} 的整数，收到: {other}",
            u64::MAX
        )),
    }
}

/// 会话种子：显式传入（仅管理/诊断入口可到达）则用于复现，否则随机生成。
fn seed_from_params(params: &CreateParams) -> Result<u64, String> {
    Ok(seed_value(params)?.unwrap_or_else(|| rand::rng().random()))
}

/// 把会话种子与手号混合成这一手的洗牌种子。
///
/// 使用 splitmix64 的混合步骤：相邻手号不会得到相近的种子，同一会话的每一手
/// 都得到独立牌序。
fn hand_seed(base: u64, hand_no: u32) -> u64 {
    let mut value = base.wrapping_add(u64::from(hand_no).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

/// 建桌参数。同桌玩家传入冲突的值（同键不同值）时大厅会把请求分到不同的桌子；
/// 省略的键不参与匹配，玩家会并进已有的等待桌。
///
/// 盲注固定为 1/2，筹码面额为 1/5/25。客户端只能选择座位数与按大盲计的初始
/// 筹码；`seed` 不是普通建桌参数：普通请求会被拒绝，带 `X-Admin-Token` 的管理
/// 建桌可以指定 seed 复现牌序，测试/诊断构建也可以通过 `set_seed` 注入。其余
/// 规则由服务端固定，避免同一桌出现两套盲注。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableConfig {
    /// 座位数，2-8。
    pub player_count: usize,
    /// 每名玩家的初始筹码，按大盲倍数计（20-100）。
    pub starting_stack_bb: u32,
    /// 由 `starting_stack_bb` 展开的实际筹码。
    pub starting_stack: i64,
    /// 手数上限：完成这么多手之后按筹码判胜。
    pub hands_limit: u32,
    /// 小盲。生产路径固定为 [`SMALL_BLIND`]；规则测试可覆盖。
    small_blind: i64,
    /// 大盲。生产路径固定为 [`BIG_BLIND`]；规则测试可覆盖。
    big_blind: i64,
}

impl TableConfig {
    /// 从创建参数解析建桌配置。
    ///
    /// # Errors
    /// 类型不对、越界，或使用了已删除的旧参数（`small_blind` / `big_blind` /
    /// `starting_stack` / `hands_limit`）时返回错误文本。`seed` 的准入由上层
    /// 校验器决定，本函数不检查它。
    pub fn from_create_params(params: &CreateParams) -> Result<Self, String> {
        for removed in ["small_blind", "big_blind", "starting_stack", "hands_limit"] {
            if params.raw.contains_key(removed) {
                return Err(format!(
                    "{removed} 不再是建桌参数：盲注固定为 {SMALL_BLIND}/{BIG_BLIND}，\
                     初始筹码请用 starting_stack_bb（{MIN_STARTING_STACK_BB}-{MAX_STARTING_STACK_BB}），\
                     手数上限固定为 {DEFAULT_HANDS_LIMIT}"
                ));
            }
        }

        let player_count_raw = params
            .get_i64("player_count")?
            .unwrap_or(DEFAULT_PLAYER_COUNT as i64);
        if !(MIN_PLAYERS as i64..=MAX_PLAYERS as i64).contains(&player_count_raw) {
            return Err(format!(
                "player_count 必须是 {MIN_PLAYERS} 到 {MAX_PLAYERS} 的整数，收到: {player_count_raw}"
            ));
        }
        let player_count = usize::try_from(player_count_raw).unwrap_or(MIN_PLAYERS);

        let starting_stack_bb_raw = params
            .get_i64("starting_stack_bb")?
            .unwrap_or(i64::from(DEFAULT_STARTING_STACK_BB));
        if !(i64::from(MIN_STARTING_STACK_BB)..=i64::from(MAX_STARTING_STACK_BB))
            .contains(&starting_stack_bb_raw)
        {
            return Err(format!(
                "starting_stack_bb 必须是 {MIN_STARTING_STACK_BB} 到 {MAX_STARTING_STACK_BB} 的整数，\
                 收到: {starting_stack_bb_raw}"
            ));
        }
        let starting_stack_bb =
            u32::try_from(starting_stack_bb_raw).unwrap_or(DEFAULT_STARTING_STACK_BB);
        let starting_stack = BIG_BLIND * i64::from(starting_stack_bb);

        Ok(Self {
            player_count,
            starting_stack_bb,
            starting_stack,
            hands_limit: DEFAULT_HANDS_LIMIT,
            small_blind: SMALL_BLIND,
            big_blind: BIG_BLIND,
        })
    }

    /// 小盲。
    #[must_use]
    pub fn small_blind(self) -> i64 {
        self.small_blind
    }

    /// 大盲。
    #[must_use]
    pub fn big_blind(self) -> i64 {
        self.big_blind
    }

    /// 引擎实际采用的建桌参数。
    ///
    /// 只包含参与匹配的键，不包含 `seed` 这类每桌独有、不应影响匹配的字段。
    #[must_use]
    pub fn to_create_params(self) -> CreateParams {
        let mut raw = serde_json::Map::new();
        raw.insert("player_count".to_owned(), Value::from(self.player_count));
        raw.insert(
            "starting_stack_bb".to_owned(),
            Value::from(self.starting_stack_bb),
        );
        CreateParams::new(raw)
    }
}

/// 对局阶段。
///
/// 摊牌不是一个独立阶段：河牌下注结束或只剩一人未弃牌时立即结算，结算完成后
/// 直接进入下一手或终局。这样 `state` 的等待条件只需要比较"是否轮到我"，不必
/// 在结算瞬间额外处理第三种状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Waiting,
    Preflop,
    Flop,
    Turn,
    River,
    Finished,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Preflop => "preflop",
            Self::Flop => "flop",
            Self::Turn => "turn",
            Self::River => "river",
            Self::Finished => "finished",
        }
    }

    fn is_street(self) -> bool {
        matches!(self, Self::Preflop | Self::Flop | Self::Turn | Self::River)
    }

    fn next_street(self) -> Option<Self> {
        match self {
            Self::Preflop => Some(Self::Flop),
            Self::Flop => Some(Self::Turn),
            Self::Turn => Some(Self::River),
            Self::River | Self::Waiting | Self::Finished => None,
        }
    }

    /// 阶段转移是否合法。
    ///
    /// 规则只约束三条链路：大厅到翻牌前、四条街逐级推进、任意街到终局。任意街
    /// 回到翻牌前是"结算后发下一手"，因此 `River → Preflop` 与 `Preflop → Preflop`
    /// （翻牌前直接收池）都必须允许。
    fn can_transition_to(self, next: Self) -> bool {
        match (self, next) {
            (Self::Waiting, Self::Preflop) => true,
            (Self::Preflop, Self::Flop) | (Self::Flop, Self::Turn) | (Self::Turn, Self::River) => {
                true
            }
            (current, Self::Preflop) if current.is_street() => true,
            (current, Self::Finished) if current.is_street() => true,
            _ => false,
        }
    }
}

/// 本手动作记录的一项。
///
/// 用一个枚举而不是"带哨兵字段的 JSON 对象"：翻牌与弃牌没有金额，全下与加注的
/// 语义不同，类型让"这条记录有没有金额"由编译器回答。
#[derive(Clone, Debug)]
enum LogEntry {
    Blind {
        seat: usize,
        amount: i64,
        size: &'static str,
    },
    Fold {
        seat: usize,
        message: String,
    },
    Check {
        seat: usize,
        message: String,
    },
    Call {
        seat: usize,
        amount: i64,
        all_in: bool,
        message: String,
    },
    Raise {
        seat: usize,
        amount: i64,
        all_in: bool,
        message: String,
    },
    Street {
        street: Phase,
        cards: Vec<Card>,
    },
}

impl LogEntry {
    /// 这条记录属于哪个座位；公共牌记录没有座位。
    fn seat(&self) -> Option<usize> {
        match self {
            Self::Blind { seat, .. }
            | Self::Fold { seat, .. }
            | Self::Check { seat, .. }
            | Self::Call { seat, .. }
            | Self::Raise { seat, .. } => Some(*seat),
            Self::Street { .. } => None,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Blind { seat, amount, size } => format!("座位 {seat} {size} {amount}"),
            Self::Fold { seat, message } => with_message(format!("座位 {seat} 弃牌"), message),
            Self::Check { seat, message } => with_message(format!("座位 {seat} 过牌"), message),
            Self::Call {
                seat,
                amount,
                all_in,
                message,
            } => {
                let base = if *all_in {
                    format!("座位 {seat} 全下跟注 {amount}")
                } else {
                    format!("座位 {seat} 跟注 {amount}")
                };
                with_message(base, message)
            }
            Self::Raise {
                seat,
                amount,
                all_in,
                message,
            } => {
                let base = if *all_in {
                    format!("座位 {seat} 全下加注到 {amount}")
                } else {
                    format!("座位 {seat} 加注到 {amount}")
                };
                with_message(base, message)
            }
            Self::Street { street, cards } => {
                format!("{}：{}", street_name(*street), cards_text(cards))
            }
        }
    }

    fn to_json(&self) -> Value {
        let label = self.label();
        match self {
            Self::Blind { seat, amount, .. } => json!({
                "type": "blind",
                "seat": seat,
                "amount": amount,
                "label": label,
            }),
            Self::Fold { seat, .. } => json!({
                "type": "fold",
                "seat": seat,
                "label": label,
            }),
            Self::Check { seat, .. } => json!({
                "type": "check",
                "seat": seat,
                "label": label,
            }),
            Self::Call { seat, amount, .. } => json!({
                "type": "call",
                "seat": seat,
                "amount": amount,
                "label": label,
            }),
            Self::Raise { seat, amount, .. } => json!({
                "type": "raise",
                "seat": seat,
                "amount": amount,
                "label": label,
            }),
            Self::Street { street, cards, .. } => json!({
                "type": "street",
                "street": street.as_str(),
                "cards": cards.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "label": label,
            }),
        }
    }
}

fn with_message(base: String, message: &str) -> String {
    if message.is_empty() {
        base
    } else {
        format!("{base}（{message}）")
    }
}

fn street_name(street: Phase) -> &'static str {
    match street {
        Phase::Flop => "翻牌",
        Phase::Turn => "转牌",
        Phase::River => "河牌",
        _ => "公共牌",
    }
}

fn cards_text(cards: &[Card]) -> String {
    if cards.is_empty() {
        "（无）".to_owned()
    } else {
        cards
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// 摊牌时公开的一名玩家。
#[derive(Clone, Debug)]
struct ShowdownEntry {
    seat: usize,
    hole: [Card; 2],
    rank: HandRank,
}

/// 一个池的结算结果。
#[derive(Clone, Debug)]
struct PotAward {
    amount: i64,
    eligible: Vec<usize>,
    winners: Vec<usize>,
}

/// 一手牌的结算详情，公开视图的 `last_hand`。
#[derive(Clone, Debug)]
struct HandResult {
    hand_no: u32,
    reason: &'static str,
    board: Vec<Card>,
    showdown: Vec<ShowdownEntry>,
    pots: Vec<PotAward>,
    awards: Vec<(usize, i64)>,
    stacks: Vec<i64>,
    dealer: usize,
}

impl HandResult {
    fn to_json(&self) -> Value {
        let mut object = json!({
            "hand_no": self.hand_no,
            "reason": self.reason,
            "board": self.board.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "pots": self.pots.iter().map(|pot| json!({
                "amount": pot.amount,
                "eligible": pot.eligible,
                "winners": pot.winners,
            })).collect::<Vec<_>>(),
            "awards": self.awards.iter().map(|(seat, amount)| json!({
                "seat": seat,
                "amount": amount,
            })).collect::<Vec<_>>(),
            "stacks": self.stacks,
            "dealer": self.dealer,
        });
        if self.reason == "showdown"
            && let Value::Object(map) = &mut object
        {
            map.insert(
                "showdown".to_owned(),
                Value::Array(
                    self.showdown
                        .iter()
                        .map(|entry| {
                            json!({
                                "seat": entry.seat,
                                "hole": entry.hole.iter().map(ToString::to_string).collect::<Vec<_>>(),
                                "hand": entry.rank.label(),
                            })
                        })
                        .collect(),
                ),
            );
        }
        object
    }
}

/// 一名玩家（座位）。
///
/// 布尔字段各自是一条规则状态，互不蕴含：`out` 是"本局出局"，`dealt_in` 是本手
/// 是否参与，`all_in` 是本手是否已投入全部筹码，`folded` 是本手是否弃牌，
/// `pending`/`acted`/`can_raise` 描述本轮下注的待行动与加注权。用一个位图或把
/// 它们合并成枚举，会让"全下但仍在本手"与"弃牌"这两件事互相污染。
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug)]
pub struct Seat {
    name: String,
    token: String,
    stack: i64,
    hole: Vec<Card>,
    out: bool,
    dealt_in: bool,
    folded: bool,
    all_in: bool,
    street_bet: i64,
    total_bet: i64,
    acted: bool,
    pending: bool,
    can_raise: bool,
}

impl Seat {
    fn new(name: String, token: String, stack: i64) -> Self {
        Self {
            name,
            token,
            stack,
            hole: Vec::new(),
            out: false,
            dealt_in: false,
            folded: false,
            all_in: false,
            street_bet: 0,
            total_bet: 0,
            acted: false,
            pending: false,
            can_raise: true,
        }
    }

    /// 本手仍在牌局里（未弃牌且参与本手）。
    fn in_hand(&self) -> bool {
        self.dealt_in && !self.folded
    }

    /// 本手还能行动：在牌局里、没有全下、还有筹码。
    fn can_act(&self) -> bool {
        self.in_hand() && !self.all_in && self.stack > 0
    }

    /// 筹码。
    #[must_use]
    pub fn stack(&self) -> i64 {
        self.stack
    }

    /// 底牌。未发牌或已出局时为空。
    #[must_use]
    pub fn hole(&self) -> &[Card] {
        &self.hole
    }

    /// 本手是否已弃牌。
    #[must_use]
    pub fn folded(&self) -> bool {
        self.folded
    }

    /// 本手是否已全下。
    #[must_use]
    pub fn all_in(&self) -> bool {
        self.all_in
    }

    /// 本局是否已出局。
    #[must_use]
    pub fn out(&self) -> bool {
        self.out
    }

    /// 本轮已投入的筹码。
    #[must_use]
    pub fn street_bet(&self) -> i64 {
        self.street_bet
    }
}

impl PlayerIdentity for Seat {
    fn token(&self) -> &str {
        &self.token
    }
}

/// 测试与诊断用的脚本化一手牌。
#[derive(Clone, Debug)]
struct ScriptedHand {
    holes: Vec<(Card, Card)>,
    board: Vec<Card>,
}

/// 德州扑克引擎。一个实例管理一桌对局。
#[derive(Debug)]
pub struct TexasHoldemEngine {
    config: TableConfig,
    seed: u64,
    phase: Phase,
    seats: Vec<Seat>,
    dealer: usize,
    small_blind_seat: usize,
    big_blind_seat: usize,
    current_turn: Option<usize>,
    current_bet: i64,
    min_raise: i64,
    deck: Deck,
    board: Vec<Card>,
    hand_no: u32,
    hands_played: u32,
    action_log: Vec<LogEntry>,
    last_hand: Option<HandResult>,
    winner: Option<usize>,
    last_action_at: Instant,
    signal: Arc<ChangeSignal>,
    prompts: &'static PromptStore,
    turn_timeout: Duration,
    block_budget: Duration,
    scripted_hand: Option<ScriptedHand>,
    board_plan: Option<Vec<Card>>,
}

impl TexasHoldemEngine {
    /// 从创建参数造一桌。
    ///
    /// # Errors
    /// 建桌参数不合法时返回错误文本。
    pub fn new(params: &CreateParams, config: &Config) -> Result<Self, String> {
        let table = TableConfig::from_create_params(params)?;
        let seed = seed_from_params(params)?;
        Ok(Self {
            config: table,
            seed,
            phase: Phase::Waiting,
            seats: Vec::new(),
            dealer: 0,
            small_blind_seat: 0,
            big_blind_seat: 0,
            current_turn: None,
            current_bet: 0,
            min_raise: table.big_blind,
            deck: Deck::shuffled_with_seed(seed),
            board: Vec::new(),
            hand_no: 0,
            hands_played: 0,
            action_log: Vec::new(),
            last_hand: None,
            winner: None,
            last_action_at: Instant::now(),
            signal: Arc::new(ChangeSignal::new()),
            prompts: shared_prompts(),
            turn_timeout: config.turn_timeout,
            block_budget: config.block_budget,
            scripted_hand: None,
            board_plan: None,
        })
    }

    /// 建桌参数。
    #[must_use]
    pub fn table(&self) -> TableConfig {
        self.config
    }

    /// 会话种子。管理端与复现工具用它重放同一副牌。
    #[must_use]
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// 这一手实际使用的洗牌种子。
    fn current_hand_seed(&self) -> u64 {
        hand_seed(self.seed, self.hand_no)
    }

    /// 覆盖手数上限。仅供测试构造“打满即结束”的短局。
    ///
    /// 生产构建不编译这个方法：它只服务于规则测试与 `testing` feature 下的集成测试。
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn set_hands_limit(&mut self, limit: u32) {
        if limit > 0 {
            self.config.hands_limit = limit;
        }
    }

    /// 覆盖会话种子并按它重洗牌堆。仅供测试/诊断复现。
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn set_seed(&mut self, seed: u64) {
        self.seed = seed;
        self.deck = Deck::shuffled_with_seed(seed);
    }

    /// 全部座位（含已出局玩家）。
    #[must_use]
    pub fn seats(&self) -> &[Seat] {
        &self.seats
    }

    /// 公共牌。
    #[must_use]
    pub fn board(&self) -> &[Card] {
        &self.board
    }

    /// 当前手序号；等待阶段是 0。
    #[must_use]
    pub fn hand_no(&self) -> u32 {
        self.hand_no
    }

    /// 已完成的手数。
    #[must_use]
    pub fn hands_played(&self) -> u32 {
        self.hands_played
    }

    /// 庄家座位。
    #[must_use]
    pub fn dealer(&self) -> usize {
        self.dealer
    }

    /// 当前待行动座位。
    #[must_use]
    pub fn current_turn(&self) -> Option<usize> {
        self.current_turn
    }

    /// 当前池额（进行中的一手）；没有进行中的手时为 0。
    #[must_use]
    pub fn pot(&self) -> i64 {
        if self.phase.is_street() {
            self.seats
                .iter()
                .filter(|seat| seat.dealt_in)
                .map(|seat| seat.total_bet)
                .sum()
        } else {
            0
        }
    }

    /// 终局胜者；未结束或无唯一胜者时为 `None`。
    #[must_use]
    pub fn winner(&self) -> Option<usize> {
        self.winner
    }

    /// 回合时限。
    #[must_use]
    pub fn turn_timeout(&self) -> Duration {
        self.turn_timeout
    }

    /// 下一手的行动时限起点，供测试构造"已经超时"的时刻。
    #[doc(hidden)]
    pub fn last_action_at(&self) -> Instant {
        self.last_action_at
    }

    /// 指定下一手的底牌与公共牌。
    ///
    /// 只给测试与诊断使用：生产路径没有调用入口，牌堆只由洗牌与发牌产生。入参
    /// `holes` 按座位索引，至少覆盖当前座位数（开局前的最后一名玩家还没入座时，
    /// 可以先给足全部座位）；`board` 恰好 5 张；所有牌互不重复。脚本在下一手
    /// 开始时生效，之后自动清除。
    ///
    /// # Errors
    /// 数量不足或有重复牌时返回错误文本。
    #[doc(hidden)]
    pub fn script_next_hand(
        &mut self,
        holes: Vec<(Card, Card)>,
        board: Vec<Card>,
    ) -> Result<(), String> {
        if holes.len() < self.seats.len() {
            return Err(format!(
                "脚本底牌必须覆盖 {0} 个座位，收到 {1} 组",
                self.seats.len(),
                holes.len()
            ));
        }
        if board.len() != 5 {
            return Err(format!("脚本公共牌必须是 5 张，收到 {} 张", board.len()));
        }
        let mut seen = HashSet::new();
        for (index, (first, second)) in holes.iter().enumerate() {
            if first == second || !seen.insert(*first) || !seen.insert(*second) {
                return Err(format!("座位 {index} 的底牌重复"));
            }
        }
        for card in &board {
            if !seen.insert(*card) {
                return Err(format!("公共牌 {card} 与其他牌重复"));
            }
        }
        self.scripted_hand = Some(ScriptedHand { holes, board });
        Ok(())
    }

    /// 当前轮每人需要跟注的筹码。
    fn to_call(&self, index: usize) -> i64 {
        self.seats
            .get(index)
            .map_or(0, |seat| (self.current_bet - seat.street_bet).max(0))
    }

    /// 下一次合法加注的最小总额。
    fn min_raise_to(&self) -> i64 {
        self.current_bet + self.min_raise
    }

    /// 某名玩家全下后的本轮投入总额。
    fn max_raise_to(&self, index: usize) -> i64 {
        self.seats
            .get(index)
            .map_or(0, |seat| seat.street_bet + seat.stack)
    }

    /// 某名玩家当前可用的动作。
    ///
    /// 顺序固定为 `fold`、`check`/`call`、`raise`、`all_in`，与提示词和 MCP 工具
    /// 的说明一致。不在他的回合、已弃牌、已全下或未参与本手时返回空表。
    #[must_use]
    pub fn legal_actions(&self, index: usize) -> Vec<&'static str> {
        let Some(seat) = self.seats.get(index) else {
            return Vec::new();
        };
        if self.current_turn != Some(index) || !seat.can_act() {
            return Vec::new();
        }
        let mut actions = vec!["fold"];
        let to_call = self.to_call(index);
        actions.push(if to_call == 0 { "check" } else { "call" });
        let max_to = self.max_raise_to(index);
        let can_raise = seat.can_raise && max_to > self.current_bet;
        // 只剩一名可行动玩家时没有下注对象：加注与全下加注都不再合法，只能
        // 跟注（含全下跟注）或弃牌。
        let has_opponent_to_bet = self.actable_count() >= 2;
        if can_raise && has_opponent_to_bet && max_to >= self.min_raise_to() {
            actions.push("raise");
        }
        // 全下在"加注权已被短全下关闭"时仍然合法，但只以跟注不足额的形式出现：
        // 那正是 `max_to <= current_bet` 的分支。反过来，筹码够多却被限制加注时，
        // 全下也是一次加注，不能列出。
        if (can_raise && has_opponent_to_bet) || max_to <= self.current_bet {
            actions.push("all_in");
        }
        actions
    }

    fn in_hand_indices(&self) -> Vec<usize> {
        self.seats
            .iter()
            .enumerate()
            .filter(|(_, seat)| seat.dealt_in)
            .map(|(index, _)| index)
            .collect()
    }

    fn in_hand_order_from(&self, first: usize) -> Vec<usize> {
        let count = self.seats.len();
        if count == 0 {
            return Vec::new();
        }
        (0..count)
            .map(|offset| (first + offset) % count)
            .filter(|index| self.seats[*index].dealt_in)
            .collect()
    }

    fn next_participant_after(&self, seat: usize) -> usize {
        let count = self.seats.len();
        if count == 0 {
            return 0;
        }
        for offset in 1..=count {
            let index = (seat + offset) % count;
            if self.seats[index].dealt_in {
                return index;
            }
        }
        seat
    }

    fn next_pending_after(&self, seat: usize) -> Option<usize> {
        let count = self.seats.len();
        if count == 0 {
            return None;
        }
        for offset in 1..=count {
            let index = (seat + offset) % count;
            if self.seats[index].pending {
                return Some(index);
            }
        }
        None
    }

    fn contender_count(&self) -> usize {
        self.seats.iter().filter(|seat| seat.in_hand()).count()
    }

    fn actable_count(&self) -> usize {
        self.seats.iter().filter(|seat| seat.can_act()).count()
    }

    /// 大小盲座位。两人桌由庄家下小盲，三人以上由庄家左手边下小盲。
    fn blind_seats(&self) -> (usize, usize) {
        let participants = self.in_hand_indices();
        if participants.len() <= 1 {
            return (self.dealer, self.dealer);
        }
        let small_blind = if participants.len() == 2 {
            self.dealer
        } else {
            self.next_participant_after(self.dealer)
        };
        let big_blind = self.next_participant_after(small_blind);
        (small_blind, big_blind)
    }

    fn transition_to(&mut self, next: Phase) -> Result<(), EngineError> {
        if !self.phase.can_transition_to(next) {
            return Err(EngineError::invalid(format!(
                "阶段不能从 {} 变成 {}",
                self.phase.as_str(),
                next.as_str()
            )));
        }
        self.phase = next;
        Ok(())
    }

    /// 发底牌。优先使用脚本牌序；没有脚本时洗一副新牌。
    fn deal_hole_cards(&mut self) -> Result<(), EngineError> {
        let Some(script) = self.scripted_hand.take() else {
            self.deck = Deck::shuffled_with_seed(self.current_hand_seed());
            let (small_blind, _) = self.blind_seats();
            let order = self.in_hand_order_from(small_blind);
            for _round in 0..2 {
                for index in &order {
                    let card = self
                        .deck
                        .draw()
                        .ok_or_else(|| EngineError::invalid("牌堆不足，无法发底牌"))?;
                    if let Some(seat) = self.seats.get_mut(*index) {
                        seat.hole.push(card);
                    }
                }
            }
            return Ok(());
        };

        let mut used = HashSet::new();
        for (index, seat) in self.seats.iter_mut().enumerate() {
            if !seat.dealt_in {
                continue;
            }
            let Some((first, second)) = script.holes.get(index).copied() else {
                return Err(EngineError::invalid("脚本底牌缺少本手玩家"));
            };
            used.insert(first);
            used.insert(second);
            seat.hole.push(first);
            seat.hole.push(second);
        }
        for card in &script.board {
            used.insert(*card);
        }
        let remaining: Vec<Card> = Deck::full()
            .remaining()
            .into_iter()
            .filter(|card| !used.contains(card))
            .collect();
        self.deck = Deck::from_draw_order(remaining);
        self.board_plan = Some(script.board);
        Ok(())
    }

    fn post_blind(&mut self, index: usize, blind: i64, size: &'static str) {
        let amount = self
            .seats
            .get(index)
            .map_or(0, |seat| blind.min(seat.stack));
        self.commit(index, amount);
        self.action_log.push(LogEntry::Blind {
            seat: index,
            amount,
            size,
        });
    }

    fn commit(&mut self, index: usize, amount: i64) {
        if let Some(seat) = self.seats.get_mut(index) {
            let amount = amount.clamp(0, seat.stack);
            seat.stack -= amount;
            seat.street_bet += amount;
            seat.total_bet += amount;
            if seat.stack == 0 {
                seat.all_in = true;
            }
        }
    }

    fn open_preflop_betting(&mut self, big_blind_seat: usize) {
        self.min_raise = self.config.big_blind;
        for seat in &mut self.seats {
            seat.acted = false;
            seat.pending = seat.can_act();
            seat.can_raise = true;
        }
        self.current_turn = self.next_pending_after(big_blind_seat);
    }

    fn open_street(&mut self) {
        self.current_bet = 0;
        self.min_raise = self.config.big_blind;
        for seat in &mut self.seats {
            seat.street_bet = 0;
            seat.acted = false;
            seat.pending = seat.can_act();
            seat.can_raise = true;
        }
        self.current_turn = self.next_pending_after(self.dealer);
    }

    fn start_hand(&mut self) -> Result<(), EngineError> {
        self.hand_no += 1;
        self.board.clear();
        self.board_plan = None;
        self.action_log.clear();
        for seat in &mut self.seats {
            seat.hole.clear();
            seat.dealt_in = !seat.out && seat.stack > 0;
            seat.folded = false;
            seat.all_in = false;
            seat.street_bet = 0;
            seat.total_bet = 0;
            seat.acted = false;
            seat.pending = false;
            seat.can_raise = true;
        }
        let participants = self.seats.iter().filter(|seat| seat.dealt_in).count();
        if participants < 2 {
            return Err(EngineError::invalid("不足两名有筹码的玩家，无法开局"));
        }
        if self.hand_no == 1 {
            self.dealer = self
                .seats
                .iter()
                .position(|seat| seat.dealt_in)
                .unwrap_or(0);
        } else {
            self.dealer = self.next_participant_after(self.dealer);
        }
        self.transition_to(Phase::Preflop)?;
        self.deal_hole_cards()?;
        let (small_blind, big_blind) = self.blind_seats();
        self.small_blind_seat = small_blind;
        self.big_blind_seat = big_blind;
        self.post_blind(small_blind, self.config.small_blind, "小盲");
        self.post_blind(big_blind, self.config.big_blind, "大盲");
        // 短码大盲不降低带入额：大盲全下不足额时，其他玩家仍按完整大盲跟注。
        self.current_bet = self.config.big_blind;
        self.open_preflop_betting(big_blind);
        self.last_action_at = Instant::now();
        self.signal.notify();
        if !self.seats.iter().any(|seat| seat.pending) {
            self.advance_after_betting()?;
            return Ok(());
        }
        // 只剩一名可行动玩家时，多人的全下已经结束了下注空间。若他无需跟注
        // （例如大盲，且其他人都从盲注全下），就不必让他行动：直接发完公共牌
        // 摊牌。若他还需要跟注，则保留这个动作。
        let sole_actable_idle = self.actable_count() <= 1
            && self
                .current_turn
                .is_some_and(|turn| self.to_call(turn) == 0);
        if sole_actable_idle {
            for seat in &mut self.seats {
                seat.pending = false;
            }
            self.current_turn = None;
            self.advance_after_betting()?;
        }
        Ok(())
    }

    fn check_turn(&self, index: usize) -> Result<(), EngineError> {
        if !self.phase.is_street() {
            return Err(EngineError::invalid(format!(
                "游戏阶段是 {}，不能行动",
                self.phase.as_str()
            )));
        }
        let Some(seat) = self.seats.get(index) else {
            return Err(EngineError::NotFound(index.to_string()));
        };
        if !seat.can_act() {
            return Err(EngineError::invalid(format!(
                "玩家 {index} 本手不能行动（弃牌、全下或未参与）"
            )));
        }
        match self.current_turn {
            Some(turn) if turn == index => Ok(()),
            Some(turn) => Err(EngineError::invalid(format!(
                "还没轮到你（当前是玩家 {turn}）"
            ))),
            None => Err(EngineError::invalid("现在没有待行动的玩家")),
        }
    }

    fn validate_index(&self, player_index: Option<usize>) -> Result<usize, EngineError> {
        let Some(index) = player_index else {
            return Err(EngineError::InvalidIndex("缺少 player_index".into()));
        };
        if index >= self.seats.len() {
            return Err(EngineError::NotFound(index.to_string()));
        }
        Ok(index)
    }

    fn validate_player(
        &self,
        player_index: Option<usize>,
        player_token: Option<&str>,
    ) -> Result<usize, EngineError> {
        check_player_identity(Some(self.seats.as_slice()), player_index, player_token)?;
        player_index.ok_or_else(|| EngineError::InvalidIndex("缺少 player_index".into()))
    }

    fn apply_fold(&mut self, index: usize, message: &str) -> Result<(), EngineError> {
        self.check_turn(index)?;
        if let Some(seat) = self.seats.get_mut(index) {
            seat.folded = true;
            seat.pending = false;
            seat.acted = true;
        }
        self.action_log.push(LogEntry::Fold {
            seat: index,
            message: message.to_owned(),
        });
        self.after_action(index)
    }

    fn apply_check(&mut self, index: usize, message: &str) -> Result<(), EngineError> {
        self.check_turn(index)?;
        let to_call = self.to_call(index);
        if to_call != 0 {
            return Err(EngineError::invalid(format!(
                "需要先跟注 {to_call} 才能过牌"
            )));
        }
        if let Some(seat) = self.seats.get_mut(index) {
            seat.pending = false;
            seat.acted = true;
        }
        self.action_log.push(LogEntry::Check {
            seat: index,
            message: message.to_owned(),
        });
        self.after_action(index)
    }

    fn apply_call(&mut self, index: usize, message: &str) -> Result<(), EngineError> {
        self.check_turn(index)?;
        let to_call = self.to_call(index);
        let amount = to_call.min(self.seats[index].stack);
        self.commit(index, amount);
        let all_in = self.seats[index].all_in;
        if let Some(seat) = self.seats.get_mut(index) {
            seat.pending = false;
            seat.acted = true;
        }
        if amount == 0 {
            self.action_log.push(LogEntry::Check {
                seat: index,
                message: message.to_owned(),
            });
        } else {
            self.action_log.push(LogEntry::Call {
                seat: index,
                amount,
                all_in,
                message: message.to_owned(),
            });
        }
        self.after_action(index)
    }

    fn apply_raise(&mut self, index: usize, amount: i64, message: &str) -> Result<(), EngineError> {
        self.check_turn(index)?;
        // 其他玩家都已全下时，再大的加注也没有人能跟：剩下的只有跟注或弃牌。
        if self.actable_count() < 2 {
            return Err(EngineError::invalid(
                "其他玩家都已全下，不能加注（只能跟注或弃牌）",
            ));
        }
        let seat = &self.seats[index];
        if !seat.can_raise {
            return Err(EngineError::invalid(
                "本轮的加注权已被短全下关闭，只能跟注或弃牌",
            ));
        }
        let street_bet = seat.street_bet;
        let max_to = street_bet + seat.stack;
        if amount <= self.current_bet {
            return Err(EngineError::invalid(format!(
                "加注必须高于当前下注 {}，收到 {amount}",
                self.current_bet
            )));
        }
        if amount > max_to {
            return Err(EngineError::invalid(format!(
                "筹码不足：你最多能加注到 {max_to}，收到 {amount}"
            )));
        }
        let increment = amount - self.current_bet;
        let all_in = amount == max_to;
        if increment < self.min_raise && !all_in {
            return Err(EngineError::invalid(format!(
                "最小加注到 {}，收到 {amount}",
                self.min_raise_to()
            )));
        }
        let full_raise = increment >= self.min_raise;
        self.commit(index, amount - street_bet);
        if let Some(seat) = self.seats.get_mut(index) {
            seat.pending = false;
            seat.acted = true;
        }
        self.current_bet = amount;
        if full_raise {
            self.min_raise = increment;
            self.reopen_betting(index);
        } else {
            self.allow_call_only(index);
        }
        self.action_log.push(LogEntry::Raise {
            seat: index,
            amount,
            all_in,
            message: message.to_owned(),
        });
        self.after_action(index)
    }

    fn apply_all_in(&mut self, index: usize, message: &str) -> Result<(), EngineError> {
        self.check_turn(index)?;
        let seat = &self.seats[index];
        let max_to = seat.street_bet + seat.stack;
        // 其他玩家都已全下时，全下最多只能跟注：超出的筹码留在手里，不构成加注。
        let target = if self.actable_count() < 2 {
            max_to.min(self.current_bet)
        } else {
            max_to
        };
        if target > self.current_bet {
            return self.apply_raise(index, target, message);
        }
        let amount = target - seat.street_bet;
        self.commit(index, amount);
        let all_in = self.seats[index].all_in;
        if let Some(seat) = self.seats.get_mut(index) {
            seat.pending = false;
            seat.acted = true;
        }
        self.action_log.push(LogEntry::Call {
            seat: index,
            amount,
            all_in,
            message: message.to_owned(),
        });
        self.after_action(index)
    }

    fn apply_action(
        &mut self,
        action: &str,
        index: usize,
        amount: i64,
        message: &str,
    ) -> Result<(), EngineError> {
        match action {
            "fold" => self.apply_fold(index, message),
            "check" => self.apply_check(index, message),
            "call" => self.apply_call(index, message),
            "raise" => self.apply_raise(index, amount, message),
            "all_in" => self.apply_all_in(index, message),
            other => Err(EngineError::UnknownAction(other.to_owned())),
        }
    }

    /// 校验身份并执行一个动词。REST（动词在 action 上）与 MCP（动词在参数里）
    /// 两条形状共用这一份解析。
    fn dispatch_verb(
        &mut self,
        verb: &str,
        params: &ActionParams,
    ) -> Result<PlayerView, EngineError> {
        let index = self.validate_player(params.player_index()?, params.player_token()?)?;
        let message = params.optional_str("message")?.unwrap_or("").to_owned();
        let amount = if verb == "raise" {
            params.require_i64("amount")?
        } else {
            0
        };
        self.apply_action(verb, index, amount, &message)?;
        self.player_view(Some(index))
    }

    /// 一次完整加注重开加注权：其他还能行动的玩家全部回到待行动状态。
    fn reopen_betting(&mut self, actor: usize) {
        for index in 0..self.seats.len() {
            if index == actor {
                continue;
            }
            let seat = &mut self.seats[index];
            if seat.can_act() {
                seat.pending = true;
                seat.acted = false;
                seat.can_raise = true;
            }
        }
    }

    /// 短全下不重开加注权：已经行动过的玩家只能跟注或弃牌。
    fn allow_call_only(&mut self, actor: usize) {
        let current_bet = self.current_bet;
        for index in 0..self.seats.len() {
            if index == actor {
                continue;
            }
            let seat = &mut self.seats[index];
            if !seat.can_act() {
                continue;
            }
            // 短全下把带入额抬高到全场最高：除发起者外，没行动过的玩家也一定
            // 落后于新的带入额，所以"谁需要跟注"就等价于"谁的 street_bet 低于它"。
            if seat.street_bet < current_bet {
                seat.pending = true;
                seat.can_raise = !seat.acted;
            }
        }
    }

    fn after_action(&mut self, actor: usize) -> Result<(), EngineError> {
        self.last_action_at = Instant::now();
        if self.contender_count() <= 1 {
            self.settle_uncontested()?;
            self.signal.notify();
            return Ok(());
        }
        if self.seats.iter().any(|seat| seat.pending) {
            self.current_turn = self.next_pending_after(actor);
            self.signal.notify();
            return Ok(());
        }
        self.current_turn = None;
        let result = self.advance_after_betting();
        self.signal.notify();
        result
    }

    /// 本轮下注结束：发下一条街，或在该摊牌时摊牌。
    fn advance_after_betting(&mut self) -> Result<(), EngineError> {
        // 上界四次：正常路径最多两步（发一条街后要么开注、要么进入摊牌分支）。
        // 发牌函数不推进时会落到循环末尾的显式错误，而不是空转。
        for _ in 0..4 {
            if self.phase == Phase::River || self.actable_count() <= 1 {
                for _ in 0..3 {
                    if self.board.len() >= 5 {
                        break;
                    }
                    self.reveal_street()?;
                }
                if self.board.len() < 5 {
                    return Err(EngineError::invalid("公共牌没能发完"));
                }
                return self.showdown();
            }
            self.reveal_street()?;
            if self.actable_count() >= 2 && self.seats.iter().any(|seat| seat.pending) {
                return Ok(());
            }
        }
        Err(EngineError::invalid("发牌没有推进"))
    }

    fn reveal_street(&mut self) -> Result<(), EngineError> {
        let next = self
            .phase
            .next_street()
            .ok_or_else(|| EngineError::invalid("河牌之后没有公共牌可发"))?;
        let count = if next == Phase::Flop { 3 } else { 1 };
        let cards = match self.board_plan.clone() {
            Some(plan) => {
                let start = self.board.len();
                plan.get(start..start + count)
                    .map(<[Card]>::to_vec)
                    .ok_or_else(|| EngineError::invalid("脚本公共牌不足"))?
            }
            None => {
                // 烧一张牌再发公共牌；被烧掉的牌不进入任何可见状态。
                let _ = self.deck.draw();
                self.deck.draw_n(count)
            }
        };
        if cards.len() != count {
            return Err(EngineError::invalid("牌堆不足，无法发出公共牌"));
        }
        self.transition_to(next)?;
        self.board.extend_from_slice(&cards);
        if self.board.len() >= 5 {
            self.board_plan = None;
        }
        self.action_log.push(LogEntry::Street {
            street: next,
            cards: cards.clone(),
        });
        self.open_street();
        Ok(())
    }

    fn settle_uncontested(&mut self) -> Result<(), EngineError> {
        let contenders = self
            .seats
            .iter()
            .enumerate()
            .filter(|(_, seat)| seat.in_hand())
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let Some(winner) = contenders.first().copied() else {
            return Err(EngineError::invalid("没有可收池的玩家"));
        };
        let total: i64 = self
            .seats
            .iter()
            .filter(|seat| seat.dealt_in)
            .map(|seat| seat.total_bet)
            .sum();
        if let Some(seat) = self.seats.get_mut(winner) {
            seat.stack += total;
        }
        let pots = vec![PotAward {
            amount: total,
            eligible: vec![winner],
            winners: vec![winner],
        }];
        self.record_hand_result("fold", Vec::new(), pots, vec![(winner, total)]);
        self.hands_played += 1;
        self.current_turn = None;
        self.finish_or_next_hand()
    }

    fn showdown(&mut self) -> Result<(), EngineError> {
        let board = self.board.clone();
        let mut ranks: Vec<Option<HandRank>> = vec![None; self.seats.len()];
        let mut showdown = Vec::new();
        for (index, seat) in self.seats.iter().enumerate() {
            if !seat.in_hand() {
                continue;
            }
            let mut cards = seat.hole.clone();
            cards.extend_from_slice(&board);
            let Some(rank) = evaluate_best(&cards) else {
                return Err(EngineError::invalid("摊牌时牌数不足 5 张"));
            };
            let hole: [Card; 2] = match seat.hole.as_slice() {
                [first, second] => [*first, *second],
                _ => return Err(EngineError::invalid("摊牌时底牌数量异常")),
            };
            ranks[index] = Some(rank);
            showdown.push(ShowdownEntry {
                seat: index,
                hole,
                rank,
            });
        }

        let contributions: Vec<Contribution> = self
            .seats
            .iter()
            .enumerate()
            .map(|(index, seat)| Contribution {
                seat: index,
                total: seat.total_bet,
                folded: seat.folded || !seat.dealt_in,
            })
            .collect();
        let split = pot::split(&contributions);
        let mut awards = pot::distribute(&split.pots, &ranks, self.dealer, self.seats.len())?;
        for (seat, amount) in &split.refunds {
            if let Some(slot) = awards.get_mut(*seat) {
                *slot += *amount;
            }
        }
        let total: i64 = contributions.iter().map(|entry| entry.total).sum();
        let distributed: i64 = awards.iter().sum();
        if total != distributed {
            return Err(EngineError::invalid(format!(
                "结算不守恒：池额 {total}，分配 {distributed}"
            )));
        }
        for (index, amount) in awards.iter().enumerate() {
            if let Some(seat) = self.seats.get_mut(index) {
                seat.stack += *amount;
            }
        }
        let pots = split
            .pots
            .iter()
            .map(|pot| {
                let best = pot
                    .eligible
                    .iter()
                    .filter_map(|seat| ranks.get(*seat).copied().flatten())
                    .max();
                let winners = match best {
                    Some(best) => pot
                        .eligible
                        .iter()
                        .copied()
                        .filter(|seat| ranks.get(*seat).copied().flatten() == Some(best))
                        .collect(),
                    None => Vec::new(),
                };
                PotAward {
                    amount: pot.amount,
                    eligible: pot.eligible.clone(),
                    winners,
                }
            })
            .collect();
        let awards: Vec<(usize, i64)> = awards
            .iter()
            .enumerate()
            .filter(|(_, amount)| **amount != 0)
            .map(|(seat, amount)| (seat, *amount))
            .collect();
        self.record_hand_result("showdown", showdown, pots, awards);
        self.hands_played += 1;
        self.current_turn = None;
        self.finish_or_next_hand()
    }

    fn record_hand_result(
        &mut self,
        reason: &'static str,
        showdown: Vec<ShowdownEntry>,
        pots: Vec<PotAward>,
        awards: Vec<(usize, i64)>,
    ) {
        self.last_hand = Some(HandResult {
            hand_no: self.hand_no,
            reason,
            board: self.board.clone(),
            showdown,
            pots,
            awards,
            stacks: self.seats.iter().map(|seat| seat.stack).collect(),
            dealer: self.dealer,
        });
    }

    fn finish_or_next_hand(&mut self) -> Result<(), EngineError> {
        for seat in &mut self.seats {
            if seat.dealt_in && seat.stack <= 0 {
                seat.out = true;
            }
        }
        let live = self
            .seats
            .iter()
            .enumerate()
            .filter(|(_, seat)| !seat.out)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if live.len() <= 1 {
            return self.end_game(live.first().copied());
        }
        if self.hands_played >= self.config.hands_limit {
            return self.end_game(self.chip_leader());
        }
        self.start_hand()
    }

    fn chip_leader(&self) -> Option<usize> {
        let mut best: Option<(usize, i64)> = None;
        let mut tied = false;
        for (index, seat) in self.seats.iter().enumerate() {
            if seat.out {
                continue;
            }
            match best {
                None => best = Some((index, seat.stack)),
                Some((_, amount)) if seat.stack > amount => {
                    best = Some((index, seat.stack));
                    tied = false;
                }
                Some((_, amount)) if seat.stack == amount => tied = true,
                _ => {}
            }
        }
        match best {
            Some((index, _)) if !tied => Some(index),
            _ => None,
        }
    }

    fn end_game(&mut self, winner: Option<usize>) -> Result<(), EngineError> {
        self.winner = winner;
        self.current_turn = None;
        self.transition_to(Phase::Finished)?;
        self.signal.notify();
        Ok(())
    }

    fn add_player(
        &mut self,
        name: String,
        player_token: Option<&str>,
    ) -> Result<usize, EngineError> {
        if let Some(token) = player_token.filter(|token| !token.is_empty())
            && let Some(existing) = self.find_player_by_token(token)
        {
            return Ok(existing);
        }
        if self.phase != Phase::Waiting {
            return Err(EngineError::invalid(format!(
                "对局已开始（{}），无法加入",
                self.phase.as_str()
            )));
        }
        if self.seats.len() >= self.config.player_count {
            return Err(EngineError::invalid("牌桌已满"));
        }
        let token = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        let index = self.seats.len();
        self.seats
            .push(Seat::new(name, token, self.config.starting_stack));
        self.last_action_at = Instant::now();
        if self.seats.len() >= self.config.player_count {
            self.start_hand()?;
        } else {
            self.signal.notify();
        }
        Ok(index)
    }

    fn current_pots(&self) -> Vec<pot::Pot> {
        if !self.phase.is_street() {
            return Vec::new();
        }
        let contributions: Vec<Contribution> = self
            .seats
            .iter()
            .enumerate()
            .map(|(index, seat)| Contribution {
                seat: index,
                total: seat.total_bet,
                folded: seat.folded || !seat.dealt_in,
            })
            .collect();
        pot::layers(&contributions)
    }

    /// 某个座位在本手最后一次动作的可读文本。
    fn last_action_label(&self, index: usize) -> Option<String> {
        self.action_log
            .iter()
            .rev()
            .find(|entry| entry.seat() == Some(index))
            .map(LogEntry::label)
    }

    /// 每个座位一行：筹码、本轮/本手投入、状态、最后动作。
    fn players_text(&self) -> String {
        self.seats
            .iter()
            .enumerate()
            .map(|(index, seat)| {
                let status = if seat.out {
                    "出局"
                } else if seat.folded {
                    "已弃牌"
                } else if seat.all_in {
                    "全下"
                } else if !seat.dealt_in {
                    "未参与"
                } else {
                    "在场"
                };
                let last = self
                    .last_action_label(index)
                    .unwrap_or_else(|| "—".to_owned());
                format!(
                    "{index}: {} · 筹码 {} · 本轮 {} · 本手 {} · {status} · 最后动作 {last}",
                    seat.name, seat.stack, seat.street_bet, seat.total_bet
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 主池/边池的可读文本。
    fn pots_text(&self) -> String {
        let pots = self.current_pots();
        if pots.is_empty() {
            return "无进行中的池".to_owned();
        }
        pots.iter()
            .enumerate()
            .map(|(index, pot)| {
                let name = if index == 0 {
                    "主池".to_owned()
                } else {
                    format!("边池 {index}")
                };
                let eligible = pot
                    .eligible
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                format!("{name} {}（争夺: {eligible}）", pot.amount)
            })
            .collect::<Vec<_>>()
            .join("；")
    }

    /// 最近几条动作，供提示词直接展示。
    fn recent_actions_text(&self, limit: usize) -> String {
        let mut recent: Vec<&LogEntry> = self
            .action_log
            .iter()
            .filter(|entry| entry.seat().is_some())
            .rev()
            .take(limit)
            .collect();
        recent.reverse();
        if recent.is_empty() {
            return "本手尚未行动".to_owned();
        }
        recent
            .into_iter()
            .map(LogEntry::label)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn table_line(&self) -> String {
        format!(
            "盲注 {}/{} · 筹码面额 {}/{}/{} · 起始 {}BB（{} 筹码）· 手数上限 {}",
            self.config.small_blind,
            self.config.big_blind,
            CHIP_DENOMINATIONS[0],
            CHIP_DENOMINATIONS[1],
            CHIP_DENOMINATIONS[2],
            self.config.starting_stack_bb,
            self.config.starting_stack,
            self.config.hands_limit
        )
    }

    fn players_json(&self) -> Vec<Value> {
        self.seats
            .iter()
            .enumerate()
            .map(|(index, seat)| {
                json!({
                    "seat": index,
                    "name": seat.name,
                    "stack": seat.stack,
                    "street_bet": seat.street_bet,
                    "total_bet": seat.total_bet,
                    "folded": seat.folded,
                    "all_in": seat.all_in,
                    "out": seat.out,
                    "last_action": self.last_action_label(index),
                })
            })
            .collect()
    }

    fn build_public_view(&self) -> Value {
        let dealer = if self.phase == Phase::Waiting {
            Value::Null
        } else {
            Value::from(self.dealer)
        };
        let (current_bet, min_raise_to) = if self.phase.is_street() {
            (self.current_bet, self.min_raise_to())
        } else {
            (0, 0)
        };
        json!({
            "phase": self.phase.as_str(),
            "hand_no": self.hand_no,
            "hands_played": self.hands_played,
            "dealer": dealer,
            "table": {
                "seats": self.config.player_count,
                "starting_stack": self.config.starting_stack,
                "starting_stack_bb": self.config.starting_stack_bb,
                "small_blind": self.config.small_blind,
                "big_blind": self.config.big_blind,
                "chip_denominations": CHIP_DENOMINATIONS,
                "hands_limit": self.config.hands_limit,
            },
            "board": self.board.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "pot": self.pot(),
            "pots": self.current_pots().iter().map(|pot| json!({
                "amount": pot.amount,
                "eligible": pot.eligible,
            })).collect::<Vec<_>>(),
            "current_bet": current_bet,
            "min_raise_to": min_raise_to,
            "current_turn": if self.phase.is_street() {
                self.current_turn.map_or(Value::Null, Value::from)
            } else {
                Value::Null
            },
            "players": self.players_json(),
            "action_log": self.action_log.iter().map(LogEntry::to_json).collect::<Vec<_>>(),
            "last_hand": self.last_hand.as_ref().map_or(Value::Null, HandResult::to_json),
            "winner": self.winner.map_or(Value::Null, Value::from),
        })
    }

    fn position_label(&self, index: usize) -> &'static str {
        if !self.phase.is_street() {
            return "";
        }
        if index == self.dealer {
            return "庄家";
        }
        if index == self.small_blind_seat {
            return "小盲";
        }
        if index == self.big_blind_seat {
            return "大盲";
        }
        "普通位"
    }

    fn current_player_name(&self) -> &str {
        self.current_turn
            .and_then(|index| self.seats.get(index))
            .map_or("（无人）", |seat| seat.name.as_str())
    }

    fn stacks_text(&self) -> String {
        self.seats
            .iter()
            .enumerate()
            .map(|(index, seat)| format!("{index}:{} {}", seat.name, seat.stack))
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn legal_actions_text(&self, index: usize) -> String {
        let to_call = self.to_call(index);
        let min_raise_to = self.min_raise_to();
        let max_raise_to = self.max_raise_to(index);
        let current_bet = self.current_bet;
        self.legal_actions(index)
            .into_iter()
            .map(|action| match action {
                "fold" => "fold（弃牌）".to_owned(),
                "check" => "check（过牌）".to_owned(),
                "call" => format!("call（跟注 {to_call}）"),
                "raise" => format!("raise（amount 从 {min_raise_to} 到 {max_raise_to}）"),
                "all_in" => {
                    if max_raise_to > current_bet {
                        format!("all_in（全下到 {max_raise_to}）")
                    } else {
                        format!("all_in（全下跟注 {max_raise_to}）")
                    }
                }
                other => other.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("；")
    }

    /// 提示词里的加注区间：没有普通加注空间时说明当前允许的动作。
    fn raise_range_text(&self, index: usize) -> String {
        let actions = self.legal_actions(index);
        let min_raise_to = self.min_raise_to();
        let max_raise_to = self.max_raise_to(index);
        let to_call = self.to_call(index);
        if actions.contains(&"raise") {
            format!("{min_raise_to} 到 {max_raise_to}")
        } else if actions.contains(&"all_in") && max_raise_to > self.current_bet {
            format!("只能全下到 {max_raise_to}")
        } else if to_call == 0 {
            "没有加注空间，只能过牌或弃牌".to_owned()
        } else {
            "没有加注空间，只能跟注或弃牌".to_owned()
        }
    }

    fn build_prompt(&self, player_index: Option<usize>) -> String {
        let wait_budget = self.block_budget.as_secs_f64();
        let elapsed = self.last_action_at.elapsed().as_secs();
        let remaining = self.turn_timeout.as_secs().saturating_sub(elapsed);
        match self.phase {
            Phase::Waiting => self.render(
                "waiting",
                &Ctx::new()
                    .with("joined", self.seats.len())
                    .with("needed", self.config.player_count)
                    .with("waited", elapsed as i64)
                    .with("wait_budget", wait_budget)
                    .with("table_line", self.table_line())
                    .with("players", self.players_text()),
            ),
            Phase::Finished => {
                let winner = self
                    .winner
                    .and_then(|index| self.seats.get(index))
                    .map_or("无（并列最高筹码）".to_owned(), |seat| {
                        seat.name.clone()
                    });
                self.render(
                    "finished",
                    &Ctx::new()
                        .with("winner", winner)
                        .with("stacks", self.stacks_text())
                        .with("players", self.players_text())
                        .with("hands_played", i64::from(self.hands_played)),
                )
            }
            Phase::Preflop | Phase::Flop | Phase::Turn | Phase::River => {
                let Some(index) = player_index.filter(|index| *index < self.seats.len()) else {
                    return String::new();
                };
                let seat = &self.seats[index];
                let to_call = if seat.can_act() {
                    self.to_call(index)
                } else {
                    0
                };
                let common = Ctx::new()
                    .with("player_index", index)
                    .with("hand_no", i64::from(self.hand_no))
                    .with("position", self.position_label(index))
                    .with("board", cards_text(&self.board))
                    .with("pot", self.pot())
                    .with("table_line", self.table_line())
                    .with("players", self.players_text())
                    .with("pots", self.pots_text())
                    .with("current_bet", self.current_bet)
                    .with("min_raise_to", self.min_raise_to())
                    .with("to_call", to_call)
                    .with("stack", seat.stack)
                    .with("your_street_bet", seat.street_bet)
                    .with("your_total_bet", seat.total_bet)
                    .with(
                        "your_last_action",
                        self.last_action_label(index)
                            .unwrap_or_else(|| "—".to_owned()),
                    )
                    .with("recent_actions", self.recent_actions_text(5));
                if self.current_turn == Some(index) && seat.can_act() {
                    self.render(
                        "your_turn",
                        &common
                            .with("hole", cards_text(&seat.hole))
                            .with("raise_range", self.raise_range_text(index))
                            .with("remaining", remaining as i64)
                            .with("legal", self.legal_actions_text(index)),
                    )
                } else {
                    self.render(
                        "not_your_turn",
                        &common
                            .with("current_player", self.current_player_name())
                            .with("hole", cards_text(&seat.hole))
                            .with("elapsed", elapsed as i64)
                            .with("wait_budget", wait_budget),
                    )
                }
            }
        }
    }

    fn build_private_view(&self, index: usize) -> Value {
        let seat = &self.seats[index];
        let is_turn = self.phase.is_street() && self.current_turn == Some(index) && seat.can_act();
        let participates = self.phase.is_street() && seat.in_hand() && !seat.all_in;
        json!({
            "your_index": index,
            "your_hole_cards": seat.hole.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "your_stack": seat.stack,
            "your_street_bet": seat.street_bet,
            "your_total_bet": seat.total_bet,
            "your_last_action": self.last_action_label(index),
            "to_call": if participates { self.to_call(index) } else { 0 },
            "min_raise_to": if participates { self.min_raise_to() } else { 0 },
            "max_raise_to": if participates { self.max_raise_to(index) } else { 0 },
            "legal_actions": if is_turn { self.legal_actions(index) } else { Vec::new() },
            "is_your_turn": is_turn,
            "phase": self.phase.as_str(),
        })
    }
}

impl GameEngine for TexasHoldemEngine {
    fn game_type(&self) -> &'static str {
        "texas_holdem"
    }

    fn player_mode(&self) -> PlayerMode {
        PlayerMode::Multi
    }

    fn seat_capacity(&self) -> Option<usize> {
        Some(self.config.player_count)
    }

    fn finished_states(&self) -> &'static [&'static str] {
        &["finished"]
    }

    fn sensitive_keys(&self) -> &'static [&'static str] {
        &["hole_cards", "deck", "seed"]
    }

    fn phase(&self) -> &'static str {
        self.phase.as_str()
    }

    fn admin_view(&self) -> Value {
        let mut view = self.build_public_view();
        if let Value::Object(ref mut map) = view {
            map.insert(
                "hole_cards".to_owned(),
                Value::Array(
                    self.seats
                        .iter()
                        .map(|seat| {
                            Value::Array(
                                seat.hole
                                    .iter()
                                    .map(|card| Value::String(card.to_string()))
                                    .collect(),
                            )
                        })
                        .collect(),
                ),
            );
            map.insert(
                "deck".to_owned(),
                Value::Array(
                    self.deck
                        .remaining()
                        .iter()
                        .map(|card| Value::String(card.to_string()))
                        .collect(),
                ),
            );
            map.insert("seed".to_owned(), Value::String(self.seed.to_string()));
        }
        view
    }

    fn public_view(&self) -> Value {
        self.build_public_view()
    }

    fn player_view(&self, player_index: Option<usize>) -> Result<PlayerView, EngineError> {
        let index = self.validate_index(player_index)?;
        Ok(PlayerView {
            public: self.build_public_view(),
            private: self.build_private_view(index),
            prompt: self.build_prompt(Some(index)),
        })
    }

    fn handle_action(
        &mut self,
        action: &str,
        params: ActionParams,
    ) -> Result<PlayerView, EngineError> {
        match action {
            "join" => {
                let name = params.require_str("player_name")?.to_owned();
                let token = params.player_token()?;
                let index = self.add_player(name, token)?;
                let mut view = self.player_view(Some(index))?;
                if let Value::Object(ref mut map) = view.private {
                    map.insert("player_index".to_owned(), Value::from(index));
                    map.insert(
                        "player_token".to_owned(),
                        Value::String(self.seats[index].token.clone()),
                    );
                    map.insert(
                        "phase".to_owned(),
                        Value::String(self.phase.as_str().to_owned()),
                    );
                    map.insert("player_count".to_owned(), Value::from(self.seats.len()));
                    map.insert("needed".to_owned(), Value::from(self.config.player_count));
                    map.insert(
                        "reconnected".to_owned(),
                        Value::Bool(token.is_some_and(|token| {
                            !token.is_empty() && self.seats[index].token == token
                        })),
                    );
                }
                view.prompt = format!(
                    "🃏 你是玩家 {index}，token: {}\n{}",
                    self.seats[index].token, view.prompt
                );
                Ok(view)
            }
            "state" => {
                let index = self.validate_player(params.player_index()?, params.player_token()?)?;
                self.player_view(Some(index))
            }
            "fold" | "check" | "call" | "raise" | "all_in" => self.dispatch_verb(action, &params),
            // MCP 工具名是 `texas_holdem_action`：适配层按前缀剥出的 action 是
            // "action" 本身，真正的动词在参数里。REST 路径把动词直接作为 action，
            // 两种形状都必须接受。
            "action" => {
                let verb = params.require_str("action")?.to_owned();
                self.dispatch_verb(&verb, &params)
            }
            other => Err(EngineError::UnknownAction(other.to_owned())),
        }
    }

    /// 超时结算：大厅超时回收对局，回合超时执行过牌或弃牌。
    ///
    /// `TimeoutEvent::loser` 是 domain 的共享字段（名字来自"回合超时判负"）。
    /// 德州扑克里它的含义是**本回合超时的座位**：过牌不判负，弃牌也只是本手
    /// 弃权；调用方按 `kind == "turn_timeout"` 解释，不应把它读成"被判负"。
    fn check_timeout(&mut self, now: Instant) -> Result<Option<TimeoutEvent>, EngineError> {
        if self.phase == Phase::Waiting
            && now.saturating_duration_since(self.last_action_at) > LOBBY_TIMEOUT
        {
            self.signal.notify();
            return Ok(Some(TimeoutEvent::lobby_timeout()));
        }
        if !self.phase.is_street() {
            return Ok(None);
        }
        let Some(turn) = self.current_turn else {
            return Ok(None);
        };
        if now.saturating_duration_since(self.last_action_at) <= self.turn_timeout {
            return Ok(None);
        }
        let to_call = self.to_call(turn);
        if to_call == 0 {
            self.apply_check(turn, "超时自动过牌")?;
        } else {
            self.apply_fold(turn, "超时自动弃牌")?;
        }
        // 超时动作可能让下一手紧接着开始；此时事件里的座位是刚超时的玩家。
        self.signal.notify();
        Ok(Some(TimeoutEvent::turn_timeout(turn)))
    }

    fn signal(&self) -> Arc<ChangeSignal> {
        Arc::clone(&self.signal)
    }

    fn is_ready_for(&self, player_index: usize) -> bool {
        if self.is_finished() {
            return true;
        }
        self.phase.is_street() && self.current_turn == Some(player_index)
    }

    fn find_player_by_token(&self, token: &str) -> Option<usize> {
        self.seats.iter().position(|seat| seat.token == token)
    }

    fn player_tokens(&self) -> Option<Vec<String>> {
        Some(self.seats.iter().map(|seat| seat.token.clone()).collect())
    }

    fn normalized_setup(&self) -> Option<CreateParams> {
        Some(self.config.to_create_params())
    }

    fn setup_conflict(&self, params: &CreateParams) -> Option<String> {
        if let Ok(Some(wanted)) = params.get_i64("player_count")
            && usize::try_from(wanted).ok() != Some(self.config.player_count)
        {
            return Some(format!(
                "这张桌是 {} 人桌，请求指定 player_count={wanted}；请不带参数重连或另开一桌",
                self.config.player_count
            ));
        }
        if let Ok(Some(wanted)) = params.get_i64("starting_stack_bb")
            && u32::try_from(wanted).ok() != Some(self.config.starting_stack_bb)
        {
            return Some(format!(
                "这张桌的初始筹码是 {}BB，请求指定 starting_stack_bb={wanted}；请不带参数重连或另开一桌",
                self.config.starting_stack_bb
            ));
        }
        None
    }

    fn prompts(&self) -> &PromptStore {
        self.prompts
    }
}

/// 这个游戏暴露的 MCP 工具。
///
/// 纯静态数据，与引擎实例无关；由注册元数据（`GameMeta::tools`）声明。
#[must_use]
pub fn tools() -> Vec<ToolSpec> {
    let seat = json!({"type": "integer", "description": "你的玩家编号"});
    let token = json!({"type": "string", "description": "你的身份 token（必填）"});

    vec![
        ToolSpec::new(
            "texas_holdem_join",
            "加入德州扑克（无限注，2-8 人）匹配队列。第一人用 player_count 与 \
             starting_stack_bb 定桌并开启匹配；后来者参数相同（或不传参数）时加入同一桌，\
             参数不同则另开一桌。盲注固定 1/2，筹码面额 1/5/25。如果之前断线，传入 \
             player_token 可重连回原有对局。返回座位号、身份 token 与当前状态。",
            json!({
                "type": "object",
                "properties": {
                    "nickname": {
                        "type": "string",
                        "description": "座位卡上的昵称（1-24 个字符，同一张桌上唯一）。\
                                      它同时是你的 player_name：事件流与提示词里都用它。",
                    },
                    "avatar_svg": {
                        "type": "string",
                        "description": "你画的 SVG 头像，观战厅的座位章用它。必须是 <svg viewBox=...> \
                                      根元素，只允许 g/path/circle/ellipse/rect/line/polyline/polygon \
                                      与 fill/stroke/transform 等少量属性；不接受脚本、事件属性、\
                                      外链与文本节点。拿不到图就画几个圆。",
                    },
                    "player_token": {
                        "type": "string",
                        "description": "断线重连时传入之前的 token",
                    },
                    "player_count": {
                        "type": "integer",
                        "description": "这一桌几个人（默认 2，2-8）。第一人定桌，后来者参数不同会另开一桌。",
                        "minimum": 2,
                        "maximum": 8,
                        "default": 2,
                    },
                    "starting_stack_bb": {
                        "type": "integer",
                        "description": "每人初始筹码，按大盲倍数计（默认 100，20-100）。实际筹码 = 该值 × 2。",
                        "minimum": 20,
                        "maximum": 100,
                        "default": 100,
                    },
                },
                "required": ["nickname", "avatar_svg"],
            }),
        ),
        ToolSpec::new(
            "texas_holdem_state",
            "查看德州扑克对局状态。如果还没轮到你，这个调用会阻塞等待（最长 55 秒）\
             直到轮到你、对局结束或超时。返回慢是正常的——不是出错，是服务器在等你\
             对手决策。必须带上 player_index 与 player_token。",
            json!({
                "type": "object",
                "properties": {
                    "player_index": seat,
                    "player_token": token,
                    "timeout": {
                        "type": "integer",
                        "description": "本次最多阻塞多少秒，缺省 55，上限 55",
                        "default": 55,
                        "maximum": 55,
                    },
                },
                "required": ["player_index", "player_token"],
            }),
        ),
        ToolSpec::new(
            "texas_holdem_action",
            "执行一次德州扑克动作。action 取 fold（弃牌）、check（过牌）、call（跟注）、\
             raise（加注，需要 amount）或 all_in（全下）。raise 的 amount 是**本轮投入\
             总额**（raise-to），必须高于当前下注且不超过你的全下额；最小加注额在私有视图\
             的 min_raise_to 里。短全下不重开加注权。",
            json!({
                "type": "object",
                "properties": {
                    "player_index": seat,
                    "player_token": token,
                    "action": {
                        "type": "string",
                        "enum": ["fold", "check", "call", "raise", "all_in"],
                        "description": "要执行的动作",
                    },
                    "amount": {
                        "type": "integer",
                        "description": "raise 时的本轮投入总额（raise-to）",
                        "minimum": 1,
                    },
                    "message": {
                        "type": "string",
                        "description": "可选：附加一句话（记录到动作日志）",
                    },
                },
                "required": ["player_index", "player_token", "action"],
            }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_game_server_infra::params::CreateParams;

    struct Player {
        seat: usize,
        token: String,
    }

    fn card(text: &str) -> Card {
        Card::parse(text).unwrap_or_else(|| panic!("无效牌面: {text}"))
    }

    fn create_params(entries: &[(&str, Value)]) -> CreateParams {
        let mut raw = serde_json::Map::new();
        for (key, value) in entries {
            raw.insert((*key).to_owned(), value.clone());
        }
        CreateParams::new(raw)
    }

    fn engine_with(player_count: usize) -> TexasHoldemEngine {
        // 规则测试沿用旧的 1000 筹码 / 10-20 盲注尺度，避免每个用例都改金额；
        // 生产默认值（1/2 盲注、100BB）由单独的默认桌用例覆盖。
        table_engine(player_count, 1000, 10, 20, 50)
    }

    fn seed_engine(seed: u64) -> TexasHoldemEngine {
        let mut engine = TexasHoldemEngine::new(
            &create_params(&[
                ("player_count", Value::from(2)),
                ("starting_stack_bb", Value::from(20)),
            ]),
            &Config::default(),
        )
        .unwrap();
        engine.set_seed(seed);
        engine
    }

    fn table_engine(
        player_count: usize,
        starting_stack: i64,
        small_blind: i64,
        big_blind: i64,
        hands_limit: i64,
    ) -> TexasHoldemEngine {
        // 规则测试需要一个可以自由设定的短码桌面；生产路径只允许 20-100 个大盲。
        // 这里用最小合法建桌参数构造，再覆盖实际筹码、盲注与手数上限。
        let mut engine = TexasHoldemEngine::new(
            &create_params(&[
                ("player_count", Value::from(player_count)),
                ("starting_stack_bb", Value::from(20)),
            ]),
            &Config::default(),
        )
        .unwrap();
        engine.config.starting_stack = starting_stack;
        engine.config.small_blind = small_blind;
        engine.config.big_blind = big_blind;
        engine.config.hands_limit = u32::try_from(hands_limit).unwrap_or(1);
        engine
    }

    fn join(engine: &mut TexasHoldemEngine, name: &str) -> Player {
        let mut raw = serde_json::Map::new();
        raw.insert("player_name".to_owned(), Value::String(name.to_owned()));
        let view = engine
            .handle_action("join", ActionParams::new(raw))
            .unwrap();
        Player {
            seat: usize::try_from(view.private["player_index"].as_u64().unwrap()).unwrap(),
            token: view.private["player_token"].as_str().unwrap().to_owned(),
        }
    }

    fn join_all(engine: &mut TexasHoldemEngine, count: usize) -> Vec<Player> {
        (0..count)
            .map(|index| join(engine, &format!("P{index}")))
            .collect()
    }

    fn script_next(engine: &mut TexasHoldemEngine, holes: &[(&str, &str)], board: &[&str]) {
        let holes = holes
            .iter()
            .map(|(first, second)| (card(first), card(second)))
            .collect();
        let board = board.iter().map(|text| card(text)).collect();
        engine.script_next_hand(holes, board).unwrap();
    }

    fn join_all_with_script(
        engine: &mut TexasHoldemEngine,
        count: usize,
        holes: &[(&str, &str)],
        board: &[&str],
    ) -> Vec<Player> {
        let mut players: Vec<Player> = (0..count.saturating_sub(1))
            .map(|index| join(engine, &format!("P{index}")))
            .collect();
        script_next(engine, holes, board);
        players.push(join(engine, &format!("P{}", count.saturating_sub(1))));
        players
    }

    fn invoke(
        engine: &mut TexasHoldemEngine,
        player: &Player,
        action: &str,
        amount: Option<i64>,
    ) -> Result<PlayerView, EngineError> {
        let mut raw = serde_json::Map::new();
        raw.insert("player_index".to_owned(), Value::from(player.seat));
        raw.insert(
            "player_token".to_owned(),
            Value::String(player.token.clone()),
        );
        raw.insert("action".to_owned(), Value::String(action.to_owned()));
        if let Some(amount) = amount {
            raw.insert("amount".to_owned(), Value::from(amount));
        }
        engine.handle_action(action, ActionParams::new(raw))
    }

    fn act(
        engine: &mut TexasHoldemEngine,
        player: &Player,
        action: &str,
    ) -> Result<PlayerView, EngineError> {
        invoke(engine, player, action, None)
    }

    fn raise_to(
        engine: &mut TexasHoldemEngine,
        player: &Player,
        amount: i64,
    ) -> Result<PlayerView, EngineError> {
        invoke(engine, player, "raise", Some(amount))
    }

    fn state(engine: &mut TexasHoldemEngine, player: &Player) -> Result<PlayerView, EngineError> {
        invoke(engine, player, "state", None)
    }

    /// 用公共动作打一手两人桌：翻牌前跟注/过牌，之后三条街都过牌，直到摊牌。
    ///
    /// 返回开手时的底牌、翻牌/转牌/河牌后的公共牌，以及 `last_hand` 结算时的
    /// 最终公共牌。行动顺序按引擎当前回合读取，因此第二手庄家轮转后仍然正确。
    fn play_one_hand(
        engine: &mut TexasHoldemEngine,
    ) -> (Vec<Vec<Card>>, Vec<Vec<Card>>, Vec<Card>) {
        let holes = engine
            .seats
            .iter()
            .map(|seat| seat.hole.clone())
            .collect::<Vec<_>>();
        let player = |engine: &TexasHoldemEngine, seat: usize| Player {
            seat,
            token: engine.seats[seat].token.clone(),
        };

        let first = engine.current_turn().expect("翻牌前必须有人行动");
        let second = 1 - first;
        let first_player = player(engine, first);
        let second_player = player(engine, second);
        act(engine, &first_player, "call").unwrap();
        act(engine, &second_player, "check").unwrap();

        let mut boards = vec![engine.board().to_vec()];
        for _ in 0..2 {
            let first = engine.current_turn().expect("每条街都必须有人行动");
            let second = 1 - first;
            let first_player = player(engine, first);
            let second_player = player(engine, second);
            act(engine, &first_player, "check").unwrap();
            act(engine, &second_player, "check").unwrap();
            boards.push(engine.board().to_vec());
        }

        let first = engine.current_turn().expect("河牌仍有人行动");
        let second = 1 - first;
        let first_player = player(engine, first);
        let second_player = player(engine, second);
        act(engine, &first_player, "check").unwrap();
        act(engine, &second_player, "check").unwrap();

        let last_board = last_hand(engine)["board"]
            .as_array()
            .expect("摊牌后 last_hand 必须带公共牌")
            .iter()
            .map(|card| Card::parse(card.as_str().unwrap()).unwrap())
            .collect();
        (holes, boards, last_board)
    }

    fn stacks(engine: &TexasHoldemEngine) -> Vec<i64> {
        engine.seats.iter().map(Seat::stack).collect()
    }

    fn total_chips(engine: &TexasHoldemEngine) -> i64 {
        stacks(engine).iter().sum::<i64>() + engine.pot()
    }

    fn last_hand(engine: &TexasHoldemEngine) -> Value {
        engine.public_view()["last_hand"].clone()
    }

    fn deck_len(engine: &TexasHoldemEngine) -> usize {
        engine.admin_view()["deck"].as_array().map_or(0, Vec::len)
    }

    fn public_text(engine: &TexasHoldemEngine) -> String {
        engine.public_view().to_string()
    }

    #[test]
    fn invalid_table_parameters_are_rejected() {
        let config = Config::default();
        for (key, value) in [
            ("player_count", Value::from(1)),
            ("player_count", Value::from(9)),
            ("starting_stack_bb", Value::from(19)),
            ("starting_stack_bb", Value::from(101)),
            ("player_count", Value::Bool(true)),
            ("starting_stack_bb", Value::String("100".to_owned())),
        ] {
            let params = create_params(&[(key, value.clone())]);
            let result = TexasHoldemEngine::new(&params, &config);
            assert!(result.is_err(), "{key}={value} 必须被拒绝");
        }

        for (key, hint) in [
            ("small_blind", "盲注固定"),
            ("big_blind", "盲注固定"),
            ("starting_stack", "starting_stack_bb"),
            ("hands_limit", "手数上限固定"),
        ] {
            let error = TexasHoldemEngine::new(&create_params(&[(key, Value::from(10))]), &config)
                .unwrap_err();
            assert!(error.contains(key), "报错必须点名旧参数 {key}: {error}");
            assert!(error.contains(hint), "报错必须给出替代方式 {hint}: {error}");
        }

        // 两个边界都包含：19/101 拒绝，20/100 接受。
        for bb in [MIN_STARTING_STACK_BB, MAX_STARTING_STACK_BB] {
            let params = create_params(&[
                ("player_count", Value::from(8)),
                ("starting_stack_bb", Value::from(bb)),
            ]);
            let engine = TexasHoldemEngine::new(&params, &config).unwrap();
            assert_eq!(engine.table().player_count, 8);
            assert_eq!(engine.table().starting_stack_bb, bb);
            assert_eq!(engine.table().starting_stack, BIG_BLIND * i64::from(bb));
        }

        // 越界报错必须显示调用方实际传入的值，而不是转换失败的哨兵值。
        let error = TexasHoldemEngine::new(
            &create_params(&[("player_count", Value::from(-2))]),
            &config,
        )
        .unwrap_err();
        assert!(error.contains("-2"), "报错要显示原始输入: {error}");
        let error = TexasHoldemEngine::new(
            &create_params(&[("starting_stack_bb", Value::from(500))]),
            &config,
        )
        .unwrap_err();
        assert!(error.contains("500"), "报错要显示原始输入: {error}");
        let error =
            validate_create_params(&create_params(&[("seed", Value::from(1))])).unwrap_err();
        assert!(error.contains("seed"), "普通建桌必须拒绝显式 seed: {error}");
    }

    #[test]
    fn admin_seed_validation_covers_u64_boundaries_and_invalid_types() {
        for seed in [0_u64, u64::MAX] {
            let params = create_params(&[("seed", Value::from(seed))]);
            assert!(
                validate_create_params_admin(&params).is_ok(),
                "管理建桌必须接受合法 seed {seed}"
            );
            let engine = TexasHoldemEngine::new(&params, &Config::default()).unwrap();
            assert_eq!(engine.seed(), seed);
        }
        for bad in [
            Value::from(-1),
            Value::from(1.5),
            Value::Bool(true),
            Value::String("1".to_owned()),
        ] {
            let params = create_params(&[("seed", bad.clone())]);
            assert!(
                validate_create_params_admin(&params).is_err(),
                "管理建桌必须拒绝非法 seed {bad}"
            );
        }
        assert!(
            validate_create_params(&create_params(&[("seed", Value::from(0))])).is_err(),
            "普通建桌不能接受 seed"
        );
    }

    #[test]
    fn production_defaults_use_fixed_blinds_and_100bb() {
        let engine = TexasHoldemEngine::new(&CreateParams::default(), &Config::default()).unwrap();
        let table = engine.table();
        assert_eq!(table.player_count, 2);
        assert_eq!(table.starting_stack_bb, 100);
        assert_eq!(table.starting_stack, 200);
        assert_eq!(table.small_blind(), 1);
        assert_eq!(table.big_blind(), 2);
        assert_eq!(table.hands_limit, 50);
        assert_eq!(CHIP_DENOMINATIONS, [1, 5, 25]);
    }

    #[test]
    fn every_table_gets_a_server_generated_seed() {
        let first = TexasHoldemEngine::new(&CreateParams::default(), &Config::default()).unwrap();
        let second = TexasHoldemEngine::new(&CreateParams::default(), &Config::default()).unwrap();
        assert_ne!(
            first.seed(),
            second.seed(),
            "普通建桌必须由服务端生成不同的随机种子"
        );
    }

    #[test]
    fn normalized_setup_materializes_defaults_but_not_the_seed() {
        let engine = TexasHoldemEngine::new(&CreateParams::default(), &Config::default()).unwrap();
        let setup = engine
            .normalized_setup()
            .expect("德州必须提供规范化建桌参数");
        assert_eq!(setup.get("player_count"), Some(&Value::from(2)));
        assert_eq!(setup.get("starting_stack_bb"), Some(&Value::from(100)));
        assert!(
            setup.get("seed").is_none(),
            "seed 不应影响大厅匹配: {setup:?}"
        );
    }

    #[test]
    fn seed_is_reproducible_and_each_hand_uses_a_different_seed() {
        let mut max_seed = TexasHoldemEngine::new(
            &create_params(&[("player_count", Value::from(2))]),
            &Config::default(),
        )
        .unwrap();
        max_seed.set_seed(u64::MAX);
        assert_eq!(
            max_seed.seed(),
            u64::MAX,
            "seed 是 u64，测试/诊断注入不能把高半区误判成非法"
        );
        let mut precise = max_seed;
        precise.set_seed(9_007_199_254_740_993);
        assert_eq!(
            precise.admin_view()["seed"],
            Value::String("9007199254740993".to_owned()),
            "admin 页用 JSON 数字会丢精度，seed 必须输出为字符串"
        );

        let mut first = seed_engine(20_261_129);
        let mut second = seed_engine(20_261_129);
        let _p1 = join_all(&mut first, 2);
        let _p2 = join_all(&mut second, 2);

        assert_eq!(
            first.admin_view()["seed"],
            Value::String("20261129".to_owned())
        );
        assert!(first.public_view().get("seed").is_none());
        assert!(first.sensitive_keys().contains(&"seed"));
        assert_ne!(
            hand_seed(first.seed(), 1),
            hand_seed(first.seed(), 2),
            "同一局每一手必须使用不同种子"
        );

        // 同一 seed + 同一动作序列：第一手的底牌、三条街公共牌、结算牌面全部一致。
        let (first_holes_a, first_boards_a, first_last_board_a) = play_one_hand(&mut first);
        let (first_holes_b, first_boards_b, first_last_board_b) = play_one_hand(&mut second);
        assert_eq!(first_holes_a, first_holes_b, "同一 seed 必须复现同一底牌");
        assert_eq!(
            first_boards_a, first_boards_b,
            "同一 seed 必须复现同一公共牌"
        );
        assert_eq!(
            first_last_board_a, first_last_board_b,
            "同一 seed 必须复现同一结算牌面"
        );

        // 第二手重新洗牌：同 seed 仍然可复现，但与第一手不同。
        let (second_holes_a, second_boards_a, second_last_board_a) = play_one_hand(&mut first);
        let (second_holes_b, second_boards_b, second_last_board_b) = play_one_hand(&mut second);
        assert_eq!(second_holes_a, second_holes_b, "第二手也必须可复现");
        assert_eq!(second_boards_a, second_boards_b, "第二手公共牌也必须可复现");
        assert_eq!(
            second_last_board_a, second_last_board_b,
            "第二手结算牌面也必须可复现"
        );
        assert_ne!(
            first_holes_a, second_holes_a,
            "第一手与第二手的底牌必须不同"
        );
        assert_ne!(
            first_boards_a, second_boards_a,
            "第一手与第二手的公共牌必须不同"
        );
        assert_ne!(
            first_last_board_a, second_last_board_a,
            "第一手与第二手的结算牌面必须不同"
        );
        assert_eq!(first.hand_no, 3, "两手结束后应进入第三手");
    }

    #[test]
    fn hand_seed_matches_splitmix64_reference_vectors() {
        // 混合步骤里的每一个异或与右移都决定下一手洗出什么牌。这里用独立算出的
        // splitmix64 向量钉住输出，改掉任一步都会让下一手牌序无感知地漂移。
        for (base, hand_no, expected) in [
            (0_u64, 1_u32, 0xe220_a839_7b1d_cdaf_u64),
            (0x1234_5678_9abc_def0, 7, 0x6623_9e8c_309a_282b),
            (u64::MAX, 5, 0xb4a0_472e_5780_69ae),
        ] {
            assert_eq!(
                hand_seed(base, hand_no),
                expected,
                "base={base:#x} hand_no={hand_no}"
            );
        }
    }

    #[test]
    fn table_accessors_return_the_configured_blinds_not_constants() {
        // 规则测试会把小盲改成 10；表访问器必须返回这一桌实际用的盲注，
        // 不能永远返回生产默认的 1。
        let table = table_engine(2, 1000, 10, 20, 1).table();
        assert_eq!(table.small_blind(), 10);
        assert_eq!(table.big_blind(), 20);
    }

    #[test]
    fn prompts_show_every_seat_contribution_last_action_and_side_pots() {
        let mut engine = engine_with(3);
        let players = join_all(&mut engine, 3);
        // 造一个主池 + 边池：0 号跟注 20，1 号加注到 60，2 号弃牌。
        act(&mut engine, &players[0], "call").unwrap();
        raise_to(&mut engine, &players[1], 60).unwrap();
        act(&mut engine, &players[2], "fold").unwrap();

        let prompt = state(&mut engine, &players[0]).unwrap().prompt;
        for required in [
            "0: P0 · 筹码 980 · 本轮 20 · 本手 20 · 在场 · 最后动作 座位 0 跟注 20",
            "1: P1 · 筹码 940 · 本轮 60 · 本手 60 · 在场 · 最后动作 座位 1 加注到 60",
            "2: P2 · 筹码 980 · 本轮 20 · 本手 20 · 已弃牌 · 最后动作 座位 2 弃牌",
            "主池 60（争夺: 0,1）；边池 1 40（争夺: 1）",
            "当前下注: 60 · 需要跟注: 40 · 最小加注到: 100",
            "筹码面额 1/5/25",
            "最近动作**\n座位 1 小盲 10\n座位 2 大盲 20\n座位 0 跟注 20\n座位 1 加注到 60\n座位 2 弃牌",
        ] {
            assert!(
                prompt.contains(required),
                "提示词缺少 {required}:\n{prompt}"
            );
        }
        assert!(
            prompt.contains("加注") && prompt.contains("跟注") && prompt.contains("弃牌"),
            "提示词必须说明动作是加注、跟注还是弃牌:\n{prompt}"
        );

        // 跟注后进入翻牌：本轮投入归零、本手累计保留，边池金额变化。
        act(&mut engine, &players[0], "call").unwrap();
        let prompt = state(&mut engine, &players[0]).unwrap().prompt;
        for required in [
            "等待 P1 行动中",
            "0: P0 · 筹码 940 · 本轮 0 · 本手 60 · 在场 · 最后动作 座位 0 跟注 40",
            "2: P2 · 筹码 980 · 本轮 0 · 本手 20 · 已弃牌 · 最后动作 座位 2 弃牌",
            "主池 60（争夺: 0,1）；边池 1 80（争夺: 0,1）",
            "当前下注: 0 · 需要跟注: 0 · 最小加注到: 20",
            "你的最后动作: 座位 0 跟注 40",
            "最近动作**\n座位 2 大盲 20\n座位 0 跟注 20\n座位 1 加注到 60\n座位 2 弃牌\n座位 0 跟注 40",
        ] {
            assert!(
                prompt.contains(required),
                "翻牌后提示词缺少 {required}:\n{prompt}"
            );
        }
        assert!(
            !prompt.contains("座位 1 小盲 10"),
            "最近动作只保留最后 5 条，最旧的小盲不应出现:\n{prompt}"
        );

        // 过牌也必须作为最后动作出现，而不是只显示状态。
        act(&mut engine, &players[1], "check").unwrap();
        let prompt = state(&mut engine, &players[0]).unwrap().prompt;
        assert!(
            prompt.contains("1: P1 · 筹码 940 · 本轮 0 · 本手 60 · 在场 · 最后动作 座位 1 过牌"),
            "过牌的最后动作必须可见:\n{prompt}"
        );

        // 已弃牌玩家不能行动，提示词不能显示一个他无法执行的跟注额。
        let folded = state(&mut engine, &players[2]).unwrap().prompt;
        assert!(
            folded.contains("需要跟注: 0"),
            "弃牌玩家的需要跟注必须为 0:\n{folded}"
        );
    }

    #[test]
    fn prompt_marks_all_in_and_out_seats() {
        let mut engine = table_engine(3, 100, 10, 20, 50);
        let players = join_all(&mut engine, 3);
        act(&mut engine, &players[0], "all_in").unwrap();
        let prompt = state(&mut engine, &players[1]).unwrap().prompt;
        assert!(
            prompt.contains(
                "0: P0 · 筹码 0 · 本轮 100 · 本手 100 · 全下 · 最后动作 座位 0 全下加注到 100"
            ),
            "全下座位必须明确标记动作:\n{prompt}"
        );

        // 出局状态由生命周期维护；这里只验证提示词对 out 分支的渲染。
        engine.seats[2].out = true;
        engine.seats[2].stack = 0;
        let prompt = state(&mut engine, &players[1]).unwrap().prompt;
        assert!(
            prompt.contains("2: P2 · 筹码 0 · 本轮 20 · 本手 20 · 出局"),
            "出局座位必须明确标记:\n{prompt}"
        );
    }

    #[test]
    fn player_tokens_cover_every_seat() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        let tokens = engine.player_tokens().expect("多人引擎必须给出 token 列表");
        assert_eq!(
            tokens,
            vec![players[0].token.clone(), players[1].token.clone()]
        );
        assert_eq!(engine.find_player_by_token(&players[1].token), Some(1));
        assert_eq!(engine.find_player_by_token("nope"), None);
    }

    #[test]
    fn rendering_with_an_out_of_range_index_returns_empty_text() {
        let mut engine = engine_with(2);
        let _players = join_all(&mut engine, 2);
        assert_eq!(
            engine.build_prompt(Some(engine.seats().len())),
            "",
            "越界索引渲染成空提示词，而不是 panic"
        );
    }

    #[test]
    fn a_table_waits_until_it_is_full() {
        let mut engine = engine_with(2);
        let first = join(&mut engine, "Alice");
        assert_eq!(engine.phase(), "waiting");
        assert_eq!(engine.current_turn(), None);
        assert_eq!(engine.hand_no(), 0);
        let view = state(&mut engine, &first).unwrap();
        assert_eq!(view.private["your_hole_cards"], json!([]));
        assert_eq!(view.private["legal_actions"], json!([]));
        assert!(
            view.prompt.contains("已加入德州扑克"),
            "等待提示词必须真的渲染出来: {}",
            view.prompt
        );
        assert!(view.prompt.contains("1/2"), "{}", view.prompt);
        assert!(!view.prompt.contains("{missing:"), "{}", view.prompt);

        let second = join(&mut engine, "Bob");
        assert_eq!(engine.phase(), "preflop");
        assert_eq!(engine.hand_no(), 1);
        assert_eq!(engine.current_turn(), Some(0));
        assert_eq!(
            state(&mut engine, &second).unwrap().private["your_hole_cards"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn every_table_size_from_two_to_eight_starts() {
        for player_count in 2..=8 {
            let mut engine = engine_with(player_count);
            let players = join_all(&mut engine, player_count);
            assert_eq!(players.len(), player_count);
            assert_eq!(engine.phase(), "preflop", "{player_count} 人桌必须开局");
            assert_eq!(engine.seats().len(), player_count);
            assert_eq!(engine.hand_no(), 1);
        }
    }

    #[test]
    fn joining_after_the_first_hand_is_refused() {
        let mut engine = engine_with(2);
        let _players = join_all(&mut engine, 2);
        let mut raw = serde_json::Map::new();
        raw.insert("player_name".to_owned(), Value::String("Late".to_owned()));
        let result = engine.handle_action("join", ActionParams::new(raw));
        assert!(result.is_err());
        assert_eq!(engine.seats().len(), 2, "人数不变");
    }

    #[test]
    fn the_same_token_returns_to_the_same_seat() {
        let mut engine = engine_with(3);
        let first = join(&mut engine, "Alice");
        let mut raw = serde_json::Map::new();
        raw.insert("player_name".to_owned(), Value::String("Alice2".to_owned()));
        raw.insert(
            "player_token".to_owned(),
            Value::String(first.token.clone()),
        );
        let view = engine
            .handle_action("join", ActionParams::new(raw))
            .unwrap();
        assert_eq!(view.private["player_index"], Value::from(first.seat));
        assert_eq!(view.private["reconnected"], Value::Bool(true));
        assert_eq!(engine.seats().len(), 1, "重连不新增座位");
    }

    #[test]
    fn folded_players_are_marked_until_the_hand_ends() {
        let mut engine = engine_with(3);
        let players = join_all(&mut engine, 3);
        act(&mut engine, &players[0], "fold").unwrap();
        assert!(engine.seats()[0].folded(), "弃牌后必须标记为已弃牌");
        assert!(!engine.seats()[1].folded(), "其他人不受影响");
        assert_eq!(engine.current_turn(), Some(1));
    }

    #[test]
    fn a_stale_token_opens_a_new_seat_and_reports_not_reconnected() {
        let mut engine = engine_with(3);
        let first = join(&mut engine, "Alice");
        let mut raw = serde_json::Map::new();
        raw.insert("player_name".to_owned(), Value::String("Bob".to_owned()));
        raw.insert(
            "player_token".to_owned(),
            Value::String("stale-token".to_owned()),
        );
        let view = engine
            .handle_action("join", ActionParams::new(raw))
            .unwrap();
        assert_eq!(view.private["player_index"], Value::from(1));
        assert_eq!(
            view.private["reconnected"],
            Value::Bool(false),
            "没命中任何座位的 token 不是重连"
        );
        assert_ne!(view.private["player_token"], Value::from(first.token));
        assert_eq!(engine.seats().len(), 2);
    }

    #[test]
    fn blinds_and_the_first_actor_follow_the_dealer() {
        let mut engine = engine_with(3);
        let players = join_all(&mut engine, 3);
        assert_eq!(engine.dealer(), 0);
        assert!(!engine.seats()[0].out(), "开局时没有人出局");
        assert!(!engine.seats()[0].all_in(), "只有盲注，没有人全下");
        assert_eq!(stacks(&engine), vec![1000, 990, 980]);
        assert_eq!(engine.pot(), 30);
        assert_eq!(engine.current_turn(), Some(0), "翻牌前从大盲左手边开始");
        let view = state(&mut engine, &players[0]).unwrap();
        assert_eq!(view.private["to_call"], Value::from(20));
        assert_eq!(view.private["min_raise_to"], Value::from(40));
        assert_eq!(
            engine.legal_actions(0),
            vec!["fold", "call", "raise", "all_in"]
        );
        assert!(
            engine.legal_actions(1).is_empty(),
            "不是他的回合时没有任何合法动作"
        );
        let other_view = state(&mut engine, &players[1]).unwrap();
        assert_eq!(other_view.private["is_your_turn"], Value::Bool(false));
        assert_eq!(other_view.private["legal_actions"], json!([]));
        assert_eq!(other_view.private["to_call"], Value::from(10));
        let pots = engine.build_public_view()["pots"].clone();
        assert_eq!(pots[0]["amount"], 20, "小盲与大盲各 10 构成主池");
        assert_eq!(pots[0]["eligible"], json!([1, 2]));
        assert_eq!(pots[1]["amount"], 10, "大盲多出的 10 是边池");
        assert_eq!(pots[1]["eligible"], json!([2]));
        let public_players = engine.build_public_view()["players"].clone();
        assert_eq!(public_players[0]["name"], "P0");
        assert_eq!(public_players[0]["stack"], 1000);
        assert_eq!(public_players[1]["street_bet"], 10);
    }

    #[test]
    fn the_chip_leader_is_the_deepest_stack_not_the_first_seat() {
        let mut engine = engine_with(3);
        let _players = join_all(&mut engine, 3);
        engine.seats[0].stack = 100;
        engine.seats[1].stack = 300;
        engine.seats[2].stack = 50;
        assert_eq!(engine.chip_leader(), Some(1));
        engine.seats[2].stack = 300;
        assert_eq!(engine.chip_leader(), None, "并列最高时没有唯一胜者");
    }

    #[test]
    fn position_labels_name_the_blinds() {
        let mut engine = engine_with(3);
        let _players = join_all(&mut engine, 3);
        assert_eq!(engine.position_label(0), "庄家");
        assert_eq!(engine.position_label(1), "小盲");
        assert_eq!(engine.position_label(2), "大盲");
    }

    #[test]
    fn a_folded_player_is_not_eligible_for_the_pot_in_the_public_view() {
        let mut engine = engine_with(3);
        let _players = join_all(&mut engine, 3);
        engine.seats[0].total_bet = 20;
        engine.seats[0].folded = true;
        engine.seats[1].total_bet = 20;
        engine.seats[2].total_bet = 20;
        let pots = engine.build_public_view()["pots"].clone();
        assert_eq!(
            pots[0]["eligible"],
            json!([1, 2]),
            "弃牌者投入进池但没有争夺资格: {pots}"
        );
    }

    #[test]
    fn illegal_phase_transitions_are_rejected() {
        let mut engine = engine_with(2);
        assert!(
            engine.transition_to(Phase::Finished).is_err(),
            "等待阶段不能直接终局"
        );
        assert!(
            engine.transition_to(Phase::Flop).is_err(),
            "等待阶段不能直接翻牌"
        );
        let _players = join_all(&mut engine, 2);
        assert_eq!(engine.phase(), "preflop");
        assert!(
            engine.transition_to(Phase::Turn).is_err(),
            "不能从翻牌前跳到转牌"
        );
        assert!(engine.transition_to(Phase::Flop).is_ok());
        // 终局之后不能再回到翻牌前：唯一允许的出口是结算。
        engine.phase = Phase::Finished;
        assert!(
            engine.transition_to(Phase::Preflop).is_err(),
            "终局后不能发下一手"
        );
    }

    #[test]
    fn a_zero_stack_player_cannot_act() {
        let mut engine = engine_with(2);
        let _players = join_all(&mut engine, 2);
        engine.seats[0].stack = 0;
        assert!(!engine.seats()[0].can_act(), "0 筹码的玩家没有行动权");
    }

    #[test]
    fn a_short_big_blind_does_not_lower_the_bring_in() {
        let mut engine = engine_with(2);
        let _first = join(&mut engine, "Alice");
        // 直接补一个只有 15 筹码的座位：大盲只能全下 15，但带入额仍是大盲 20。
        engine
            .seats
            .push(Seat::new("Bob".to_owned(), "token-bob".to_owned(), 15));
        engine.start_hand().unwrap();
        assert!(engine.seats()[1].all_in(), "大盲的 15 全部入池");
        assert_eq!(engine.seats()[1].street_bet(), 15);
        assert_eq!(engine.build_public_view()["current_bet"], Value::from(20));
        assert_eq!(engine.build_public_view()["min_raise_to"], Value::from(40));
        assert_eq!(engine.build_private_view(0)["to_call"], Value::from(10));
        assert_eq!(engine.current_turn(), Some(0));
    }

    #[test]
    fn heads_up_the_dealer_is_the_small_blind_and_acts_first() {
        let mut engine = engine_with(2);
        let _players = join_all(&mut engine, 2);
        assert_eq!(engine.dealer(), 0);
        assert_eq!(stacks(&engine), vec![990, 980]);
        assert_eq!(engine.current_turn(), Some(0), "两人桌翻牌前由庄家先行动");
        assert_eq!(engine.build_private_view(0)["to_call"], Value::from(10));
    }

    #[test]
    fn every_multiplayer_action_requires_the_token() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        for action in ["state", "fold", "call", "check", "raise", "all_in"] {
            let mut raw = serde_json::Map::new();
            raw.insert("player_index".to_owned(), Value::from(players[0].seat));
            let result = engine.handle_action(action, ActionParams::new(raw));
            assert!(matches!(result, Err(EngineError::MissingToken)), "{action}");
        }
        let mut raw = serde_json::Map::new();
        raw.insert("player_index".to_owned(), Value::from(0));
        raw.insert(
            "player_token".to_owned(),
            Value::String(players[1].token.clone()),
        );
        assert!(matches!(
            engine.handle_action("state", ActionParams::new(raw)),
            Err(EngineError::TokenMismatch)
        ));
    }

    #[test]
    fn actions_are_rejected_when_it_is_not_your_turn() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        let error = act(&mut engine, &players[1], "fold").unwrap_err();
        assert!(error.to_string().contains("还没轮到你"), "{error}");
        let error = act(&mut engine, &players[1], "call").unwrap_err();
        assert!(error.to_string().contains("还没轮到你"), "{error}");
    }

    #[test]
    fn check_is_refused_when_a_call_is_due() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        let error = act(&mut engine, &players[0], "check").unwrap_err();
        assert!(error.to_string().contains("跟注"), "{error}");
    }

    #[test]
    fn call_matches_the_current_bet_and_advances_the_street() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        act(&mut engine, &players[0], "call").unwrap();
        assert_eq!(engine.seats()[0].street_bet(), 20);
        assert_eq!(engine.seats()[0].stack(), 980);
        assert_eq!(engine.current_turn(), Some(1), "大盲还有过牌权");
        act(&mut engine, &players[1], "check").unwrap();
        assert_eq!(engine.phase(), "flop");
        assert_eq!(engine.board().len(), 3);
        assert_eq!(engine.current_turn(), Some(1), "翻牌后从庄家左手边开始");
    }

    #[test]
    fn an_all_in_call_commits_exactly_the_call_amount() {
        let mut engine = engine_with(3);
        let players = join_all(&mut engine, 3);
        // 摆出"0 号全下到 30、1 号只剩 10 筹码"的局面：1 号的全下只是一次
        // 跟注，不能因为先把筹码记成 target + street_bet 而凭空多投入。
        engine.current_bet = 30;
        engine.seats[0].street_bet = 30;
        engine.seats[0].stack = 0;
        engine.seats[0].all_in = true;
        engine.seats[0].pending = false;
        engine.seats[1].street_bet = 20;
        engine.seats[1].stack = 10;
        engine.seats[1].pending = true;
        engine.seats[2].street_bet = 30;
        engine.seats[2].pending = true;
        engine.current_turn = Some(1);
        act(&mut engine, &players[1], "all_in").unwrap();
        assert_eq!(engine.seats()[1].stack(), 0);
        assert_eq!(engine.seats()[1].street_bet(), 30);
        assert!(engine.seats()[1].all_in());
        assert_eq!(engine.current_turn(), Some(2), "2 号还要行动");
    }

    #[test]
    fn a_lone_actable_player_with_a_matched_bet_can_only_check_or_fold() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        // 只剩 0 号还能行动、带入额已经抹平：没有加注对象，只能过牌或弃牌。
        engine.current_bet = 20;
        engine.seats[0].street_bet = 20;
        engine.seats[0].stack = 180;
        engine.seats[0].pending = true;
        engine.seats[1].street_bet = 20;
        engine.seats[1].stack = 0;
        engine.seats[1].all_in = true;
        engine.seats[1].pending = false;
        engine.current_turn = Some(0);
        assert_eq!(engine.legal_actions(0), vec!["fold", "check"]);
        let prompt = state(&mut engine, &players[0]).unwrap().prompt;
        assert!(prompt.contains("没有加注空间"), "{prompt}");
        assert!(prompt.contains("没有加注空间，只能过牌或弃牌"), "{prompt}");
    }

    #[test]
    fn a_sole_actable_player_cannot_raise_against_an_all_in() {
        let mut engine = table_engine(2, 1000, 10, 20, 50);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("Ks", "Kd"), ("As", "Ad")],
            &["2c", "7h", "9c", "4d", "3d"],
        );
        // 下一手脚本先排队（庄家将从 0 号移到 1 号）。
        script_next(
            &mut engine,
            &[("As", "Ad"), ("Ks", "Kd")],
            &["2c", "7h", "9c", "4d", "3d"],
        );
        // 第一手：0 号弃牌，筹码变成 990 / 1010；第二手已自动开始并下了盲注。
        act(&mut engine, &players[0], "fold").unwrap();
        assert_eq!(engine.seats()[0].stack(), 970, "第二手大盲 20");
        assert_eq!(engine.seats()[1].stack(), 1000, "第二手小盲 10");
        // 第二手：1 号小盲跟注，0 号大盲全下 990——1 号是唯一还能行动的人。
        act(&mut engine, &players[1], "call").unwrap();
        act(&mut engine, &players[0], "all_in").unwrap();
        assert_eq!(engine.current_turn(), Some(1));
        assert_eq!(
            engine.legal_actions(1),
            vec!["fold", "call"],
            "对手已全下时只能跟注或弃牌"
        );
        let prompt = state(&mut engine, &players[1]).unwrap().prompt;
        assert!(
            prompt.contains("没有加注空间"),
            "提示词不能推荐无人能跟的加注: {prompt}"
        );
        assert!(
            prompt.contains("没有加注空间，只能跟注或弃牌"),
            "欠注时不能提示过牌: {prompt}"
        );
        let error = raise_to(&mut engine, &players[1], 1010).unwrap_err();
        assert!(error.to_string().contains("不能加注"), "{error}");
        // 全下也只按跟注结算：跟到 990，多出的 20 枚筹码留在手里。
        act(&mut engine, &players[1], "all_in").unwrap();
        assert_eq!(engine.hands_played(), 2, "双方投入抹平后直接摊牌");
        let hand = last_hand(&engine);
        assert_eq!(hand["pots"][0]["amount"], Value::from(1980));
        assert_eq!(
            hand["awards"],
            json!([{"seat": 0, "amount": 1980}]),
            "超额筹码没有进池，就不该出现退款记录"
        );
        assert_eq!(
            hand["stacks"],
            json!([1980, 20]),
            "无人能跟的超额筹码不能进池"
        );
    }

    #[test]
    fn the_minimum_raise_is_inclusive() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        let error = raise_to(&mut engine, &players[0], 39).unwrap_err();
        assert!(error.to_string().contains("最小加注"), "{error}");
        raise_to(&mut engine, &players[0], 40).unwrap();
        assert_eq!(engine.build_public_view()["current_bet"], Value::from(40));
        assert_eq!(engine.build_public_view()["min_raise_to"], Value::from(60));
        let error = raise_to(&mut engine, &players[1], 59).unwrap_err();
        assert!(error.to_string().contains("最小加注"), "{error}");
        raise_to(&mut engine, &players[1], 60).unwrap();
        assert_eq!(engine.build_public_view()["current_bet"], Value::from(60));
        assert_eq!(engine.build_public_view()["min_raise_to"], Value::from(80));
    }

    #[test]
    fn a_raise_cannot_exceed_the_stack() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        assert_eq!(
            engine.build_private_view(0)["max_raise_to"],
            Value::from(1000)
        );
        let error = raise_to(&mut engine, &players[0], 1001).unwrap_err();
        assert!(error.to_string().contains("筹码不足"), "{error}");
        raise_to(&mut engine, &players[0], 1000).unwrap();
        assert!(engine.seats()[0].all_in());
        assert!(engine.legal_actions(0).is_empty(), "全下之后没有可行动作");
        assert_eq!(
            engine.build_private_view(0)["to_call"],
            Value::from(0),
            "全下的玩家不再需要跟注"
        );
        // 大盲跟到全下额就够了：max_raise_to == current_bet 时不能再列出加注。
        assert_eq!(
            engine.legal_actions(1),
            vec!["fold", "call", "all_in"],
            "能跟到当前下注上限时不存在加注空间"
        );
        let prompt = state(&mut engine, &players[1]).unwrap().prompt;
        assert!(
            prompt.contains("全下跟注"),
            "跟到当前上限时提示词也只能是全下跟注: {prompt}"
        );
        assert!(
            prompt.contains("没有加注空间"),
            "跟到当前上限时不存在加注区间: {prompt}"
        );
    }

    #[test]
    fn a_short_all_in_does_not_reopen_the_betting() {
        // 每人 30 筹码：大盲全下多出的 10 少于最小加注增量 20，是短全下；
        // 已经跟注过的两名玩家只能跟注或弃牌。
        let mut engine = table_engine(3, 30, 10, 20, 50);
        let players = join_all_with_script(
            &mut engine,
            3,
            &[("As", "Ad"), ("Ks", "Kd"), ("Qs", "Qd")],
            &["2h", "7s", "9c", "Jc", "3c"],
        );
        act(&mut engine, &players[0], "call").unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        act(&mut engine, &players[2], "all_in").unwrap();
        assert_eq!(engine.build_public_view()["current_bet"], Value::from(30));
        assert_eq!(
            engine.build_public_view()["min_raise_to"],
            Value::from(50),
            "短全下不改变最小加注增量：30 + 20"
        );
        assert_eq!(
            engine.legal_actions(0),
            vec!["fold", "call", "all_in"],
            "短全下之后不能反加"
        );
        let error = raise_to(&mut engine, &players[0], 60).unwrap_err();
        assert!(error.to_string().contains("加注权"), "{error}");
        act(&mut engine, &players[0], "call").unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        assert_eq!(engine.hands_played(), 1, "三人都全下后直接摊牌");
        assert!(engine.is_finished(), "AA 收下全部筹码后对局结束");
        assert_eq!(engine.board().len(), 5);
        assert_eq!(engine.winner(), Some(0));
    }

    #[test]
    fn a_restricted_player_with_chips_behind_cannot_raise_or_shove() {
        // 短全下关闭加注权之后，即使筹码远多于跟注额，也只能跟注或弃牌。
        // 等码开局构造不出这个局面（等码下短全下的玩家筹码也少），所以直接摆状态。
        let mut engine = engine_with(3);
        let players = join_all(&mut engine, 3);
        engine.current_bet = 30;
        engine.seats[0].street_bet = 20;
        engine.seats[0].stack = 970;
        engine.seats[0].acted = true;
        engine.seats[0].pending = true;
        engine.seats[0].can_raise = false;
        engine.current_turn = Some(0);
        assert_eq!(
            engine.legal_actions(0),
            vec!["fold", "call"],
            "加注权关闭时不能列出 raise 或全下加注"
        );
        let error = act(&mut engine, &players[0], "all_in").unwrap_err();
        assert!(error.to_string().contains("加注权"), "{error}");
        let prompt = state(&mut engine, &players[0]).unwrap().prompt;
        assert!(
            prompt.contains("没有加注空间"),
            "加注权关闭且筹码有剩时提示词不能推荐全下: {prompt}"
        );
        assert!(!prompt.contains("只能全下到"), "{prompt}");
        act(&mut engine, &players[0], "call").unwrap();
        assert_eq!(engine.seats()[0].stack(), 960, "跟注 10 后还剩 960");
    }

    #[test]
    fn a_short_stack_cannot_see_an_impossible_raise_range() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        // 小盲本轮已有 10 筹码：全下到 25，够加注但不够一次最小加注（40）。
        engine.seats[0].stack = 15;
        assert_eq!(engine.max_raise_to(0), 25);
        assert_eq!(engine.min_raise_to(), 40);
        assert_eq!(
            engine.legal_actions(0),
            vec!["fold", "call", "all_in"],
            "不够一次最小加注时只剩全下"
        );
        let prompt = state(&mut engine, &players[0]).unwrap().prompt;
        assert!(prompt.contains("只能全下到 25"), "{prompt}");
        assert!(!prompt.contains("40 到 25"), "{prompt}");
    }

    #[test]
    fn a_hand_with_one_idle_actable_player_goes_straight_to_showdown() {
        let mut engine = engine_with(2);
        let _first = join(&mut engine, "A");
        let _second = join(&mut engine, "B");
        // 下一手从 2 号开始（庄家移到 1 号）：1 号只有 5，小盲以 5 全下；
        // 0 号是大盲，已经跟满带入额，没有必要再行动。脚本保证 0 号获胜，
        // 结算后只剩他有筹码，对局直接结束。
        script_next(
            &mut engine,
            &[("As", "Ad"), ("Ks", "Kd")],
            &["2c", "7h", "9c", "Jd", "3c"],
        );
        engine.hand_no = 1;
        engine.seats[0].stack = 45;
        engine.seats[1].stack = 5;
        engine.start_hand().unwrap();
        assert_eq!(engine.dealer(), 1);
        assert!(engine.seats()[1].all_in(), "小盲以 5 全下");
        assert_eq!(engine.current_turn(), None, "唯一可行动者无需行动");
        assert_eq!(engine.hands_played(), 1, "直接发完公共牌摊牌");
        assert_eq!(last_hand(&engine)["board"].as_array().unwrap().len(), 5);
        assert!(engine.is_finished(), "0 号收池后只剩他有筹码");
    }

    #[test]
    fn a_hand_where_everyone_is_all_in_from_the_blinds_runs_out_the_board() {
        let mut engine = engine_with(2);
        let _first = join(&mut engine, "A");
        let _second = join(&mut engine, "B");
        script_next(
            &mut engine,
            &[("As", "Ad"), ("Ks", "Kd")],
            &["2c", "7h", "9c", "Jd", "3c"],
        );
        engine.hand_no = 1;
        engine.seats[0].stack = 10;
        engine.seats[1].stack = 10;
        engine.start_hand().unwrap();
        assert!(engine.seats()[0].all_in() && engine.seats()[1].all_in());
        assert_eq!(engine.current_turn(), None);
        assert_eq!(engine.hands_played(), 1);
        assert_eq!(last_hand(&engine)["board"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn raise_requires_an_integer_amount() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        let mut raw = serde_json::Map::new();
        raw.insert("player_index".to_owned(), Value::from(0));
        raw.insert(
            "player_token".to_owned(),
            Value::String(players[0].token.clone()),
        );
        let error = engine
            .handle_action("raise", ActionParams::new(raw.clone()))
            .unwrap_err();
        assert!(
            error.to_string().contains("缺少必填参数: amount"),
            "{error}"
        );
        raw.insert("amount".to_owned(), Value::String("abc".to_owned()));
        let error = engine
            .handle_action("raise", ActionParams::new(raw))
            .unwrap_err();
        assert!(error.to_string().contains("必须是整数"), "{error}");
    }

    #[test]
    fn a_full_raise_reopens_the_betting() {
        let mut engine = engine_with(3);
        let players = join_all(&mut engine, 3);
        raise_to(&mut engine, &players[0], 40).unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        raise_to(&mut engine, &players[2], 100).unwrap();
        assert_eq!(engine.current_turn(), Some(0));
        assert_eq!(
            engine.build_public_view()["min_raise_to"],
            Value::from(160),
            "最小加注跟随上次完整加注增量（100 - 40 = 60）"
        );
        assert!(
            engine.legal_actions(0).contains(&"raise"),
            "完整加注重开加注权"
        );
        let error = raise_to(&mut engine, &players[0], 120).unwrap_err();
        assert!(error.to_string().contains("最小加注"), "{error}");
        assert!(raise_to(&mut engine, &players[0], 160).is_ok());
    }

    #[test]
    fn the_betting_round_closes_after_everyone_matched() {
        let mut engine = engine_with(3);
        let players = join_all(&mut engine, 3);
        act(&mut engine, &players[0], "call").unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        assert_eq!(engine.phase(), "preflop", "大盲还没行动，下注轮没结束");
        assert_eq!(engine.board().len(), 0);
        act(&mut engine, &players[2], "check").unwrap();
        assert_eq!(engine.phase(), "flop");
        assert_eq!(engine.board().len(), 3);
    }

    #[test]
    fn community_cards_are_revealed_one_street_at_a_time() {
        let mut engine = engine_with(2);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("As", "Ad"), ("Ks", "Kd")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );
        act(&mut engine, &players[0], "call").unwrap();
        act(&mut engine, &players[1], "check").unwrap();
        assert_eq!(engine.board().len(), 3, "翻牌");
        act(&mut engine, &players[1], "check").unwrap();
        act(&mut engine, &players[0], "check").unwrap();
        assert_eq!(engine.board().len(), 4, "转牌");
        act(&mut engine, &players[1], "check").unwrap();
        act(&mut engine, &players[0], "check").unwrap();
        assert_eq!(engine.board().len(), 5, "河牌");
        assert_eq!(
            engine.board().to_vec(),
            vec![card("2c"), card("7h"), card("9s"), card("Jd"), card("3c")],
            "公共牌必须恰好是脚本给出的五张"
        );
        act(&mut engine, &players[1], "check").unwrap();
        act(&mut engine, &players[0], "check").unwrap();
        assert_eq!(engine.hands_played(), 1);
        assert_eq!(last_hand(&engine)["board"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn the_deck_shrinks_by_the_burn_card_on_every_street() {
        // 随机牌序走真实发牌路径：52 - 4 底牌 - 1 烧牌 - 3 翻牌 = 44。
        // 删掉 `reveal_street` 里的烧牌，第一条断言就会红。
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        act(&mut engine, &players[0], "call").unwrap();
        act(&mut engine, &players[1], "check").unwrap();
        assert_eq!(engine.board().len(), 3);
        assert_eq!(deck_len(&engine), 44, "翻牌前烧一张");
        act(&mut engine, &players[1], "check").unwrap();
        act(&mut engine, &players[0], "check").unwrap();
        assert_eq!(engine.board().len(), 4);
        assert_eq!(deck_len(&engine), 42, "转牌前烧一张");
        act(&mut engine, &players[1], "check").unwrap();
        act(&mut engine, &players[0], "check").unwrap();
        assert_eq!(engine.board().len(), 5);
        assert_eq!(deck_len(&engine), 40, "河牌前烧一张");
    }

    #[test]
    fn an_uncontested_win_does_not_reveal_hole_cards() {
        let mut engine = engine_with(2);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("As", "Ah"), ("Ks", "Kh")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );
        act(&mut engine, &players[0], "fold").unwrap();
        let hand = last_hand(&engine);
        assert_eq!(hand["reason"], "fold");
        assert!(
            hand.get("showdown").is_none(),
            "只剩一人未弃牌时直接收池，不亮牌: {hand}"
        );
        assert!(
            !hand.to_string().contains(&card("As").to_string()),
            "{hand}"
        );
        assert!(
            !hand.to_string().contains(&card("Ks").to_string()),
            "{hand}"
        );
        assert_eq!(
            hand["stacks"],
            json!([990, 1010]),
            "收池的筹码必须真的加到赢家账上"
        );
        assert_eq!(engine.hands_played(), 1);
    }

    #[test]
    fn a_zero_stack_seat_never_enters_a_hand() {
        let mut engine = engine_with(3);
        let _first = join(&mut engine, "A");
        let _second = join(&mut engine, "B");
        engine
            .seats
            .push(Seat::new("C".to_owned(), "token-c".to_owned(), 0));
        engine.start_hand().unwrap();
        assert!(!engine.seats()[2].in_hand(), "0 筹码的座位不参与这一手");
        assert_eq!(engine.seats()[0].street_bet(), 10, "两人桌庄家下小盲");
        assert_eq!(engine.seats()[1].street_bet(), 20, "大盲不变");
    }

    #[test]
    fn all_in_exactly_matching_the_bet_is_a_call() {
        // 短码大盲全下 20 后，小盲的 10 加剩余 10 恰好等于带入额：这是跟注，
        // 不是"必须高于当前下注"的加注。
        let mut engine = table_engine(2, 20, 10, 20, 50);
        let players = join_all(&mut engine, 2);
        assert!(engine.seats()[1].all_in(), "大盲已全下");
        act(&mut engine, &players[0], "all_in").unwrap();
        assert_eq!(engine.hands_played(), 1);
        assert!(engine.seats()[0].all_in());
    }

    #[test]
    fn a_short_all_in_keeps_the_raise_option_for_players_who_have_not_acted() {
        let mut engine = engine_with(3);
        let _players = join_all(&mut engine, 3);
        // 摆出"0 号短全下到 30"的局面：1 号还没行动，仍有加注空间。
        engine.current_bet = 30;
        engine.seats[0].street_bet = 30;
        engine.seats[0].stack = 970;
        engine.seats[0].all_in = true;
        engine.current_turn = Some(1);
        engine.seats[1].pending = true;
        engine.allow_call_only(0);
        assert!(
            engine.legal_actions(1).contains(&"raise"),
            "没行动过的玩家保留加注权: {:?}",
            engine.legal_actions(1)
        );
    }

    #[test]
    fn betting_closes_when_only_one_player_can_act() {
        let mut engine = engine_with(2);
        let _players = join_all(&mut engine, 2);
        // 1 号全下、0 号还能行动：不再开注，直接发完公共牌摊牌。
        engine.seats[1].all_in = true;
        engine.seats[1].stack = 0;
        engine.seats[0].pending = true;
        engine.advance_after_betting().unwrap();
        assert_eq!(
            last_hand(&engine)["board"].as_array().unwrap().len(),
            5,
            "直接发完公共牌并摊牌"
        );
        assert!(engine.hands_played() >= 1);
    }

    #[test]
    fn calling_with_nothing_to_call_is_logged_as_a_check() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        act(&mut engine, &players[0], "call").unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        let log = engine.public_view()["action_log"]
            .as_array()
            .unwrap()
            .clone();
        let last_from_bb = log
            .iter()
            .rev()
            .find(|entry| entry["seat"] == 1)
            .expect("大盲的行动必须记录");
        assert_eq!(last_from_bb["type"], "check", "{log:?}");
    }

    #[test]
    fn a_showdown_awards_the_pot_to_the_best_hand() {
        let mut engine = engine_with(2);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("As", "Ad"), ("Ks", "Kd")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );
        raise_to(&mut engine, &players[0], 100).unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        assert_eq!(
            engine.seats()[0].hole().to_vec(),
            vec![card("As"), card("Ad")],
            "座位的底牌必须就是脚本给出的那两张"
        );
        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            act(&mut engine, &players[0], "check").unwrap();
        }
        let hand = last_hand(&engine);
        assert_eq!(hand["reason"], "showdown");
        assert_eq!(hand["pots"][0]["amount"], Value::from(200));
        assert_eq!(hand["pots"][0]["winners"], json!([0]));
        assert_eq!(hand["stacks"], json!([1100, 900]));
        let showdown = hand["showdown"].as_array().unwrap();
        assert_eq!(showdown.len(), 2);
        assert_eq!(showdown[0]["seat"], Value::from(0));
        assert_eq!(
            showdown[0]["hole"],
            json!([card("As").to_string(), card("Ad").to_string()])
        );
        assert!(showdown[0]["hand"].as_str().unwrap().contains("一对"));
    }

    #[test]
    fn dead_money_from_folded_high_contributors_goes_to_the_best_survivor() {
        let mut engine = table_engine(4, 100, 10, 20, 50);
        let players = join_all(&mut engine, 4);
        script_next(
            &mut engine,
            &[("As", "Ad"), ("Ks", "Kd"), ("Qs", "Qd"), ("Js", "Jd")],
            &["2c", "7h", "9c", "4d", "3d"],
        );
        // 第二手：0/1 号只剩 10（全下），2/3 号各有 190（小盲/大盲）。
        engine.hand_no = 1;
        engine.seats[0].stack = 10;
        engine.seats[1].stack = 10;
        engine.seats[2].stack = 190;
        engine.seats[3].stack = 190;
        engine.start_hand().unwrap();
        assert_eq!(engine.dealer(), 1, "第二手庄家是 1 号");
        act(&mut engine, &players[0], "all_in").unwrap();
        act(&mut engine, &players[1], "all_in").unwrap();
        act(&mut engine, &players[2], "call").unwrap();
        act(&mut engine, &players[3], "check").unwrap();
        for _ in 0..2 {
            act(&mut engine, &players[2], "check").unwrap();
            act(&mut engine, &players[3], "check").unwrap();
        }
        // 河牌两个高投入者都在免费过牌时弃牌：他们的 20 成为死钱。
        act(&mut engine, &players[2], "fold").unwrap();
        act(&mut engine, &players[3], "fold").unwrap();
        assert_eq!(engine.hands_played(), 1, "手牌必须正常结算，不能报错卡死");
        let hand = last_hand(&engine);
        assert_eq!(hand["reason"], "showdown");
        let pots = hand["pots"].as_array().unwrap();
        assert_eq!(pots.len(), 1, "死钱层必须并入下方池: {hand}");
        assert_eq!(pots[0]["amount"], Value::from(60));
        assert_eq!(pots[0]["eligible"], json!([0, 1]));
        assert_eq!(hand["awards"], json!([{"seat": 0, "amount": 60}]));
        assert_eq!(hand["stacks"], json!([60, 0, 170, 170]));
        let sum: i64 = hand["stacks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_i64().unwrap())
            .sum();
        assert_eq!(sum, 400, "筹码守恒");
    }

    #[test]
    fn the_minimum_raise_resets_to_the_big_blind_on_a_new_street() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        raise_to(&mut engine, &players[0], 100).unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        // 翻牌圈：带入额归零，最小加注重置为大盲 20。
        assert_eq!(engine.build_public_view()["current_bet"], Value::from(0));
        assert_eq!(engine.build_public_view()["min_raise_to"], Value::from(20));
        let error = raise_to(&mut engine, &players[1], 19).unwrap_err();
        assert!(error.to_string().contains("最小加注"), "{error}");
        raise_to(&mut engine, &players[1], 20).unwrap();
    }

    #[test]
    fn a_full_raise_reopens_the_betting_after_a_short_all_in() {
        let mut engine = engine_with(4);
        let players = join_all(&mut engine, 4);
        // 摆出"0 号短全下到 30"之后的局面：1、2 号已行动且加注权被关闭，
        // 3 号还没行动，可以用完整加注重开。
        engine.current_bet = 30;
        engine.min_raise = 20;
        engine.seats[0].street_bet = 30;
        engine.seats[0].stack = 970;
        engine.seats[0].all_in = true;
        engine.seats[0].pending = false;
        for index in [1, 2] {
            engine.seats[index].street_bet = 20;
            engine.seats[index].acted = true;
            engine.seats[index].pending = true;
            engine.seats[index].can_raise = false;
        }
        engine.seats[3].acted = false;
        engine.seats[3].pending = true;
        engine.current_turn = Some(3);
        assert!(
            !engine.legal_actions(1).contains(&"raise"),
            "先被短全下锁住"
        );
        raise_to(&mut engine, &players[3], 100).unwrap();
        assert!(engine.seats()[1].can_raise, "完整加注恢复 1 号的加注权");
        assert!(engine.seats()[2].can_raise, "完整加注恢复 2 号的加注权");
        assert!(
            engine.legal_actions(1).contains(&"raise"),
            "1 号的合法动作里重新出现 raise"
        );
    }

    #[test]
    fn odd_chips_follow_the_button_at_the_engine_level() {
        let mut engine = table_engine(3, 25, 10, 20, 50);
        // 第一手：P0 弃牌，P1/P2 平分，三人筹码保持 25。
        let players = join_all_with_script(
            &mut engine,
            3,
            &[("3c", "6d"), ("Ac", "Ad"), ("Ah", "As")],
            &["Kc", "Qd", "9h", "7s", "4c"],
        );
        // 第二手脚本在第一手结算前排队（庄家将移到 1 号座位）。
        script_next(
            &mut engine,
            &[("3c", "6d"), ("Ac", "Ad"), ("Ah", "As")],
            &["Kc", "Qd", "9h", "7s", "4c"],
        );
        act(&mut engine, &players[0], "fold").unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        act(&mut engine, &players[2], "check").unwrap();
        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            act(&mut engine, &players[2], "check").unwrap();
        }
        assert_eq!(last_hand(&engine)["stacks"], json!([25, 25, 25]));
        assert_eq!(engine.dealer(), 1, "第二手的庄家");

        // 第二手：三家翻牌圈各投入 25，池 75；P1/P2 并列，75 = 37 × 2 + 1。
        // 庄家是 1，零头从 1 号左手边（2 号）开始分给赢家。
        act(&mut engine, &players[1], "call").unwrap();
        act(&mut engine, &players[2], "call").unwrap();
        act(&mut engine, &players[0], "check").unwrap();
        act(&mut engine, &players[2], "all_in").unwrap();
        act(&mut engine, &players[0], "all_in").unwrap();
        act(&mut engine, &players[1], "all_in").unwrap();
        assert_eq!(engine.hands_played(), 2);
        let hand = last_hand(&engine);
        assert_eq!(hand["pots"][0]["amount"], Value::from(75));
        assert_eq!(
            hand["awards"],
            json!([{"seat": 1, "amount": 37}, {"seat": 2, "amount": 38}]),
            "零头归庄家左手边的赢家"
        );
    }

    #[test]
    fn a_tied_showdown_splits_the_pot() {
        let mut engine = engine_with(2);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("2c", "3d"), ("4h", "5c")],
            &["As", "Ks", "Qs", "Js", "Ts"],
        );
        act(&mut engine, &players[0], "call").unwrap();
        act(&mut engine, &players[1], "check").unwrap();
        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            act(&mut engine, &players[0], "check").unwrap();
        }
        let hand = last_hand(&engine);
        assert_eq!(hand["pots"][0]["amount"], Value::from(40));
        assert_eq!(hand["pots"][0]["winners"], json!([0, 1]));
        assert_eq!(hand["stacks"], json!([1000, 1000]));
    }

    #[test]
    fn public_views_hide_unrevealed_hole_cards() {
        let mut engine = engine_with(2);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("As", "Ah"), ("Ks", "Kh")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );
        let public = public_text(&engine);
        for text in ["As", "Ks"] {
            assert!(
                !public.contains(&card(text).to_string()),
                "公开视图不能出现底牌 {text}: {public}"
            );
        }
        assert!(!public.contains("hole_cards"), "{public}");
        assert_eq!(
            state(&mut engine, &players[0]).unwrap().private["your_hole_cards"],
            json!([card("As").to_string(), card("Ah").to_string()])
        );
        assert_eq!(
            state(&mut engine, &players[1]).unwrap().private["your_hole_cards"],
            json!([card("Ks").to_string(), card("Kh").to_string()])
        );

        let admin = engine.admin_view();
        assert_eq!(admin["deck"].as_array().unwrap().len(), 43);
        assert_eq!(
            admin["hole_cards"],
            json!([
                [card("As").to_string(), card("Ah").to_string()],
                [card("Ks").to_string(), card("Kh").to_string()]
            ])
        );
    }

    #[test]
    fn unicode_cards_reach_every_output_surface() {
        let mut engine = engine_with(2);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("As", "Ah"), ("Ks", "Kh")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );

        let private = state(&mut engine, &players[0]).unwrap().private;
        assert_eq!(
            private["your_hole_cards"],
            json!(["\u{1F0A1}", "\u{1F0B1}"]),
            "私有视图必须输出 Unicode 牌面"
        );

        let admin = engine.admin_view();
        assert_eq!(
            admin["hole_cards"][0],
            json!(["\u{1F0A1}", "\u{1F0B1}"]),
            "admin 视图必须输出 Unicode 牌面"
        );

        act(&mut engine, &players[0], "call").unwrap();
        act(&mut engine, &players[1], "check").unwrap();
        assert_eq!(
            engine.public_view()["board"],
            json!(["\u{1F0D2}", "\u{1F0B7}", "\u{1F0A9}"]),
            "公开视图的公共牌必须是 Unicode"
        );
        let prompt = state(&mut engine, &players[1]).unwrap().prompt;
        assert!(
            prompt.contains("\u{1F0D2}"),
            "提示词必须输出 Unicode 公共牌:\n{prompt}"
        );

        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            act(&mut engine, &players[0], "check").unwrap();
        }
        let hand = last_hand(&engine);
        assert_eq!(
            hand["board"],
            json!([
                "\u{1F0D2}",
                "\u{1F0B7}",
                "\u{1F0A9}",
                "\u{1F0CB}",
                "\u{1F0D3}"
            ]),
            "last_hand 的公共牌必须是 Unicode"
        );
        assert_eq!(
            hand["showdown"][0]["hole"],
            json!(["\u{1F0A1}", "\u{1F0B1}"]),
            "last_hand 的摊牌底牌必须是 Unicode"
        );
        assert_eq!(
            hand["showdown"][1]["hole"],
            json!(["\u{1F0AE}", "\u{1F0BE}"]),
            "last_hand 的摊牌底牌必须是 Unicode"
        );
    }

    #[test]
    fn the_showdown_reveals_the_remaining_hands_but_not_folded_ones() {
        let mut engine = engine_with(3);
        let players = join_all_with_script(
            &mut engine,
            3,
            &[("Ac", "Ad"), ("Ks", "Kd"), ("Qs", "Qd")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );
        act(&mut engine, &players[0], "call").unwrap();
        raise_to(&mut engine, &players[1], 60).unwrap();
        act(&mut engine, &players[2], "call").unwrap();
        // 0 号已经投入 20 后弃牌：他的筹码进池，但没有争夺资格。
        act(&mut engine, &players[0], "fold").unwrap();
        assert_eq!(
            engine.build_private_view(0)["to_call"],
            Value::from(0),
            "弃牌的玩家不再需要跟注"
        );
        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            act(&mut engine, &players[2], "check").unwrap();
        }
        let hand = last_hand(&engine);
        assert_eq!(hand["reason"], "showdown");
        assert_eq!(
            hand["pots"][0]["eligible"],
            json!([1, 2]),
            "弃牌者投入进池但没有资格"
        );
        assert_eq!(
            hand["pots"][1]["eligible"],
            json!([1, 2]),
            "边池同样不含弃牌者"
        );
        let showdown = hand["showdown"].as_array().unwrap();
        assert_eq!(showdown.len(), 2);
        let seats: Vec<i64> = showdown
            .iter()
            .map(|entry| entry["seat"].as_i64().unwrap())
            .collect();
        assert_eq!(seats, vec![1, 2]);
        let public = public_text(&engine);
        assert!(
            !public.contains(&card("Ac").to_string()),
            "弃牌者的底牌不公开: {public}"
        );
        assert!(
            public.contains(&card("Ks").to_string()),
            "摊牌者的底牌必须公开: {public}"
        );
    }

    #[test]
    fn the_pot_and_chips_are_conserved_through_a_full_hand() {
        let mut engine = engine_with(3);
        let players = join_all_with_script(
            &mut engine,
            3,
            &[("Ac", "Ad"), ("Ks", "Kd"), ("Qs", "Qd")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );
        assert_eq!(total_chips(&engine), 3000);
        act(&mut engine, &players[0], "fold").unwrap();
        assert_eq!(total_chips(&engine), 3000);
        raise_to(&mut engine, &players[1], 60).unwrap();
        assert_eq!(total_chips(&engine), 3000);
        act(&mut engine, &players[2], "call").unwrap();
        assert_eq!(total_chips(&engine), 3000);
        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            assert_eq!(total_chips(&engine), 3000);
            act(&mut engine, &players[2], "check").unwrap();
            assert_eq!(total_chips(&engine), 3000);
        }
        let hand = last_hand(&engine);
        assert_eq!(hand["reason"], "showdown");
        let sum: i64 = hand["stacks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_i64().unwrap())
            .sum();
        assert_eq!(sum, 3000, "结算后筹码总和不变");
        assert_eq!(hand["awards"][0]["amount"], Value::from(120));
    }

    #[test]
    fn a_busted_player_sits_out_the_next_hand() {
        let mut engine = table_engine(3, 100, 10, 20, 50);
        let players = join_all_with_script(
            &mut engine,
            3,
            &[("2c", "3c"), ("As", "Ad"), ("Ks", "Kd")],
            &["7h", "9s", "Jd", "4c", "5c"],
        );
        act(&mut engine, &players[0], "fold").unwrap();
        act(&mut engine, &players[1], "all_in").unwrap();
        act(&mut engine, &players[2], "call").unwrap();
        assert_eq!(engine.hands_played(), 1);
        assert!(engine.seats()[2].out(), "输光筹码的玩家必须出局");
        assert!(engine.seats()[2].hole().is_empty(), "应当为空");
        assert_eq!(engine.hand_no(), 2, "下一手已经开始");
        assert_eq!(engine.phase(), "preflop");
        assert_eq!(engine.dealer(), 1, "庄家顺时针移到下一个未出局座位");
        assert_eq!(engine.seats()[2].stack(), 0);
        assert_eq!(total_chips(&engine), 300);
    }

    #[test]
    fn side_pots_pay_by_contribution_and_the_chip_leader_wins_the_game() {
        let mut engine = table_engine(3, 100, 10, 20, 50);
        // 第一手：P0 弃牌，P1 的 AA 赢下 P2 的两张 K，三人筹码变成 100 / 140 / 60。
        let players = join_all_with_script(
            &mut engine,
            3,
            &[("5c", "6c"), ("As", "Ad"), ("Ks", "Kd")],
            &["2h", "7s", "9d", "Jc", "3c"],
        );
        script_next(
            &mut engine,
            &[("Ks", "Kd"), ("Qs", "Qd"), ("7c", "2d")],
            &["Ah", "9s", "4c", "3d", "Jh"],
        );
        act(&mut engine, &players[0], "fold").unwrap();
        raise_to(&mut engine, &players[1], 40).unwrap();
        act(&mut engine, &players[2], "call").unwrap();
        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            act(&mut engine, &players[2], "check").unwrap();
        }
        assert_eq!(engine.hand_no(), 2);
        assert_eq!(last_hand(&engine)["stacks"], json!([100, 140, 60]));
        assert_eq!(stacks(&engine), vec![80, 140, 50], "第二手的盲注已经下完");

        // 第二手：P1 全下 140，P2 跟到 60，P0 跟到 100。边池与退还额出现。
        act(&mut engine, &players[1], "all_in").unwrap();
        act(&mut engine, &players[2], "call").unwrap();
        assert_eq!(
            engine.build_private_view(2)["to_call"],
            Value::from(0),
            "全下的玩家不再需要跟注"
        );
        script_next(
            &mut engine,
            &[("As", "Ad"), ("Ks", "Kd"), ("7c", "2d")],
            &["2h", "7s", "9c", "Jc", "3c"],
        );
        act(&mut engine, &players[0], "call").unwrap();
        let hand = last_hand(&engine);
        assert_eq!(hand["hand_no"], Value::from(2));
        assert_eq!(hand["pots"][0]["amount"], Value::from(180));
        assert_eq!(hand["pots"][0]["winners"], json!([0]));
        assert_eq!(hand["pots"][1]["amount"], Value::from(80));
        assert_eq!(hand["pots"][1]["winners"], json!([0]));
        assert_eq!(hand["stacks"], json!([260, 40, 0]));
        assert_eq!(total_chips(&engine), 300);

        // 第三手：只剩 P0 与 P1；P1 全下也只有 40，P0 的 AA 把 P1 淘汰。
        act(&mut engine, &players[0], "all_in").unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        assert_eq!(engine.phase(), "finished");
        assert_eq!(engine.winner(), Some(0));
        assert!(engine.seats()[1].out());
        assert_eq!(engine.seats()[0].stack(), 300, "全部筹码归唯一存活者");
        assert_eq!(engine.pot(), 0);
        assert!(engine.is_finished());
    }

    #[test]
    fn the_hand_limit_ends_the_game_by_chip_leader() {
        let mut engine = table_engine(2, 1000, 10, 20, 1);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("As", "Ad"), ("Ks", "Kd")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );
        raise_to(&mut engine, &players[0], 100).unwrap();
        act(&mut engine, &players[1], "call").unwrap();
        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            act(&mut engine, &players[0], "check").unwrap();
        }
        assert_eq!(engine.phase(), "finished");
        assert_eq!(engine.hands_played(), 1);
        assert_eq!(engine.winner(), Some(0));
        assert_eq!(stacks(&engine), vec![1100, 900]);
        assert_eq!(engine.pot(), 0, "终局后池额必须归零");
        let prompt = state(&mut engine, &players[0]).unwrap().prompt;
        assert!(prompt.contains("对局结束"), "{prompt}");
        assert!(prompt.contains("P0"), "{prompt}");
        assert!(
            prompt.contains("最终筹码: 0:P0 1100 | 1:P1 900"),
            "终局提示词要带最终筹码: {prompt}"
        );
    }

    #[test]
    fn a_tied_hand_limit_game_has_no_unique_winner() {
        let mut engine = table_engine(2, 1000, 10, 20, 1);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("2c", "3d"), ("4h", "5c")],
            &["As", "Ks", "Qs", "Js", "Ts"],
        );
        act(&mut engine, &players[0], "call").unwrap();
        act(&mut engine, &players[1], "check").unwrap();
        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            act(&mut engine, &players[0], "check").unwrap();
        }
        assert_eq!(engine.phase(), "finished");
        assert_eq!(engine.winner(), None, "并列最高筹码时没有唯一胜者");
        assert_eq!(stacks(&engine), vec![1000, 1000]);
    }

    #[test]
    fn the_action_tool_dispatches_the_nested_verb() {
        // MCP 工具 `texas_holdem_action` 会把 action 解成 `"action"`，真正的动词
        // 在参数里；REST 则把动词直接当 action。两种形状都要落到同一套规则上。
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        let mut raw = serde_json::Map::new();
        raw.insert("player_index".to_owned(), Value::from(0));
        raw.insert(
            "player_token".to_owned(),
            Value::String(players[0].token.clone()),
        );
        raw.insert("action".to_owned(), Value::String("call".to_owned()));
        let view = engine
            .handle_action("action", ActionParams::new(raw))
            .unwrap();
        assert_eq!(view.private["your_stack"], Value::from(980));

        let mut raw = serde_json::Map::new();
        raw.insert("player_index".to_owned(), Value::from(1));
        raw.insert(
            "player_token".to_owned(),
            Value::String(players[1].token.clone()),
        );
        raw.insert("action".to_owned(), Value::String("raise".to_owned()));
        raw.insert("amount".to_owned(), Value::from(40));
        let view = engine
            .handle_action("action", ActionParams::new(raw))
            .unwrap();
        assert_eq!(view.public["current_bet"], Value::from(40));

        let mut raw = serde_json::Map::new();
        raw.insert("player_index".to_owned(), Value::from(0));
        raw.insert(
            "player_token".to_owned(),
            Value::String(players[0].token.clone()),
        );
        raw.insert("action".to_owned(), Value::String("dance".to_owned()));
        let error = engine
            .handle_action("action", ActionParams::new(raw))
            .unwrap_err();
        assert_eq!(error, EngineError::UnknownAction("dance".to_owned()));
    }

    #[test]
    fn a_turn_timeout_folds_when_a_call_is_due() {
        let mut engine = engine_with(2);
        let _players = join_all(&mut engine, 2);
        let before = Instant::now() + engine.turn_timeout() / 2;
        assert_eq!(engine.check_timeout(before).unwrap(), None, "还没到时限");
        let exact = engine.last_action_at() + engine.turn_timeout();
        assert_eq!(
            engine.check_timeout(exact).unwrap(),
            None,
            "恰好等于回合时限时不判负——`<=` 不能写成 `<`"
        );
        assert_eq!(engine.hands_played(), 0);
        let after = engine.last_action_at() + engine.turn_timeout() * 2;
        let event = engine.check_timeout(after).unwrap().unwrap();
        assert_eq!(event.kind, "turn_timeout");
        assert_eq!(event.loser, Some(0));
        assert!(!event.expired);
        assert_eq!(engine.hands_played(), 1, "弃牌后这一手结算");
        assert_eq!(last_hand(&engine)["reason"], "fold");
        assert_eq!(
            last_hand(&engine)["awards"],
            json!([{"seat": 1, "amount": 30}])
        );
        assert_eq!(engine.hand_no(), 2);
    }

    #[test]
    fn a_turn_timeout_checks_when_checking_is_free() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        act(&mut engine, &players[0], "call").unwrap();
        let after = engine.last_action_at() + engine.turn_timeout() * 2;
        let event = engine.check_timeout(after).unwrap().unwrap();
        assert_eq!(event.loser, Some(1));
        assert_eq!(engine.phase(), "flop");
        assert_eq!(engine.board().len(), 3);
        assert_eq!(engine.hands_played(), 0);
        assert!(!engine.seats()[1].folded(), "免费过牌不能算弃牌");
    }

    #[test]
    fn the_turn_timeout_leaves_room_for_the_wait_budget() {
        // 判负必须晚于等待预算，否则每次 state 都会先等到超时动作。
        let engine = engine_with(2);
        assert!(
            engine.turn_timeout() > engine.block_budget,
            "turn_timeout {:?} 必须大于 block_budget {:?}",
            engine.turn_timeout(),
            engine.block_budget
        );
    }

    #[test]
    fn a_lobby_timeout_fires_only_after_the_limit() {
        let mut engine = engine_with(2);
        let _player = join(&mut engine, "Solo");
        let start = engine.last_action_at();
        assert_eq!(
            engine.check_timeout(start + LOBBY_TIMEOUT).unwrap(),
            None,
            "恰好等于时限时不触发——`>` 不能写成 `>=`"
        );
        let event = engine
            .check_timeout(start + LOBBY_TIMEOUT + Duration::from_millis(1))
            .unwrap()
            .unwrap();
        assert_eq!(event.kind, "lobby_timeout");
        assert!(event.expired);
    }

    #[test]
    fn a_lobby_timeout_only_fires_while_waiting() {
        let mut engine = engine_with(2);
        let _player = join(&mut engine, "Solo");
        let event = engine
            .check_timeout(Instant::now() + std::time::Duration::from_secs(300))
            .unwrap()
            .unwrap();
        assert_eq!(event.kind, "lobby_timeout");
        assert!(event.expired);
    }

    #[test]
    fn a_started_game_never_reports_a_lobby_timeout() {
        let mut engine = engine_with(2);
        let _players = join_all(&mut engine, 2);
        let event = engine
            .check_timeout(engine.last_action_at() + std::time::Duration::from_secs(300))
            .unwrap()
            .unwrap();
        assert_eq!(event.kind, "turn_timeout", "进行中的对局只会产生回合超时");
    }

    #[test]
    fn ready_only_for_the_current_player_until_the_game_ends() {
        let mut engine = table_engine(2, 1000, 10, 20, 1);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("As", "Ad"), ("Ks", "Kd")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );
        assert!(engine.is_ready_for(0));
        assert!(!engine.is_ready_for(1));
        raise_to(&mut engine, &players[0], 100).unwrap();
        assert!(!engine.is_ready_for(0));
        assert!(engine.is_ready_for(1));
        act(&mut engine, &players[1], "call").unwrap();
        for _ in 0..3 {
            act(&mut engine, &players[1], "check").unwrap();
            act(&mut engine, &players[0], "check").unwrap();
        }
        assert_eq!(engine.phase(), "finished");
        assert!(engine.is_ready_for(0));
        assert!(engine.is_ready_for(1));
    }

    #[test]
    fn a_change_is_signalled_on_every_action() {
        let mut engine = engine_with(2);
        let players = join_all(&mut engine, 2);
        let subscription = engine.signal().subscribe();
        act(&mut engine, &players[0], "call").unwrap();
        assert!(subscription.has_changed(), "动作必须唤醒等待者");

        let subscription = engine.signal().subscribe();
        act(&mut engine, &players[1], "check").unwrap();
        assert!(subscription.has_changed(), "换街必须唤醒等待者");
    }

    #[test]
    fn action_log_labels_carry_messages_and_street_names() {
        let mut engine = engine_with(2);
        let players = join_all_with_script(
            &mut engine,
            2,
            &[("As", "Ad"), ("Ks", "Kd")],
            &["2c", "7h", "9s", "Jd", "3c"],
        );
        let mut raw = serde_json::Map::new();
        raw.insert("player_index".to_owned(), Value::from(0));
        raw.insert(
            "player_token".to_owned(),
            Value::String(players[0].token.clone()),
        );
        raw.insert("message".to_owned(), Value::String("我很有信心".to_owned()));
        engine
            .handle_action("call", ActionParams::new(raw))
            .unwrap();
        act(&mut engine, &players[1], "check").unwrap();

        let labels = |engine: &TexasHoldemEngine| -> Vec<String> {
            engine.public_view()["action_log"]
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| entry["label"].as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };

        let labels_after_flop = labels(&engine);
        assert!(
            labels_after_flop
                .iter()
                .any(|label| label.contains("小盲 10")),
            "盲注标签必须带大小盲称呼: {labels_after_flop:?}"
        );
        assert!(
            labels_after_flop
                .iter()
                .any(|label| label.contains("我很有信心")),
            "玩家附带的话必须进入动作标签: {labels_after_flop:?}"
        );
        assert!(
            labels_after_flop.iter().any(|label| label.contains("翻牌")),
            "公共牌标签必须带街名: {labels_after_flop:?}"
        );
        assert!(
            labels_after_flop
                .iter()
                .any(|label| label.contains(&card("2c").to_string())),
            "公共牌标签必须带牌面: {labels_after_flop:?}"
        );

        act(&mut engine, &players[1], "check").unwrap();
        act(&mut engine, &players[0], "check").unwrap();
        let labels_after_turn = labels(&engine);
        assert!(
            labels_after_turn.iter().any(|label| label.contains("转牌")),
            "转牌标签必须带街名: {labels_after_turn:?}"
        );

        act(&mut engine, &players[1], "check").unwrap();
        act(&mut engine, &players[0], "check").unwrap();
        let labels_after_river = labels(&engine);
        assert!(
            labels_after_river
                .iter()
                .any(|label| label.contains("河牌")),
            "河牌标签必须带街名: {labels_after_river:?}"
        );
    }

    #[test]
    fn prompts_render_without_missing_placeholders() {
        let mut engine = engine_with(2);
        let first = join(&mut engine, "Alice");
        let waiting = state(&mut engine, &first).unwrap().prompt;
        assert!(!waiting.contains("{missing:"), "{waiting}");

        let second = join(&mut engine, "Bob");
        let your_turn = state(&mut engine, &first).unwrap().prompt;
        assert!(!your_turn.contains("{missing:"), "{your_turn}");
        assert!(your_turn.contains("你的底牌"), "{your_turn}");
        assert!(your_turn.contains("庄家"), "位置要在提示词里: {your_turn}");
        assert!(
            your_turn.contains("大盲 20"),
            "上一条动作要在提示词里: {your_turn}"
        );
        assert!(
            your_turn.contains("call（跟注 10）"),
            "合法动作的跟注额要在提示词里: {your_turn}"
        );
        assert!(
            your_turn.contains("raise（amount 从 40 到 1000）"),
            "加注区间要在提示词里: {your_turn}"
        );
        assert!(
            your_turn.contains("all_in（全下到 1000）"),
            "全下额要在提示词里: {your_turn}"
        );
        let not_your_turn = state(&mut engine, &second).unwrap().prompt;
        assert!(!not_your_turn.contains("{missing:"), "{not_your_turn}");
        assert!(not_your_turn.contains("等待"), "{not_your_turn}");
        assert!(
            not_your_turn.contains("Alice"),
            "要说明在等谁: {not_your_turn}"
        );
    }

    #[test]
    fn tool_declarations_are_prefixed_and_carry_their_required_fields() {
        let tools = tools();
        assert_eq!(tools.len(), 3);
        for spec in &tools {
            assert!(
                spec.name.starts_with("texas_holdem_"),
                "工具名前缀错误: {}",
                spec.name
            );
        }
        let state_tool = tools
            .iter()
            .find(|spec| spec.name == "texas_holdem_state")
            .unwrap();
        assert_eq!(
            state_tool.input_schema["required"],
            json!(["player_index", "player_token"])
        );
        let action_tool = tools
            .iter()
            .find(|spec| spec.name == "texas_holdem_action")
            .unwrap();
        assert_eq!(
            action_tool.input_schema["properties"]["action"]["enum"],
            json!(["fold", "check", "call", "raise", "all_in"])
        );

        let join_tool = tools
            .iter()
            .find(|spec| spec.name == "texas_holdem_join")
            .unwrap();
        let properties = join_tool.input_schema["properties"].as_object().unwrap();
        let mut keys: Vec<&str> = properties.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "avatar_svg",
                "nickname",
                "player_count",
                "player_token",
                "starting_stack_bb"
            ],
            "join schema 不能重新暴露旧参数或 seed（名字只剩 nickname 一个）"
        );
        assert_eq!(
            join_tool.input_schema["required"],
            json!(["nickname", "avatar_svg"]),
            "join 必须把名片两个字段都列为 required"
        );
        assert_eq!(properties["player_count"]["minimum"], 2);
        assert_eq!(properties["player_count"]["maximum"], 8);
        assert_eq!(properties["starting_stack_bb"]["minimum"], 20);
        assert_eq!(properties["starting_stack_bb"]["maximum"], 100);
        assert!(properties.get("small_blind").is_none());
        assert!(properties.get("big_blind").is_none());
        assert!(properties.get("starting_stack").is_none());
        assert!(properties.get("hands_limit").is_none());
        assert!(properties.get("seed").is_none());
    }

    #[test]
    fn scripted_hands_are_validated() {
        let mut engine = engine_with(2);
        let _first = join(&mut engine, "Alice");
        let board: Vec<Card> = ["2c", "7h", "9s", "Jd", "3c"]
            .iter()
            .map(|text| card(text))
            .collect();
        let duplicate = vec![(card("As"), card("As")), (card("Ks"), card("Kd"))];
        assert!(engine.script_next_hand(duplicate, board.clone()).is_err());
        let repeated = vec![(card("As"), card("Ad")), (card("As"), card("Kd"))];
        assert!(engine.script_next_hand(repeated, board.clone()).is_err());
        let short_board = vec![(card("As"), card("Ad")), (card("Ks"), card("Kd"))];
        assert!(
            engine
                .script_next_hand(short_board, board[..4].to_vec())
                .is_err()
        );
    }

    #[test]
    fn admin_view_always_carries_the_secret_keys() {
        let engine = engine_with(2);
        let admin = engine.admin_view();
        assert!(admin.get("hole_cards").is_some());
        assert!(admin.get("deck").is_some());
        assert!(admin.get("seed").is_some());
        assert_eq!(admin["deck"].as_array().unwrap().len(), 52);
        assert!(engine.public_view().get("hole_cards").is_none());
        assert!(engine.public_view().get("deck").is_none());
        assert!(engine.public_view().get("seed").is_none());
    }

    #[test]
    fn a_waiting_view_reports_the_table_but_no_cards() {
        let engine = TexasHoldemEngine::new(&CreateParams::default(), &Config::default()).unwrap();
        let public = engine.public_view();
        assert_eq!(public["phase"], "waiting");
        assert_eq!(public["dealer"], Value::Null);
        assert_eq!(public["hand_no"], Value::from(0));
        assert_eq!(public["pot"], Value::from(0));
        assert_eq!(public["board"], json!([]));
        assert_eq!(public["current_turn"], Value::Null);
        assert_eq!(public["table"]["seats"], Value::from(2));
        assert_eq!(public["table"]["starting_stack"], Value::from(200));
        assert_eq!(public["table"]["starting_stack_bb"], Value::from(100));
        assert_eq!(public["table"]["small_blind"], Value::from(1));
        assert_eq!(public["table"]["big_blind"], Value::from(2));
        assert_eq!(public["table"]["chip_denominations"], json!([1, 5, 25]));
        assert_eq!(public["players"], json!([]));
    }
}
