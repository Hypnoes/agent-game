//! 入口级测试的共享替身：记录传到校验器、setup_conflict 与引擎动作的键。
//!
//! `profile::PROFILE_KEYS` 的过滤有三处入口（REST 的 join 预校验、MCP 的
//! 预校验/新建/已有会话冲突、`GameManager::act`），只测 `GameManager::create`
//! 覆盖不了它们。这个替身在每条入口调用时记下实际收到的键，任何名片字段
//! 漏进去都会让对应断言或校验器直接失败。
#![allow(dead_code)]

use std::sync::{Arc, Mutex, OnceLock};

use agent_game_server_core::profile::PROFILE_KEYS;
use agent_game_server_core::testing::DummyEngine;
use agent_game_server_core::{
    ActionParams, BoxedEngine, ChangeSignal, CreateParams, EngineError, GameEngine, GameMeta,
    PlayerMode, PlayerView, PromptStore, Registry,
};
use serde_json::{Map, Value};

#[derive(Debug, Default)]
pub struct ProbeLog {
    /// 每次自定义引擎工厂收到的实际建桌参数（键的排序列表）。
    pub created: Vec<Vec<String>>,
    /// 每次 `setup_conflict` 收到的实际参数。
    pub conflicts: Vec<Vec<String>>,
    /// 每次 `join` 到达引擎时的动作参数。
    pub actions: Vec<Vec<String>>,
}

static VALIDATOR_SEEN: OnceLock<Mutex<Vec<Vec<String>>>> = OnceLock::new();

fn validator_seen() -> &'static Mutex<Vec<Vec<String>>> {
    VALIDATOR_SEEN.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn reset_validator_seen() {
    validator_seen().lock().unwrap().clear();
}

pub fn take_validator_seen() -> Vec<Vec<String>> {
    std::mem::take(&mut *validator_seen().lock().unwrap())
}

fn keys_of_map(map: &Map<String, Value>) -> Vec<String> {
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort();
    keys
}

fn create_keys(params: &CreateParams) -> Vec<String> {
    keys_of_map(&params.raw)
}

fn action_keys(params: &ActionParams) -> Vec<String> {
    keys_of_map(&params.raw)
}

pub fn leaked_profile_keys(keys: &[String]) -> Vec<&'static str> {
    PROFILE_KEYS
        .iter()
        .copied()
        .filter(|profile_key| keys.iter().any(|key| key == profile_key))
        .collect()
}

/// 断言记录非空并且每条记录都没有任何名片字段。
pub fn assert_profile_free(cases: &[Vec<String>], label: &str) {
    assert!(!cases.is_empty(), "{label} 没有被调用");
    for keys in cases {
        let leaked = leaked_profile_keys(keys);
        assert!(
            leaked.is_empty(),
            "{label} 收到了名片字段 {leaked:?}: {keys:?}"
        );
    }
}

/// 走所有 `PROFILE_KEYS`：当前两项用各自的合法值，将来新增的字段用占位字符串，
/// 让测试不会因为硬编码两个键名而在新增字段时继续全绿。
pub fn profile_params(nickname: &str, avatar: &str) -> Map<String, Value> {
    let mut map = Map::new();
    for key in PROFILE_KEYS {
        let value = match key {
            "nickname" => Value::from(nickname),
            "avatar_svg" => Value::from(avatar),
            _ => Value::from("probe"),
        };
        map.insert((*key).to_owned(), value);
    }
    map
}

/// 校验器没有捕获状态（GameMeta 存的是 fn 指针），所以需要一个进程内日志。
/// 每个使用它的测试文件只安排一个测试用这个替身，并在开始时 reset。
fn record_validator(params: &CreateParams) -> Result<(), String> {
    let keys = create_keys(params);
    let leaked = leaked_profile_keys(&keys);
    validator_seen().lock().unwrap().push(keys);
    if leaked.is_empty() {
        Ok(())
    } else {
        Err(format!("validate_create 收到了名片字段: {leaked:?}"))
    }
}

#[derive(Debug)]
struct ProfileProbeEngine {
    inner: DummyEngine,
    log: Arc<Mutex<ProbeLog>>,
}

impl GameEngine for ProfileProbeEngine {
    fn game_type(&self) -> &'static str {
        self.inner.game_type()
    }

    fn player_mode(&self) -> PlayerMode {
        self.inner.player_mode()
    }

    fn phase(&self) -> &'static str {
        self.inner.phase()
    }

    fn public_view(&self) -> Value {
        self.inner.public_view()
    }

    fn player_view(&self, player_index: Option<usize>) -> Result<PlayerView, EngineError> {
        self.inner.player_view(player_index)
    }

    fn handle_action(
        &mut self,
        action: &str,
        params: ActionParams,
    ) -> Result<PlayerView, EngineError> {
        if action == "join" {
            self.log.lock().unwrap().actions.push(action_keys(&params));
            return Ok(PlayerView::default());
        }
        self.inner.handle_action(action, params)
    }

    fn signal(&self) -> Arc<ChangeSignal> {
        self.inner.signal()
    }

    fn prompts(&self) -> &PromptStore {
        self.inner.prompts()
    }

    fn setup_conflict(&self, params: &CreateParams) -> Option<String> {
        let keys = create_keys(params);
        let leaked = leaked_profile_keys(&keys);
        self.log.lock().unwrap().conflicts.push(keys);
        if leaked.is_empty() {
            None
        } else {
            Some(format!("setup_conflict 收到了名片字段: {leaked:?}"))
        }
    }
}

/// 注册一款名为 `liars_dice` 的探针引擎：工具表仍用真大话骰的（MCP 的
/// `liars_dice_join` 路由依赖它），但工厂、校验器与冲突检查都记录实际参数。
pub fn profile_probe_registry() -> (Registry, Arc<Mutex<ProbeLog>>) {
    reset_validator_seen();
    let log = Arc::new(Mutex::new(ProbeLog::default()));
    let log_for_factory = Arc::clone(&log);
    let mut registry = Registry::new();
    registry.register(
        GameMeta::new("liars_dice", PlayerMode::Multi, move |params, _config| {
            log_for_factory
                .lock()
                .unwrap()
                .created
                .push(create_keys(params));
            let inner = DummyEngine::new("liars_dice")
                .with_player_mode(PlayerMode::Multi)
                .with_phase("waiting")
                .with_waiting_phase("waiting");
            Ok(Box::new(ProfileProbeEngine {
                inner,
                log: Arc::clone(&log_for_factory),
            }) as BoxedEngine)
        })
        .with_display_name("profile probe")
        .with_validator(record_validator)
        .with_tools(agent_game_server_core::games::liars_dice::tools()),
    );
    (registry, log)
}
