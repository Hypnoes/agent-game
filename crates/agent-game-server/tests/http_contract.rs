//! HTTP 合同层：服务端对外承诺的形状与分类。
//!
//! 这一层不测游戏规则（那是 core 的规则层），只测"调用方拿到什么"：
//! 状态码、错误分类、秘密边界、鉴权。每条都对应 Python 版一个真实出过的问题，
//! 或者一条必须成立的契约。

// 集成测试是独立 crate，不在 `cfg(test)` 里，clippy 的 `allow-unwrap-in-tests`
// 管不到它。测试里 unwrap 就是"断言这里必须成功"。
#![allow(clippy::unwrap_used, clippy::expect_used)]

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
    let guess_prompt = after_guess["prompt"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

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
            Some(&json!({"action": "join", "player_name": name}).to_string()),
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
            json!({"action": "join", "player_name": "A", "small_blind": 10}),
            "small_blind",
        ),
        (
            json!({"action": "join", "player_name": "A", "big_blind": 20}),
            "big_blind",
        ),
        (
            json!({"action": "join", "player_name": "A", "starting_stack": 1000}),
            "starting_stack",
        ),
        (
            json!({"action": "join", "player_name": "A", "hands_limit": 1}),
            "hands_limit",
        ),
        (
            json!({"action": "join", "player_name": "A", "seed": 1}),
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
            let payload = json!({"action": "join", "player_name": name});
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
        json!({"action": "join", "player_name": "A", "starting_stack_bb": 100}),
        json!({"action": "join", "player_name": "A", "player_count": 3}),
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
            Some(&json!({"action": "join", "player_name": name}).to_string()),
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
