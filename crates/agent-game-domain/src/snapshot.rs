//! 对外快照：把框架字段装在信封里，不塞进引擎自己的 JSON。

use serde_json::Value;

use crate::game::TimeoutEvent;
use crate::session::SessionId;
use agent_game_server_infra::profile::PlayerCard;

/// 一次超时结算的结果。
#[derive(Clone, Debug)]
pub struct TimeoutRecord {
    pub session_id: SessionId,
    pub game_type: &'static str,
    pub event: TimeoutEvent,
}

impl TimeoutRecord {
    /// 转成事件 JSON：`{session_id, game_type, type, expired?, loser?}`。
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut object = match self.event.to_json() {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        object.insert(
            "session_id".to_owned(),
            Value::String(self.session_id.clone()),
        );
        object.insert(
            "game_type".to_owned(),
            Value::String(self.game_type.to_owned()),
        );
        Value::Object(object)
    }
}

/// admin 列表里的一行。
#[derive(Clone, Debug)]
pub struct SessionSnapshot {
    pub session_id: SessionId,
    pub game_type: &'static str,
    pub display_name: &'static str,
    pub created_at_ms: u128,
    /// 引擎的 admin 视图（含秘密）。公开出口不会用它。
    pub state: Value,
    /// 座位卡（入场顺序）。单人局为空。
    pub roster: Vec<PlayerCard>,
    /// 引擎自报的座位数；`None` 表示这款游戏没有座位概念。
    pub capacity: Option<usize>,
}

impl SessionSnapshot {
    /// 座位卡数组。
    #[must_use]
    pub fn roster_json(&self) -> Value {
        Value::Array(self.roster.iter().map(PlayerCard::to_json).collect())
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "session_id": self.session_id,
            "game_type": self.game_type,
            "display_name": self.display_name,
            "created_at": self.created_at_ms,
            "state": self.state,
            // 座位卡与座位数是**框架**的事实，不塞进 `state`：它们描述"谁坐在这里"
            // 而不是"牌局怎么样了"，塞进引擎视图会让每个引擎都得抄一遍。
            "roster": self.roster_json(),
            "capacity": self.capacity,
        })
    }
}
