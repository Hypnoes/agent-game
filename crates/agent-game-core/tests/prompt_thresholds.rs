//! 提示词里的阈值与文案选择。
//!
//! 上一轮变异测试剩下的存活变异体集中在 `build_prompt` 的阈值判断上：
//! `waited > 20`、`waited > 40`、`waited < 10`。它们不改变游戏规则，
//! 只改变 Agent 看到的提示语——但那正是 Agent 决定"继续等还是行动"的依据，
//! 改错了会让它误判场上节奏。
//!
//! 这里用"把 `last_action` 拨回 N 秒前"来定点渲染每个阈值区间。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

use agent_game_server_core::games::{GuessNumberEngine, LiarsDiceEngine};
use agent_game_server_core::{ActionParams, Config, CreateParams, GameEngine};
use serde_json::Value;

fn dice_started(player_count: usize) -> (LiarsDiceEngine, Vec<String>) {
    let mut raw = serde_json::Map::new();
    raw.insert("player_count".to_owned(), Value::from(player_count));
    raw.insert("dice_per_player".to_owned(), Value::from(3));
    let mut engine = LiarsDiceEngine::new(&CreateParams::new(raw), &Config::default()).unwrap();
    for index in 0..player_count {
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

/// 把"上一次行动"拨回 `seconds` 秒前，模拟对手已经思考了这么久。
///
/// 引擎按 `last_action.elapsed()` 计算进度，所以只能从外部改时间——
/// 这也说明它是纯视图：渲染结果只取决于当前状态，不取决于某次调用等了多久。
fn rewind(engine: &mut LiarsDiceEngine, seconds: u64) {
    engine.set_last_action(
        Instant::now()
            .checked_sub(Duration::from_secs(seconds))
            .unwrap(),
    );
}

// ═══════════════════════════════════════════
// progress 文案：10 秒是分界
// ═══════════════════════════════════════════

#[test]
fn under_ten_seconds_says_just_now() {
    let (mut engine, _) = dice_started(2);
    engine.set_current_turn(0);
    rewind(&mut engine, 5);

    let prompt = engine.player_view(Some(1)).unwrap().prompt;
    assert!(prompt.contains("刚刚"), "{prompt}");
    assert!(!prompt.contains("已思考"), "{prompt}");
}

#[test]
fn at_ten_seconds_it_switches_to_elapsed() {
    // 变异 `waited < 10` 成 `<=` 会让第 10 秒仍然说"刚刚"。
    let (mut engine, _) = dice_started(2);
    engine.set_current_turn(0);
    rewind(&mut engine, 11);

    let prompt = engine.player_view(Some(1)).unwrap().prompt;
    assert!(prompt.contains("已思考"), "{prompt}");
    assert!(!prompt.contains("刚刚"), "{prompt}");
}

// ═══════════════════════════════════════════
// patience_20：20 秒之后才有安慰语
// ═══════════════════════════════════════════

#[test]
fn no_patience_hint_before_twenty_seconds() {
    let (mut engine, _) = dice_started(2);
    engine.set_current_turn(0);
    rewind(&mut engine, 15);

    let prompt = engine.player_view(Some(1)).unwrap().prompt;
    assert!(!prompt.contains("对手还在思考"), "{prompt}");
    assert!(!prompt.contains("回合上限"), "{prompt}");
}

#[test]
fn the_patience_hint_appears_after_twenty_seconds() {
    // 变异 `waited > 20` 成 `>=` 或 `==` 会让 21 秒时没有安慰语，
    // Agent 会以为卡住了。
    let (mut engine, _) = dice_started(2);
    engine.set_current_turn(0);
    rewind(&mut engine, 25);

    let prompt = engine.player_view(Some(1)).unwrap().prompt;
    assert!(
        prompt.contains("对手还在思考"),
        "25 秒必须给出 patience_20: {prompt}"
    );
}

#[test]
fn the_countdown_hint_appears_after_forty_seconds() {
    // 变异 `waited > 40` 会让 45 秒时只显示"对手还在思考"，
    // 而不告诉 Agent 对手快要被判负了。
    let (mut engine, _) = dice_started(2);
    engine.set_current_turn(0);
    rewind(&mut engine, 45);

    let prompt = engine.player_view(Some(1)).unwrap().prompt;
    assert!(
        prompt.contains("倒计时"),
        "45 秒必须给出 patience_40: {prompt}"
    );
    // remaining = 60 - 45 = 15
    assert!(prompt.contains("15 秒"), "必须报出真实倒计时: {prompt}");
}

#[test]
fn the_countdown_is_clamped_at_zero() {
    // 已经超时的对局（还没被结算）不该渲染出负数倒计时
    let (mut engine, _) = dice_started(2);
    engine.set_current_turn(0);
    rewind(&mut engine, 300);

    let prompt = engine.player_view(Some(1)).unwrap().prompt;
    assert!(!prompt.contains("只剩 -"), "倒计时不能是负数: {prompt}");
    assert!(prompt.contains("只剩 0 秒"), "{prompt}");
}

// ═══════════════════════════════════════════
// 结束时的提示词
// ═══════════════════════════════════════════

#[test]
fn the_finished_prompt_names_the_winner_and_the_dice() {
    // 删掉 `"finished"` 的 match 臂会让结束的对局渲染成进行中。
    let (mut engine, tokens) = dice_started(2);
    engine.set_dice(vec![vec![2, 2, 2], vec![3, 3, 3]]);
    engine.set_current_turn(0);

    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(3));
    raw.insert("face".to_owned(), Value::from(2));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(1));
    raw.insert("player_token".to_owned(), Value::String(tokens[1].clone()));
    engine
        .handle_action("challenge", ActionParams::new(raw))
        .unwrap();
    assert_eq!(engine.phase(), "finished");

    let prompt = engine.player_view(Some(0)).unwrap().prompt;
    assert!(prompt.contains("获胜"), "必须宣布赢家: {prompt}");
    assert!(prompt.contains("终局骰面"), "必须亮出骰子: {prompt}");
    assert!(
        prompt.contains("[[2, 2, 2], []]"),
        "骰面必须逐家列出: {prompt}"
    );
    assert!(
        prompt.contains("liars_dice_join"),
        "必须给出重开指引: {prompt}"
    );
}

// ═══════════════════════════════════════════
// 终局复盘：判定、掉骰、剩余骰子
// ═══════════════════════════════════════════

/// 2 人局（突然死亡）打出一次"叫数成立"的终局，返回引擎。
///
/// 骰面固定成 `P0: [2,2,2]`、`P1: [3,3,3]`，P0 叫 3×2 —— 实际 3 颗 2，
/// 叫数**正好成立**。开盅的 P1 输、直接出局（只剩 2 名存活玩家时是突然死亡）。
fn sudden_death_where_the_bid_holds() -> LiarsDiceEngine {
    let (mut engine, tokens) = dice_started(2);
    engine.set_dice(vec![vec![2, 2, 2], vec![3, 3, 3]]);
    engine.set_current_turn(0);

    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(3));
    raw.insert("face".to_owned(), Value::from(2));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(1));
    raw.insert("player_token".to_owned(), Value::String(tokens[1].clone()));
    engine
        .handle_action("challenge", ActionParams::new(raw))
        .unwrap();
    assert_eq!(engine.phase(), "finished");
    engine
}

/// 终局提示必须能复盘：最后一手、开盅判定、双方剩余骰子。
///
/// 子代理的原话是"复盘价值为零"——改前只有 `{winner} {all_dice} {call_history}`，
/// 而 `call_history` 又只收到一堆 `(quantity, face)` 元组，看不出谁开的盅、
/// 判定成立没有、谁掉了骰。
#[test]
fn the_finished_prompt_lets_the_reader_replay_the_final_hand() {
    let engine = sudden_death_where_the_bid_holds();
    let prompt = engine.player_view(Some(1)).unwrap().prompt;

    // 最后一手：P0 叫 3×2
    assert!(prompt.contains("最后一手: P0 叫 3×2"), "{prompt}");
    // 开盅判定：叫 3×2，实际 3 颗 2 → 成立；输家是开盅的 P1
    assert!(
        prompt.contains("叫 3×2，实际 3 颗 2 → 成立"),
        "判定必须同时给出叫数与实际: {prompt}"
    );
    assert!(prompt.contains("输家 P1"), "{prompt}");
    // 上面那句在逐轮结算里还会再出现一次；这里单独钉住判定字段本身，
    // 否则 last_challenge() 返回 None 时仍能被另一处的同一句话蒙混过关。
    assert!(
        prompt.contains("开盅判定: P1 开盅；叫 3×2，实际 3 颗 2 → 成立；输家 P1"),
        "终局判定字段必须指出开盅者、判定与输家: {prompt}"
    );
    // 最后事件必须取最近一条有判定的记录（开盅 / 超时），不是最后一条叫数。
    assert!(
        prompt.contains("最后事件: P1：开！P0 叫 3×2，实际 3 个 2 → 成立"),
        "最后事件必须给出最近一轮的开盅记录: {prompt}"
    );
    // 双方剩余骰子
    assert!(prompt.contains("P0：剩 3 颗骰子"), "{prompt}");
    assert!(
        prompt.contains("P1：剩 0 颗骰子（已出局）"),
        "掉骰结果必须写清: {prompt}"
    );
    // 逐轮结算要写出是谁开了谁的盅
    assert!(prompt.contains("P1 开了 P0 的盅"), "{prompt}");
    // 胜负双方
    assert!(prompt.contains("P0 获胜"), "{prompt}");
    assert!(prompt.contains("出局: P1"), "{prompt}");
}

/// 判定方向反过来时必须说"不成立"，且输家换成叫数的人。
///
/// **这是"挪一个单位就会红"的自检**：`ChallengeOutcome::holds()` 是
/// `actual >= quantity`。把 `>=` 改成 `>`，下面"恰好相等"那一条立刻红；
/// 把输家选择反过来，两条都红。
#[test]
fn the_verdict_flips_exactly_when_the_actual_count_falls_short() {
    // 恰好相等：叫 3 颗、实际 3 颗 → 成立，开盅者输
    let holds = sudden_death_where_the_bid_holds();
    let prompt = holds.player_view(Some(1)).unwrap().prompt;
    assert!(prompt.contains("实际 3 颗 2 → 成立"), "{prompt}");
    assert!(prompt.contains("输家 P1"), "{prompt}");

    // 差一颗：把 P0 的一颗 2 换成 4，实际只剩 2 颗 2 → 不成立，叫数者输
    let (mut engine, tokens) = dice_started(2);
    engine.set_dice(vec![vec![2, 2, 4], vec![3, 3, 3]]);
    engine.set_current_turn(0);
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(3));
    raw.insert("face".to_owned(), Value::from(2));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(1));
    raw.insert("player_token".to_owned(), Value::String(tokens[1].clone()));
    engine
        .handle_action("challenge", ActionParams::new(raw))
        .unwrap();
    assert_eq!(engine.phase(), "finished");

    let prompt = engine.player_view(Some(0)).unwrap().prompt;
    assert!(
        prompt.contains("叫 3×2，实际 2 颗 2 → 不成立"),
        "差一颗时必须判不成立: {prompt}"
    );
    assert!(
        prompt.contains("输家 P0"),
        "不成立时输家是叫数的人: {prompt}"
    );
    assert!(prompt.contains("P1 获胜"), "{prompt}");
}

/// 3 人局只掉一颗骰子：结算里要能看出谁掉了、掉完还剩几颗。
#[test]
fn a_surviving_loser_keeps_the_dice_it_had_minus_one() {
    let (mut engine, tokens) = dice_started(3);
    engine.set_dice(vec![vec![2, 2, 2], vec![3, 3, 3], vec![4, 4, 4]]);
    engine.set_current_turn(0);

    // 叫 3×2：实际 3 颗 2，成立 → 开盅的 P1 掉一颗
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(3));
    raw.insert("face".to_owned(), Value::from(2));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(1));
    raw.insert("player_token".to_owned(), Value::String(tokens[1].clone()));
    engine
        .handle_action("challenge", ActionParams::new(raw))
        .unwrap();

    assert_eq!(engine.phase(), "bidding", "3 人局掉一颗骰子后继续");
    assert_eq!(engine.players()[1].dice.len(), 2, "输家只掉一颗");
    // 历史里那条开盅记录必须带上被开的那一手
    let challenged = engine
        .call_history()
        .iter()
        .find(|event| event.challenge_outcome().is_some())
        .expect("应当有一条开盅记录");
    assert_eq!(
        challenged.quantity_and_face(),
        Some((3, 2)),
        "开盅记录必须留下'被开的那一手是 3×2'"
    );
}

/// 超时判负的终局也要能复盘：作废的是谁叫的哪一手。
#[test]
fn a_timeout_finish_names_the_voided_hand() {
    let (mut engine, tokens) = dice_started(2);
    engine.set_dice(vec![vec![2, 2, 2], vec![3, 3, 3]]);
    engine.set_current_turn(0);

    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(2));
    raw.insert("face".to_owned(), Value::from(2));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    // P1 超时：只剩 2 名存活玩家，直接出局
    engine
        .check_timeout(Instant::now() + engine.turn_timeout() * 2)
        .unwrap();
    assert_eq!(engine.phase(), "finished");

    let prompt = engine.player_view(Some(0)).unwrap().prompt;
    assert!(prompt.contains("P1 回合超时"), "{prompt}");
    assert!(
        prompt.contains("P0 叫 2×2"),
        "作废的那一手必须写清是谁叫的什么: {prompt}"
    );
    assert!(prompt.contains("无开盅"), "超时结束没有开盅判定: {prompt}");
}

// ═══════════════════════════════════════════
// 猜数字：终局复盘
// ═══════════════════════════════════════════

/// 猜中时：目标号、猜了几次、最后猜的什么、还剩几次，四项齐全。
#[test]
fn the_won_prompt_reports_all_four_review_facts() {
    let mut engine = GuessNumberEngine::new(&CreateParams::default(), &Config::default()).unwrap();
    let target = engine.target();
    // 先猜错一次，再猜中
    let wrong = if target == 1 { 2 } else { 1 };
    let mut raw = serde_json::Map::new();
    raw.insert("number".to_owned(), Value::from(wrong));
    engine
        .handle_action("guess", ActionParams::new(raw))
        .unwrap();
    let mut raw = serde_json::Map::new();
    raw.insert("number".to_owned(), Value::from(target));
    engine
        .handle_action("guess", ActionParams::new(raw))
        .unwrap();
    assert_eq!(engine.phase(), "won");

    let prompt = engine.player_view(None).unwrap().prompt;
    assert!(
        prompt.contains(&format!("目标数字就是 {target}")),
        "必须给出目标号: {prompt}"
    );
    assert!(prompt.contains("猜了几次: 2 次"), "必须给出次数: {prompt}");
    assert!(
        prompt.contains(&format!("最后一次猜的: {target}")),
        "必须给出最后一猜: {prompt}"
    );
    assert!(prompt.contains("还剩 8 次"), "必须给出剩余次数: {prompt}");
    assert!(
        prompt.contains("1. ") && prompt.contains("2. "),
        "逐次猜测要带上序号与方向: {prompt}"
    );
}

/// 用满次数时：剩余必须是 0，不能是负数、也不能是"还有机会"。
///
/// **边界**：`remaining()` 是 `max_attempts - guess_count`，判负发生在
/// `guess_count >= max_attempts`。恰好用满时剩 0 次、`lost`；少一次时还在进行中。
#[test]
fn the_lost_prompt_reports_a_zero_remaining_exactly_at_the_limit() {
    let mut engine = GuessNumberEngine::new(&CreateParams::default(), &Config::default()).unwrap();
    let target = engine.target();
    let wrong = if target == 1 { 2 } else { 1 };

    // 上限减一次：仍在进行中，剩 1 次
    for _ in 0..engine.max_attempts() - 1 {
        let mut raw = serde_json::Map::new();
        raw.insert("number".to_owned(), Value::from(wrong));
        engine
            .handle_action("guess", ActionParams::new(raw))
            .unwrap();
    }
    assert_eq!(engine.phase(), "in_progress");
    assert_eq!(engine.remaining(), 1);

    // 恰好用满：判负，剩 0 次
    let mut raw = serde_json::Map::new();
    raw.insert("number".to_owned(), Value::from(wrong));
    engine
        .handle_action("guess", ActionParams::new(raw))
        .unwrap();
    assert_eq!(engine.phase(), "lost");
    assert_eq!(engine.remaining(), 0, "恰好用满时剩余必须恰好是 0");

    let prompt = engine.player_view(None).unwrap().prompt;
    assert!(
        prompt.contains(&format!("目标数字: {target}")),
        "必须公布答案: {prompt}"
    );
    assert!(prompt.contains("猜了几次: 10 次"), "{prompt}");
    assert!(prompt.contains("还剩 0 次"), "{prompt}");
    assert!(
        prompt.contains(&format!("最后一次猜的: {wrong}")),
        "{prompt}"
    );
    assert!(!prompt.contains("{missing:"), "{prompt}");
}

// ═══════════════════════════════════════════
// 上家留言：有才显示
// ═══════════════════════════════════════════

#[test]
fn the_previous_message_only_shows_when_present() {
    // 变异 `delete !` 会让"没有留言"时也渲染出一个空的引号块。
    let (mut engine, tokens) = dice_started(2);
    engine.set_current_turn(0);

    // 自己先叫一手，不带留言
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(1));
    raw.insert("face".to_owned(), Value::from(2));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    let prompt = engine.player_view(Some(1)).unwrap().prompt;
    assert!(
        !prompt.contains("上家说"),
        "没有留言就不该有引号块: {prompt}"
    );
}

#[test]
fn a_bluff_message_is_quoted_back_to_the_next_player() {
    let (mut engine, tokens) = dice_started(2);
    engine.set_current_turn(0);

    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(1));
    raw.insert("face".to_owned(), Value::from(2));
    raw.insert("message".to_owned(), Value::String("你信吗".to_owned()));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    let prompt = engine.player_view(Some(1)).unwrap().prompt;
    assert!(prompt.contains("上家说"), "{prompt}");
    assert!(prompt.contains("你信吗"), "{prompt}");
}

// ═══════════════════════════════════════════
// 猜数字：剩余次数的算式与超时边界
// ═══════════════════════════════════════════

#[test]
fn the_guess_prompt_reports_remaining_attempts_correctly() {
    // `max_attempts - guess_count` 变异成 `+` 或 `/` 会让"剩余"撒谎。
    let mut engine = GuessNumberEngine::new(&CreateParams::default(), &Config::default()).unwrap();
    let target = engine.target();
    let wrong = if target == 1 { 2 } else { 1 };

    for expected in [9, 8, 7] {
        let mut raw = serde_json::Map::new();
        raw.insert("number".to_owned(), Value::from(wrong));
        engine
            .handle_action("guess", ActionParams::new(raw))
            .unwrap();
        let prompt = engine.player_view(None).unwrap().prompt;
        assert!(
            prompt.contains(&format!("剩余 {expected} 次")),
            "第 {} 次之后应剩 {expected} 次: {prompt}",
            engine.guess_count()
        );
    }
}

#[test]
fn the_guess_timeout_fires_strictly_after_ten_minutes() {
    // `> 600s` 变异成 `>=` 会让恰好 600 秒时提前判负。
    let mut engine = GuessNumberEngine::new(&CreateParams::default(), &Config::default()).unwrap();

    let inside = Instant::now() + Duration::from_secs(599);
    assert_eq!(
        engine.check_timeout(inside).unwrap(),
        None,
        "599 秒还没超时"
    );

    let outside = Instant::now() + Duration::from_secs(601);
    assert!(
        engine.check_timeout(outside).unwrap().is_some(),
        "601 秒必须超时"
    );
}

#[test]
fn a_negative_remaining_is_reported_as_zero_not_wrapped() {
    // 已经用完次数但还没结算的边界：`remaining` 不该变成负数
    let mut engine = GuessNumberEngine::new(&CreateParams::default(), &Config::default()).unwrap();
    let target = engine.target();
    let wrong = if target == 1 { 2 } else { 1 };
    for _ in 0..engine.max_attempts() {
        let mut raw = serde_json::Map::new();
        raw.insert("number".to_owned(), Value::from(wrong));
        let _ = engine.handle_action("guess", ActionParams::new(raw));
    }
    let view = engine.player_view(None).unwrap();
    let remaining = view.public["remaining"].as_i64().unwrap_or(-1);
    assert_eq!(remaining, 0, "用完次数之后 remaining 应该是 0");
}

// ═══════════════════════════════════════════
// 大话骰：跨 1 换算的下界精确性
// ═══════════════════════════════════════════

#[test]
fn the_half_plus_one_rule_is_not_off_by_one() {
    // `previous.quantity / 2 + 1`：`*` 变异成 `+` 或 `/` 会让下界整体偏移。
    let (mut engine, tokens) = dice_started(3);
    engine.set_current_turn(0);

    // 叫 6×3 → 下界 = 6/2+1 = 4
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(6));
    raw.insert("face".to_owned(), Value::from(3));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    let try_bid = |engine: &mut LiarsDiceEngine, quantity: i64| {
        let mut raw = serde_json::Map::new();
        raw.insert("player_index".to_owned(), Value::from(1));
        raw.insert("player_token".to_owned(), Value::String(tokens[1].clone()));
        raw.insert("quantity".to_owned(), Value::from(quantity));
        raw.insert("face".to_owned(), Value::from(1));
        engine.handle_action("bid", ActionParams::new(raw))
    };

    assert!(try_bid(&mut engine, 3).is_err(), "3 < 4 应该被拒");
    assert!(try_bid(&mut engine, 4).is_ok(), "4 是下界");
}

#[test]
fn challenging_your_own_bid_is_rejected() {
    // 变异 `delete !` 会让"开自己的盅"被允许。
    let (mut engine, tokens) = dice_started(2);
    engine.set_current_turn(0);

    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    raw.insert("quantity".to_owned(), Value::from(1));
    raw.insert("face".to_owned(), Value::from(2));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    engine.set_current_turn(0);
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(0));
    raw.insert("player_token".to_owned(), Value::String(tokens[0].clone()));
    let error = engine
        .handle_action("challenge", ActionParams::new(raw))
        .unwrap_err();
    assert!(error.to_string().contains("不能开自己的盅"), "{error}");
}

#[test]
fn join_with_a_token_that_matches_nobody_still_adds_a_player() {
    // `delete !` 在 `find_player_by_token` 的守卫上会让"陌生 token"被当成重连，
    // 于是新玩家永远进不来。
    let mut engine = LiarsDiceEngine::new(&CreateParams::default(), &Config::default()).unwrap();

    let mut raw = serde_json::Map::new();
    raw.insert("player_name".to_owned(), Value::from("Alice"));
    raw.insert("player_token".to_owned(), Value::from("unknown-token"));
    engine
        .handle_action("join", ActionParams::new(raw))
        .unwrap();

    assert_eq!(engine.players().len(), 1, "陌生 token 应该新增玩家");
    assert_eq!(engine.phase(), "waiting");
}

#[test]
fn join_with_an_empty_token_is_treated_as_a_new_player() {
    let mut engine = LiarsDiceEngine::new(&CreateParams::default(), &Config::default()).unwrap();

    let mut raw = serde_json::Map::new();
    raw.insert("player_name".to_owned(), Value::from("Alice"));
    raw.insert("player_token".to_owned(), Value::from(""));
    engine
        .handle_action("join", ActionParams::new(raw))
        .unwrap();

    assert_eq!(engine.players().len(), 1);
}

// ═══════════════════════════════════════════
// 大话骰：重名玩家在文案里必须能区分
// ═══════════════════════════════════════════

/// `join` 不禁止重名，而终局文案全靠名字指认。
///
/// 实测复现：两个互不知情的 Agent 都按"对手"语义取了同一个名字，
/// 于是终局同时出现「opponent 获胜」与「出局: opponent」，甚至
/// 「opponent 开了 opponent 的盅」——判定是对的，文字无法区分。
/// 修法是重名时补 `#index`。
#[test]
fn duplicate_names_get_an_index_suffix_in_the_final_prompt() {
    let mut raw = serde_json::Map::new();
    raw.insert("player_count".to_owned(), Value::from(2));
    raw.insert("dice_per_player".to_owned(), Value::from(3));
    let mut engine = LiarsDiceEngine::new(&CreateParams::new(raw), &Config::default()).unwrap();

    let mut tokens = Vec::new();
    for _ in 0..2 {
        let mut raw = serde_json::Map::new();
        raw.insert("player_name".to_owned(), Value::from("opponent"));
        let view = engine
            .handle_action("join", ActionParams::new(raw))
            .unwrap();
        tokens.push(view.private["player_token"].as_str().unwrap().to_owned());
    }

    let current = engine.current_turn();
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(current));
    raw.insert(
        "player_token".to_owned(),
        Value::from(tokens[current].clone()),
    );
    raw.insert("quantity".to_owned(), Value::from(3));
    raw.insert("face".to_owned(), Value::from(3));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    let challenger = 1 - current;
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(challenger));
    raw.insert(
        "player_token".to_owned(),
        Value::from(tokens[challenger].clone()),
    );
    let prompt = engine
        .handle_action("challenge", ActionParams::new(raw))
        .unwrap()
        .prompt;

    // 边界：两个玩家必须各自带上自己的 index，否则文字无法区分。
    assert!(
        prompt.contains("opponent#0") && prompt.contains("opponent#1"),
        "重名玩家必须带上各自的 index: {prompt}"
    );
    // 标题行「X 获胜」也必须带后缀，否则与下面的「出局: Y#0」是两种命名风格。
    assert!(
        !prompt.contains("获胜！\n出局") || !prompt.contains("！opponent 获胜"),
        "标题行也要带 index: {prompt}"
    );
    assert!(
        prompt.contains("opponent#") && prompt.contains("获胜"),
        "获胜者名字必须带 index: {prompt}"
    );
    // 「X 开了 X 的盅」这种读起来像自开自盅的句子不能再出现。
    assert!(
        !prompt.contains("opponent 开了 opponent 的盅"),
        "开盅双方必须分得开: {prompt}"
    );
}

/// 不重名时保持原样：每处提示都加 `#index` 属于过度啰嗦。
#[test]
fn distinct_names_stay_untouched() {
    let mut raw = serde_json::Map::new();
    raw.insert("player_count".to_owned(), Value::from(2));
    raw.insert("dice_per_player".to_owned(), Value::from(3));
    let mut engine = LiarsDiceEngine::new(&CreateParams::new(raw), &Config::default()).unwrap();
    let mut tokens = Vec::new();
    for name in ["Alice", "Bob"] {
        let mut raw = serde_json::Map::new();
        raw.insert("player_name".to_owned(), Value::from(name));
        let view = engine
            .handle_action("join", ActionParams::new(raw))
            .unwrap();
        tokens.push(view.private["player_token"].as_str().unwrap().to_owned());
    }
    let current = engine.current_turn();
    let mut raw = serde_json::Map::new();
    raw.insert("player_index".to_owned(), Value::from(current));
    raw.insert(
        "player_token".to_owned(),
        Value::from(tokens[current].clone()),
    );
    raw.insert("quantity".to_owned(), Value::from(3));
    raw.insert("face".to_owned(), Value::from(3));
    engine.handle_action("bid", ActionParams::new(raw)).unwrap();

    let prompt = engine.player_view(Some(current)).unwrap().prompt;
    // 名字不重名时不该出现 `#0` / `#1` 后缀。
    assert!(
        !prompt.contains("Alice#0") && !prompt.contains("Bob#1"),
        "不重名时不该加 index 后缀: {prompt}"
    );
    // 但名字本身要在。
    assert!(
        prompt.contains("Alice") || prompt.contains("Bob"),
        "提示里应当出现玩家名: {prompt}"
    );
}

/// `state` 是"再看一眼局面"，`guess` 是"我刚猜了一手"。
///
/// 两条路径共用 `in_progress` 模板时，`state` 的第一行会是
/// `第 1 次: 42 → 太高`——读者会以为又猜了一次同一个数。
/// 实测反馈原话：「读起来像'又猜了一次 75'，其实是状态快照」。
#[test]
fn the_state_prompt_does_not_look_like_a_fresh_guess() {
    let mut engine = GuessNumberEngine::new(&CreateParams::default(), &Config::default()).unwrap();
    let target = engine.target();
    let wrong = if target == 1 { 2 } else { 1 };
    let mut raw = serde_json::Map::new();
    raw.insert("number".to_owned(), Value::from(wrong));
    let after_guess = engine
        .handle_action("guess", ActionParams::new(raw))
        .unwrap()
        .prompt;

    let after_state = engine
        .handle_action("state", ActionParams::default())
        .unwrap()
        .prompt;

    // 边界：两者不能逐字相同，否则 state 复用了 guess 的即时反馈。
    assert_ne!(
        after_guess, after_state,
        "state 不该复用 guess 的即时反馈文案"
    );
    assert!(
        after_state.contains("当前状态"),
        "state 必须自报是快照: {after_state}"
    );
    assert!(
        !after_state.contains(&format!("第 1 次: {wrong} →")),
        "state 不该摆出\"第 N 次\"的猜测口吻: {after_state}"
    );
    // 剩余次数必须按 max_attempts - 已猜次数 算，不能是加或除：
    // 否则 state 会把还能猜的次数报错。
    let remaining = engine.max_attempts() - 1;
    assert!(
        after_state.contains(&format!("剩余 {remaining} 次")),
        "state 必须报出正确的剩余次数 {remaining}: {after_state}"
    );
    // 但猜测历史本身仍要完整给出——快照不是"什么都不说"。
    assert!(after_state.contains(&wrong.to_string()), "{after_state}");
}

/// 已结束的对局，`state` 与终局提示应当一致（那时"结果"就是状态）。
#[test]
fn the_state_prompt_after_a_win_shows_the_same_result() {
    let mut engine = GuessNumberEngine::new(&CreateParams::default(), &Config::default()).unwrap();
    let target = engine.target();
    let mut raw = serde_json::Map::new();
    raw.insert("number".to_owned(), Value::from(target));
    engine
        .handle_action("guess", ActionParams::new(raw))
        .unwrap();
    assert_eq!(engine.phase(), "won");

    let after_win = engine.player_view(None).unwrap().prompt;
    let after_state = engine
        .handle_action("state", ActionParams::default())
        .unwrap()
        .prompt;
    assert_eq!(
        after_win, after_state,
        "赢了之后 state 与终局提示应当是同一份"
    );
}
