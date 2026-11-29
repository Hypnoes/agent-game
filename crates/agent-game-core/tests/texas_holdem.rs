//! 德州扑克的公开契约：注册信息、公开 API 驱动的一手牌、大厅匹配。
//!
//! 单元测试住在 `src/games/texas_holdem/` 里，能直接读私有字段；这个文件只用
//! `agent-game-server-core` 的公开面，证明外部调用方（服务器、MCP 适配层）拿到
//! 的东西与单元测试里断言的一致。

// 集成测试是独立 crate，clippy 的 `allow-unwrap-in-tests` 管不到它。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Instant;

use agent_game_server_core::games::texas_holdem::{
    Card, TexasHoldemEngine, tools, validate_create_params, validate_create_params_admin,
};
use agent_game_server_core::{
    ActionParams, BoxedEngine, Config, CreateParams, GameEngine, GameManager, GameMeta, PlayerMode,
    PlayerView, Registry,
};
use serde_json::{Value, json};

fn create_params(entries: &[(&str, Value)]) -> CreateParams {
    let mut raw = serde_json::Map::new();
    for (key, value) in entries {
        raw.insert((*key).to_owned(), value.clone());
    }
    CreateParams::new(raw)
}

fn table(player_count: i64) -> CreateParams {
    create_params(&[("player_count", Value::from(player_count))])
}

fn action_params(entries: &[(&str, Value)]) -> ActionParams {
    let mut raw = serde_json::Map::new();
    for (key, value) in entries {
        raw.insert((*key).to_owned(), value.clone());
    }
    ActionParams::new(raw)
}

fn join(engine: &mut dyn GameEngine, name: &str) -> (usize, String) {
    let view = engine
        .handle_action(
            "join",
            action_params(&[("player_name", Value::String(name.to_owned()))]),
        )
        .unwrap();
    (
        usize::try_from(view.private["player_index"].as_u64().unwrap()).unwrap(),
        view.private["player_token"].as_str().unwrap().to_owned(),
    )
}

fn act(
    engine: &mut dyn GameEngine,
    seat: usize,
    token: &str,
    action: &str,
    amount: Option<i64>,
) -> Result<PlayerView, agent_game_server_core::EngineError> {
    let mut params = vec![
        ("player_index", Value::from(seat)),
        ("player_token", Value::String(token.to_owned())),
    ];
    if let Some(amount) = amount {
        params.push(("amount", Value::from(amount)));
    }
    engine.handle_action(action, action_params(&params))
}

fn script(engine: &mut TexasHoldemEngine, holes: [(&str, &str); 2], board: [&str; 5]) {
    let holes = holes
        .into_iter()
        .map(|(first, second)| (Card::parse(first).unwrap(), Card::parse(second).unwrap()))
        .collect();
    let board = board
        .into_iter()
        .map(|text| Card::parse(text).unwrap())
        .collect();
    engine.script_next_hand(holes, board).unwrap();
}

#[test]
fn the_registration_contract_matches_the_framework_expectations() {
    let engine = TexasHoldemEngine::new(&table(2), &Config::default()).unwrap();
    assert_eq!(engine.game_type(), "texas_holdem");
    assert_eq!(engine.player_mode(), PlayerMode::Multi);
    assert_eq!(engine.phase(), "waiting");
    assert_eq!(engine.waiting_phase(), "waiting");
    assert_eq!(engine.finished_states(), &["finished"]);
    assert_eq!(engine.sensitive_keys(), &["hole_cards", "deck", "seed"]);

    let tools = tools();
    assert_eq!(tools.len(), 3);
    let names: Vec<&str> = tools.iter().map(|spec| spec.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "texas_holdem_join",
            "texas_holdem_state",
            "texas_holdem_action"
        ]
    );
}

#[test]
fn a_scripted_hand_settles_through_the_public_api() {
    let mut engine = TexasHoldemEngine::new(&table(2), &Config::default()).unwrap();
    let (alice, alice_token) = join(&mut engine, "Alice");
    // 脚本要在最后一名玩家入座（自动开局）之前排队。
    script(
        &mut engine,
        [("As", "Ad"), ("Ks", "Kd")],
        ["2c", "7h", "9s", "Jd", "3c"],
    );
    let (bob, bob_token) = join(&mut engine, "Bob");
    assert_eq!((alice, bob), (0, 1));
    assert_eq!(engine.phase(), "preflop");

    let public = engine.public_view().to_string();
    assert!(
        !public.contains(&Card::parse("As").unwrap().to_string()),
        "公开视图不能出现底牌: {public}"
    );

    act(&mut engine, alice, &alice_token, "call", None).unwrap();
    act(&mut engine, bob, &bob_token, "check", None).unwrap();
    assert_eq!(engine.board().len(), 3);
    let admin = engine.admin_view();
    assert_eq!(
        admin["hole_cards"],
        json!([
            [
                Card::parse("As").unwrap().to_string(),
                Card::parse("Ad").unwrap().to_string()
            ],
            [
                Card::parse("Ks").unwrap().to_string(),
                Card::parse("Kd").unwrap().to_string()
            ]
        ])
    );
    assert_eq!(admin["deck"].as_array().unwrap().len(), 43);

    for _ in 0..3 {
        act(&mut engine, bob, &bob_token, "check", None).unwrap();
        act(&mut engine, alice, &alice_token, "check", None).unwrap();
    }

    let public = engine.public_view();
    assert_eq!(public["last_hand"]["reason"], "showdown");
    assert_eq!(public["last_hand"]["pots"][0]["amount"], Value::from(4));
    assert_eq!(public["last_hand"]["pots"][0]["winners"], json!([0]));
    assert_eq!(public["last_hand"]["stacks"], json!([202, 198]));
    let showdown = public["last_hand"]["showdown"].to_string();
    assert!(
        showdown.contains(&Card::parse("As").unwrap().to_string()),
        "摊牌必须公开底牌: {showdown}"
    );
    assert!(
        showdown.contains(&Card::parse("Ks").unwrap().to_string()),
        "摊牌必须公开底牌: {showdown}"
    );

    let view = engine.player_view(Some(alice)).unwrap();
    assert_eq!(view.public["last_hand"]["hand_no"], Value::from(1));
    assert!(!view.prompt.is_empty(), "不应为空");
}

fn texas_manager() -> GameManager {
    texas_manager_with_hand_limit(None)
}

fn texas_manager_with_hand_limit(limit: Option<u32>) -> GameManager {
    let mut registry = Registry::new();
    registry.register(
        GameMeta::new("texas_holdem", PlayerMode::Multi, move |params, config| {
            let mut engine = TexasHoldemEngine::new(params, config)?;
            if let Some(limit) = limit {
                engine.set_hands_limit(limit);
            }
            Ok(Box::new(engine) as BoxedEngine)
        })
        .with_display_name("德州扑克")
        .with_tools(tools())
        .with_validator(validate_create_params)
        .with_admin_validator(validate_create_params_admin),
    );
    GameManager::new(registry, Config::default())
}

#[tokio::test]
async fn the_lobby_matches_tables_by_setup_and_reuses_the_token() {
    let manager = texas_manager();
    let now = Instant::now();
    let three_seats = table(3);
    let first = manager
        .create("texas_holdem", three_seats.clone(), now)
        .await
        .unwrap();
    let second = manager
        .create("texas_holdem", three_seats, now)
        .await
        .unwrap();
    assert_eq!(first.id, second.id, "同样的建桌参数必须并进同一张桌子");

    let other = manager.create("texas_holdem", table(2), now).await.unwrap();
    assert_ne!(first.id, other.id, "不同座位数不能同桌");

    let engine = first.engine.lock().await;
    let (seat, token) = {
        let mut guard = engine;
        let view = guard
            .handle_action(
                "join",
                action_params(&[("player_name", Value::String("Alice".to_owned()))]),
            )
            .unwrap();
        (
            view.private["player_index"].as_u64().unwrap(),
            view.private["player_token"].as_str().unwrap().to_owned(),
        )
    };
    assert_eq!(seat, 0);

    let reconnected = manager
        .create(
            "texas_holdem",
            create_params(&[
                ("player_count", Value::from(2)),
                ("player_token", Value::String(token)),
            ]),
            now,
        )
        .await
        .unwrap();
    assert_eq!(
        reconnected.id, first.id,
        "带已有 token 的创建请求必须回到原对局"
    );
}

#[tokio::test]
async fn a_default_table_is_not_joined_by_a_conflicting_stack_bb() {
    let manager = texas_manager();
    let now = Instant::now();
    let default = manager
        .create("texas_holdem", CreateParams::default(), now)
        .await
        .unwrap();
    let conflicting = manager
        .create(
            "texas_holdem",
            create_params(&[("starting_stack_bb", Value::from(20))]),
            now,
        )
        .await
        .unwrap();
    assert_ne!(
        default.id, conflicting.id,
        "第一人省略参数时默认 100BB 必须被物化，20BB 请求不能并进同一桌"
    );

    // 显式写出同一份默认值也必须命中那张默认桌。
    let same = manager
        .create(
            "texas_holdem",
            create_params(&[
                ("player_count", Value::from(2)),
                ("starting_stack_bb", Value::from(100)),
            ]),
            now,
        )
        .await
        .unwrap();
    assert_eq!(same.id, default.id, "显式默认值应与省略参数视为同一桌");

    // 在只有一张默认桌时，完全不传参数的新玩家可以加入它。
    let solo_manager = texas_manager();
    let solo_default = solo_manager
        .create("texas_holdem", CreateParams::default(), now)
        .await
        .unwrap();
    let omitted = solo_manager
        .create("texas_holdem", CreateParams::default(), now)
        .await
        .unwrap();
    assert_eq!(
        omitted.id, solo_default.id,
        "省略参数应作为通配符加入唯一的等待桌"
    );
}

#[tokio::test]
async fn removed_table_parameters_are_rejected_through_the_lobby() {
    let manager = texas_manager();
    let now = Instant::now();
    manager
        .create("texas_holdem", CreateParams::default(), now)
        .await
        .unwrap();

    for (key, value) in [
        ("small_blind", Value::from(10)),
        ("big_blind", Value::from(20)),
        ("starting_stack", Value::from(1000)),
        ("hands_limit", Value::from(50)),
    ] {
        let error = manager
            .create("texas_holdem", create_params(&[(key, value)]), now)
            .await
            .unwrap_err();
        assert!(error.contains(key), "大厅路径必须点名 {key}: {error}");
        assert!(
            error.contains("不再是建桌参数"),
            "大厅路径必须给出迁移提示: {error}"
        );
    }

    // 范围错误同样不能被“并进等待桌”绕过。
    let error = manager
        .create(
            "texas_holdem",
            create_params(&[("starting_stack_bb", Value::from(19))]),
            now,
        )
        .await
        .unwrap_err();
    assert!(error.contains("19"), "大厅路径必须拒绝越界值: {error}");

    let error = manager
        .create(
            "texas_holdem",
            create_params(&[("seed", Value::String("abc".to_owned()))]),
            now,
        )
        .await
        .unwrap_err();
    assert!(error.contains("seed"), "大厅路径必须校验 seed: {error}");

    assert_eq!(manager.len(), 1, "非法请求不能新建或加入对局");
}

#[tokio::test]
async fn non_default_first_player_params_are_materialized() {
    let manager = texas_manager();
    let now = Instant::now();

    // 只显式给座位数：默认 100BB 必须被物化，20BB 请求不能并进这张桌。
    let seats_only = manager
        .create(
            "texas_holdem",
            create_params(&[("player_count", Value::from(3))]),
            now,
        )
        .await
        .unwrap();
    assert_eq!(
        seats_only.setup.get("player_count"),
        Some(&Value::from(3)),
        "显式座位数必须保留"
    );
    assert_eq!(
        seats_only.setup.get("starting_stack_bb"),
        Some(&Value::from(100)),
        "省略的初始筹码必须被物化为默认 100BB"
    );
    let different_stack = manager
        .create(
            "texas_holdem",
            create_params(&[
                ("player_count", Value::from(3)),
                ("starting_stack_bb", Value::from(20)),
            ]),
            now,
        )
        .await
        .unwrap();
    assert_ne!(
        different_stack.id, seats_only.id,
        "显式 20BB 不能并进物化了 100BB 的桌子"
    );

    // 只显式给初始筹码：默认座位数必须被物化。
    let second_manager = texas_manager();
    let stack_only = second_manager
        .create(
            "texas_holdem",
            create_params(&[("starting_stack_bb", Value::from(20))]),
            now,
        )
        .await
        .unwrap();
    assert_eq!(
        stack_only.setup.get("starting_stack_bb"),
        Some(&Value::from(20)),
        "显式初始筹码必须保留"
    );
    assert_eq!(
        stack_only.setup.get("player_count"),
        Some(&Value::from(2)),
        "省略的座位数必须被物化为默认 2"
    );
    let different_seats = second_manager
        .create(
            "texas_holdem",
            create_params(&[
                ("player_count", Value::from(3)),
                ("starting_stack_bb", Value::from(20)),
            ]),
            now,
        )
        .await
        .unwrap();
    assert_ne!(
        different_seats.id, stack_only.id,
        "显式 3 人不能并进物化了 2 人的桌子"
    );
    assert_eq!(
        different_seats.setup.get("player_count"),
        Some(&Value::from(3))
    );
    assert_eq!(
        different_seats.setup.get("starting_stack_bb"),
        Some(&Value::from(20))
    );
}

#[tokio::test]
async fn admin_create_accepts_u64_seed_boundaries() {
    let manager = texas_manager();
    let now = Instant::now();
    for seed in [0_u64, u64::MAX] {
        let session = manager
            .create_admin(
                "texas_holdem",
                create_params(&[("seed", Value::from(seed))]),
                now,
            )
            .await
            .unwrap();
        let engine = session.engine.lock().await;
        assert_eq!(
            engine.admin_view()["seed"],
            Value::String(seed.to_string()),
            "管理建桌必须接受 seed {seed} 并以字符串返回"
        );
    }
}

#[tokio::test]
async fn a_finished_table_is_not_reused_for_matching() {
    let manager = texas_manager_with_hand_limit(Some(1));
    let now = Instant::now();
    let params = create_params(&[("player_count", Value::from(2))]);
    let session = manager
        .create("texas_holdem", params.clone(), now)
        .await
        .unwrap();

    // 直接驱动引擎跑完一手：两名玩家中先行动的一位弃牌，手数上限为 1 直接终局。
    {
        let mut engine = session.engine.lock().await;
        let mut joined = Vec::new();
        for name in ["Alice", "Bob"] {
            let view = engine
                .handle_action(
                    "join",
                    action_params(&[("player_name", Value::String(name.to_owned()))]),
                )
                .unwrap();
            joined.push((
                view.private["player_index"].as_u64().unwrap(),
                view.private["player_token"].as_str().unwrap().to_owned(),
            ));
        }
        assert_eq!(engine.phase(), "preflop");
        let (first, _second) = (&joined[0], &joined[1]);
        engine
            .handle_action(
                "fold",
                action_params(&[
                    ("player_index", Value::from(first.0)),
                    ("player_token", Value::String(first.1.clone())),
                ]),
            )
            .unwrap();
        assert_eq!(engine.phase(), "finished");
    }

    let fresh = manager.create("texas_holdem", params, now).await.unwrap();
    assert_ne!(session.id, fresh.id, "已结束的对局不能再被匹配复用");
}
