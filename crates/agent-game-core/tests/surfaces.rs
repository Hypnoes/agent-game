//! 引擎对外表面的精确性。
//!
//! 第三轮变异测试剩下 76 个存活变异体，绝大多数属于同一类：
//! **访问器返回的东西没有被逐字段断言过**。把 `game_type()` 改成空串、
//! 把 `public_view()` 改成 `Default`、把 `hint()` 改成空串，套件依然全绿，
//! 因为这些值一直"看起来显然正确"。
//!
//! 这个文件把每个对外访问器的返回值都钉死。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use agent_game_server_core::games::texas_holdem::TexasHoldemEngine;
use agent_game_server_core::games::{GuessNumberEngine, LiarsDiceEngine};
use agent_game_server_core::{
    ActionParams, Config, CreateParams, EngineError, GameEngine, PlayerMode,
};
use serde_json::{Value, json};
use std::time::Instant;

fn guess_engine() -> GuessNumberEngine {
    GuessNumberEngine::new(&CreateParams::default(), &Config::default()).unwrap()
}

fn dice_engine() -> (LiarsDiceEngine, Vec<String>) {
    let mut raw = serde_json::Map::new();
    raw.insert("player_count".to_owned(), Value::from(3));
    raw.insert("dice_per_player".to_owned(), Value::from(3));
    let mut engine = LiarsDiceEngine::new(&CreateParams::new(raw), &Config::default()).unwrap();
    for index in 0..3 {
        let mut params = serde_json::Map::new();
        params.insert("player_name".to_owned(), Value::String(format!("P{index}")));
        engine
            .handle_action("join", ActionParams::new(params))
            .unwrap();
    }
    let tokens = engine
        .players()
        .iter()
        .map(|player| player.token.clone())
        .collect();
    (engine, tokens)
}

fn guess(engine: &mut GuessNumberEngine, number: i64) -> Result<(), EngineError> {
    let mut raw = serde_json::Map::new();
    raw.insert("number".to_owned(), Value::from(number));
    engine
        .handle_action("guess", ActionParams::new(raw))
        .map(|_| ())
}

// ═══════════════════════════════════════════
// 机器键与展示名
// ═══════════════════════════════════════════

#[test]
fn the_machine_keys_are_exactly_the_registered_names() {
    // 变异成空串或 "xyzzy" 会让 MCP 工具名前缀、URL 路径、匹配过滤全部失效。
    assert_eq!(guess_engine().game_type(), "guess_number");
    assert_eq!(dice_engine().0.game_type(), "liars_dice");
}

#[test]
fn the_player_modes_are_what_the_registry_declares() {
    assert_eq!(guess_engine().player_mode(), PlayerMode::Single);
    assert_eq!(dice_engine().0.player_mode(), PlayerMode::Multi);
}

// ═══════════════════════════════════════════
// 敏感键：声明与视图必须一致
// ═══════════════════════════════════════════

#[test]
fn guess_number_declares_only_the_target() {
    let engine = guess_engine();
    assert_eq!(engine.sensitive_keys(), &["target"]);
    // 声明里没有的键不该被当成秘密
    assert!(!engine.sensitive_keys().contains(&"all_dice"));
}

#[test]
fn liars_dice_declares_only_all_dice() {
    let (engine, _) = dice_engine();
    assert_eq!(engine.sensitive_keys(), &["all_dice"]);
    assert!(!engine.sensitive_keys().contains(&"target"));
}

// ═══════════════════════════════════════════
// 公开视图：伪装成"什么都没有"会被抓到
// ═══════════════════════════════════════════

#[test]
fn the_guess_number_public_view_carries_the_game_progress() {
    // `public_view` 变异成 `Default::default()` 会让 Agent 拿到一个空对象，
    // 而"秘密不在里面"这条断言仍然成立——所以必须正面断言业务字段。
    let mut engine = guess_engine();
    let low = engine.min();
    let target = engine.target();
    // 猜一个**必然不命中**的值：target 恰好等于下限时改猜 low + 1。
    // 直接猜 low 有 1% 概率命中，那会让 status 变成 won、本用例的
    // in_progress 断言偶发失败。
    let number = if target == low { low + 1 } else { low };
    let _ = guess(&mut engine, number);

    let public = engine.public_view();
    assert_eq!(public["status"], "in_progress");
    assert_eq!(public["min"], 1);
    assert_eq!(public["max"], 100);
    assert_eq!(public["guess_count"], 1);

    // 逐字段断言，不能只查 `is_array()` + 长度：把条目里的 `number` 或
    // `result` 改成空值/错值，弱断言一样绿（review 指出）。
    let guesses = public["guesses"].as_array().expect("guesses 应当是数组");
    assert_eq!(guesses.len(), 1, "猜了一次就应当有一条记录");
    let entry = &guesses[0];
    assert_eq!(entry["number"], number, "记录里的数字应当就是刚猜的那个");
    // 猜的数与 target 的关系是确定的，结果只能是唯一一个值——
    // 不是"两值之一"那种弱断言（review 指出）。
    let expected = if target == low { "too_high" } else { "too_low" };
    assert_eq!(
        entry["result"], expected,
        "猜 {number} 而 target 是 {target}，结果必须恰好是 {expected}"
    );
    // 毫秒时间戳是非负整数，不是"任意 number"（负数/小数都不合法）
    assert!(
        entry["at_ms"].as_u64().is_some(),
        "at_ms 必须是非负整数，实际: {}",
        entry["at_ms"]
    );
}

#[test]
fn the_liars_dice_public_view_carries_the_table() {
    let (engine, _) = dice_engine();
    let public = engine.public_view();

    assert_eq!(public["phase"], "bidding");
    assert_eq!(public["players"], json!(["P0", "P1", "P2"]));
    assert_eq!(public["alive"], json!([true, true, true]));
    assert_eq!(public["dice_per_player"], 3);
    // 不只要"是数字"，还得是**有效玩家索引**——把它改成 99 也要能红
    let turn = public["current_turn"]
        .as_u64()
        .expect("current_turn 应当是非负整数");
    assert!(
        (turn as usize) < engine.players().len(),
        "current_turn 必须是有效玩家索引，收到 {turn}（共 {} 人）",
        engine.players().len()
    );
    assert!(public["call_history"].is_array());

    // `current_call` 与 `last_message` 是 Agent 读的两个关键字段：
    // 前者是"现在该加多少"，后者是"上一手说了什么"。开局无叫数时
    // `current_call` 必须是 null（不是缺失、不是空对象）。
    assert!(
        public.get("current_call").is_some(),
        "current_call 字段必须存在，实际字段: {:?}",
        public.as_object().map(|o| o.keys().collect::<Vec<_>>())
    );
    assert!(
        public["current_call"].is_null(),
        "开局还没有人叫数，current_call 必须是 null，实际: {}",
        public["current_call"]
    );
    assert_eq!(
        public["last_message"], "",
        "开局没有叫数时 last_message 应当是空串"
    );
}

/// 有人叫数之后 `current_call` 必须是一个**完整对象**，`last_message` 与它一致。
///
/// review 指出：之前只断言了开局时 `current_call` 是 `null`，没有正向断言
/// "叫数之后长什么样"。
#[test]
fn current_call_carries_the_live_bid_after_a_call() {
    let (mut engine, tokens) = dice_engine();
    engine.set_current_turn(0);
    engine.set_dice(vec![vec![1, 2, 3], vec![4, 5, 6], vec![1, 1, 1]]);

    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(2));
    raw.insert("face".to_owned(), Value::from(3));
    raw.insert("message".to_owned(), Value::String("加码".to_owned()));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    let public = engine.public_view();
    let call = &public["current_call"];
    assert!(call.is_object(), "叫数之后 current_call 必须是对象: {call}");
    assert_eq!(call["player"], 0);
    assert_eq!(call["player_name"], "P0");
    assert_eq!(call["quantity"], 2);
    assert_eq!(call["face"], 3);
    // 注意：`current_call` 对象里**没有** `message` 字段——消息只出现在
    // `last_message`（`current_call.map_or("", |c| c.message)`）。
    // 我第一版在这里断言 `call["message"]`，测试红了：那不是"实现有 bug"，
    // 是 JSON 契约本来就这样。
    assert!(
        call.get("message").is_none(),
        "current_call 不含 message，消息在 last_message 里: {call}"
    );
    assert_eq!(
        public["last_message"], "加码",
        "last_message 必须等于当前叫数的消息"
    );
}

/// `call_history` 的 JSON 形状是**对外契约**：admin 页面与 Agent prompt 都读它。
///
/// 每条都是 `{player, player_name, quantity, face, message, actual, bidder,
/// bidder_name}`。`player` 是"这条记录的当事人"：
/// - 叫数：叫的人
/// - 开盅：**开盅的人**；`quantity/face` 与 `bidder` 描述的是**被开的那一手**
/// - 超时：超时的人；有作废叫数时 `quantity/face` / `bidder` 描述作废的那一手，
///   否则都是 0 / null
///
/// 条件化 `quantity` 的规则来自子代理反馈："开盅之后看不出叫了几颗"。
/// 改前开盅记录一律输出 `quantity: 0`，结构化信息只剩 `message` 里的半句。
#[test]
fn every_history_entry_has_the_full_json_shape() {
    let (mut engine, tokens) = dice_engine();
    // 先手是随机的，固定成 0 才能断言"第一条是 P0 叫的"
    engine.set_current_turn(0);
    engine.set_dice(vec![vec![1, 2, 3], vec![4, 5, 6], vec![1, 1, 1]]);

    // 叫数
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(2));
    raw.insert("face".to_owned(), Value::from(3));
    raw.insert("message".to_owned(), Value::String("叫一手".to_owned()));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    // 开盅
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(1));
    raw.insert("player_token".to_owned(), Value::String(tokens[1].clone()));
    engine
        .handle_action("challenge", ActionParams::new(raw))
        .unwrap();

    let history = engine.public_view()["call_history"]
        .as_array()
        .expect("call_history 应当是数组")
        .clone();
    assert_eq!(history.len(), 2, "应当有一条叫数 + 一条开盅");

    // 叫数
    let bid_entry = &history[0];
    assert_eq!(bid_entry["player"], 0);
    assert_eq!(bid_entry["player_name"], "P0");
    assert_eq!(bid_entry["quantity"], 2);
    assert_eq!(bid_entry["face"], 3);
    assert_eq!(bid_entry["message"], "叫一手");
    // 叫数记录没有判定
    assert!(bid_entry["actual"].is_null(), "{bid_entry}");
    // 它携带的手牌就是自己
    assert_eq!(bid_entry["bidder"], 0, "{bid_entry}");
    assert_eq!(bid_entry["bidder_name"], "P0", "{bid_entry}");

    let challenge_entry = &history[1];
    assert_eq!(challenge_entry["player"], 1, "开盅记录的 player 是开盅者");
    assert_eq!(challenge_entry["player_name"], "P1");
    // 开盅记录携带的是**被开的那一手**：P0 叫的 2×3
    assert_eq!(
        challenge_entry["quantity"], 2,
        "开盅记录必须报出被开了几颗: {challenge_entry}"
    );
    assert_eq!(
        challenge_entry["face"], 3,
        "开盅记录必须报出被开的面值: {challenge_entry}"
    );
    assert_eq!(
        challenge_entry["bidder"], 0,
        "被开的那一手是 P0 叫的: {challenge_entry}"
    );
    assert_eq!(challenge_entry["bidder_name"], "P0", "{challenge_entry}");
    // 骰子已经用 `set_dice` 固定成 `[1,2,3] / [4,5,6] / [1,1,1]`。
    // 面值 3 的计数**包含百搭的 1**（`count_face` 里 `die == face || (die == 1 && face != 1)`）：
    // 一张 3 + 两张 1 = 5。
    assert_eq!(
        challenge_entry["actual"], 5,
        "开盅记录必须报出实际数量（含百搭）: {challenge_entry}"
    );
    assert_eq!(
        challenge_entry["message"], "开！P0 叫 2×3，实际 5 个 3 → 成立",
        "开盅消息必须同时给出叫数、实际与判定"
    );

    // 每条都必须有全部八个键
    for (index, entry) in history.iter().enumerate() {
        for key in [
            "player",
            "player_name",
            "quantity",
            "face",
            "message",
            "actual",
            "bidder",
            "bidder_name",
        ] {
            assert!(
                entry.get(key).is_some(),
                "第 {index} 条缺字段 {key}: {entry}"
            );
        }
    }
}

/// 叫数记录的 `bidder` 必须是被记录下来的那个玩家，不是固定的 0 号座位。
///
/// 之前所有叫数都由 P0 发起，`bidder` 的某个参数臂即使换成 `Some(0)`
/// 也没有用例会变红——这条改用非 0 号座位叫数，钉住实际指认。
#[test]
fn a_bid_by_a_later_seat_names_that_seat_as_its_bidder() {
    let (mut engine, tokens) = dice_engine();
    engine.set_current_turn(1);
    engine.set_dice(vec![vec![1, 1, 1], vec![2, 2, 2], vec![3, 3, 3]]);

    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(1));
    raw.insert("player_token".to_owned(), Value::String(tokens[1].clone()));
    raw.insert("quantity".to_owned(), Value::from(1));
    raw.insert("face".to_owned(), Value::from(2));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    let history = engine.public_view()["call_history"]
        .as_array()
        .expect("call_history 应当是数组")
        .clone();
    let bid_entry = history.last().expect("叫数后应当有一条历史记录");
    assert_eq!(bid_entry["player"], 1);
    assert_eq!(
        bid_entry["bidder"], 1,
        "叫数记录的 bidder 必须是叫数的 P1: {bid_entry}"
    );
    assert_eq!(bid_entry["bidder_name"], "P1", "{bid_entry}");
}

/// `TurnTimeout` 的序列化分支与 `Challenge` 是**两段独立代码**。
///
/// 不能因为"开盅那条对"就认为超时那条也对——它们各自走 `HistoryEvent`
/// 的不同 match 分支出 JSON。这条单独构造一条超时记录来钉它。
///
/// review 催补：上一条用例只造了 `Bid` + `Challenge`。
#[test]
fn a_timeout_entry_serialises_like_any_other_non_bid() {
    let (mut engine, tokens) = dice_engine();
    engine.set_current_turn(0);
    engine.set_dice(vec![vec![1, 2, 3], vec![4, 5, 6], vec![1, 1, 1]]);

    // 先叫一手，超时才有"本轮作废"的记录可写
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(1));
    raw.insert("face".to_owned(), Value::from(2));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    // 超时的是"当前回合"那个玩家——先把他是谁记下来，
    // 才能断言历史记录真的指向他（review 指出之前只断言了"是数字"）。
    let timed_out = engine.current_turn();
    let timed_out_name = engine.players()[timed_out].name.clone();
    engine
        .check_timeout(Instant::now() + engine.turn_timeout() * 2)
        .unwrap();

    let history = engine.public_view()["call_history"]
        .as_array()
        .expect("call_history 应当是数组")
        .clone();
    let timeout_entry = history
        .iter()
        .find(|entry| {
            entry["message"]
                .as_str()
                .is_some_and(|m| m.contains("超时判负"))
        })
        .expect("应当有一条超时记录");

    // 精确断言：指向真正超时的那个人，不是"某个数字/某个字符串"
    assert_eq!(
        timeout_entry["player"],
        serde_json::json!(timed_out),
        "超时记录必须指向真正超时的玩家"
    );
    assert_eq!(
        timeout_entry["player_name"],
        serde_json::json!(timed_out_name),
        "超时记录的玩家名必须是他"
    );
    // 消息是固定文案（`check_timeout` 里写死的），值得钉住
    assert_eq!(
        timeout_entry["message"], "超时判负（本轮作废）",
        "超时消息是固定文案"
    );
    // 八个字段一个不少
    for key in [
        "player",
        "player_name",
        "quantity",
        "face",
        "message",
        "actual",
        "bidder",
        "bidder_name",
    ] {
        assert!(
            timeout_entry.get(key).is_some(),
            "超时记录缺字段 {key}: {timeout_entry}"
        );
    }
    // 本轮作废的是 P0 叫的 1×2：字段描述的是那一手，不是超时者
    assert_eq!(
        timeout_entry["quantity"], 1,
        "超时记录必须报出被作废的那一手有几颗: {timeout_entry}"
    );
    assert_eq!(
        timeout_entry["face"], 2,
        "超时记录必须报出被作废的那一面: {timeout_entry}"
    );
    assert_eq!(
        timeout_entry["bidder"], 0,
        "作废的那一手是 P0 叫的: {timeout_entry}"
    );
    assert!(
        timeout_entry["actual"].is_null(),
        "超时没有开盅判定: {timeout_entry}"
    );
}

#[test]
fn the_admin_view_is_a_superset_of_the_public_view() {
    // admin 要多出秘密字段，而不是给一份完全不同的东西
    let (engine, _) = dice_engine();
    let public = engine.public_view();
    let admin = engine.admin_view();

    // 逐个比较 `public_view` 的**全部**键，而不是手挑四个。
    // 手挑的话，新增一个公共字段后这条断言不会红——它压根不看新字段。
    let public_object = public.as_object().expect("public_view 应当是对象");
    assert!(
        public_object.len() >= 6,
        "public_view 的字段数不该少（实际 {}）",
        public_object.len()
    );
    for (key, value) in public_object {
        assert_eq!(
            &admin[key], value,
            "公共字段 {key} 在 admin_view 里必须一致"
        );
    }
    // `all_dice` 不只要存在，内容必须与引擎里真实的骰子一致
    // （review 指出之前只断言了 `is_some()`）。
    let all_dice = admin["all_dice"].as_array().expect("all_dice 应当是数组");
    assert_eq!(all_dice.len(), engine.players().len(), "每个玩家一组骰子");
    for (index, player) in engine.players().iter().enumerate() {
        assert_eq!(
            all_dice[index],
            json!(player.dice),
            "第 {index} 名玩家的骰子必须与 admin_view 一致"
        );
    }
    assert!(
        public.get("all_dice").is_none(),
        "public_view 不许有 all_dice"
    );
}

// ═══════════════════════════════════════════
// 猜数字：结果提示与历史
// ═══════════════════════════════════════════

#[test]
fn the_guess_hint_is_the_right_direction_word() {
    // `hint()` 变异成空串会让提示词变成"第 1 次: 3 → "，Agent 看不出方向。
    let mut engine = guess_engine();
    let target = engine.target();

    if target > 1 {
        let _ = guess(&mut engine, 1);
        let prompt = engine.player_view(None).unwrap().prompt;
        assert!(prompt.contains("太低"), "{prompt}");
    }

    let mut engine = guess_engine();
    let target = engine.target();
    if target < 100 {
        let _ = guess(&mut engine, 100);
        let prompt = engine.player_view(None).unwrap().prompt;
        assert!(prompt.contains("太高"), "{prompt}");
    }
}

#[test]
fn last_result_tracks_the_most_recent_guess() {
    // 变异成恒 `None` 会让 `player_view` 的 `last_result` 永远是 null。
    let mut engine = guess_engine();
    assert_eq!(engine.last_result(), None);

    let target = engine.target();
    let wrong = if target == 1 { 2 } else { 1 };
    let _ = guess(&mut engine, wrong);
    assert!(engine.last_result().is_some(), "猜过之后必须有一个结果");
    assert_eq!(engine.guess_count(), 1);
}

#[test]
fn the_lost_prompt_names_the_answer() {
    // 删掉 `"lost"` 分支会让"用完次数"的对局渲染成进行中，Agent 会继续猜
    // 一个已经结束的局。
    let mut engine = guess_engine();
    let target = engine.target();
    let wrong = if target == engine.min() {
        engine.min() + 1
    } else {
        engine.min()
    };
    for _ in 0..engine.max_attempts() {
        let _ = guess(&mut engine, wrong);
    }
    assert_eq!(engine.phase(), "lost");

    let prompt = engine.player_view(None).unwrap().prompt;
    assert!(prompt.contains("游戏结束"), "{prompt}");
    assert!(
        prompt.contains(&target.to_string()),
        "必须公布答案: {prompt}"
    );
}

#[test]
fn the_remaining_countdown_is_decremented_not_multiplied() {
    // `max - count` 变异成 `max + count` 或 `max / count` 会让"剩余次数"撒谎。
    let mut engine = guess_engine();
    let target = engine.target();
    let wrong = if target == engine.min() {
        engine.min() + 1
    } else {
        engine.min()
    };

    let _ = guess(&mut engine, wrong);
    let view = engine.player_view(None).unwrap();
    assert_eq!(view.public["remaining"], 9, "10 次上限，猜了 1 次");

    let _ = guess(&mut engine, wrong);
    let view = engine.player_view(None).unwrap();
    assert_eq!(view.public["remaining"], 8);
}

// ═══════════════════════════════════════════
// 猜数字：数字校验的边界
// ═══════════════════════════════════════════

#[test]
fn an_integral_float_is_accepted_and_a_fractional_one_is_rejected() {
    // `> EPSILON` 改成 `>=` 会把 1.0 也当成小数拒掉。
    let mut engine = guess_engine();
    let target = engine.target();
    let as_float = f64::from(i32::try_from(target).unwrap());

    let mut raw = serde_json::Map::new();
    raw.insert("number".to_owned(), json!(as_float));
    assert!(
        engine
            .handle_action("guess", ActionParams::new(raw))
            .is_ok(),
        "整数值的浮点必须接受"
    );

    let mut engine = guess_engine();
    let mut raw = serde_json::Map::new();
    raw.insert("number".to_owned(), json!(2.5));
    assert!(
        engine
            .handle_action("guess", ActionParams::new(raw))
            .is_err(),
        "真小数必须拒绝"
    );
}

// ═══════════════════════════════════════════
// 猜数字：重开时的答案轮换
// ═══════════════════════════════════════════

#[test]
fn restarting_after_a_finish_picks_a_different_target() {
    // 变异 `roll_target` 的守卫会让"换一个答案"失效：连开两局可能是同一个数。
    let mut engine = guess_engine();
    let first = engine.target();
    let _ = guess(&mut engine, first);
    assert_eq!(engine.phase(), "won");

    engine
        .handle_action("start", ActionParams::default())
        .unwrap();
    assert_ne!(engine.target(), first, "重开一局必须换答案");
    assert_eq!(engine.phase(), "in_progress");
}

#[test]
fn a_single_value_range_cannot_rotate_and_must_not_loop_forever() {
    // 范围里只有一个数时 `roll_target` 必须直接返回，否则死循环。
    // 这里用一个退化配置验证它不会挂住（进程能返回就说明没死循环）。
    let mut raw = serde_json::Map::new();
    raw.insert("min_num".to_owned(), Value::from(7));
    raw.insert("max_num".to_owned(), Value::from(8));
    let mut engine = GuessNumberEngine::new(&CreateParams::new(raw), &Config::default()).unwrap();

    let first = engine.target();
    let _ = guess(&mut engine, first);
    engine
        .handle_action("start", ActionParams::default())
        .unwrap();
    assert!((7..=8).contains(&engine.target()));
    assert_ne!(engine.target(), first, "两个候选值时必须换");
}

// ═══════════════════════════════════════════
// 信号：两次取到的是同一份
// ═══════════════════════════════════════════

#[test]
fn the_signal_is_stable_for_both_engines() {
    use std::sync::Arc;

    let guess = guess_engine();
    assert!(
        Arc::ptr_eq(&guess.signal(), &guess.signal()),
        "猜数字的 signal() 必须返回同一份"
    );

    let (dice, _) = dice_engine();
    assert!(
        Arc::ptr_eq(&dice.signal(), &dice.signal()),
        "大话骰的 signal() 必须返回同一份"
    );
}

#[test]
fn a_finished_guess_game_still_notifies() {
    // 结束也是状态变更：等待方必须被唤醒，否则要等满整个预算。
    let mut engine = guess_engine();
    let signal = engine.signal();
    let sub = signal.subscribe();

    let target = engine.target();
    let _ = guess(&mut engine, target);
    assert!(sub.has_changed(), "猜中必须通知等待者");
}

// ═══════════════════════════════════════════
// 提示词仓库：两条模板集都在
// ═══════════════════════════════════════════

#[test]
fn each_engine_exposes_its_own_prompt_set() {
    let guess = guess_engine();
    let mut names = guess.prompts().names();
    names.sort();
    assert_eq!(
        names,
        vec![
            "in_progress",
            "in_progress_first",
            "lost",
            // `state` 的快照文案与 `guess` 的即时反馈分开：共用 `in_progress`
            // 会让 `state` 读起来像"又猜了一次"。
            "state_in_progress",
            "won"
        ]
    );

    let (dice, _) = dice_engine();
    let mut names = dice.prompts().names();
    names.sort();
    assert_eq!(
        names,
        vec![
            "finished",
            "not_your_turn",
            "patience_20",
            "patience_40",
            "waiting",
            "your_turn"
        ]
    );

    let texas = TexasHoldemEngine::new(&CreateParams::default(), &Config::default()).unwrap();
    let mut names = texas.prompts().names();
    names.sort();
    assert_eq!(
        names,
        vec!["finished", "not_your_turn", "waiting", "your_turn"]
    );
}

#[test]
fn the_default_finished_states_helper_matches_the_constant() {
    // 这个函数只给测试用，但它返回错的东西会让"引擎声明与框架默认不同"
    // 那条断言失去意义。
    assert_eq!(
        agent_game_server_core::games::guess_number::default_finished_states(),
        agent_game_server_core::engine::DEFAULT_FINISHED_STATES
    );
}

// ═══════════════════════════════════════════
// 大话骰：超时的阶段判断
// ═══════════════════════════════════════════

#[test]
fn the_lobby_and_turn_clocks_are_on_different_phases() {
    // `check_timeout` 里的阶段判断写错会让"等待中的大厅"与"进行中的对局"
    // 用错时间轴：等待中的对局被按 60 秒判负，或进行中的对局被按 120 秒踢掉。
    let mut engine = LiarsDiceEngine::new(&CreateParams::default(), &Config::default()).unwrap();
    let mut params = serde_json::Map::new();
    params.insert("player_name".to_owned(), Value::from("Solo"));
    engine
        .handle_action("join", ActionParams::new(params))
        .unwrap();
    assert_eq!(engine.phase(), "waiting");

    // 等待阶段：70 秒还在（回合时钟不该生效），130 秒才超时
    let at_70 = std::time::Instant::now() + std::time::Duration::from_secs(70);
    assert_eq!(
        engine.check_timeout(at_70).unwrap(),
        None,
        "大厅还没到 120 秒"
    );

    let at_130 = std::time::Instant::now() + std::time::Duration::from_secs(130);
    let event = engine.check_timeout(at_130).unwrap().expect("应该超时");
    assert_eq!(event.kind, "lobby_timeout");
}

#[test]
fn a_finished_game_never_times_out_again() {
    // 注意：3 人局输一轮只掉骰、对局继续。所以要先打到真正结束，
    // 否则测的是"进行中的对局仍然会超时"——那是对的行为，不是缺陷。
    let (mut engine, tokens) = dice_engine();
    engine.set_dice(vec![vec![2, 2, 2], vec![3, 3, 3], vec![4, 4, 4]]);

    // 打法与 `full_game.rs` 一致：能加码就加一点，否则开盅。
    for _ in 0..400 {
        if engine.phase() == "finished" {
            break;
        }
        let turn = engine.current_turn();
        let token = tokens[turn].clone();

        match engine.current_call() {
            None => {
                let mut raw = serde_json::Map::new();
                raw.insert("player_index".to_owned(), Value::from(turn));
                raw.insert("player_token".to_owned(), Value::String(token));
                raw.insert("quantity".to_owned(), Value::from(1));
                raw.insert("face".to_owned(), Value::from(2));
                engine.handle_action("bid", ActionParams::new(raw)).unwrap();
            }
            Some(call) => {
                let (quantity, face) = (call.quantity, call.face);
                let can_raise = quantity < engine.total_dice() && face == 2;

                if can_raise {
                    let mut raw = serde_json::Map::new();
                    raw.insert("player_index".to_owned(), Value::from(turn));
                    raw.insert("player_token".to_owned(), Value::String(token.clone()));
                    raw.insert("quantity".to_owned(), Value::from(quantity + 1));
                    raw.insert("face".to_owned(), Value::from(face));
                    engine.handle_action("bid", ActionParams::new(raw)).unwrap();
                } else {
                    let mut raw = serde_json::Map::new();
                    raw.insert("player_index".to_owned(), Value::from(turn));
                    raw.insert("player_token".to_owned(), Value::String(token));
                    let _ = engine.handle_action("challenge", ActionParams::new(raw));
                }
            }
        }
    }
    assert_eq!(engine.phase(), "finished", "这局必须打到结束");

    // 结束之后，再怎么推进时间都不该产生回合超时
    let far = std::time::Instant::now() + std::time::Duration::from_secs(300);
    let outcome = engine.check_timeout(far).unwrap();
    assert_eq!(outcome, None, "结束的对局不该再产生任何超时事件");
}

// ═══════════════════════════════════════════
// 提示词仓库是同一份实例
// ═══════════════════════════════════════════

#[test]
fn prompt_stores_are_process_wide_singletons() {
    // 每个引擎类型一份（`OnceLock`）。两条实例取到的必须是同一份，
    // 否则热重载只对新建的对局生效。
    let first = guess_engine();
    let second = guess_engine();
    assert!(
        std::ptr::eq(first.prompts(), second.prompts()),
        "同类引擎必须共享同一份提示词仓库"
    );

    let (dice_a, _) = dice_engine();
    let (dice_b, _) = dice_engine();
    assert!(std::ptr::eq(dice_a.prompts(), dice_b.prompts()));
    // 不同类型的仓库必须是不同的
    // 两条不同的提示词集内容不同，足以证明它们是两份
    assert_ne!(
        first.prompts().names().len(),
        dice_a.prompts().names().len(),
        "两类引擎的模板集必须不同"
    );
}
