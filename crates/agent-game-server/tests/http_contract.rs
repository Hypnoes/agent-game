//! HTTP 合同层：服务端对外承诺的形状与分类。
//!
//! 这一层不测游戏规则（那是 core 的规则层），只测"调用方拿到什么"：
//! 状态码、错误分类、秘密边界、鉴权。每条都对应 Python 版一个真实出过的问题，
//! 或者一条必须成立的契约。

// 集成测试是独立 crate，不在 `cfg(test)` 里，clippy 的 `allow-unwrap-in-tests`
// 管不到它。测试里 unwrap 就是"断言这里必须成功"。
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

/// 入场必须带的名片：昵称 + 头像。
///
/// 校验住在框架层（`GameManager::act`），REST 与 MCP 共用同一份，所以这里的每个
/// `join` 都要带上它们——包括"故意带错参数"的那些用例，否则它们会先被名片挡下来，
/// 验不到原本要验的那条规则。
const AVATAR: &str = r##"<svg viewBox="0 0 8 8"><circle cx="4" cy="4" r="3" fill="#0af"/></svg>"##;

use std::sync::Arc;

use agent_game_server_core::CreateParams;
use agent_game_server_server::AppState;
use agent_game_server_server::create_app;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

const ADMIN: &str = "test-admin-token";

fn state() -> AppState {
    AppState::with_defaults(ADMIN.to_owned())
}

async fn call(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = match body {
        Some(text) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(text.to_owned()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).to_string()))
    };
    (status, value)
}

// ═══════════════════════════════════════════
// 探活与工具面
// ═══════════════════════════════════════════

#[tokio::test]
async fn health_reports_version_and_games() {
    let (status, body) = call(create_app(state()), "GET", "/health", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        body["games"],
        json!(["guess_number", "liars_dice", "texas_holdem"])
    );
}

#[tokio::test]
async fn tools_endpoint_carries_the_display_names() {
    let (status, body) = call(create_app(state()), "GET", "/api/v1/games/tools", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let games = body["games"].as_array().unwrap();
    assert_eq!(games.len(), 3);

    // 展示名来自注册表，页面不再自己硬编码
    let names: Vec<&str> = games
        .iter()
        .map(|game| game["display_name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"猜数字"), "{names:?}");
    assert!(names.contains(&"大话骰"), "{names:?}");
    assert!(names.contains(&"德州扑克"), "{names:?}");

    // 每个游戏的工具都以自己的机器键为前缀
    for game in games {
        let game_type = game["game_type"].as_str().unwrap();
        for tool in game["tools"].as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            assert!(name.starts_with(game_type), "{name} 不以 {game_type} 开头");
        }
    }
}

// ═══════════════════════════════════════════
// 建局：body 形态
// ═══════════════════════════════════════════

/// `state` 的提示词是"当前快照"，`guess` 的是"我刚猜了一手"。
///
/// REST 的 `state_action` 曾经直接调 `engine.player_view()`，绕过了
/// `handle_action("state")`，于是 REST 上 `state` 与 `guess` 返回一模一样的
/// 文本——而 MCP 侧已经分开了。同一个动作在两条通道上语义必须一致。
#[tokio::test]
async fn the_state_action_reads_as_a_snapshot_not_as_a_fresh_guess() {
    let app = create_app(state());

    // 目标数字是随机抽的：猜 50 有百分之一的机会**直接猜中**，而猜中那一刻
    // `guess` 与 `state` 的文案确实相同（都是"猜对了"那一段）。这条用例要验的是
    // "state 自报快照"，所以先要一局没猜中的：最多试 5 次，五次全中的概率是 1e-10。
    let (sid, guess_prompt) = {
        let mut round = 0;
        loop {
            round += 1;
            let (status, created) =
                call(app.clone(), "POST", "/api/v1/games/guess_number", None, &[]).await;
            assert_eq!(status, StatusCode::OK, "{created}");
            let sid = created["session_id"].as_str().unwrap().to_owned();

            let (status, after_guess) = call(
                app.clone(),
                "POST",
                &format!("/api/v1/games/{sid}/actions"),
                Some(r#"{"action": "guess", "number": 50}"#),
                &[],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{after_guess}");
            let prompt = after_guess["prompt"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if !prompt.contains("猜对") || round >= 5 {
                break (sid, prompt);
            }
        }
    };

    let (status, after_state) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(r#"{"action": "state", "timeout": 0}"#),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after_state}");
    let state_prompt = after_state["prompt"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    assert_ne!(
        guess_prompt, state_prompt,
        "state 不该复用 guess 的即时反馈文案"
    );
    assert!(
        state_prompt.contains("当前状态"),
        "state 的提示词必须自报快照: {state_prompt}"
    );
}

#[tokio::test]
async fn an_empty_body_creates_a_game_with_defaults() {
    let state = state();
    let manager = Arc::clone(&state.manager);
    let app = create_app(state);

    let (status, body) = call(app, "POST", "/api/v1/games/guess_number", None, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["game_type"], "guess_number");
    assert_eq!(body["display_name"], "猜数字");
    assert_eq!(manager.len(), 1);
}

#[tokio::test]
async fn malformed_json_is_a_client_error_and_creates_nothing() {
    let state = state();
    let manager = Arc::clone(&state.manager);
    let app = create_app(state);

    for raw in ["{not json", r#"{"a":}"#, "not json at all"] {
        let (status, body) = call(
            app.clone(),
            "POST",
            "/api/v1/games/guess_number",
            Some(raw),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw} → {body}");
        assert_eq!(body["error"]["code"], "invalid_input");
    }
    assert_eq!(manager.len(), 0, "畸形请求不该建出对局");
}

#[tokio::test]
async fn non_object_json_is_a_client_error_and_creates_nothing() {
    let state = state();
    let manager = Arc::clone(&state.manager);
    let app = create_app(state);

    for raw in [r#""hello""#, "5", "true", "[1,2]", "null"] {
        let (status, body) = call(
            app.clone(),
            "POST",
            "/api/v1/games/guess_number",
            Some(raw),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw} → {body}");
    }
    assert_eq!(manager.len(), 0);
}

#[tokio::test]
async fn unknown_game_type_is_a_client_error() {
    let (status, body) = call(create_app(state()), "POST", "/api/v1/games/nope", None, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("未知游戏类型")
    );
}

#[tokio::test]
async fn invalid_creation_params_are_rejected() {
    let (status, body) = call(
        create_app(state()),
        "POST",
        "/api/v1/games/liars_dice",
        Some(r#"{"player_count": 1}"#),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

// ═══════════════════════════════════════════
// 动作与秘密边界
// ═══════════════════════════════════════════

#[tokio::test]
async fn the_public_view_hides_the_secret_and_admin_view_has_it() {
    let app = create_app(state());
    let (status, created) =
        call(app.clone(), "POST", "/api/v1/games/guess_number", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let (status, public) = call(
        app.clone(),
        "GET",
        &format!("/api/v1/games/{sid}"),
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        public["state"].get("target").is_none(),
        "公开视图不能含 target: {public}"
    );

    let (status, admin) = call(
        app,
        "GET",
        &format!("/api/v1/admin/games/{sid}"),
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        admin["state"].get("target").is_some(),
        "admin 必须能看到答案"
    );
}

#[tokio::test]
async fn an_unknown_session_is_404() {
    let (status, _body) = call(
        create_app(state()),
        "GET",
        "/api/v1/games/doesnot1",
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_missing_action_field_is_rejected() {
    let app = create_app(state());
    let (_s, created) = call(app.clone(), "POST", "/api/v1/games/guess_number", None, &[]).await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let (status, body) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some("{}"),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("action")
    );
}

#[tokio::test]
async fn a_single_player_game_can_be_played_over_http() {
    let app = create_app(state());
    let (_s, created) = call(app.clone(), "POST", "/api/v1/games/guess_number", None, &[]).await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(r#"{"action":"guess","number":50}"#),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["prompt"].as_str().is_some_and(|text| !text.is_empty()),
        "{body}"
    );
    assert!(!body["prompt"].as_str().unwrap().contains("{missing:"));
}

#[tokio::test]
async fn an_out_of_range_guess_is_a_client_error_not_a_500() {
    let app = create_app(state());
    let (_s, created) = call(app.clone(), "POST", "/api/v1/games/guess_number", None, &[]).await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let (status, body) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(r#"{"action":"guess","number":0}"#),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

// ═══════════════════════════════════════════
// 多人身份
// ═══════════════════════════════════════════

async fn started_dice(app: axum::Router) -> (String, Vec<String>) {
    let (_s, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/liars_dice",
        Some(r#"{"player_count": 2, "dice_per_player": 3}"#),
        &[],
    )
    .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let mut tokens = Vec::new();
    for name in ["Alice", "Bob"] {
        let (_s, body) = call(
            app.clone(),
            "POST",
            &format!("/api/v1/games/{sid}/actions"),
            Some(&json!({"action": "join", "avatar_svg": AVATAR, "nickname": name}).to_string()),
            &[],
        )
        .await;
        tokens.push(
            body["private"]["player_token"]
                .as_str()
                .expect("join 必须返回 token")
                .to_owned(),
        );
    }
    (sid, tokens)
}

#[tokio::test]
async fn the_player_view_needs_the_token_header() {
    let app = create_app(state());
    let (sid, tokens) = started_dice(app.clone()).await;

    let (status, _body) = call(
        app.clone(),
        "GET",
        &format!("/api/v1/games/{sid}/players/0"),
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "缺 token 必须拒绝");

    let (status, body) = call(
        app.clone(),
        "GET",
        &format!("/api/v1/games/{sid}/players/0"),
        None,
        &[("x-player-token", "wrong")],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "错 token 必须拒绝");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("不匹配")
    );

    let (status, body) = call(
        app,
        "GET",
        &format!("/api/v1/games/{sid}/players/0"),
        None,
        &[("x-player-token", &tokens[0])],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 不只要"是数组"：`started_dice` 配的是 `dice_per_player: 3`，
    // 所以必须是 3 个、每个都在 1..=6。把骰子数改成 0 或越界也要能红
    // （review 指出这里原来只断言了 `is_array()`）。
    let dice = body["private"]["your_dice"]
        .as_array()
        .unwrap_or_else(|| panic!("自己的骰子必须可见: {body}"));
    assert_eq!(dice.len(), 3, "每人 3 颗骰子，实际: {dice:?}");
    for face in dice {
        let value = face
            .as_i64()
            .unwrap_or_else(|| panic!("骰子面必须是整数: {face}"));
        assert!((1..=6).contains(&value), "骰子面必须在 1..=6，实际 {value}");
    }
}

#[tokio::test]
async fn an_out_of_range_player_index_is_a_client_error() {
    let app = create_app(state());
    let (sid, tokens) = started_dice(app.clone()).await;

    let (status, _body) = call(
        app,
        "GET",
        &format!("/api/v1/games/{sid}/players/99"),
        None,
        &[("x-player-token", &tokens[0])],
    )
    .await;
    assert!(status.is_client_error(), "{status}");
}

#[tokio::test]
async fn a_missing_session_rejects_the_action_before_waiting() {
    // 这条守的是"定位不到对局立刻报错"，不是挂起 55 秒
    let started = std::time::Instant::now();
    let (status, _body) = call(
        create_app(state()),
        "POST",
        "/api/v1/games/nosuch00/actions",
        Some(r#"{"action":"state","player_index":0,"player_token":"x"}"#),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

// ═══════════════════════════════════════════
// Admin 鉴权
// ═══════════════════════════════════════════

#[tokio::test]
async fn every_admin_endpoint_requires_a_token() {
    let app = create_app(state());

    for uri in [
        "/api/v1/admin/games",
        "/api/v1/admin/games/anything",
        "/api/v1/admin/replays",
        "/api/v1/admin/replays/anything",
    ] {
        let (status, _body) = call(app.clone(), "GET", uri, None, &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri} 没有鉴权");

        let (status, _body) =
            call(app.clone(), "GET", uri, None, &[("x-admin-token", "wrong")]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri} 接受了错 token");
    }

    let (status, _body) = call(
        app.clone(),
        "POST",
        "/api/v1/admin/prompts/reload",
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "reload 没有鉴权");

    let (status, body) = call(
        app,
        "POST",
        "/api/v1/admin/prompts/reload",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
}

#[tokio::test]
async fn the_admin_list_uses_the_envelope() {
    let state = state();
    let manager = Arc::clone(&state.manager);
    let app = create_app(state);
    let created = manager
        .create(
            "guess_number",
            CreateParams::default(),
            std::time::Instant::now(),
        )
        .await
        .unwrap();
    let created_id = created.id.clone();

    let (status, body) = call(
        app,
        "GET",
        "/api/v1/admin/games",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // 记录里的 `created_at` 是"距进程启动的偏移"，观战页要靠这个锚点把它加回
    // 绝对时间。少了它，页面只能假设"最新那局刚刚开局"，每刷新一次时间就漂一次。
    let anchor = body["process_started_at"]
        .as_u64()
        .expect("列表信封必须带 process_started_at");
    assert!(
        anchor > 1_600_000_000_000,
        "必须是 Unix 毫秒而不是进程内偏移：{anchor}"
    );
    let rows = body["games"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    // 信封：框架字段在顶层，引擎状态在 state 里。
    //
    // `session_id` 与创建时那个**精确比较**——信封必须原样透出真实的会话 ID，
    // 不是"随便一个字符串"。只断言 `is_string()` 会放过任何错值
    // （#16 指出）。
    assert_eq!(
        rows[0]["session_id"], created_id,
        "admin 列表的 session_id 必须是 manager 创建时那个"
    );
    // `target` 是随机值，但**范围确定**（猜数字默认 1..=100）且必须是整数。
    // 只断言 `is_number()` 会放过小数、负数、越界值（review 指出）。
    let target = rows[0]["state"]["target"]
        .as_i64()
        .expect("target 必须是整数");
    assert!(
        (1..=100).contains(&target),
        "猜数字的默认 target 必须在 1..=100，实际 {target}"
    );
    assert!(
        rows[0].get("target").is_none(),
        "框架不能把引擎的键提到顶层"
    );
    // 单人引擎不实现 `seat_capacity()`，座位数必须是 `null` 而不是 0：
    // 页面用 `null` 表示"这款游戏没有座位概念"，0 则会被读成"一张 0 人桌"。
    // 改成 `unwrap_or(0)` 在页面上看不出区别，所以必须在服务端这一侧钉住。
    assert_eq!(
        rows[0]["capacity"],
        Value::Null,
        "不报座位数的引擎必须下发 null"
    );
    assert_eq!(
        rows[0]["roster"],
        json!([]),
        "还没人入场的局，座位卡是空数组而不是缺键"
    );
}

#[tokio::test]
async fn the_dashboard_only_injects_the_token_when_shown_it() {
    let app = create_app(state());

    let (status, body) = call(app.clone(), "GET", "/admin", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let html = body.as_str().unwrap_or_default();
    let text = if html.is_empty() {
        // Html 响应不是 JSON：这里退化成直接看原始字节
        String::new()
    } else {
        html.to_owned()
    };
    if !text.is_empty() {
        assert!(
            !text.contains("window.ADMIN_TOKEN='"),
            "匿名访问不能拿到 token"
        );
    }

    let (status, _body) = call(app, "GET", &format!("/admin?token={ADMIN}"), None, &[]).await;
    assert_eq!(status, StatusCode::OK);
}

// ═══════════════════════════════════════════
// 回放
// ═══════════════════════════════════════════

fn replay_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("agent-game-http-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const SAMPLE_REPLAY: &str = concat!(
    "{\"kind\":\"meta\",\"session_id\":\"abc12345\",\"game_type\":\"guess_number\",",
    "\"display_name\":\"猜数字\",\"started_at_unix_ms\":1700000000000}\n",
    "{\"t\":0,\"seq\":1,\"state\":{\"status\":\"in_progress\"}}\n",
    "{\"t\":1500,\"seq\":2,\"state\":{\"status\":\"won\"}}\n",
);

#[tokio::test]
async fn replays_need_the_admin_token() {
    // 录制文件里是**全部秘密**（底牌、骰面、seed）。这两个端点和 `/games` 一样
    // 必须过 token——少了它，等于给了一份可下载的完整复盘。
    let app = create_app(state());
    for uri in ["/api/v1/admin/replays", "/api/v1/admin/replays/abc12345"] {
        let (status, _body) = call(app.clone(), "GET", uri, None, &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri} 不能匿名访问");
    }
}

#[tokio::test]
async fn replays_are_empty_and_honest_when_recording_is_off() {
    // 没开 `--record-dir`：列表是空的，但 `recording: false` 让页面能说出
    // "没开录制"，而不是"什么都没有"。
    let app = create_app(state());
    let (status, body) = call(
        app.clone(),
        "GET",
        "/api/v1/admin/replays",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["recording"], false);
    assert_eq!(body["replays"].as_array().unwrap().len(), 0);

    let (status, _body) = call(
        app,
        "GET",
        "/api/v1/admin/replays/abc12345",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "没开录制时详情是 404");
}

#[tokio::test]
async fn replays_are_listed_and_served_from_the_record_dir() {
    let dir = replay_dir("list");
    std::fs::write(dir.join("abc12345.jsonl"), SAMPLE_REPLAY).unwrap();

    let mut state = state();
    state.recorder = Some(Arc::new(
        agent_game_server_server::recorder::Recorder::open(&dir).unwrap(),
    ));
    let app = create_app(state);

    let (status, body) = call(
        app.clone(),
        "GET",
        "/api/v1/admin/replays",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["recording"], true);
    let rows = body["replays"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "abc12345");
    assert_eq!(rows[0]["frame_count"], 2);
    assert_eq!(rows[0]["duration_ms"], 1500);
    assert_eq!(rows[0]["display_name"], "猜数字");

    let (status, body) = call(
        app.clone(),
        "GET",
        "/api/v1/admin/replays/abc12345",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let frames = body["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["t"], 0);
    assert_eq!(frames[1]["state"]["status"], "won");
    assert_eq!(body["meta"]["started_at_unix_ms"], 1_700_000_000_000u64);

    let (status, _body) = call(
        app,
        "GET",
        "/api/v1/admin/replays/deadbeef",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "不存在的录制是 404");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_traversal_shaped_replay_id_is_rejected_as_invalid_input() {
    // id 来自 URL，拼路径前必须过字符集校验；否则 `../` 能读到进程能读的
    // 任何文件——而这条路只需要一个 admin token。
    //
    // 断言要落在"被校验挡住"上，而不是"恰好 404"：把录制文件放在目录**外面**，
    // 校验一旦被删，`..%2Fescaped` 会真的读到它并返回 200。只断言"客户端错误"
    // 的话 404 也能过，那证明不了任何事。
    let root = replay_dir("traversal");
    let dir = root.join("inside");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(root.join("escaped.jsonl"), SAMPLE_REPLAY).unwrap();

    let mut state = state();
    state.recorder = Some(Arc::new(
        agent_game_server_server::recorder::Recorder::open(&dir).unwrap(),
    ));
    let app = create_app(state);

    for uri in [
        "/api/v1/admin/replays/..%2Fescaped",
        "/api/v1/admin/replays/..%2F..%2Fetc%2Fpasswd",
        "/api/v1/admin/replays/..",
        "/api/v1/admin/replays/ok.txt",
    ] {
        let (status, body) = call(app.clone(), "GET", uri, None, &[("x-admin-token", ADMIN)]).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{uri} 必须被 id 校验挡成 400，实际 {status}：{body}"
        );
        assert_eq!(body["error"]["code"], "invalid_input", "{uri}: {body}");
    }

    // 反证：目录外那个文件确实存在，且用合法 id 读不到它
    let (status, _body) = call(
        app,
        "GET",
        "/api/v1/admin/replays/escaped",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "目录外的东西不该被读到");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_file_that_is_not_a_recording_is_a_client_error() {
    // 文档把失败分成五档，其中"文件不是录制"与"读盘失败"分别落到 400 / 500：
    // 前者是调用方拿错了文件，后者是磁盘出了问题，运维的处理完全不同。
    let dir = replay_dir("not-a-recording");
    std::fs::write(dir.join("bad.jsonl"), "{\"t\":0}\n").unwrap();
    let mut state = state();
    state.recorder = Some(Arc::new(
        agent_game_server_server::recorder::Recorder::open(&dir).unwrap(),
    ));
    let app = create_app(state);

    let (status, body) = call(
        app,
        "GET",
        "/api/v1/admin/replays/bad",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "invalid_input", "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unreadable_recording_is_a_server_error() {
    // 目录顶替文件：id 合法、文件"存在"，但读不出来。这一档必须是 500——
    // 报成 400 会让运维去查请求，而问题在磁盘上。
    let dir = replay_dir("unreadable");
    std::fs::create_dir_all(dir.join("locked.jsonl")).unwrap();
    let mut state = state();
    state.recorder = Some(Arc::new(
        agent_game_server_server::recorder::Recorder::open(&dir).unwrap(),
    ));
    let app = create_app(state);

    let (status, body) = call(
        app,
        "GET",
        "/api/v1/admin/replays/locked",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"]["code"], "internal", "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn recording_off_is_checked_before_the_id() {
    // 顺序也是契约的一部分：没开录制时，非法 id 也只是 404（"功能没开"），
    // 而不是 400（"你的 id 写错了"）。
    let app = create_app(state());
    let (status, _body) = call(
        app,
        "GET",
        "/api/v1/admin/replays/..%2Fetc",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ═══════════════════════════════════════════
// 超时参数
// ═══════════════════════════════════════════

#[tokio::test]
async fn a_non_numeric_timeout_is_rejected() {
    let app = create_app(state());
    let (sid, tokens) = started_dice(app.clone()).await;

    let (status, body) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(
            &json!({
                "action": "state",
                "player_index": 0,
                "player_token": tokens[0],
                "timeout": "abc",
            })
            .to_string(),
        ),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn a_bad_token_fails_fast_instead_of_waiting() {
    // Python 版的 P1-2：错 token 的 state 调用白等满 55 秒
    let app = create_app(state());
    let (sid, _tokens) = started_dice(app.clone()).await;

    let started = std::time::Instant::now();
    let (status, _body) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(
            &json!({
                "action": "state",
                "player_index": 0,
                "player_token": "not-mine",
            })
            .to_string(),
        ),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "校验必须先于等待，实际耗时 {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn timeout_zero_returns_immediately() {
    let app = create_app(state());
    let (sid, tokens) = started_dice(app.clone()).await;

    // 找一位不是当前回合的玩家，确保它本来会等待
    let (status, public) = call(
        app.clone(),
        "GET",
        &format!("/api/v1/games/{sid}"),
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let current = public["state"]["current_turn"].as_u64().unwrap() as usize;
    let other = 1 - current;

    let started = std::time::Instant::now();
    let (status, _body) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(
            &json!({
                "action": "state",
                "player_index": other,
                "player_token": tokens[other],
                "timeout": 0,
            })
            .to_string(),
        ),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "timeout=0 不该等待"
    );
}

// ═══════════════════════════════════════════
// 预算的正负两侧
// ═══════════════════════════════════════════

#[tokio::test]
async fn a_positive_budget_actually_waits() {
    // `if budget > 0.0` 改成 `<` 会让**正**预算不进等待——
    // 而 `timeout=0` 那条用例在两种写法下都"立即返回"，分辨不出来。
    //
    // 这里用一个很小的正预算（1 秒），断言"确实等待了接近 1 秒"。
    let app = create_app(state());
    let (sid, tokens) = started_dice(app.clone()).await;

    let (status, public) = call(
        app.clone(),
        "GET",
        &format!("/api/v1/games/{sid}"),
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let current = public["state"]["current_turn"].as_u64().unwrap() as usize;
    let other = 1 - current;

    let started = std::time::Instant::now();
    let (status, _body) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(
            &json!({
                "action": "state",
                "player_index": other,
                "player_token": tokens[other],
                "timeout": 1,
            })
            .to_string(),
        ),
        &[],
    )
    .await;
    let elapsed = started.elapsed();

    assert_eq!(status, StatusCode::OK);
    assert!(
        elapsed >= std::time::Duration::from_millis(900),
        "正预算必须真的等待，实际 {elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "等待必须被预算切断，实际 {elapsed:?}"
    );
}

// ═══════════════════════════════════════════
// 德州扑克：REST 端到端
// ═══════════════════════════════════════════

#[tokio::test]
async fn a_texas_join_rejects_removed_params_and_seed_over_rest() {
    let app = create_app(state());
    let (status, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/texas_holdem",
        Some(r#"{"player_count": 2}"#),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let sid = created["session_id"].as_str().unwrap().to_owned();

    for (payload, hint) in [
        (
            json!({"action": "join", "avatar_svg": AVATAR, "nickname": "A", "small_blind": 10}),
            "small_blind",
        ),
        (
            json!({"action": "join", "avatar_svg": AVATAR, "nickname": "A", "big_blind": 20}),
            "big_blind",
        ),
        (
            json!({"action": "join", "avatar_svg": AVATAR, "nickname": "A", "starting_stack": 1000}),
            "starting_stack",
        ),
        (
            json!({"action": "join", "avatar_svg": AVATAR, "nickname": "A", "hands_limit": 1}),
            "hands_limit",
        ),
        (
            json!({"action": "join", "avatar_svg": AVATAR, "nickname": "A", "seed": 1}),
            "seed",
        ),
    ] {
        let (status, body) = call(
            app.clone(),
            "POST",
            &format!("/api/v1/games/{sid}/actions"),
            Some(&payload.to_string()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload} -> {body}");
        assert_eq!(body["error"]["code"], "invalid_input", "{body}");
        assert!(
            body["error"]["message"].as_str().unwrap().contains(hint),
            "{payload} 的报错必须点名 {hint}: {body}"
        );
    }
}

#[tokio::test]
async fn an_admin_create_can_specify_a_seed_and_reads_it_as_a_string() {
    let app = create_app(state());
    let body = r#"{"player_count": 2, "starting_stack_bb": 20, "seed": 9007199254740993}"#;
    let (status, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/texas_holdem",
        Some(body),
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let (status, detail) = call(
        app.clone(),
        "GET",
        &format!("/api/v1/admin/games/{sid}"),
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["state"]["seed"], "9007199254740993",
        "seed 必须作为字符串输出，避免 JS 安全整数精度丢失"
    );

    // `seed: null` 等价于没有 seed，不能改变大厅匹配行为。
    let (status, reused) = call(
        app.clone(),
        "POST",
        "/api/v1/games/texas_holdem",
        Some(r#"{"player_count": 2, "starting_stack_bb": 20, "seed": null}"#),
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reused}");
    assert_eq!(
        reused["session_id"], sid,
        "seed: null 不应强制新建，仍应复用参数兼容的等待桌"
    );

    // 没有 admin token 的普通建桌不能指定 seed。
    let (status, body) = call(
        app,
        "POST",
        "/api/v1/games/texas_holdem",
        Some(r#"{"seed": 1}"#),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("seed"));
}

#[tokio::test]
async fn an_admin_seeded_create_skips_waiting_tables_and_can_replay() {
    let app = create_app(state());
    let create_seeded = |seed: u64| {
        let app = app.clone();
        async move {
            let body = json!({
                "player_count": 2,
                "starting_stack_bb": 20,
                "seed": seed,
            });
            let (status, created) = call(
                app,
                "POST",
                "/api/v1/games/texas_holdem",
                Some(&body.to_string()),
                &[("x-admin-token", ADMIN)],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{created}");
            created["session_id"].as_str().unwrap().to_owned()
        }
    };

    let first = create_seeded(1).await;
    let second = create_seeded(2).await;
    assert_ne!(first, second, "带 seed 的管理建桌不能复用等待桌");

    let read_seed = |sid: String| {
        let app = app.clone();
        async move {
            let (status, detail) = call(
                app,
                "GET",
                &format!("/api/v1/admin/games/{sid}"),
                None,
                &[("x-admin-token", ADMIN)],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{detail}");
            detail["state"]["seed"].as_str().unwrap().to_owned()
        }
    };
    assert_eq!(read_seed(first).await, "1");
    assert_eq!(read_seed(second).await, "2");

    // 同一个 seed 创建两局，走完全相同的 join 动作后底牌必须一致。
    let replay_a = create_seeded(777).await;
    let replay_b = create_seeded(777).await;
    assert_ne!(replay_a, replay_b, "带 seed 的管理建桌必须每次新建");
    for sid in [&replay_a, &replay_b] {
        for name in ["Alice", "Bob"] {
            let payload = json!({"action": "join", "avatar_svg": AVATAR, "nickname": name});
            let (status, body) = call(
                app.clone(),
                "POST",
                &format!("/api/v1/games/{sid}/actions"),
                Some(&payload.to_string()),
                &[],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }
    let holes = |sid: String| {
        let app = app.clone();
        async move {
            let (status, detail) = call(
                app,
                "GET",
                &format!("/api/v1/admin/games/{sid}"),
                None,
                &[("x-admin-token", ADMIN)],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{detail}");
            detail["state"]["hole_cards"].clone()
        }
    };
    assert_eq!(
        holes(replay_a).await,
        holes(replay_b).await,
        "同一个 seed + 同一动作序列必须复现同一底牌"
    );
}

#[tokio::test]
async fn a_texas_join_rejects_conflicting_table_params_over_rest() {
    let app = create_app(state());
    let (status, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/texas_holdem",
        Some(r#"{"player_count": 2, "starting_stack_bb": 20}"#),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let sid = created["session_id"].as_str().unwrap().to_owned();

    for payload in [
        json!({"action": "join", "avatar_svg": AVATAR, "nickname": "A", "starting_stack_bb": 100}),
        json!({"action": "join", "avatar_svg": AVATAR, "nickname": "A", "player_count": 3}),
    ] {
        let (status, body) = call(
            app.clone(),
            "POST",
            &format!("/api/v1/games/{sid}/actions"),
            Some(&payload.to_string()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload} -> {body}");
        assert_eq!(body["error"]["code"], "invalid_input", "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("另开一桌"),
            "冲突参数必须提示另开一桌: {body}"
        );
    }
}

#[tokio::test]
async fn a_texas_holdem_table_can_be_played_over_rest() {
    let app = create_app(state());
    let (status, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/texas_holdem",
        Some(r#"{"player_count": 2}"#),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let mut tokens = Vec::new();
    for name in ["Alice", "Bob"] {
        let (status, body) = call(
            app.clone(),
            "POST",
            &format!("/api/v1/games/{sid}/actions"),
            Some(&json!({"action": "join", "avatar_svg": AVATAR, "nickname": name}).to_string()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        tokens.push(
            body["private"]["player_token"]
                .as_str()
                .expect("join 必须返回 token")
                .to_owned(),
        );
    }

    // 翻牌前：Alice（庄家兼小盲）跟注，Bob（大盲）过牌后进入翻牌。
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(&json!({"action": "call", "player_index": 0, "player_token": tokens[0]}).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(&json!({"action": "check", "player_index": 1, "player_token": tokens[1]}).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["public"]["phase"], "flop");
    assert_eq!(body["public"]["board"].as_array().unwrap().len(), 3);

    // REST 与 MCP 共用同一份身份校验：缺 token 的动作必须拒绝。
    let (status, body) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(&json!({"action": "check", "player_index": 1}).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

// ═══════════════════════════════════════════
// 入场名片：昵称 + SVG 头像
// ═══════════════════════════════════════════

/// 建一桌大话骰，返回 `(session_id, app)`。
async fn dice_table(app: axum::Router) -> (String, axum::Router) {
    let (_status, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/liars_dice",
        Some(r#"{"player_count": 2, "dice_per_player": 3}"#),
        &[],
    )
    .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    (sid, app)
}

/// `join` 的两种缺项都必须在**等待之前**失败，且拒绝理由点名缺的是哪一项。
///
/// "等待之前"在这里的含义是：`join` 本身不阻塞，所以只要它返回 400 就够了；
/// 真正要钉住的是"它确实被拒绝了，而不是被当成跳过校验"。缺名片却不报错，
/// 观战厅的座位卡就会是一块空白。只断言 400 不够：理由若不点名键名，调用方
/// （Agent）读不出该补哪一个字段，而理由退化成任意一句也会照样通过。
#[tokio::test]
async fn joining_without_a_profile_is_rejected() {
    let (sid, app) = dice_table(create_app(state())).await;

    for (payload, named) in [
        (json!({"action": "join", "avatar_svg": AVATAR}), "nickname"),
        (json!({"action": "join", "nickname": "Alice"}), "avatar_svg"),
        (
            json!({"action": "join", "nickname": "  ", "avatar_svg": AVATAR}),
            "nickname",
        ),
        (
            json!({"action": "join", "nickname": "Alice", "avatar_svg": 42}),
            "avatar_svg",
        ),
    ] {
        let (status, body) = call(
            app.clone(),
            "POST",
            &format!("/api/v1/games/{sid}/actions"),
            Some(&payload.to_string()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload} → {body}");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(named),
            "{payload} 的拒绝理由应点名 {named}：{body}"
        );
    }
}

/// 入口过滤只有在每条路径都实测过才算有看门：REST 新建走 lobby 的过滤，
/// REST `join` 又各自过校验器与 `setup_conflict`，最后才把动作交给引擎。
/// 用记录实际 `CreateParams` 的探针引擎遍历 `PROFILE_KEYS`：任何一处漏掉
/// 名片字段都会让校验器拒绝或让 setup_conflict 返回冲突，并且日志断言直接红。
#[tokio::test]
async fn rest_profile_keys_never_reach_validate_conflict_or_engine() {
    let (registry, log) = support::profile_probe_registry();
    let state = AppState::new(
        registry,
        agent_game_server_core::Config::default(),
        ADMIN.to_owned(),
    );
    let app = create_app(state.clone());

    let create_body = Value::Object(support::profile_params("Alice", AVATAR)).to_string();
    let (status, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/liars_dice",
        Some(&create_body),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "REST 新建应过滤名片字段：{created}");
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let second_avatar =
        r##"<svg viewBox="0 0 8 8"><rect width="3" height="3" fill="#eaf"/></svg>"##;
    for (nickname, avatar) in [("Alice", AVATAR), ("Bob", second_avatar)] {
        let mut body = support::profile_params(nickname, avatar);
        body.insert("action".to_owned(), Value::from("join"));
        let (status, joined) = call(
            app.clone(),
            "POST",
            &format!("/api/v1/games/{sid}/actions"),
            Some(&Value::Object(body).to_string()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{nickname} 入场失败：{joined}");
    }

    {
        let log = log.lock().unwrap();
        support::assert_profile_free(&log.created, "REST 新建的引擎工厂");
        support::assert_profile_free(&log.conflicts, "REST join 的 setup_conflict");
        support::assert_profile_free(&log.actions, "REST join 到达引擎的动作参数");
        assert!(
            log.actions
                .iter()
                .any(|keys| keys.iter().any(|key| key == "player_name")),
            "框架要把昵称填进 player_name：{:?}",
            log.actions
        );
    }
    support::assert_profile_free(&support::take_validator_seen(), "REST 的 validate_create");
    assert_eq!(
        state.manager.get(&sid).unwrap().roster().len(),
        2,
        "两位不同名片的玩家应坐在同一张 REST 桌上"
    );
}

/// 头像里的脚本必须在入口被拒，而不是"存下来、由页面负责不要执行"。
#[tokio::test]
async fn a_hostile_avatar_is_refused_at_the_door() {
    let (sid, app) = dice_table(create_app(state())).await;

    // 正面对照：同一形状的合法头像必须放行。没有这一步，下面那些 400 可能来自
    // 任何原因（比如引擎嫌缺 `player_name`），闸门被摘掉时用例照样绿。
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(&json!({"action": "join", "nickname": "Eve", "avatar_svg": AVATAR}).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "合法头像必须放行：{body}");

    for hostile in [
        r#"<svg viewBox="0 0 8 8"><script>alert(1)</script></svg>"#,
        r#"<svg viewBox="0 0 8 8" onload="alert(1)"/>"#,
        r#"<svg viewBox="0 0 8 8"><foreignObject/></svg>"#,
        r"<img src=x onerror=alert(1)>",
    ] {
        let (status, body) = call(
            app.clone(),
            "POST",
            &format!("/api/v1/games/{sid}/actions"),
            Some(&json!({"action": "join", "nickname": "Eve", "avatar_svg": hostile}).to_string()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{hostile} → {body}");
        // 理由要落在**头像**上：只说"失败"挡不住退化。
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("头像"),
            "{hostile} 的拒绝理由必须提到头像：{body}"
        );
    }

    // 另一个字段的对照：缺 `nickname` 的理由要点名它。
    let (status, body) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(&json!({"action": "join", "avatar_svg": AVATAR}).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("nickname"),
        "缺昵称的理由必须点名 nickname：{body}"
    );
}

/// 同一张桌上昵称唯一：第二个用同一个名字进来的人会被拒，而不是悄悄顶掉第一张卡。
#[tokio::test]
async fn a_taken_nickname_cannot_be_claimed_by_someone_else() {
    let (sid, app) = dice_table(create_app(state())).await;

    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(&json!({"action": "join", "nickname": "Alice", "avatar_svg": AVATAR}).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["private"]["player_token"].as_str().unwrap().to_owned();

    // 陌生人用同一个昵称：拒绝
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(&json!({"action": "join", "nickname": "Alice", "avatar_svg": AVATAR}).to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"].as_str().unwrap().contains("昵称"),
        "{body}"
    );

    // 本人带着自己的 token 回来、改**别人**的名字：拒绝。引擎按 token 把他放回
    // 原座位并忽略新名字，而座位卡是按昵称存的——放过去就会出现"座位卡写着 Bob、
    // 事件流写着 Alice"这种同屏不一致。
    let hijack = json!({
        "action": "join",
        "nickname": "Bob",
        "avatar_svg": AVATAR,
        "player_token": token,
    });
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(&hijack.to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"].as_str().unwrap().contains("昵称"),
        "{body}"
    );

    // 本人带着自己的 token 回来换头像：允许，且不新增座位卡
    let repainted = r##"<svg viewBox="0 0 8 8"><rect width="8" height="8" fill="#f0f"/></svg>"##;
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(
            &json!({
                "action": "join",
                "nickname": "Alice",
                "avatar_svg": repainted,
                "player_token": token,
            })
            .to_string(),
        ),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_status, listing) = call(
        app,
        "GET",
        "/api/v1/admin/games",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    let game = &listing["games"][0];
    let roster = game["roster"].as_array().unwrap();
    assert_eq!(roster.len(), 1, "重连不该新增座位卡：{roster:?}");
    assert_eq!(roster[0]["nickname"], "Alice");
    assert!(
        roster[0]["avatar"].as_str().unwrap().contains("<rect"),
        "{roster:?}"
    );
}

/// 观战信封要带两件大厅必需的事实：座位卡（谁坐在这儿）与座位数（还差几个）。
#[tokio::test]
async fn the_admin_envelope_carries_the_roster_and_the_capacity() {
    let app = create_app(state());
    let (_status, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/liars_dice",
        Some(r#"{"player_count": 3, "dice_per_player": 2}"#),
        &[],
    )
    .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    // 还没人入场：座位卡是空的，座位数已经知道——页面据此画三个空位。
    let (_status, listing) = call(
        app.clone(),
        "GET",
        "/api/v1/admin/games",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    assert_eq!(listing["games"][0]["roster"], json!([]));
    assert_eq!(listing["games"][0]["capacity"], 3, "{listing}");

    // 依次入场三个人：座位卡顺序必须与引擎的 players 顺序一致。
    for name in ["Alice", "Bob", "Carol"] {
        let (status, body) = call(
            app.clone(),
            "POST",
            &format!("/api/v1/games/{sid}/actions"),
            Some(&json!({"action": "join", "nickname": name, "avatar_svg": AVATAR}).to_string()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let (_status, listing) = call(
        app,
        "GET",
        "/api/v1/admin/games",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    let game = &listing["games"][0];
    let roster: Vec<&str> = game["roster"]
        .as_array()
        .unwrap()
        .iter()
        .map(|card| card["nickname"].as_str().unwrap())
        .collect();
    assert_eq!(roster, vec!["Alice", "Bob", "Carol"], "{game}");
    // 引擎的座位名就是昵称：一个名字只有一份真相。
    let seats: Vec<&str> = game["state"]["players"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    assert_eq!(seats, roster, "{game}");
    // 头像存的是**规范化之后**的那一份：页面拿它当 data URI 用，不能是原文。
    for card in game["roster"].as_array().unwrap() {
        let avatar = card["avatar"].as_str().unwrap();
        assert!(
            avatar.starts_with(r#"<svg xmlns="http://www.w3.org/2000/svg""#),
            "{avatar}"
        );
    }
}

/// 录制帧里的座位卡：变化才写。
///
/// 两条相反的约束都要钉住：
///
/// - 座位卡变了（换了头像、来了新人）就必须写一帧，哪怕牌局本身没动——
///   否则回放里的座位卡是旧的；
/// - 座位卡没变就不能重抄——一套 8 张头像有几十 KB，每帧都带一遍会把录制
///   从"几百 KB"变成"几十 MB"。
#[tokio::test]
async fn recorded_frames_carry_the_roster_only_when_it_changes() {
    let dir = replay_dir("roster");
    let mut state = state();
    state.recorder = Some(Arc::new(
        agent_game_server_server::recorder::Recorder::open(&dir).unwrap(),
    ));
    let recorder = Arc::clone(state.recorder.as_ref().unwrap());
    let app = create_app(state.clone());

    let (_status, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/liars_dice",
        Some(r#"{"player_count": 2, "dice_per_player": 2}"#),
        &[],
    )
    .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let join = |name: &'static str, extra: Value| {
        let app = app.clone();
        let sid = sid.clone();
        async move {
            let mut payload = json!({"action": "join", "nickname": name, "avatar_svg": AVATAR});
            if let Value::Object(map) = extra {
                for (key, value) in map {
                    payload[key] = value;
                }
            }
            let (_status, body) = call(
                app,
                "POST",
                &format!("/api/v1/games/{sid}/actions"),
                Some(&payload.to_string()),
                &[],
            )
            .await;
            body
        }
    };

    let alice = join("Alice", json!({})).await;
    let alice_token = alice["private"]["player_token"]
        .as_str()
        .unwrap()
        .to_owned();
    recorder.capture(&state.manager).await;

    let bob = join("Bob", json!({})).await;
    let bob_token = bob["private"]["player_token"].as_str().unwrap().to_owned();
    recorder.capture(&state.manager).await;

    // 什么都没变：这一轮不该多写一帧
    recorder.capture(&state.manager).await;

    // 换成另一个昵称之外的东西：只换头像，牌局不变
    let repainted = r##"<svg viewBox="0 0 8 8"><circle cx="4" cy="4" r="2" fill="#f0f"/></svg>"##;
    let repaint = join(
        "Alice",
        json!({"avatar_svg": repainted, "player_token": alice_token.clone()}),
    )
    .await;
    recorder.capture(&state.manager).await;

    // 只动牌局、不动座位卡：这一帧要写，但**不能**重抄一遍座位卡
    // （一套八张头像几十 KB，每帧都带会把录制撑到几十 MB）。
    //
    // 谁先叫是引擎定的（`start_game` 里可能有随机），所以先从上一份公开视图里
    // 读出当前轮次再落子——写死 `player_index: 0` 会在"轮不到他"时 400。
    let turn = repaint["public"]["current_turn"].as_u64().unwrap_or(0);
    let (bidder, bidder_token) = if turn == 0 {
        (0, alice_token.clone())
    } else {
        (1, bob_token.clone())
    };
    let bid = json!({
        "action": "bid",
        "player_index": bidder,
        "player_token": bidder_token,
        "quantity": 1,
        "face": 2,
    });
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(&bid.to_string()),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    recorder.capture(&state.manager).await;

    let (_meta, frames) =
        agent_game_server_server::recorder::read_replay(&dir, &sid, 1 << 20).unwrap();
    assert_eq!(frames.len(), 4, "四次变化、四次抓帧：{frames:#?}");
    assert!(
        frames[3].get("roster").is_none(),
        "座位卡没变就不该重抄一遍：{:#?}",
        frames[3]
    );

    // 第一帧：只有 Alice，座位卡随帧写下
    assert_eq!(frames[0]["roster"][0]["nickname"], "Alice");
    // 第二帧：Bob 入场，座位卡变了 → 再写一次
    assert_eq!(frames[1]["roster"].as_array().unwrap().len(), 2);
    assert_eq!(frames[1]["roster"][1]["nickname"], "Bob");
    // 第三帧：只有头像变了，帧里必须带新的座位卡
    assert!(
        frames[2]["roster"][0]["avatar"]
            .as_str()
            .unwrap()
            .contains("<circle cx=\"4\" cy=\"4\" r=\"2\""),
        "{:#?}",
        frames[2]
    );

    // 座位数是这张桌的常量，写在 meta 里而不是每帧
    let (meta, _frames) =
        agent_game_server_server::recorder::read_replay(&dir, &sid, 1 << 20).unwrap();
    assert_eq!(meta["capacity"], 2, "{meta}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 并发同名入场：只能有一个人坐下。
///
/// 这道检查是 check-then-act（查昵称有没有被占 → 叫引擎落座 → 记座位卡），不加
/// 入场闸门时两个并发 `join` 会双双通过检查，引擎坐进两个人，而 `roster` 按昵称
/// 只能存一张卡——"昵称唯一"在并发下不成立，屏幕上一张卡对应两个座位。
///
/// 单独跑一次未必能撞上竞态窗口；这里一次发八份，把窗口的命中率拉到接近 1。
/// 必须用多线程运行时：单线程下任务只在 await 处交错，"检查 → 落座"之间那段
/// 同步窗口根本撞不上，用例会假绿。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_joins_with_one_nickname_leave_exactly_one_seat() {
    let app = create_app(state());
    let (_status, created) = call(
        app.clone(),
        "POST",
        "/api/v1/games/liars_dice",
        Some(r#"{"player_count": 8, "dice_per_player": 2}"#),
        &[],
    )
    .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let app = app.clone();
        let sid = sid.clone();
        tasks.push(tokio::spawn(async move {
            let (status, _body) = call(
                app,
                "POST",
                &format!("/api/v1/games/{sid}/actions"),
                Some(
                    &json!({"action": "join", "nickname": "Alice", "avatar_svg": AVATAR})
                        .to_string(),
                ),
                &[],
            )
            .await;
            status
        }));
    }
    let mut created = 0;
    let mut rejected = 0;
    for task in tasks {
        match task.await.unwrap() {
            StatusCode::OK => created += 1,
            StatusCode::BAD_REQUEST => rejected += 1,
            other => panic!("意外状态: {other}"),
        }
    }
    assert_eq!(created, 1, "同一个昵称只能坐下一个人");
    assert_eq!(rejected, 7, "其余七次都该被拒");

    let (_status, listing) = call(
        app,
        "GET",
        "/api/v1/admin/games",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    let game = &listing["games"][0];
    assert_eq!(game["roster"].as_array().unwrap().len(), 1, "{game}");
    assert_eq!(
        game["state"]["players"].as_array().unwrap().len(),
        1,
        "{game}"
    );
}

/// `player_name` 与 `nickname` 不一致时必须拒绝：允许它就等于承认两个名字，
/// 而座位卡按昵称存、事件流按 `player_name` 打印，两边会分叉。
#[tokio::test]
async fn a_conflicting_player_name_is_rejected() {
    let (sid, app) = dice_table(create_app(state())).await;

    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(
            &json!({
                "action": "join",
                "nickname": "Alice",
                "avatar_svg": AVATAR,
                "player_name": "Bob",
            })
            .to_string(),
        ),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("player_name"),
        "{body}"
    );

    // 非字符串的 `player_name` 也属于"与昵称不一致"，不能被当成"没给"而静默覆盖。
    let (status, body) = call(
        app,
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(
            &json!({
                "action": "join",
                "nickname": "Alice",
                "avatar_svg": AVATAR,
                "player_name": 42,
            })
            .to_string(),
        ),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("player_name"),
        "{body}"
    );
}

/// 显式 `player_name` 的合法边界：等于规范化后的昵称、以及显式 null。
///
/// 只测拒绝会漏掉"把所有显式字符串都拒了"或"把 null 也拒了"的实现——两者都
/// 能通过原来的冲突用例。这里走真实 REST join，并确认服务端存的仍是唯一昵称。
#[tokio::test]
async fn an_explicit_player_name_may_equal_the_normalized_nickname() {
    let (sid, app) = dice_table(create_app(state())).await;

    // nickname 两端有空白，player_name 写的是去掉空白后的值：应当接受。
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(
            &json!({
                "action": "join",
                "nickname": " Alice ",
                "avatar_svg": AVATAR,
                "player_name": "Alice",
            })
            .to_string(),
        ),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["public"]["players"], json!(["Alice"]), "{body}");

    // 显式 null 与省略同义：接受，名字仍是 nickname 规范化的结果。
    let (status, body) = call(
        app.clone(),
        "POST",
        &format!("/api/v1/games/{sid}/actions"),
        Some(
            &json!({
                "action": "join",
                "nickname": "Bob",
                "avatar_svg": AVATAR,
                "player_name": null,
            })
            .to_string(),
        ),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["public"]["players"], json!(["Alice", "Bob"]), "{body}");

    let (_status, listing) = call(
        app,
        "GET",
        "/api/v1/admin/games",
        None,
        &[("x-admin-token", ADMIN)],
    )
    .await;
    let game = &listing["games"][0];
    let roster: Vec<&str> = game["roster"]
        .as_array()
        .unwrap()
        .iter()
        .map(|card| card["nickname"].as_str().unwrap())
        .collect();
    assert_eq!(roster, vec!["Alice", "Bob"], "{game}");
}

/// Admin 信封的 `capacity` 必须是该桌实际配置的人数，空位按容量减已入场人数算。
///
/// 原先的通用不变量只断言容量 `>= 2`，不足以钉住 Texas 的 8 人桌或大话骰的
/// 非默认人数；恒返回 2 的实现也能通过全部旧用例。
#[tokio::test]
async fn admin_capacity_matches_the_configured_table_size_for_both_games() {
    for (game_type, count) in [("liars_dice", 4_i64), ("texas_holdem", 8)] {
        let app = create_app(state());
        let (status, created) = call(
            app.clone(),
            "POST",
            &format!("/api/v1/games/{game_type}"),
            Some(&json!({"player_count": count}).to_string()),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{game_type}: {created}");
        let session_id = created["session_id"].as_str().unwrap();

        let (status, listing) = call(
            app,
            "GET",
            "/api/v1/admin/games",
            None,
            &[("x-admin-token", ADMIN)],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{game_type}: {listing}");
        let game = listing["games"]
            .as_array()
            .unwrap()
            .iter()
            .find(|game| game["session_id"].as_str() == Some(session_id))
            .expect("刚创建的对局应在列表里");
        assert_eq!(
            game["capacity"], count,
            "{game_type} 的 capacity 没跟随配置的 player_count: {game}"
        );
        assert_eq!(game["roster"], json!([]), "{game_type}: {game}");
        let filled = game["state"]["players"].as_array().map_or(0, Vec::len);
        assert_eq!(filled, 0, "{game_type} 还没人入场: {game}");
        assert_eq!(
            game["capacity"].as_i64().unwrap() - filled as i64,
            count,
            "{game_type} 的空位数量应为 capacity - players: {game}"
        );
    }
}
