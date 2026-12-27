//! 大厅：把一个请求匹配到已有对局，或新建一桌。
//!
//! 处理顺序：
//! 0. 先运行注册表声明的建桌参数校验；非法请求直接失败，不进入匹配。
//! 1. 带 `player_token` 且命中某个**同类型、未结束**对局里的玩家 → 回到那一局。
//! 2. 多人游戏里有一个 `waiting` 且创建参数兼容的对局 → 加入那一桌。
//! 3. 否则新建；新对局采用引擎的 `normalized_setup()` 作为匹配配置。
//!
//! 带显式 `seed` 的管理建桌跳过 1/2，始终新建，避免复用等待桌时丢掉种子。
//!
//! 这段逻辑住在独立文件里，是因为"匹配"与"超时结算"各有独立不变量
//! （AGENTS.md 第 3 条 vs 第 9/10 条），混在一个 impl 里时改一处必须读另一处。

use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;

use crate::session::{Session, SessionId};
use crate::supervisor::GameManager;
use agent_game_server_infra::params::CreateParams;

impl GameManager {
    /// 创建或复用一个 session。
    ///
    /// 顺序：
    /// 0. 校验建桌参数（若注册表声明了校验器）。
    /// 1. 带 `player_token` 且命中某个**同类型、未结束**对局里的玩家 → 回到那一局。
    /// 2. 多人游戏里有一个 `waiting` 且创建参数兼容的对局 → 加入那一桌。
    /// 3. 否则新建；`Session.setup` 采用引擎的规范化建桌参数。
    ///
    /// # Errors
    /// 未知游戏类型、建桌参数校验失败，或构造函数拒绝了参数。
    pub async fn create(
        &self,
        game_type: &str,
        params: CreateParams,
        now: Instant,
    ) -> Result<Arc<Session>, String> {
        self.create_with(game_type, params, now, false).await
    }

    /// 管理/诊断建桌：允许显式 `seed`，其余流程与 [`Self::create`] 相同。
    ///
    /// # Errors
    /// 与 [`Self::create`] 相同。
    pub async fn create_admin(
        &self,
        game_type: &str,
        params: CreateParams,
        now: Instant,
    ) -> Result<Arc<Session>, String> {
        self.create_with(game_type, params, now, true).await
    }

    async fn create_with(
        &self,
        game_type: &str,
        params: CreateParams,
        now: Instant,
        admin: bool,
    ) -> Result<Arc<Session>, String> {
        if !self.registry.contains(game_type) {
            let known = self.registry.game_types();
            return Err(format!("未知游戏类型: {game_type}。已注册: {known:?}"));
        }

        let mut setup = params.clone();
        let player_token = setup
            .raw
            .get("player_token")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        setup.raw.remove("player_token");

        // `player_name` 是**动作参数**，不是建桌配置。
        //
        // 留在 `setup` 里会让"两个人想坐同一桌"永远匹配失败：他们的名字不同，
        // `compatible` 一比较就判为不兼容，于是各开一桌。这个坑在传输层只透传
        // `player_token` 的时期被掩盖了——那时 `player_name` 根本到不了这里；
        // 把创建参数改成整体透传之后它立刻现形。
        setup.raw.remove("player_name");

        // 名片（昵称 + 头像）同理：它是**入场动作**的参数。留在 `setup` 里，
        // 第二个人换个昵称就会被判成"参数不兼容"，于是各开一桌——而两个想坐
        // 同一桌的人本来就该昵称不同。
        for key in agent_game_server_infra::profile::PROFILE_KEYS {
            setup.raw.remove(key);
        }

        // 带 seed 的管理建桌必须新建对局：等待桌的 seed 已经确定，复用会把
        // 管理员指定的 seed 静默丢掉，admin_view 就会展示另一局的种子。
        // `seed: null` 等价于没给 seed，不参与匹配。
        let seeded_admin = admin && params.raw.get("seed").is_some_and(|value| !value.is_null());

        // 校验必须发生在匹配之前：否则非法参数会被“并进已有等待桌”的快捷路径
        // 绕过，同一个请求是否报错取决于当前有没有空桌。
        if let Some(meta) = self.registry.get(game_type) {
            let validate = if admin {
                meta.validate_create_admin.or(meta.validate_create)
            } else {
                meta.validate_create
            };
            if let Some(validate) = validate {
                validate(&setup)?;
            }
        }

        if !seeded_admin {
            let existing = self.session_list();

            // 1. 断线重连：只认同类型、且未结束的对局
            if let Some(token) = player_token.as_deref() {
                for session in &existing {
                    if session.game_type != game_type || self.is_finished(session).await {
                        continue;
                    }
                    let engine = session.engine.lock().await;
                    if engine.find_player_by_token(token).is_some() {
                        drop(engine);
                        return Ok(Arc::clone(session));
                    }
                }
            }

            // 2. 多人游戏：加入等待中的、参数兼容的桌子
            let multi = self
                .registry
                .get(game_type)
                .is_some_and(|meta| meta.player_mode.is_multi());
            if multi {
                for session in &existing {
                    if session.game_type != game_type {
                        continue;
                    }
                    let engine = session.engine.lock().await;
                    // 大厅态名由引擎自报，框架不写死 `"waiting"`——否则一个把大厅态
                    // 叫别的名字的新引擎永远匹配不上，每次匹配都开新局。
                    let waiting = engine.phase() == engine.waiting_phase() && !engine.is_finished();
                    drop(engine);
                    if waiting && compatible(&session.setup, &setup) {
                        return Ok(Arc::clone(session));
                    }
                }
            }
        }

        // 3. 新建
        let engine = self.registry.create(game_type, &setup, &self.config)?;
        // 引擎可以把默认值物化进匹配配置；这样第一人省略的参数不会被后来者的
        // 显式值当成“兼容”。只影响匹配，不影响已构造的引擎。
        let setup = engine.normalized_setup().unwrap_or(setup);
        let Some(meta) = self.registry.get(game_type) else {
            return Err(format!("未知游戏类型: {game_type}"));
        };
        let session = Arc::new(Session::new(new_session_id(), meta, engine, setup, now));
        if let Ok(mut map) = self.sessions.write() {
            map.insert(session.id.clone(), Arc::clone(&session));
        }
        Ok(session)
    }
}

/// 参数兼容：请求里出现的每个键，只要已存在的 session 也给了同名键就必须相等。
///
/// 引擎没声明的键（比如它不认识的调参）忽略——与 Python 版一致，
/// 这样新增请求参数不会把老引擎挤出匹配池。
pub(crate) fn compatible(existing: &CreateParams, wanted: &CreateParams) -> bool {
    for (key, value) in &wanted.raw {
        if let Some(current) = existing.raw.get(key)
            && current != value
        {
            return false;
        }
    }
    true
}

pub(crate) fn new_session_id() -> SessionId {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}
