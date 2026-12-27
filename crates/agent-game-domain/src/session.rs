//! 一个进行中的对局：引擎加锁、结束时刻、毒化标记。

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use tokio::sync::Mutex as AsyncMutex;

use crate::game::BoxedEngine;
use crate::registry::GameMeta;
use agent_game_server_infra::params::CreateParams;
use agent_game_server_infra::profile::PlayerCard;

/// session 标识：UUID v4 的前 8 个字符。
pub type SessionId = String;

/// 一个进行中的对局。
#[derive(Debug)]
pub struct Session {
    pub id: SessionId,
    pub game_type: &'static str,
    pub display_name: &'static str,
    pub created_at: Instant,
    /// 引擎。所有访问都必须先拿这把锁，且**不要跨 await 持有**。
    pub engine: AsyncMutex<BoxedEngine>,
    /// 入场闸门：把"检查昵称 → 落座 → 记座位卡"串成一件事。
    ///
    /// 不加这道门时它是 check-then-act：两个并发 `join` 用同一个昵称会双双通过
    /// `card_taken`，引擎坐进两个人，而 `roster` 按昵称只能存一张卡——于是
    /// "昵称唯一"在并发下不成立，屏幕上一张卡对应两个座位。只有 `join` 会拿它，
    /// 其它动作互不影响。
    pub join_gate: AsyncMutex<()>,
    /// 创建参数（不含 `player_token`），用于"同一张桌子"的匹配判断。
    pub setup: CreateParams,
    /// 座位卡：入场时的昵称与头像。
    ///
    /// 顺序是**入场顺序**，与引擎给玩家分配的编号一一对应——页面按同一个下标
    /// 取用，因此这张表只是"第 i 号座位的名片"，不是另一份玩家名录。重连
    /// （同一 token 回到原座位）就地替换，不追加。
    ///
    /// 它与引擎的 `players` 是两份数据，因为归属不同：这张表是**身份**（框架持有，
    /// 与座位号一一对应），`players` 是**规则状态**（回合、弃牌、出局都在里面变）。
    /// 合成一份会让观战方依赖引擎的内部字段，而引擎一改就画不出来。单人对局没有
    /// 座位卡，`roster` 就是空的。
    roster: Mutex<Vec<PlayerCard>>,
    finished_at: Mutex<Option<Instant>>,
    poisoned: AtomicBool,
}

impl Session {
    pub(crate) fn new(
        id: SessionId,
        meta: &GameMeta,
        engine: BoxedEngine,
        setup: CreateParams,
        now: Instant,
    ) -> Self {
        Self {
            id,
            game_type: meta.game_type,
            display_name: meta.display_name,
            created_at: now,
            engine: AsyncMutex::new(engine),
            join_gate: AsyncMutex::new(()),
            setup,
            roster: Mutex::new(Vec::new()),
            finished_at: Mutex::new(None),
            poisoned: AtomicBool::new(false),
        }
    }

    /// 当前座位卡（入场顺序）。
    #[must_use]
    pub fn roster(&self) -> Vec<PlayerCard> {
        self.roster
            .lock()
            .map(|cards| cards.clone())
            .unwrap_or_default()
    }

    /// 这个昵称是否已经被某个人占着。
    ///
    /// 昵称在同一张桌上唯一，所以它同时是"座位卡的键"：同名再由本人重连进来时
    /// 替换而不是追加，两个不同的人就不能共用一个名字。
    pub(crate) fn card_taken(&self, nickname: &str) -> bool {
        self.roster
            .lock()
            .is_ok_and(|cards| cards.iter().any(|card| card.nickname() == nickname))
    }

    /// 记下一张座位卡：同昵称就地替换，新昵称追加到末尾。
    pub(crate) fn record_card(&self, card: PlayerCard) {
        let Ok(mut cards) = self.roster.lock() else {
            return;
        };
        if let Some(existing) = cards
            .iter_mut()
            .find(|existing| existing.nickname() == card.nickname())
        {
            *existing = card;
        } else {
            cards.push(card);
        }
    }

    /// 引擎是否已经 panic 过。毒化后的对局不再接受动作。
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }

    /// 标记引擎已毒化。
    pub fn poison(&self) {
        self.poisoned.store(true, Ordering::SeqCst);
    }

    pub(crate) fn finished_at(&self) -> Option<Instant> {
        self.finished_at.lock().ok().and_then(|guard| *guard)
    }

    pub(crate) fn set_finished_at(&self, value: Option<Instant>) {
        if let Ok(mut guard) = self.finished_at.lock() {
            *guard = value;
        }
    }
}
