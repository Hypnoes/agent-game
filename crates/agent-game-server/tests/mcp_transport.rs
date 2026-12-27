//! MCP 传输层：真实的 HTTP 往返，不是直接调内部函数。
//!
//! 这一层守三件事：
//!
//! 1. **`/mcp` 不能重定向**。Python 版用 `Mount` 会 307 到 `/mcp/`，裸 HTTP
//!    客户端直接失败；这里用 `nest_service`，用真实 `POST initialize` 断言 200。
//! 2. **`Mcp-Session-Id` 只是连接缓存键，身份只来自 `player_token`**。
//!    同一个 token 从两条连接进来必须回到同一局。
//! 3. **工具面**：10 个工具（猜数字 3、大话骰 4、德州扑克 3）、`required` 正确、
//!    未知工具报错不建局。
//!
//! 走真实 `TcpListener` + `reqwest`，因为 MCP 的 Streamable HTTP 涉及 SSE 流
//! 与请求头回写，内存传输会绕过一部分真实行为。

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
use std::time::Duration;

use agent_game_server_core::CreateParams;
use agent_game_server_server::{AppState, create_app};
use serde_json::{Value, json};

const ADMIN: &str = "mcp-test-token";

/// 一个跑在随机端口上的服务端实例。
struct Server {
    base: String,
    state: AppState,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Server {
    async fn start() -> Self {
        Self::start_with_state(AppState::with_defaults(ADMIN.to_owned())).await
    }

    async fn start_with_state(state: AppState) -> Self {
        let app = create_app(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let serve = axum::serve(listener, app).with_graceful_shutdown(async {
                let _ = rx.await;
            });
            let _ = serve.await;
        });

        Self {
            base: format!("http://{addr}"),
            state,
            _shutdown: shutdown,
        }
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap()
    }

    /// 完成一次 initialize 握手，返回 `Mcp-Session-Id`。
    async fn handshake(&self) -> String {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "pytest", "version": "1"},
            },
        });
        let response = Self::client()
            .post(format!("{}/mcp", self.base))
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            200,
            "/mcp 不能重定向（Python 版的 Mount 会 307 到 /mcp/）"
        );
        let session = response
            .headers()
            .get("mcp-session-id")
            .expect("initialize 响应必须带 Mcp-Session-Id")
            .to_str()
            .unwrap()
            .to_owned();

        // initialized 通知
        let _ = Self::client()
            .post(format!("{}/mcp", self.base))
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("mcp-session-id", &session)
            .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .send()
            .await
            .unwrap();

        session
    }

    /// 一次 `tools/call`，返回 `(是否错误, 文本)`。
    async fn call(&self, session: &str, tool: &str, arguments: Value) -> (bool, String) {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        });
        let response = Self::client()
            .post(format!("{}/mcp", self.base))
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("mcp-session-id", session)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "tools/call 的传输层必须成功");

        let text = response.text().await.unwrap();
        let envelope = parse_first_message(&text).expect("响应体里应有 JSON-RPC 消息");
        let result = &envelope["result"];
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let content = result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        (is_error, content)
    }

    /// 一次**不带** `Mcp-Session-Id` 的 `tools/call`，模拟 modern 无状态客户端。
    ///
    /// 按 2026-07-28 的 wire 形状带上 per-request `_meta` 与
    /// `Mcp-Protocol-Version` / `Mcp-Method` / `Mcp-Name` 头；若缺这些头，
    /// rmcp 会先以 `-32020` 拒绝，测试就测不到缓存这一层。
    async fn stateless_call(&self, tool: &str, arguments: Value) -> (bool, String) {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": arguments,
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                    "io.modelcontextprotocol/clientInfo": {"name": "dsh-mcp-client", "version": "0.0.1"},
                    "io.modelcontextprotocol/method": "tools/call",
                },
            },
        });
        let response = Self::client()
            .post(format!("{}/mcp", self.base))
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", tool)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "无状态 tools/call 的传输层必须成功");

        let text = response.text().await.unwrap();
        let envelope = parse_first_message(&text).expect("响应体里应有 JSON-RPC 消息");
        let result = &envelope["result"];
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let content = result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        (is_error, content)
    }

    async fn list_tools(&self, session: &str) -> Vec<Value> {
        let body = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}});
        let response = Self::client()
            .post(format!("{}/mcp", self.base))
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("mcp-session-id", session)
            .json(&body)
            .send()
            .await
            .unwrap();
        let text = response.text().await.unwrap();
        let envelope = parse_first_message(&text).expect("响应体里应有 JSON-RPC 消息");
        envelope["result"]["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
}

/// 从响应体里取第一条 JSON-RPC 消息。
///
/// MCP 的 Streamable HTTP 可能回 `application/json`，也可能回
/// `text/event-stream`（SSE 帧 `data: {...}`）。两种都要能解。
fn parse_first_message(text: &str) -> Option<Value> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Some(value);
    }
    let mut buffer = String::new();
    for line in text.lines() {
        if let Some(payload) = line.strip_prefix("data: ") {
            buffer.push_str(payload);
        } else if line.trim().is_empty() && !buffer.is_empty() {
            if let Ok(value) = serde_json::from_str(&buffer) {
                return Some(value);
            }
            buffer.clear();
        }
    }
    if buffer.is_empty() {
        None
    } else {
        serde_json::from_str(&buffer).ok()
    }
}

// ═══════════════════════════════════════════
// 握手与工具面
// ═══════════════════════════════════════════

/// MCP 的新建、复用与已有会话 join 各有一条 PROFILE_KEYS 过滤：
/// 第一条 join 走新建/复用与校验 + conflict，第二条换一张名片必须仍复用
/// 同一张等待桌；记录实际参数的探针让删掉任意一条过滤都会红。
#[tokio::test]
async fn mcp_profile_keys_stay_out_before_new_matching_conflict_and_engine() {
    let (registry, log) = support::profile_probe_registry();
    let state = AppState::new(
        registry,
        agent_game_server_core::Config::default(),
        ADMIN.to_owned(),
    );
    let server = Server::start_with_state(state).await;
    let session = server.handshake().await;
    let second_avatar =
        r##"<svg viewBox="0 0 8 8"><rect width="3" height="3" fill="#eaf"/></svg>"##;
    for (nickname, avatar) in [("Alice", AVATAR), ("Bob", second_avatar)] {
        let (error, text) = server
            .call(
                &session,
                "liars_dice_join",
                Value::Object(support::profile_params(nickname, avatar)),
            )
            .await;
        assert!(!error, "{nickname} 的 MCP join 失败: {text}");
        assert_eq!(
            server.state.manager.len(),
            1,
            "不同名片字段只属于入场动作，两位玩家必须同坐一张等待桌"
        );
    }
    // 前两次走的是"缓存/大厅新建或复用"分支；显式指定已有会话才会走到
    // MCP 的 setup_conflict 那条入口。
    let sid = server.state.manager.session_ids()[0].clone();
    let mut existing = support::profile_params("Carol", second_avatar);
    existing.insert("session_id".to_owned(), Value::from(sid));
    existing.insert("player_token".to_owned(), Value::from("probe-token"));
    let (error, text) = server
        .call(&session, "liars_dice_join", Value::Object(existing))
        .await;
    assert!(!error, "指定已有会话的 MCP join 失败: {text}");
    assert_eq!(server.state.manager.len(), 1);
    {
        let log = log.lock().unwrap();
        support::assert_profile_free(&log.created, "MCP 新建的引擎工厂");
        support::assert_profile_free(&log.conflicts, "MCP 已有会话的 setup_conflict");
        support::assert_profile_free(&log.actions, "MCP join 到达引擎的动作参数");
        assert!(
            log.actions
                .iter()
                .any(|keys| keys.iter().any(|key| key == "player_name")),
            "框架要把昵称填进 player_name：{:?}",
            log.actions
        );
    }
    support::assert_profile_free(&support::take_validator_seen(), "MCP 的 validate_create");
}

#[tokio::test]
async fn initialize_returns_a_session_id_without_redirecting() {
    let server = Server::start().await;
    let session = server.handshake().await;
    assert_ne!(session, String::new());
}

#[tokio::test]
async fn two_handshakes_get_different_sessions() {
    let server = Server::start().await;
    let first = server.handshake().await;
    let second = server.handshake().await;
    assert_ne!(first, second, "每次 initialize 都是独立连接");
}

#[tokio::test]
async fn tools_are_listed_with_their_required_fields() {
    let server = Server::start().await;
    let session = server.handshake().await;
    let tools = server.list_tools(&session).await;

    assert_eq!(tools.len(), 10, "{tools:?}");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or_default())
        .collect();
    for expected in [
        "guess_number_start",
        "guess_number_guess",
        "guess_number_state",
        "liars_dice_join",
        "liars_dice_state",
        "liars_dice_bid",
        "liars_dice_challenge",
        "texas_holdem_join",
        "texas_holdem_state",
        "texas_holdem_action",
    ] {
        assert!(names.contains(&expected), "缺少工具 {expected}: {names:?}");
    }

    let bid = tools
        .iter()
        .find(|tool| tool["name"] == "liars_dice_bid")
        .unwrap();
    assert_eq!(
        bid["inputSchema"]["required"],
        json!(["player_index", "player_token", "quantity", "face"])
    );
}

// ═══════════════════════════════════════════
// 一局游戏走完
// ═══════════════════════════════════════════

#[tokio::test]
async fn a_game_can_be_started_and_played_through_mcp() {
    let server = Server::start().await;
    let session = server.handshake().await;

    let (error, text) = server.call(&session, "guess_number_start", json!({})).await;
    assert!(!error, "{text}");
    assert!(text.contains("猜测"), "{text}");

    let (error, text) = server
        .call(&session, "guess_number_guess", json!({"number": 50}))
        .await;
    assert!(!error, "{text}");
    assert!(!text.contains("{missing:"), "提示词不能降级: {text}");
}

#[tokio::test]
async fn a_multiplayer_game_returns_a_token_per_player() {
    let server = Server::start().await;
    let session = server.handshake().await;

    let (error, text) = server
        .call(
            &session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice"}),
        )
        .await;
    assert!(!error, "{text}");
    assert!(
        text.contains("token"),
        "join 的提示词必须带上 token: {text}"
    );
    assert!(text.contains("1/2"), "大厅提示应显示人数: {text}");
}

#[tokio::test]
async fn tools_without_a_session_only_allow_starting_actions() {
    let server = Server::start().await;
    let session = server.handshake().await;

    // 全新连接、直接 bid：不该静默建出一局空对局
    let (error, text) = server
        .call(
            &session,
            "liars_dice_bid",
            json!({"player_index": 0, "player_token": "x", "quantity": 1, "face": 2}),
        )
        .await;
    assert!(error, "没有对局时 bid 必须失败: {text}");
    assert!(text.contains("还没有对局"), "{text}");
    assert_eq!(server.state.manager.len(), 0, "不能建出空对局");
}

#[tokio::test]
async fn an_unknown_tool_is_a_client_error_and_creates_nothing() {
    let server = Server::start().await;
    let session = server.handshake().await;

    let (error, text) = server.call(&session, "liars_dice_nope", json!({})).await;
    assert!(error, "{text}");
    assert!(text.contains("未知工具"), "{text}");
    assert_eq!(server.state.manager.len(), 0);
}

#[tokio::test]
async fn an_unregistered_prefix_is_rejected() {
    let server = Server::start().await;
    let session = server.handshake().await;

    let (error, _text) = server
        .call(&session, "totally_unknown_tool", json!({}))
        .await;
    assert!(error);
    assert_eq!(server.state.manager.len(), 0);
}

// ═══════════════════════════════════════════
// 身份：token 优先于连接
// ═══════════════════════════════════════════

#[tokio::test]
async fn the_same_token_returns_to_the_same_game_across_connections() {
    let server = Server::start().await;

    // 第一条连接：Alice 入场，拿到 token
    let first_session = server.handshake().await;
    let (error, text) = server
        .call(
            &first_session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice"}),
        )
        .await;
    assert!(!error, "{text}");
    let token = extract_token(&text).expect("提示词里应有 token");

    // 第二条连接：带着同一个 token 进来
    let second_session = server.handshake().await;
    let (error, text) = server
        .call(
            &second_session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice", "player_token": token}),
        )
        .await;
    assert!(!error, "{text}");
    assert_eq!(
        server.state.manager.len(),
        1,
        "同一 token 必须回到原对局，而不是各开一局"
    );
}

/// **无状态模式下单人对局不能丢。**
///
/// 这条用例复现了一个真实缺陷，触发条件不是"重连"，而是**协议版本协商**：
///
/// 1. DSH 的 MCP 客户端用 `versionNegotiation: { mode: "auto" }`（插件硬编码，
///    配置里改不了），connect 时先发一个 `server/discover` 探测；
/// 2. 服务端的 `supportedVersions` 里列出了 `2026-07-28`，落在客户端认的
///    modern 集合内，于是客户端判定为 **modern**，走无状态路径：**不发
///    `initialize`、不拿 `Mcp-Session-Id`**；
/// 3. 服务端的连接级缓存按 `Mcp-Session-Id` 记账。没有这个头时
///    `session_key_of()` 回落到同一个常量键 `__no_http_session__`，而
///    `STARTING_ACTIONS` 里的 `start` 分支会先 `cache.forget()` 再建局——
///    于是**每一次 `guess_number_start` 都会把上一次的缓存抹掉**，
///    同一个无头连接上的 `guess` 永远找不到刚建的那一局。
///
/// 观测到的症状：agent 反复 `start`（每次都成功、每次都在后台新建一局），
/// 而 `guess` / `state` 永远回「还没有对局」。
///
/// 单人游戏没有 `player_token` 可作身份回落，只能靠这个缓存，所以必现；
/// 多人游戏有 token 兜底，不受影响。
///
/// 这里的客户端形状按实测复刻：discover → 无 session 头的连续 `tools/call`。
#[tokio::test]
async fn a_single_player_game_survives_a_stateless_client() {
    let server = Server::start().await;

    // 第一步：开局（无 Mcp-Session-Id 头，模拟 modern 无状态客户端）
    let (error, text) = server.stateless_call("guess_number_start", json!({})).await;
    assert!(!error, "{text}");
    let started = server.state.manager.len();
    assert_eq!(started, 1, "开局必须建出一局");

    // 第二步：同一条无头连接上继续猜 —— 必须落在刚建的那一局上
    let (error, text) = server
        .stateless_call("guess_number_guess", json!({"number": 50}))
        .await;
    assert!(
        !error,
        "同一个无状态客户端必须能继续玩它自己刚开的单人局，实际拿到: {text}"
    );

    let (error, text) = server.stateless_call("guess_number_state", json!({})).await;
    assert!(!error, "{text}");

    assert_eq!(
        server.state.manager.len(),
        started,
        "后续调用不该悄悄再开一局"
    );
}

#[tokio::test]
async fn an_explicit_session_id_without_a_token_is_rejected() {
    let server = Server::start().await;
    let session = server.handshake().await;

    // 先在服务端造一局两人对局（直接走 manager，省掉两次 join 的往返）
    let created = server
        .state
        .manager
        .create(
            "liars_dice",
            CreateParams::new(serde_json::Map::new()),
            std::time::Instant::now(),
        )
        .await
        .unwrap();
    let sid = created.id.clone();

    let (error, text) = server
        .call(
            &session,
            "liars_dice_state",
            json!({"session_id": sid, "player_index": 0, "timeout": 0}),
        )
        .await;
    assert!(error, "显式 session_id 无 token 必须拒绝: {text}");
    assert!(text.contains("player_token"), "{text}");
}

#[tokio::test]
async fn a_session_id_of_another_game_type_is_rejected() {
    let server = Server::start().await;
    let session = server.handshake().await;

    let created = server
        .state
        .manager
        .create(
            "liars_dice",
            CreateParams::new(serde_json::Map::new()),
            std::time::Instant::now(),
        )
        .await
        .unwrap();

    let (error, text) = server
        .call(
            &session,
            "guess_number_state",
            json!({"session_id": created.id}),
        )
        .await;
    assert!(error, "{text}");
    assert!(text.contains("不能用于"), "{text}");
}

#[tokio::test]
async fn a_bad_token_fails_fast_over_mcp() {
    // Python 版的 P1-2：MCP 侧曾经先等待、后校验
    let server = Server::start().await;
    let session = server.handshake().await;

    // 用真实工具凑一局两人对局
    let (error, alice) = server
        .call(
            &session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice"}),
        )
        .await;
    assert!(!error, "{alice}");
    let (error, _bob) = server
        .call(
            &session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Bob"}),
        )
        .await;
    assert!(!error);

    let started = std::time::Instant::now();
    let (error, text) = server
        .call(
            &session,
            "liars_dice_state",
            json!({"player_index": 0, "player_token": "not-mine"}),
        )
        .await;
    let elapsed = started.elapsed();

    assert!(error, "{text}");
    assert!(text.contains("不匹配"), "{text}");
    assert!(
        elapsed < Duration::from_secs(1),
        "错 token 必须 fast-fail，实际等了 {elapsed:?}"
    );
}

#[tokio::test]
async fn timeout_zero_does_not_block_over_mcp() {
    let server = Server::start().await;
    let session = server.handshake().await;

    let (error, alice) = server
        .call(
            &session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice"}),
        )
        .await;
    assert!(!error, "{alice}");
    let token = extract_token(&alice).unwrap();
    let (error, _bob) = server
        .call(
            &session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Bob"}),
        )
        .await;
    assert!(!error);

    let started = std::time::Instant::now();
    let (error, text) = server
        .call(
            &session,
            "liars_dice_state",
            json!({"player_index": 0, "player_token": token, "timeout": 0}),
        )
        .await;
    assert!(!error, "{text}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "timeout=0 不该挂起"
    );
}

#[tokio::test]
async fn a_blocking_state_call_returns_when_the_opponent_acts() {
    let server = Arc::new(Server::start().await);

    // 两个玩家 = 两条 MCP 连接。这既是真实部署的样子（每个 Agent 一条连接），
    // 也避开了一个**传输层**事实：legacy session 模式下同一条会话内的请求是
    // 串行处理的，同一会话里并发 state + bid 会互相等，与阻塞等待无关。
    let alice_session = server.handshake().await;
    let bob_session = server.handshake().await;

    let (error, alice) = server
        .call(
            &alice_session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice"}),
        )
        .await;
    assert!(!error, "{alice}");
    let alice_token = extract_token(&alice).unwrap();
    let (error, bob) = server
        .call(
            &bob_session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Bob"}),
        )
        .await;
    assert!(!error, "{bob}");
    let bob_token = extract_token(&bob).unwrap();

    // 谁是先手由服务端随机决定
    let current = {
        let snapshots = server.state.manager.snapshots().await;
        snapshots
            .first()
            .and_then(|row| row.state.get("current_turn"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let current = usize::try_from(current).unwrap_or(0);
    let waiter = 1 - current;
    assert_ne!(current, waiter);
    let (waiter_session, waiter_token, actor_session, actor_token) = if waiter == 0 {
        (
            alice_session.clone(),
            alice_token.clone(),
            bob_session.clone(),
            bob_token.clone(),
        )
    } else {
        (
            bob_session.clone(),
            bob_token.clone(),
            alice_session.clone(),
            alice_token.clone(),
        )
    };

    // 对手在 100ms 后叫数，把回合交出去
    let background = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            server
                .call(
                    &actor_session,
                    "liars_dice_bid",
                    json!({
                        "player_index": current,
                        "player_token": actor_token,
                        "quantity": 1,
                        "face": 2,
                    }),
                )
                .await
        })
    };

    let started = std::time::Instant::now();
    let (error, text) = server
        .call(
            &waiter_session,
            "liars_dice_state",
            json!({"player_index": waiter, "player_token": waiter_token, "timeout": 20}),
        )
        .await;
    let elapsed = started.elapsed();

    let (bid_error, bid_text) = background.await.unwrap();
    assert!(!bid_error, "{bid_text}");
    assert!(!error, "{text}");
    assert!(
        elapsed < Duration::from_secs(5),
        "对手行动后应立刻返回，实际等了 {elapsed:?}"
    );
    // 等到的是"轮到你了"，不是"还没轮到你"
    assert!(
        text.contains("轮到你了"),
        "被对手行动唤醒后应轮到调用方: {text}"
    );
}

/// 从 join 的提示词里取出 token（`🎲 你是玩家 0，token: xxxx`）。
fn extract_token(prompt: &str) -> Option<String> {
    let marker = "token: ";
    let start = prompt.find(marker)? + marker.len();
    let rest = &prompt[start..];
    let end = rest.find('\n').unwrap_or(rest.len());
    Some(rest[..end].trim().to_owned())
}

#[tokio::test]
async fn the_admin_websocket_rejects_missing_and_wrong_tokens() {
    // WebSocket 不能设自定义头，token 走查询参数；不匹配以 1008 关闭。
    // `tokio-tungstenite` 不在依赖里，这里退一步用 axum 的会话升级前置检查：
    // 无 token 的握手必须得到 403（不是升级成功的 101）。
    let server = Server::start().await;
    let response = Server::client()
        .get(format!("{}/api/v1/admin/ws", server.base))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403, "无 token 的 WS 必须被拒绝");

    let response = Server::client()
        .get(format!("{}/api/v1/admin/ws?token=wrong", server.base))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403, "错 token 的 WS 必须被拒绝");
}

// ═══════════════════════════════════════════
// 德州扑克：工具动作的动词在参数里
// ═══════════════════════════════════════════

#[tokio::test]
async fn a_conflicting_stack_bb_opens_a_new_table_over_mcp() {
    // 第一人定桌后，后来者传了不同的 starting_stack_bb 必须另开一桌；
    // 连接缓存不能把这次 join 拉回旧桌。
    let server = Server::start().await;
    let session = server.handshake().await;

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice", "player_count": 2, "starting_stack_bb": 20}),
        )
        .await;
    assert!(!error, "{text}");
    assert_eq!(server.state.manager.len(), 1);

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({"avatar_svg": AVATAR, "nickname": "Bob", "starting_stack_bb": 100}),
        )
        .await;
    assert!(!error, "{text}");
    assert_eq!(
        server.state.manager.len(),
        2,
        "starting_stack_bb 冲突必须另开一桌，而不是被连接缓存拉回旧桌"
    );
}

#[tokio::test]
async fn join_validation_runs_even_with_token_or_session_id() {
    let server = Server::start().await;
    let session = server.handshake().await;
    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice", "player_count": 2}),
        )
        .await;
    assert!(!error, "{text}");
    let token = extract_token(&text).expect("提示词里应有 token");
    let session_id = server
        .state
        .manager
        .session_ids()
        .into_iter()
        .next()
        .expect("应有一张等待桌");

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice", "player_token": token, "small_blind": 10}),
        )
        .await;
    assert!(error, "带有效 token 也不能绕过旧参数校验: {text}");
    assert!(text.contains("small_blind"), "{text}");

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({
                "avatar_svg": AVATAR, "nickname": "Alice",
                "player_token": token,
                "session_id": session_id,
                "starting_stack_bb": 19,
            }),
        )
        .await;
    assert!(error, "显式 session_id 也不能绕过范围校验: {text}");
    assert!(text.contains("starting_stack_bb"), "{text}");

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice", "player_token": token, "seed": 1}),
        )
        .await;
    assert!(error, "带有效 token 也不能指定 seed: {text}");
    assert!(text.contains("seed"), "{text}");

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({
                "avatar_svg": AVATAR, "nickname": "Alice",
                "player_token": token,
                "starting_stack_bb": 20,
            }),
        )
        .await;
    assert!(error, "带有效 token 也不能忽略与目标桌冲突的参数: {text}");
    assert!(text.contains("另开一桌"), "{text}");
    assert_eq!(server.state.manager.len(), 1, "非法 join 不能建局或入座");
}

#[tokio::test]
async fn a_finished_liars_dice_cache_does_not_block_a_new_join() {
    use std::time::Instant;

    let server = Server::start().await;
    let session = server.handshake().await;

    let (error, text) = server
        .call(
            &session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice", "player_count": 2, "dice_per_player": 1}),
        )
        .await;
    assert!(!error, "{text}");
    let (error, text) = server
        .call(
            &session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Bob", "player_count": 2, "dice_per_player": 1}),
        )
        .await;
    assert!(!error, "{text}");

    let id = server
        .state
        .manager
        .session_ids()
        .into_iter()
        .next()
        .expect("应有一局");
    {
        let finished = server.state.manager.get(&id).expect("对局应存在");
        let mut engine = finished.engine.lock().await;
        let _ = engine
            .check_timeout(Instant::now() + Duration::from_secs(300))
            .unwrap();
        assert!(engine.is_finished(), "超时后应结束一局 1 颗骰子的对局");
    }

    let (error, text) = server
        .call(
            &session,
            "liars_dice_join",
            json!({"avatar_svg": AVATAR, "nickname": "Charlie"}),
        )
        .await;
    assert!(
        !error,
        "已结束对局的连接缓存必须被丢弃，而不是让新玩家报“对局已开始”: {text}"
    );
    assert_eq!(server.state.manager.len(), 2, "应新建一张等待桌");
}

#[tokio::test]
async fn removed_table_parameters_are_rejected_over_mcp() {
    let server = Server::start().await;
    let session = server.handshake().await;
    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice", "player_count": 2}),
        )
        .await;
    assert!(!error, "{text}");
    assert_eq!(server.state.manager.len(), 1);

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({"avatar_svg": AVATAR, "nickname": "Bob", "small_blind": 10}),
        )
        .await;
    assert!(error, "旧参数必须被拒绝: {text}");
    assert!(text.contains("small_blind"), "{text}");
    assert!(text.contains("不再是建桌参数"), "{text}");
    assert_eq!(server.state.manager.len(), 1, "非法请求不能新建对局");
}

#[tokio::test]
async fn a_texas_holdem_table_can_be_played_through_mcp() {
    // `texas_holdem_action` 的工具名后缀是 "action"，真正的动词在参数里。
    // 这条用例走真实的 MCP 调用链，证明引擎接受这种形状。
    let server = Server::start().await;
    let session = server.handshake().await;

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({"avatar_svg": AVATAR, "nickname": "Alice", "player_count": 2}),
        )
        .await;
    assert!(!error, "{text}");
    let alice = extract_token(&text).expect("提示词里应有 token");

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_join",
            json!({"avatar_svg": AVATAR, "nickname": "Bob"}),
        )
        .await;
    assert!(!error, "{text}");
    let bob = extract_token(&text).expect("提示词里应有 token");

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_action",
            json!({"player_index": 0, "player_token": alice, "action": "call"}),
        )
        .await;
    assert!(!error, "{text}");
    let (error, text) = server
        .call(
            &session,
            "texas_holdem_action",
            json!({"player_index": 1, "player_token": bob, "action": "check"}),
        )
        .await;
    assert!(!error, "{text}");

    let (error, text) = server
        .call(
            &session,
            "texas_holdem_state",
            json!({"player_index": 1, "player_token": bob, "timeout": 0}),
        )
        .await;
    assert!(!error, "{text}");
    assert!(text.contains("公共牌"), "换街之后提示词要带公共牌: {text}");
    assert_eq!(
        server.state.manager.len(),
        1,
        "两名玩家必须坐在同一张桌子上"
    );
}

// ═══════════════════════════════════════════
// 入场名片：MCP 与 REST 共用同一份校验
// ═══════════════════════════════════════════

/// 缺名片的 `join` 在 MCP 上同样必须被拒，且拒绝要快。
///
/// 这条与 `http_contract.rs` 里那条成对存在：两条通道各写一遍校验时，语义曾经
/// 分叉成"一条立刻报错、另一条先等满预算"。名片校验住在 `GameManager::act`
/// 里，所以这里要证明的是"这条通道确实走到了它"。
#[tokio::test]
async fn a_join_without_a_profile_fails_fast_over_mcp() {
    let server = Server::start().await;
    let session = server.handshake().await;

    // 每一条都要点名**是哪个字段**的问题。只断言"失败"挡不住一个退化了的状态：
    // 闸门被摘掉之后，引擎自己也会因为缺 `player_name` 报错——同样失败、同样很快，
    // 用例照样绿。理由里带着 `nickname` / `avatar_svg` / `头像` 才证明拒绝来自闸门。
    for (arguments, expected) in [
        (json!({"nickname": "Alice"}), "avatar_svg"),
        (json!({"avatar_svg": AVATAR}), "nickname"),
        (
            json!({"nickname": "Alice", "avatar_svg": "<svg><script>x</script></svg>"}),
            "头像",
        ),
    ] {
        let started = std::time::Instant::now();
        let (error, text) = server
            .call(&session, "liars_dice_join", arguments.clone())
            .await;
        assert!(error, "{arguments} 必须被拒: {text}");
        assert!(
            text.contains(expected),
            "{arguments} 的拒绝理由里必须提到 {expected}: {text}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "缺名片必须立刻失败，不能先等满预算：{text}"
        );
    }
}

/// 名字只有一个来源：MCP 工具面里已经没有 `player_name` 了。
#[tokio::test]
async fn the_join_tool_no_longer_offers_player_name() {
    let server = Server::start().await;
    let session = server.handshake().await;
    let tools = server.list_tools(&session).await;
    let join = tools
        .iter()
        .find(|tool| tool["name"] == "liars_dice_join")
        .expect("必须有 join 工具");
    let properties = join["inputSchema"]["properties"].as_object().unwrap();
    assert!(properties.get("nickname").is_some(), "{properties:?}");
    assert!(properties.get("avatar_svg").is_some(), "{properties:?}");
    assert!(
        properties.get("player_name").is_none(),
        "player_name 已由 nickname 取代，工具面不该再暴露它：{properties:?}"
    );
}
