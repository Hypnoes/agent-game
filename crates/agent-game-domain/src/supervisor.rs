//! 对局监督者：动作分发、超时结算、已结束对局的回收。
//!
//! 三处与 Python 版刻意不同的地方：
//!
//! 1. **引擎装在 `tokio::sync::Mutex` 里，持锁不跨 `.await`**。等待路径见
//!    [`agent_game_server_infra::wait`]：取条件、放锁、再等。旧版是单线程 asyncio，一条
//!    "取状态 → 渲染 → 返回"中间没有 await，天然不会有这种问题；Rust 里必须
//!    以锁的边界显式表达。
//! 2. **`check_timeouts` 逐 session 隔离错误**。一个坏引擎返回 `Err` 只影响它
//!    自己——那条"坏引擎不能杀死整个服务"的约束从 `except Exception` 变成类型上
//!    的 `Result`。
//! 3. **快照是信封**：`{session_id, game_type, display_name, created_at, state}`。
//!    框架字段不再塞进引擎的 JSON，污染在结构上不可能发生。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use crate::registry::Registry;
use crate::session::{Session, SessionId};
use crate::snapshot::{SessionSnapshot, TimeoutRecord};
use agent_game_server_infra::config::Config;
use agent_game_server_infra::error::{EngineError, SessionNotFound};
use agent_game_server_infra::params::ActionParams;
use agent_game_server_infra::profile::PlayerCard;
use serde_json::Value;

/// 已上报过的超时事件的缓存上限。
const MAX_SEEN_EXPIRED: usize = 512;

/// 入场的动作名。
///
/// 本模块内两处共用：`act` 的闸门条件与 `admit` 的早退判断。引擎那侧仍是字面量
/// `"join"`（它不认识这张名片），所以改引擎的动作名时要同步这里——漏改的后果是
/// "名片从不校验"，而 `join` 依旧能入场。
const JOIN: &str = "join";

/// Session 路由与生命周期。
#[derive(Debug)]
pub struct GameManager {
    pub(crate) registry: Registry,
    pub(crate) config: Config,
    pub(crate) sessions: RwLock<BTreeMap<SessionId, Arc<Session>>>,
    /// `(session_id, 事件类型)` —— 同一个超时事件不跨多次轮询重复上报。
    pub(crate) seen_expired: Mutex<Vec<(SessionId, &'static str)>>,
    /// 起始时刻，`created_at_ms` 由它与 session 的 `Instant` 差值算出。
    started: Instant,
}

impl GameManager {
    #[must_use]
    pub fn new(registry: Registry, config: Config) -> Self {
        Self {
            registry,
            config,
            sessions: RwLock::new(BTreeMap::new()),
            seen_expired: Mutex::new(Vec::new()),
            started: Instant::now(),
        }
    }

    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// 进程启动时刻的墙钟毫秒（Unix 纪元）。
    ///
    /// 快照里的 `created_at_ms` 是相对**本 manager 的起点**的偏移（见
    /// [`Self::snapshots`]），把它加回这个锚点才是绝对时间。观战的"开局
    /// 18:22:41"与录制的 meta 都靠它。
    #[must_use]
    pub fn started_at_unix_ms(&self) -> u128 {
        let elapsed = self.started.elapsed();
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |now| now.saturating_sub(elapsed).as_millis())
    }

    /// 距进程启动的毫秒数：`created_at_ms` 就活在这条时间轴上。
    ///
    /// 用它减去某局的 `created_at_ms`，得到的是**距那一局开局多久**（录制的
    /// 每帧记的就是这个 `t`）。要"那一局的绝对开局时刻"，走的是
    /// `started_at_unix_ms() + created_at_ms`——两者不能混。
    #[must_use]
    pub fn elapsed_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    /// 当前对局数量（测试与 `/health` 用）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.sessions.read().map_or(0, |map| map.len())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 所有 session 的 id（诊断用）。
    #[must_use]
    pub fn session_ids(&self) -> Vec<SessionId> {
        self.sessions
            .read()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn get(&self, session_id: &str) -> Option<Arc<Session>> {
        self.sessions
            .read()
            .ok()
            .and_then(|map| map.get(session_id).cloned())
    }

    /// 移除一个 session。
    pub fn remove(&self, session_id: &str) {
        if let Ok(mut map) = self.sessions.write() {
            map.remove(session_id);
        }
    }

    /// 对局是否已结束。
    ///
    /// 公开版本：传输层要判断"这局还能不能接受动作"，但不需要碰引擎内部。
    pub async fn is_finished(&self, session: &Arc<Session>) -> bool {
        let engine = session.engine.lock().await;
        engine.is_finished()
    }

    /// 取 session 快照列表（Arc 的克隆），供调用方在锁外逐个处理。
    pub(crate) fn session_list(&self) -> Vec<Arc<Session>> {
        self.sessions
            .read()
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default()
    }

    /// 全部 session 的 admin 快照。
    pub async fn snapshots(&self) -> Vec<SessionSnapshot> {
        let sessions = self.session_list();
        let mut rows = Vec::with_capacity(sessions.len());
        for session in sessions {
            let engine = session.engine.lock().await;
            let state = engine.admin_view();
            // 座位数与座位卡在**持锁期间**一起取：它们同属"这张桌子长什么样"。
            // 分两次读（先放锁再读 roster）会让并发入场落在中间，页面看到
            // "2 个座位、3 张名片"这种只在一次读里成立的状态。
            // 读写顺序固定为 engine → roster，`record_card` 也是这个顺序，不会死锁。
            let capacity = engine.seat_capacity();
            let roster = session.roster();
            drop(engine);
            rows.push(SessionSnapshot {
                session_id: session.id.clone(),
                game_type: session.game_type,
                display_name: session.display_name,
                created_at_ms: (session.created_at - self.started).as_millis(),
                state,
                roster,
                capacity,
            });
        }
        rows
    }

    /// 全部 session 的指纹：序列化后用于"状态真的变了吗"的判断。
    ///
    /// `Value` 序列化失败会返回 `None`（比如引擎塞了会 panic 的 `Debug` 实现），
    /// 由调用方决定强制广播——一次序列化失败不能把轮询循环打死。
    pub async fn state_signature(&self) -> Option<String> {
        let rows: Vec<serde_json::Value> = self
            .snapshots()
            .await
            .into_iter()
            .map(|row| row.to_json())
            .collect();
        serde_json::to_string(&rows).ok()
    }

    /// 结算全部 session 的超时，并回收超过保留期的已结束对局。
    ///
    /// 单个引擎的错误就地隔离：记日志后继续下一个。这是**唯一**结算超时的地方，
    /// 一个坏引擎不能让其余对局永远不再超时。
    pub async fn check_timeouts(&self, now: Instant) -> Vec<TimeoutRecord> {
        let mut events = Vec::new();
        for session in self.session_list() {
            let mut engine = session.engine.lock().await;

            // 已结束：第一次看到时记下结束时刻，超过保留期就回收
            if engine.is_finished() {
                drop(engine);
                let finished_at = session.finished_at().unwrap_or_else(|| {
                    session.set_finished_at(Some(now));
                    now
                });
                if now.saturating_duration_since(finished_at) > self.config.finished_retention {
                    self.remove(&session.id);
                }
                continue;
            }

            // 重新开局（同一 session 又 start 了一局）：旧一轮的结束时刻必须清掉，
            // 否则下一轮结束会被立刻当成过期回收。
            session.set_finished_at(None);

            let outcome = engine.check_timeout(now);
            let finished_now = engine.is_finished();
            drop(engine);

            match outcome {
                Ok(Some(event)) => {
                    if event.expired {
                        // 大厅/单人对局超时：只报一次，随后立刻回收
                        let first_time = self.mark_expired(&session.id, event.kind);
                        self.remove(&session.id);
                        if first_time {
                            events.push(TimeoutRecord {
                                session_id: session.id.clone(),
                                game_type: session.game_type,
                                event,
                            });
                        }
                    } else {
                        if finished_now {
                            session.set_finished_at(Some(now));
                        }
                        events.push(TimeoutRecord {
                            session_id: session.id.clone(),
                            game_type: session.game_type,
                            event,
                        });
                    }
                }
                Ok(None) => {
                    if finished_now {
                        session.set_finished_at(Some(now));
                    }
                }
                Err(error) => {
                    // 坏引擎只影响自己：记日志，继续下一个
                    tracing::warn!(
                        session_id = %session.id,
                        game_type = session.game_type,
                        %error,
                        "check_timeouts 跳过异常 session"
                    );
                }
            }
        }
        events
    }

    /// 登记一个已上报的超时事件。
    ///
    /// 返回 `true` 表示这是第一次上报。顺带把缓存限制在有界范围内，
    /// 避免长期运行后无限增长（FIFO 淘汰）。
    ///
    /// 测试入口：[`Self::mark_expired_for_test`] —— 正常路径只能通过
    /// `check_timeouts` 走到这里，而那条路径要求一个"会产生 expired 事件"
    /// 的引擎，不好在单元测试里定点构造。
    fn mark_expired(&self, session_id: &str, kind: &'static str) -> bool {
        let Ok(mut seen) = self.seen_expired.lock() else {
            return true;
        };
        if seen
            .iter()
            .any(|(id, existing)| id == session_id && *existing == kind)
        {
            return false;
        }
        seen.push((session_id.to_owned(), kind));
        while seen.len() > MAX_SEEN_EXPIRED {
            seen.remove(0);
        }
        true
    }

    /// [`Self::mark_expired`] 的测试入口。
    ///
    /// 正常路径只能通过 `check_timeouts` 走到 `mark_expired`，而那条路径要求
    /// 一个会产生 expired 事件的引擎。单元测试要验证"同一 (session, kind)
    /// 只报一次"，直接调这个更清楚，也不必为此造一个假引擎。
    #[doc(hidden)]
    pub fn mark_expired_for_test(&self, session_id: &str, kind: &'static str) -> bool {
        self.mark_expired(session_id, kind)
    }

    /// 已上报缓存当前的条目数（测试用，用来验证有界）。
    #[doc(hidden)]
    pub fn seen_expired_len_for_test(&self) -> usize {
        self.seen_expired.lock().map_or(0, |seen| seen.len())
    }

    /// 定位一个对局。
    ///
    /// # Errors
    /// session 不存在。
    pub fn require(&self, session_id: &str) -> Result<Arc<Session>, SessionNotFound> {
        self.get(session_id)
            .ok_or_else(|| SessionNotFound(session_id.to_owned()))
    }

    /// 在一个会话上执行动作，并把"引擎 panic"翻译成"毒化这个对局"。
    ///
    /// 引擎是外部代码（新游戏由别人写），它的内部 bug 不该让整个进程去死。
    /// `catch_unwind` 需要 `UnwindSafe`，而 `Box<dyn GameEngine>` 不保证它，
    /// 所以调用方用 `AssertUnwindSafe` 显式声明"我接受 panic 之后状态可能不一致"
    /// ——这正是要把对局毒化掉的原因：它确实可能不一致了。
    ///
    /// 这个包装是**唯一**把 panic 变成毒化状态的地方，传输层只需要读
    /// [`Session::is_poisoned`]。
    ///
    /// # 入场名片（`join`）
    ///
    /// 多人对局的 `join` 先在这里过一道名片校验：`nickname` 与 `avatar_svg`
    /// 都必需，头像会被规范化成白名单 SVG，昵称会成为引擎认识的 `player_name`。
    /// 三条理由让它住在这里而不是引擎里：
    ///
    /// 1. **只有一份实现**：REST 与 MCP 都经过本函数，新增一款多人游戏不必再写
    ///    一遍同样的校验（AGENTS.md 第 12 条的同一结论）。
    /// 2. **引擎不该看见 SVG**：头像进提示词只是几十个 token 的噪声，引擎需要知道
    ///    的只是"谁坐在第几号位"。
    /// 3. **一个名字只有一份真相**：`nickname` 就是 `player_name`，框架填给它。
    ///    两边各存一个名字时，观战厅的座位卡与事件流里的名字会对不上号。
    ///
    /// # Errors
    /// 引擎返回的错误原样透传；panic 转成 [`EngineError::Internal`]；
    /// 入场名片缺失/非法、昵称已被占用时返回 [`EngineError::Invalid`]。
    pub async fn act(
        &self,
        session: &Arc<Session>,
        action: &str,
        params: agent_game_server_infra::params::ActionParams,
    ) -> Result<crate::game::PlayerView, agent_game_server_infra::error::EngineError> {
        // 入场要独占："检查昵称有没有被占"与"把座位卡记下来"之间不能插进另一个
        // 同名 `join`。其它动作不拿这道门，所以并发对局不受影响。
        let gate = if action == JOIN && self.is_multi(session) {
            Some(session.join_gate.lock().await)
        } else {
            None
        };

        let (card, params) = self.admit(session, action, params).await?;

        let mut engine = session.engine.lock().await;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            engine.handle_action(action, params)
        }));

        match outcome {
            Ok(Ok(view)) => {
                // 座位卡要在**持锁期间**记下：并发入场时，先释放引擎锁再记录会让
                // `roster` 的顺序与引擎分配的座位号错开，而观战页是按下标取卡的。
                // 这一步不 await（`record_card` 是同步的），不会把锁带出去。
                if let Some(card) = card {
                    session.record_card(card);
                }
                drop(engine);
                drop(gate);
                Ok(view)
            }
            Ok(Err(error)) => Err(error),
            Err(_payload) => {
                session.poison();
                tracing::error!(
                    session_id = %session.id,
                    game_type = session.game_type,
                    action,
                    "引擎在 handle_action 中 panic，对局标记为 poisoned"
                );
                Err(agent_game_server_infra::error::EngineError::Internal(
                    "引擎在处理动作时崩溃".to_owned(),
                ))
            }
        }
    }

    /// 入场前的名片闸门：把请求参数换成引擎认识的那一份，并把名片交出来。
    ///
    /// 返回 `(待记录的座位卡, 交给引擎的参数)`。非 `join`、以及单人对局
    /// 都是"原样放行"。
    async fn admit(
        &self,
        session: &Arc<Session>,
        action: &str,
        mut params: ActionParams,
    ) -> Result<(Option<PlayerCard>, ActionParams), EngineError> {
        if action != JOIN || !self.is_multi(session) {
            return Ok((None, params));
        }

        let card = PlayerCard::from_params(&params)?;
        // 重连判定要在锁内做：同一 token 回到原座位时昵称本来就被自己占着，
        // 那是"换了个头像回来"，不是"抢了别人的名字"。
        let token = params.player_token()?.map(ToOwned::to_owned);
        let reconnect = match token.as_deref().filter(|token| !token.is_empty()) {
            Some(token) => {
                let engine = session.engine.lock().await;
                engine.find_player_by_token(token)
            }
            None => None,
        };
        let occupied = || EngineError::invalid(format!("昵称已被占用: {}", card.nickname()));
        if let Some(index) = reconnect {
            // 重连**必须沿用原昵称**：引擎按 token 把他放回原座位、忽略新名字，
            // 而座位卡是按昵称存的。允许改名会让"座位卡上的名字"与"事件流里的
            // 名字"分叉——那正是"一个名字只有一份真相"要挡的事。换头像不受限。
            match session.roster().get(index) {
                Some(existing) if existing.nickname() != card.nickname() => {
                    return Err(EngineError::invalid(format!(
                        "重连必须沿用原昵称: {}（本次传入 {}）",
                        existing.nickname(),
                        card.nickname()
                    )));
                }
                // 引擎认出了这个座位，但那个下标上没有卡（卡还没记上，或将来有入口
                // 绕过 `act` 去记）。没有原卡就无从核对"沿用原昵称"，一律拒绝：
                // 放行会让 `record_card` 按新昵称追加，`roster.len()` 就与
                // `players.len()` 对不上，观战页按下标取卡整体错位；改名也会被当成
                // 一次新入场，而"重连必须沿用原昵称"是这张名片的前提。
                None => {
                    return Err(EngineError::invalid(format!(
                        "重连必须沿用原昵称: 座位 {index} 上没有座位卡（本次传入 {}）",
                        card.nickname()
                    )));
                }
                Some(_) => {}
            }
        } else if session.card_taken(card.nickname()) {
            return Err(occupied());
        }

        // 显式传了就按它判：非字符串也属于"与昵称不一致"，不能被当成没给。
        // 静默覆盖正是第 20 条要挡的那类事——名字只存一份，不接受第二份来源。
        let declared = match params.get("player_name") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.as_str()),
            Some(other) => {
                return Err(EngineError::invalid(format!(
                    "player_name 必须是字符串（收到 {other}）"
                )));
            }
        };
        if let Some(declared) = declared
            && declared != card.nickname()
        {
            return Err(EngineError::invalid(format!(
                "player_name 已由 nickname 取代：两者不一致（{declared} / {}）",
                card.nickname()
            )));
        }
        // 按 `PROFILE_KEYS` 剔，不写字面量：那份常量是"名片字段"的唯一定义，
        // 抄一份到这里，新增第三个字段时就会漏掉这一处。
        for key in agent_game_server_infra::profile::PROFILE_KEYS {
            params.raw.remove(key);
        }
        params.raw.insert(
            "player_name".to_owned(),
            Value::String(card.nickname().to_owned()),
        );
        Ok((Some(card), params))
    }

    /// 这台桌子是不是多人局。
    fn is_multi(&self, session: &Arc<Session>) -> bool {
        self.registry
            .get(session.game_type)
            .is_some_and(|meta| meta.player_mode.is_multi())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc as TestArc;

    use crate::game::{BoxedEngine, GameEngine, PlayerMode, TimeoutEvent};
    use crate::lobby::{compatible, new_session_id};
    use crate::registry::GameMeta;
    use crate::testing::DummyEngine;
    use agent_game_server_infra::error::EngineError;
    use agent_game_server_infra::params::{ActionParams, CreateParams};
    use agent_game_server_infra::signal::ChangeSignal;
    use serde_json::Value;

    fn meta(game_type: &'static str, mode: PlayerMode, phase: &'static str) -> GameMeta {
        GameMeta::new(game_type, mode, move |_params, _config| {
            Ok(Box::new(
                DummyEngine::new(game_type)
                    .with_player_mode(mode)
                    .with_phase(phase),
            ) as BoxedEngine)
        })
    }

    fn manager_with(entries: Vec<GameMeta>) -> GameManager {
        let mut registry = Registry::new();
        for entry in entries {
            registry.register(entry);
        }
        GameManager::new(registry, Config::default())
    }

    #[tokio::test]
    async fn create_and_lookup_a_single_player_session() {
        let manager = manager_with(vec![meta(
            "guess_number",
            PlayerMode::Single,
            "in_progress",
        )]);
        let session = manager
            .create("guess_number", CreateParams::default(), Instant::now())
            .await
            .unwrap();

        assert_eq!(session.game_type, "guess_number");
        assert_eq!(session.id.len(), 8);
        assert_eq!(manager.len(), 1);
        assert!(manager.get(&session.id).is_some());
    }

    #[tokio::test]
    async fn unknown_game_type_is_rejected() {
        let manager = manager_with(vec![]);
        let err = manager
            .create("nope", CreateParams::default(), Instant::now())
            .await
            .unwrap_err();
        assert!(err.contains("未知游戏类型"), "{err}");
    }

    #[tokio::test]
    async fn single_player_games_never_share_a_session() {
        let manager = manager_with(vec![meta(
            "guess_number",
            PlayerMode::Single,
            "in_progress",
        )]);
        let first = manager
            .create("guess_number", CreateParams::default(), Instant::now())
            .await
            .unwrap();
        let second = manager
            .create("guess_number", CreateParams::default(), Instant::now())
            .await
            .unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(manager.len(), 2);
    }

    #[tokio::test]
    async fn multi_player_requests_join_a_waiting_table() {
        let manager = manager_with(vec![meta("liars_dice", PlayerMode::Multi, "waiting")]);
        let first = manager
            .create("liars_dice", CreateParams::default(), Instant::now())
            .await
            .unwrap();
        let second = manager
            .create("liars_dice", CreateParams::default(), Instant::now())
            .await
            .unwrap();
        assert_eq!(first.id, second.id, "等待中的桌子应当被复用");
        assert_eq!(manager.len(), 1);
    }

    #[tokio::test]
    async fn a_started_table_is_not_reused_for_matching() {
        let manager = manager_with(vec![meta("liars_dice", PlayerMode::Multi, "bidding")]);
        let first = manager
            .create("liars_dice", CreateParams::default(), Instant::now())
            .await
            .unwrap();
        let second = manager
            .create("liars_dice", CreateParams::default(), Instant::now())
            .await
            .unwrap();
        assert_ne!(first.id, second.id, "已开局的桌子不该再被匹配");
    }

    #[tokio::test]
    async fn waiting_tables_with_different_setup_are_not_merged() {
        let manager = manager_with(vec![meta("liars_dice", PlayerMode::Multi, "waiting")]);
        let mut two = CreateParams::default();
        two.raw.insert("player_count".to_owned(), Value::from(2));
        let two_session = manager
            .create("liars_dice", two, Instant::now())
            .await
            .unwrap();

        let mut six = CreateParams::default();
        six.raw.insert("player_count".to_owned(), Value::from(6));
        let six_session = manager
            .create("liars_dice", six, Instant::now())
            .await
            .unwrap();

        assert_ne!(two_session.id, six_session.id);
        assert_eq!(manager.len(), 2);
    }

    #[tokio::test]
    async fn finished_sessions_are_reclaimed_after_retention() {
        let config = Config::default();
        let retention = config.finished_retention;
        let mut registry = Registry::new();
        registry.register(meta("guess_number", PlayerMode::Single, "in_progress"));
        let manager = GameManager::new(registry, config);

        let start = Instant::now();
        let session = manager
            .create("guess_number", CreateParams::default(), start)
            .await
            .unwrap();
        {
            let mut engine = session.engine.lock().await;
            engine
                .handle_action("finish", ActionParams::default())
                .unwrap();
        }

        // 第一次结算：只记下结束时刻，不回收
        manager.check_timeouts(start).await;
        assert_eq!(manager.len(), 1);

        // 超过保留期
        manager.check_timeouts(start + retention * 2).await;
        assert_eq!(manager.len(), 0);
    }

    #[tokio::test]
    async fn snapshots_carry_the_envelope_not_a_merged_map() {
        let manager = manager_with(vec![meta(
            "guess_number",
            PlayerMode::Single,
            "in_progress",
        )]);
        let session = manager
            .create("guess_number", CreateParams::default(), Instant::now())
            .await
            .unwrap();
        let rows = manager.snapshots().await;

        assert_eq!(rows.len(), 1);
        let json = rows[0].to_json();
        assert_eq!(json["session_id"], session.id);
        assert_eq!(json["game_type"], "guess_number");
        assert_eq!(json["display_name"], "guess_number");
        // admin 视图里的秘密字段待在 state 里，不会被塞进顶层
        assert_eq!(json["state"]["secret"], "admin-only");
        assert!(json.get("secret").is_none());
    }

    #[tokio::test]
    async fn a_broken_engine_does_not_stop_the_others() {
        let mut registry = Registry::new();
        registry.register(GameMeta::new("good", PlayerMode::Single, |_p, _c| {
            Ok(Box::new(
                DummyEngine::new("good")
                    .with_phase("in_progress")
                    .finishing_on_timeout(),
            ) as BoxedEngine)
        }));
        registry.register(GameMeta::new("exploding", PlayerMode::Single, |_p, _c| {
            Ok(Box::new(DummyEngine::new("exploding").exploding()) as BoxedEngine)
        }));
        let manager = GameManager::new(registry, Config::default());

        // 会话按 SessionId 的字典序遍历。直接把固定 id 的 session 放进
        // manager（而不是采样随机 id 等顺序）：坏引擎排在最前，后面的好引擎
        // 都必须被结算；删掉错误分支的 continue，这条就会稳定变红。
        let bad = TestArc::new(crate::session::Session::new(
            "0000-bad".to_owned(),
            manager.registry.get("exploding").unwrap(),
            manager
                .registry
                .create("exploding", &CreateParams::default(), manager.config())
                .unwrap(),
            CreateParams::default(),
            Instant::now(),
        ));
        let mut sessions = vec![bad];
        for index in 0..3 {
            sessions.push(TestArc::new(crate::session::Session::new(
                format!("zzzz-good-{index}"),
                manager.registry.get("good").unwrap(),
                manager
                    .registry
                    .create("good", &CreateParams::default(), manager.config())
                    .unwrap(),
                CreateParams::default(),
                Instant::now(),
            )));
        }
        {
            let mut map = manager.sessions.write().unwrap();
            for session in sessions {
                map.insert(session.id.clone(), session);
            }
        }

        // 坏引擎抛错，但排在它前后的好引擎都必须完成超时结算。
        let events = manager.check_timeouts(Instant::now()).await;
        assert_eq!(events.len(), 3, "坏引擎之后的好引擎被跳过了");
        assert!(events.iter().all(|event| event.game_type == "good"));
        assert_eq!(manager.len(), 4);
    }

    #[tokio::test]
    async fn timeout_events_are_reported_once_then_the_session_is_removed() {
        #[derive(Debug)]
        struct LobbyTimeout;
        impl GameEngine for LobbyTimeout {
            fn game_type(&self) -> &'static str {
                "lobby"
            }
            fn player_mode(&self) -> PlayerMode {
                PlayerMode::Multi
            }
            fn phase(&self) -> &'static str {
                "waiting"
            }
            fn admin_view(&self) -> Value {
                Value::Null
            }
            fn public_view(&self) -> Value {
                Value::Null
            }
            fn player_view(
                &self,
                _i: Option<usize>,
            ) -> Result<crate::game::PlayerView, EngineError> {
                Ok(crate::game::PlayerView::default())
            }
            fn handle_action(
                &mut self,
                _a: &str,
                _p: ActionParams,
            ) -> Result<crate::game::PlayerView, EngineError> {
                Ok(crate::game::PlayerView::default())
            }
            fn check_timeout(
                &mut self,
                _now: Instant,
            ) -> Result<Option<TimeoutEvent>, EngineError> {
                Ok(Some(TimeoutEvent::lobby_timeout()))
            }
            fn signal(&self) -> TestArc<ChangeSignal> {
                static SIGNAL: std::sync::OnceLock<ChangeSignal> = std::sync::OnceLock::new();
                let signal = SIGNAL.get_or_init(ChangeSignal::new);
                let _ = signal;
                TestArc::new(ChangeSignal::new())
            }
            fn prompts(&self) -> &agent_game_server_infra::prompt::PromptStore {
                static PROMPTS: std::sync::OnceLock<agent_game_server_infra::prompt::PromptStore> =
                    std::sync::OnceLock::new();
                PROMPTS.get_or_init(|| {
                    agent_game_server_infra::prompt::PromptStore::new("[templates]\n")
                })
            }
        }

        let mut registry = Registry::new();
        registry.register(GameMeta::new("lobby", PlayerMode::Multi, |_p, _c| {
            Ok(Box::new(LobbyTimeout) as BoxedEngine)
        }));
        let manager = GameManager::new(registry, Config::default());
        manager
            .create("lobby", CreateParams::default(), Instant::now())
            .await
            .unwrap();

        let events = manager.check_timeouts(Instant::now()).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.kind, "lobby_timeout");
        assert_eq!(manager.len(), 0, "大厅超时后立即回收");
    }

    #[tokio::test]
    async fn an_engine_panic_poisons_the_session_instead_of_killing_the_process() {
        // 引擎是新游戏作者写的代码，它的 bug 不该让整个进程去死。
        // panic 之后那个对局的内部状态可能已经不一致，所以标记 poisoned：
        // 后续动作一律拒绝，而不是让调用方看到一个逻辑上错乱的棋盘。
        #[derive(Debug)]
        struct Panicky;
        #[allow(clippy::panic)] // 这个用例的全部意义就是让引擎 panic
        impl GameEngine for Panicky {
            fn game_type(&self) -> &'static str {
                "panicky"
            }
            fn player_mode(&self) -> PlayerMode {
                PlayerMode::Single
            }
            fn phase(&self) -> &'static str {
                "in_progress"
            }
            fn admin_view(&self) -> Value {
                Value::Null
            }
            fn public_view(&self) -> Value {
                Value::Null
            }
            fn player_view(
                &self,
                _i: Option<usize>,
            ) -> Result<crate::game::PlayerView, EngineError> {
                Ok(crate::game::PlayerView::default())
            }
            fn handle_action(
                &mut self,
                _action: &str,
                _params: ActionParams,
            ) -> Result<crate::game::PlayerView, EngineError> {
                panic!("模拟引擎内部 bug")
            }
            fn check_timeout(
                &mut self,
                _now: Instant,
            ) -> Result<Option<TimeoutEvent>, EngineError> {
                Ok(None)
            }
            fn signal(&self) -> TestArc<ChangeSignal> {
                TestArc::new(ChangeSignal::new())
            }
            fn prompts(&self) -> &agent_game_server_infra::prompt::PromptStore {
                static PROMPTS: std::sync::OnceLock<agent_game_server_infra::prompt::PromptStore> =
                    std::sync::OnceLock::new();
                PROMPTS.get_or_init(|| {
                    agent_game_server_infra::prompt::PromptStore::new("[templates]\n")
                })
            }
        }

        let mut registry = Registry::new();
        registry.register(GameMeta::new("panicky", PlayerMode::Single, |_p, _c| {
            Ok(Box::new(Panicky) as BoxedEngine)
        }));
        let manager = GameManager::new(registry, Config::default());
        let session = manager
            .create("panicky", CreateParams::default(), Instant::now())
            .await
            .unwrap();
        assert!(!session.is_poisoned());

        let result = manager
            .act(&session, "anything", ActionParams::default())
            .await;

        assert!(result.is_err(), "panic 必须转成错误");
        assert!(session.is_poisoned(), "对局必须被标记为 poisoned");
        // 其它对局不受影响
        assert_eq!(manager.len(), 1);
    }

    #[tokio::test]
    async fn a_finished_engine_does_not_emit_timeout_events() {
        let manager = manager_with(vec![meta(
            "guess_number",
            PlayerMode::Single,
            "in_progress",
        )]);
        let session = manager
            .create("guess_number", CreateParams::default(), Instant::now())
            .await
            .unwrap();
        {
            let mut engine = session.engine.lock().await;
            engine
                .handle_action("finish", ActionParams::default())
                .unwrap();
        }
        let events = manager.check_timeouts(Instant::now()).await;
        assert!(events.is_empty(), "不该有超时事件");
        assert_eq!(manager.len(), 1, "刚结束的对局还在保留期内");
    }

    #[test]
    fn compatible_ignores_keys_the_existing_session_does_not_know() {
        let mut existing = serde_json::Map::new();
        existing.insert("player_count".to_owned(), Value::from(2));
        let mut wanted = serde_json::Map::new();
        wanted.insert("player_count".to_owned(), Value::from(2));
        wanted.insert("unknown".to_owned(), Value::from(1));

        assert!(compatible(
            &CreateParams::new(existing.clone()),
            &CreateParams::new(wanted)
        ));

        let mut mismatched = serde_json::Map::new();
        mismatched.insert("player_count".to_owned(), Value::from(6));
        assert!(!compatible(
            &CreateParams::new(existing),
            &CreateParams::new(mismatched)
        ));
    }

    #[test]
    fn session_ids_are_eight_lowercase_hex_chars() {
        let id = new_session_id();
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|ch| ch.is_ascii_hexdigit()));
    }
}

#[cfg(test)]
mod admit_tests {
    use super::*;
    use crate::game::{BoxedEngine, GameEngine, PlayerMode, PlayerView};
    use crate::registry::{GameMeta, Registry};
    use agent_game_server_infra::config::Config;
    use agent_game_server_infra::params::CreateParams;
    use agent_game_server_infra::prompt::PromptStore;
    use agent_game_server_infra::signal::ChangeSignal;
    use serde_json::Value;

    /// `KeyEcho` 认得的重连 token：报它时声称"这是 1 号座位"。
    const RECONNECT_TOKEN: &str = "key-echo-seat-1";

    /// 一个只记"收到了哪些参数键"的引擎。
    ///
    /// 用它钉住"引擎看不到名片"：`nickname` / `avatar_svg` 必须在交给引擎之前
    /// 就被剔掉，`player_name` 要由框架填好。这两件事都发生在 `admit` 里，而
    /// 它们没有任何别的观测点——摘掉那几行，其余用例全都照绿。
    #[derive(Debug)]
    struct KeyEcho {
        signal: Arc<ChangeSignal>,
        prompts: PromptStore,
        seen: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    }

    impl GameEngine for KeyEcho {
        fn game_type(&self) -> &'static str {
            "key_echo"
        }

        fn find_player_by_token(&self, token: &str) -> Option<usize> {
            // 只认约定的那一个 token，并声称它坐在 1 号位：用来构造
            // "引擎认出了下标、但 `roster` 里没有这个下标"的分支。
            (token == RECONNECT_TOKEN).then_some(1)
        }

        fn player_mode(&self) -> PlayerMode {
            PlayerMode::Multi
        }

        fn phase(&self) -> &'static str {
            "waiting"
        }

        fn public_view(&self) -> Value {
            Value::Null
        }

        fn player_view(&self, _player_index: Option<usize>) -> Result<PlayerView, EngineError> {
            Ok(PlayerView::default())
        }

        fn handle_action(
            &mut self,
            _action: &str,
            params: ActionParams,
        ) -> Result<PlayerView, EngineError> {
            let mut keys: Vec<String> = params.raw.keys().cloned().collect();
            keys.sort();
            self.seen.lock().expect("测试里不会中毒").push(keys);
            Ok(PlayerView::default())
        }

        fn signal(&self) -> Arc<ChangeSignal> {
            Arc::clone(&self.signal)
        }

        fn prompts(&self) -> &PromptStore {
            &self.prompts
        }
    }

    fn manager() -> (GameManager, Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let mut registry = Registry::new();
        registry.register(GameMeta::new(
            "key_echo",
            PlayerMode::Multi,
            move |_p, _c| {
                Ok(Box::new(KeyEcho {
                    signal: Arc::new(ChangeSignal::new()),
                    prompts: PromptStore::new("[templates]\nempty = \"\"\n"),
                    seen: Arc::clone(&log),
                }) as BoxedEngine)
            },
        ));
        (GameManager::new(registry, Config::default()), seen)
    }

    #[tokio::test]
    async fn the_engine_never_receives_the_profile_fields() {
        let (manager, seen) = manager();
        let session = manager
            .create("key_echo", CreateParams::default(), Instant::now())
            .await
            .unwrap();

        manager
            .act(&session, "join", card_params("Alice"))
            .await
            .unwrap();

        let keys = seen.lock().unwrap().last().cloned().unwrap_or_default();
        for key in agent_game_server_infra::profile::PROFILE_KEYS {
            assert!(
                !keys.iter().any(|seen| seen == key),
                "名片字段 {key} 不该进引擎: {keys:?}"
            );
        }
        assert!(
            keys.contains(&"player_name".to_owned()),
            "框架要把昵称填进 player_name：{keys:?}"
        );
    }

    /// 引擎认出了座位、但那个下标上没有座位卡时，唯一性检查不能被跳过。
    ///
    /// 这条分支正常路径不可达（`act` 记卡与落座是同一段临界区），是给"将来某个
    /// 入口绕过 `act` 记卡"留的防线：一旦跳过，`record_card` 会按昵称**追加**，
    /// `roster.len()` 就与 `players.len()` 对不上，观战页按下标取卡整体错位。
    ///
    /// 构造：先让 Alice 不带 token 坐进 0 号位（`roster` 只有一张卡）；再带
    /// `RECONNECT_TOKEN` 入场——`find_player_by_token` 报 1 号位，`roster.get(1)`
    /// 是 `None`。此时无论传入原昵称（已被占）还是没被占的新昵称，都因为没有
    /// 原卡而无法核对"沿用原昵称"，必须拒绝；否则 `record_card` 会追加一张与
    /// 座位号错开的卡。
    #[tokio::test]
    async fn a_reconnect_without_a_stored_card_is_rejected_instead_of_renaming() {
        let (manager, _seen) = manager();
        let session = manager
            .create("key_echo", CreateParams::default(), Instant::now())
            .await
            .unwrap();

        manager
            .act(&session, "join", card_params("Alice"))
            .await
            .unwrap();

        for nickname in ["Alice", "Bob"] {
            let mut params = card_params(nickname);
            params
                .raw
                .insert("player_token".to_owned(), Value::from(RECONNECT_TOKEN));
            let error = manager.act(&session, "join", params).await.unwrap_err();
            assert!(
                error.to_string().contains("重连必须沿用原昵称"),
                "下标上没有卡时 {nickname} 也不能入场：{error}"
            );
        }
        let roster = session.roster();
        assert_eq!(roster.len(), 1, "被拒的重连不该多出一张卡");
        assert_eq!(roster[0].nickname(), "Alice");
    }

    fn card_params(nickname: &str) -> ActionParams {
        ActionParams::new(
            [
                ("nickname".to_owned(), Value::from(nickname)),
                (
                    "avatar_svg".to_owned(),
                    Value::from(r#"<svg viewBox="0 0 8 8"/>"#),
                ),
            ]
            .into_iter()
            .collect(),
        )
    }
}
