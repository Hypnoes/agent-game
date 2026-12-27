//! Admin 端点与观战大厅。
//!
//! 这里是**唯一**能看到秘密信息（`target` / 底牌 / 骰面 / `seed`）的出口，全部
//! 强制 `X-Admin-Token`。Admin token 在启动时解析一次：有
//! `AGENT_GAME_ADMIN_TOKEN` 就用它，没有就随机生成，绝不退化成"不设 token 就不校验"。
//!
//! `/admin` 返回的页面是**只读**观战台：实时模式调列表接口与推送通道，回放模式
//! 换成两条录制接口；两种模式都不发任何写请求——`/api/v1/games/{id}/actions`
//! 是 Agent 的入口，观战的一端不该握有它。

use std::sync::Arc;

use agent_game_server_core::GameManager;
use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::broadcast::AdminBroadcast;
use crate::error::ApiError;
use crate::state::AppState;

/// 观战大厅页面（编译期内置）。
const DASHBOARD: &str = include_str!("templates/admin.html");

/// 单个录制文件的读取上限。
///
/// 录制是给复盘用的，不是给日志归档用的：读一个几百 MB 的文件只会把服务卡住。
/// 上限**按单个文件**算（一局一个文件），32 MB 对一局来说绰绰有余——
/// 德州每帧约 2 KB，五十手的整局也就几百帧。
const MAX_REPLAY_BYTES: u64 = 32 * 1024 * 1024;

/// 从请求头取 admin token。
///
/// 只认请求头，不认查询参数：查询参数会进访问日志。唯一的例外是
/// `/admin` 页面本身与 WebSocket 握手（浏览器不能给 WS 设自定义头）。
fn admin_token_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-admin-token")
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
        .filter(|value| !value.is_empty())
}

/// Admin 鉴权。失败一律 403——不区分"没带"与"带错"，避免给探测者任何提示。
fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let presented = admin_token_header(headers).unwrap_or_default();
    if state.token_matches(&presented) {
        Ok(())
    } else {
        Err(ApiError::forbidden("forbidden"))
    }
}

/// `GET /api/v1/admin/games`
pub async fn list_games(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, &headers)?;
    let rows: Vec<Value> = state
        .manager
        .snapshots()
        .await
        .into_iter()
        .map(|snapshot| snapshot.to_json())
        .collect();
    // 列表信封带一个锚点：`created_at` 是距进程启动的偏移，页面要加回绝对时间
    // 才能显示开局钟点。让页面自己反推就只能假设"最新那局刚刚开局"。
    Ok(Json(json!({
        "games": rows,
        "process_started_at": state.started_at_unix_ms(),
    })))
}

/// `GET /api/v1/admin/games/{session_id}` —— 单局详情。
///
/// 秘密的出口是**整个 admin 面**：列表的元素里也带同一份 `admin_view`，
/// 所以两者都必须过 `require_admin`，不要拿"列表不含秘密"当假设。
pub async fn game_detail(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, &headers)?;
    let session = state
        .manager
        .get(&session_id)
        .ok_or_else(|| ApiError::not_found("not found"))?;
    let engine = session.engine.lock().await;
    let view = engine.admin_view();
    drop(engine);

    Ok(Json(json!({
        "session_id": session.id,
        "game_type": session.game_type,
        "display_name": session.display_name,
        "state": view,
    })))
}

/// `GET /api/v1/admin/replays` —— 录制列表。
///
/// 没开录制（`--record-dir` 未传）时返回空列表加 `recording: false`，
/// 不是 404：页面要能区分"没录"与"这条不存在"。
pub async fn list_replays(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, &headers)?;
    let dir = state.record_dir().map(std::path::Path::to_path_buf);
    // 读盘与逐行解析是同步的：留在 async 里会占住一个 tokio worker，而这个
    // worker 同时还要服务对局请求。搬到阻塞线程池，观战把磁盘读满也不拖累对局。
    let scanning = dir.clone();
    let rows = match scanning {
        Some(dir) => tokio::task::spawn_blocking(move || {
            crate::recorder::list_recordings(&dir, MAX_REPLAY_BYTES)
        })
        .await
        .unwrap_or_default(),
        None => Vec::new(),
    };
    Ok(Json(json!({
        "recording": dir.is_some(),
        "replays": rows,
    })))
}

/// `GET /api/v1/admin/replays/{id}` —— 一条录制的 meta 与全部帧。
///
/// `id` 直接来自 URL，拼路径前过 [`crate::recorder::replay_id_is_valid`]：
/// 录制文件里是全部秘密（底牌、骰面、`seed`），一个 `../` 就能读到进程能读的
/// 任何文件。
pub async fn get_replay(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, &headers)?;
    let Some(dir) = state.record_dir() else {
        return Err(ApiError::not_found("没有开启录制"));
    };
    if !crate::recorder::replay_id_is_valid(&id) {
        return Err(ApiError::invalid("非法的录制 id"));
    }
    // 与列表同理：读一个 32 MB 的录制不该占着 async worker。
    let owned = dir.to_path_buf();
    let wanted = id.clone();
    let (meta, frames) = tokio::task::spawn_blocking(move || {
        crate::recorder::read_replay(&owned, &wanted, MAX_REPLAY_BYTES)
    })
    .await
    .unwrap_or_else(|error| Err(std::io::Error::other(format!("读取任务失败: {error}"))))
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => ApiError::not_found("录制不存在"),
        // 输入问题（超上限、不是录制文件）是 400；读不出来是服务端的
        // 错，报成 `invalid_input` 会让运维去查请求而不是查磁盘。
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => {
            ApiError::invalid(error.to_string())
        }
        _ => ApiError::internal(format!("读取录制失败: {error}")),
    })?;
    Ok(Json(json!({ "meta": meta, "frames": frames })))
}

/// `POST /api/v1/admin/prompts/reload`
///
/// 重载所有引擎的提示词模板。模板来自内置资产（或 `AGENT_GAME_PROMPT_DIR`
/// 指定的目录），所以"重载"的实际效果是重新读盘。
pub async fn reload_prompts(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, &headers)?;
    let reloaded = crate::state::reload_all_prompts(&state);
    Ok(Json(json!({ "ok": true, "reloaded": reloaded })))
}

/// `/admin` 的查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct DashboardQuery {
    pub token: Option<String>,
}

/// `GET /admin?token=`
///
/// 页面本身不含秘密，但也不能把 token 交给匿名访问者：
/// - `?token=` 匹配，或 `X-Admin-Token` 头匹配 → 注入 `window.ADMIN_TOKEN`，页面能拉数据
/// - 都没带或带错 → 仍返回页面骨架，但它发起的 API 调用会 403
///
/// "会 403"有个例外：凭证一旦成功注入，页面会把它存进本标签页的
/// `sessionStorage` 并在地址栏里抹掉 token。同一个标签页之后再打开不带
/// `?token=` 的 `/admin`，页面仍能拉到数据——这是刷新页面要能继续看的前提。
///
/// 这样既不泄露 token，又不把"缺 token"伪装成 404——运维一眼能看出是没给凭证，
/// 而不是服务挂了。
pub async fn dashboard(
    State(state): State<AppState>,
    Query(query): Query<DashboardQuery>,
    headers: HeaderMap,
) -> Html<String> {
    let presented = query
        .token
        .clone()
        .filter(|value| !value.is_empty())
        .or_else(|| admin_token_header(&headers))
        .unwrap_or_default();

    let html = if !presented.is_empty() && state.token_matches(&presented) {
        let injected = format!(
            "<script>window.ADMIN_TOKEN={}</script>",
            serde_json::to_string(state.admin_token.as_str()).unwrap_or_else(|_| "\"\"".to_owned())
        );
        DASHBOARD.replace("</head>", &format!("{injected}</head>"))
    } else {
        DASHBOARD.to_owned()
    };
    Html(html)
}

/// `GET /api/v1/admin/ws?token=`
///
/// 浏览器 WebSocket 不能设自定义头，所以 token 走查询参数；不匹配以 1008 关闭。
pub async fn admin_socket(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Query(query): Query<DashboardQuery>,
) -> Response {
    let presented = query.token.unwrap_or_default();
    if presented.is_empty() || !state.token_matches(&presented) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": {"code": "forbidden"}})),
        )
            .into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, Arc::clone(&state.broadcast)))
}

async fn handle_socket(mut socket: WebSocket, broadcast: Arc<AdminBroadcast>) {
    let client = broadcast.register_client();
    let mut rx = broadcast.subscribe();
    // 连上就先推一次：页面可能在握手完成前错过上一轮广播
    let _ = broadcast.notify();

    loop {
        tokio::select! {
            outcome = rx.recv() => match outcome {
                Ok(_) => {
                    let payload = json!({"type": "state_changed"}).to_string();
                    if socket.send(Message::Text(payload.into())).await.is_err() {
                        break;
                    }
                }
                // 落后太多：这个客户端下一次收到消息时反正会重新拉全量
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            incoming = socket.recv() => match incoming {
                // 客户端发什么都不处理；断开或报错就退出
                None | Some(Ok(Message::Close(_)) | Err(_)) => break,
                Some(Ok(_)) => {}
            },
        }
    }

    broadcast.unregister_client(client);
}

/// 供集成测试断言"两个 app 实例的广播互不影响"。
#[must_use]
pub fn broadcast_of(state: &AppState) -> &Arc<AdminBroadcast> {
    &state.broadcast
}

/// 让 `IntoResponse` 的返回类型在需要显式标注时可用。
pub type AdminResponse = (StatusCode, Json<Value>);

/// `/api/v1/admin/games` 的管理器视图（测试用）。
#[must_use]
pub fn manager_of(state: &AppState) -> &Arc<GameManager> {
    &state.manager
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只看**代码行**。
    ///
    /// 页面里刻意留了注释解释"为什么必须这样写"，那些注释会提到旧字段名、
    /// 旧写法与游戏名，扫进来就是误报。
    fn code() -> String {
        DASHBOARD
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn admin_token_header_is_read_only_when_non_empty() {
        let mut headers = HeaderMap::new();
        assert_eq!(admin_token_header(&headers), None);
        headers.insert("x-admin-token", "abc".parse().unwrap());
        assert_eq!(admin_token_header(&headers).as_deref(), Some("abc"));
        headers.insert("x-admin-token", "".parse().unwrap());
        assert_eq!(admin_token_header(&headers), None);
    }

    #[test]
    fn require_admin_rejects_missing_and_wrong_tokens() {
        let state = AppState::with_defaults("secret".to_owned());
        let headers = HeaderMap::new();
        assert!(require_admin(&state, &headers).is_err());

        let mut wrong = HeaderMap::new();
        wrong.insert("x-admin-token", "nope".parse().unwrap());
        assert!(require_admin(&state, &wrong).is_err());

        let mut right = HeaderMap::new();
        right.insert("x-admin-token", "secret".parse().unwrap());
        assert!(require_admin(&state, &right).is_ok());
    }

    #[test]
    fn the_spectator_page_ships_the_escape_helper() {
        // 玩家名、叫数留言、引擎的日志文案都直接来自 Agent，拼进 innerHTML
        // 前必须转义。
        assert!(DASHBOARD.contains("function esc("));
        assert!(DASHBOARD.contains("replace(/</g"));
    }

    #[test]
    fn the_spectator_page_reads_the_token_from_the_injected_global() {
        assert!(DASHBOARD.contains("window.ADMIN_TOKEN"));
    }

    #[test]
    fn the_spectator_page_hardcodes_no_game_names_or_phases() {
        // 旧版有两张硬编码表：`TYPE_LABEL`（游戏名）与一张状态优先级表。
        // 它们让"零改动加游戏"名不副实——新游戏必须回来改这个文件。
        // 展示名改由服务端下发（`display_name`），状态只分进行中/已结束。
        let code = code();
        for forbidden in ["TYPE_LABEL", "STATUS_ORDER", "猜数字", "大话骰", "🔢", "🎲"] {
            assert!(
                !code.contains(forbidden),
                "页面代码不该出现硬编码的 {forbidden}"
            );
        }
    }

    #[test]
    fn the_spectator_page_never_writes() {
        // 观战台是**只读**的。`/api/v1/games/{id}/actions` 是 Agent 的入口，
        // 页面不伸手：它会被投到大屏上、被截图贴进群里，一个误触就是替别人
        // 走了一步（那种 bug 在观战现场无法解释，也撤不回来）。
        //
        // 数据面只有两个 GET 加一条 WS：对局列表（带 state）、推送信号；
        // 回放模式换成录制列表与录制详情。舞台不读 `/games/{id}`——列表已经
        // 带回同一份 `state`，多打一个接口只会多一处"两边不一致"。
        let code = code();
        // 方法名按**带引号的字面量**查，不按裸词查：WebGPU 的
        // `GPUTextureUsage` 里含 `PUT`，裸词匹配会把一条正确的用法报成写请求。
        // 而一个 HTTP 方法在源码里只可能是字符串字面量——引号反而更准。
        for forbidden in [
            "/actions",
            "prompts/reload",
            "'POST'",
            "\"POST\"",
            "'PUT'",
            "\"PUT\"",
            "'PATCH'",
            "\"PATCH\"",
            "'DELETE'",
            "\"DELETE\"",
            "method:",
        ] {
            assert!(
                !code.contains(forbidden),
                "观战页面不该出现 {forbidden}——它没有写操作"
            );
        }
        // 黑名单只能证明"没写这些"，证明不了"只读这几个接口"。这里正向钉住
        // 端点数：新增一个接口必须同时改这条断言，而那是一次有意识的决定。
        // 3 = 列表 + 推送 + 录制（`/replays`，详情由它拼 `/{id}`）。
        let endpoints = code.matches("'/api/").count() + code.matches("\"/api/").count();
        assert_eq!(
            endpoints, 3,
            "观战页面只该有三个接口字面量（列表 + 推送 + 录制），实际：{code}"
        );
    }

    #[test]
    fn secrets_are_read_through_one_gate() {
        // 秘密字段（牌面 / 骰面 / 牌堆 / 随机种子 / 目标数字）只许经
        // `secretOf`（受开关控制，关掉返回 null）与 `secretCount`（只给张数）
        // 读取。散着读就会有人漏掉开关，而"漏掉"在页面上不会报错——它只是
        // 把牌面漏给正在看转播的人。
        //
        // 张数与牌面必须分开：每人几张牌是桌面公开信息，牌面不是。
        let code = code();
        for secret in ["'hole_cards'", "'all_dice'", "'deck'", "'seed'", "'target'"] {
            for line in code.lines() {
                if !line.contains(secret) {
                    continue;
                }
                assert!(
                    line.contains("secretOf(") || line.contains("secretCount("),
                    "{secret} 必须经由 secretOf / secretCount 读取：{line}"
                );
            }
        }
        // 引号写法只挡住一半：`state.hole_cards` 或 `state['target']` 根本不含
        // 那个带引号的字面量。这两种读法也要一条不剩，否则"只有一个取值口"
        // 只是当下恰好如此。
        for key in ["hole_cards", "all_dice", "deck", "seed", "target"] {
            for bypass in [
                format!("state.{key}"),
                format!("state['{key}']"),
                format!("state[\"{key}\"]"),
            ] {
                assert!(
                    !code.contains(&bypass),
                    "{bypass} 绕过了 secretOf / secretCount"
                );
            }
        }
        assert!(DASHBOARD.contains("function secretOf(state, key, index)"));
        assert!(DASHBOARD.contains("function secretCount(state, key, index)"));
        // 开关本身必须真的生效，否则上面两个函数只是改名而已
        assert!(DASHBOARD.contains("if (!view.secrets) return null;"));
    }

    #[test]
    fn the_spectator_page_recognises_structure_not_games() {
        // 桌面、座位、事件流都是从**状态的形状**推出来的，不是从游戏名分支。
        for required in [
            "state.players",
            "state.board",
            "state.current_turn",
            "state.action_log",
            "state.call_history",
            "state.guesses",
            "state.last_hand",
        ] {
            assert!(
                DASHBOARD.contains(required),
                "页面缺少对 {required} 的结构识别"
            );
        }
        // 认不出的字段必须还有出口，否则新引擎的状态只能靠改页面才看得见。
        assert!(DASHBOARD.contains("JSON.stringify(state"));
    }

    #[test]
    fn the_spectator_page_escapes_before_inner_html() {
        // 每个 `innerHTML =` 赋值里出现的插值都必须先经过 `esc(`。
        // 完全精确的检查需要解析 JS，这里退一步：盯住**来自 Agent 的那些
        // 字段**，并且只在**含 HTML 标签的行**上禁止裸插——纯文本构建函数里
        // 拼字符串是没问题的，只要它的输出在调用点整体 `esc()`。
        //
        // 不盯 `${state.max_attempts}` / `${seat.index}` 这类：它们是引擎
        // 自己产生的数字，不是外部输入。
        for suspicious in [
            "${call.message}",
            "${call.player_name}",
            "${game.display_name}",
            "${name}",
            "${who}",
            "${seat.name}",
            "${item.text}",
            "${item.note}",
            "${entry.label}",
        ] {
            for line in DASHBOARD.lines() {
                if !line.contains(suspicious) {
                    continue;
                }
                let builds_html =
                    line.contains("<span") || line.contains("<div") || line.contains("<td");
                assert!(
                    !builds_html,
                    "{suspicious} 直接插进了 HTML 模板行，必须先 esc()：{line}"
                );
            }
        }
        // 正向：每个来自 Agent 的字符串都在调用点整体转义。
        for escaped in [
            "esc(sid)",
            // 事件流里的"谁"：`item.who` 来自引擎，没有就退回座位名（引擎给的
            // `players`）。
            "esc(who)",
            // 聊天式留言与引擎的记录文案。
            "esc(item.note)",
            // 摊牌与收池里的座位名。
            "esc(name)",
            // 左栏摘要（纯文本，由 `esc` 整体包住）。
            "esc(railSummary(game))",
            // 错误文案：fetch 失败的消息里可能带着响应体片段。
            "esc(error.message)",
        ] {
            assert!(DASHBOARD.contains(escaped), "缺少转义点 {escaped}");
        }
        assert!(
            DASHBOARD.contains("state.last_message"),
            "叫数横幅必须读引擎给的 last_message"
        );
        // 大厅里的文字走 `fillText`（画布），它不解析标记，因此不需要 esc——
        // 但"文字不进 HTML"这件事必须成立：场景项只能是数据，不能是 HTML
        // 字符串。这条断言盯住 `buildScene` 里没有 `<span` / `<div`。
        // 切片的取法是 `next()`：按 `function` 切开后**第一段**才是它自己的函数体，
        // 取 `nth(1)` 会落到后面那个函数上——断言就盯着别人的代码了。
        let scene = DASHBOARD
            .split("function buildScene(")
            .nth(1)
            .and_then(|rest| rest.split("\n    function ").next())
            .expect("必须有 buildScene");
        for forbidden in ["<span", "<div", "innerHTML"] {
            assert!(
                !scene.contains(forbidden),
                "场景里不该出现 HTML（{forbidden}）——大厅的画布只吃数据"
            );
        }
        // 事件流的正文走 `richText`：它把牌面字符换成画出来的牌，**其余部分**
        // 必须逐段 esc。少一个 `esc(buffer)` 就等于把整段引擎文案裸插进页面。
        assert!(
            DASHBOARD.contains("richText(item.text)"),
            "事件流正文必须经 richText"
        );
        assert!(
            DASHBOARD.contains("return out + esc(buffer)"),
            "richText 必须转义非牌面部分"
        );
        assert!(
            DASHBOARD.contains("out += esc(buffer)"),
            "richText 遇到牌面时必须先转义已累积的文本"
        );
        // `describeHistoryEvent` / `railSummary` 返回**纯文本**，转义责任在调用点：
        // 它们自己的输出不能被直接拼进 HTML 模板。已经被 `esc(...)` 整体包住的
        // 行当然没问题——那正是要求。
        for builder in ["describeHistoryEvent(", "railSummary("] {
            let allowed = format!("esc({builder}");
            for line in DASHBOARD.lines() {
                if !line.contains(builder) || line.trim_start().starts_with("//") {
                    continue;
                }
                if line.contains(&allowed) {
                    continue;
                }
                let builds_html =
                    line.contains("<span") || line.contains("<div") || line.contains("<td");
                assert!(!builds_html, "{builder} 的输出不能直接进 HTML 模板：{line}");
            }
        }
    }

    #[test]
    fn the_spectator_page_uses_event_delegation_not_inline_handlers() {
        // 旧版把 session id 拼进 `onclick="showDetail('...')"`，那又是一处注入面。
        // 现在用 `data-id` + `addEventListener`。
        assert!(!DASHBOARD.contains("onclick="), "不该有内联事件处理器");
        assert!(DASHBOARD.contains("addEventListener"));
        assert!(DASHBOARD.contains("dataset.id"));
    }

    #[test]
    fn the_spectator_page_reads_only_the_documented_envelope() {
        // 页面依赖的契约只有这些：列表信封的 `games`、每局的
        // `session_id` / `display_name` / `game_type` / `state` / `created_at`，
        // 以及大厅要用的座位卡 `roster` 与座位数 `capacity`。
        // 多依赖一项都是耦合，少一项就画不出座位卡或空位。
        for required in [
            "body.games",
            "body.process_started_at",
            "game.session_id",
            "game.display_name",
            "game.game_type",
            "game.state",
            "game.created_at",
            "game.roster",
            "game.capacity",
        ] {
            assert!(DASHBOARD.contains(required), "页面缺少对 {required} 的读取");
        }
        // 旧字段 `game_name` 已不存在，页面不该再读它
        assert!(!DASHBOARD.contains("game_name"), "不该读旧字段 game_name");
    }

    #[test]
    fn the_venue_renders_on_the_gpu_and_falls_back_to_the_cpu() {
        // 大厅的主路径是 WebGPU：没有它就没有"牌桌"这件事。降级路径同样必须在
        // 页面里存在——一台没有 GPU 的机器上，观战页不能是一片空白。
        for required in [
            "navigator.gpu",
            "requestAdapter",
            "getContext('webgpu')",
            "createRenderPipeline",
            "createShaderModule",
            "copyExternalImageToTexture",
            // 降级后端
            "getContext('2d')",
            // 场景是纯函数：两份渲染器吃同一份数据，否则"有没有 GPU"就成了两种页面
            "function buildScene(",
            "function instancesOf(",
            "function bakeAtlas(",
        ] {
            assert!(DASHBOARD.contains(required), "大厅缺少 {required}");
        }
        // 场景按座位数摆位，不按游戏名分支。
        assert!(DASHBOARD.contains("function seatLayout("));
        assert!(DASHBOARD.contains("function slotCount("));
        // 头像走 `<img>`/`ImageBitmap`，绝不把 SVG 插进 DOM。
        assert!(DASHBOARD.contains("createImageBitmap"), "头像必须走位图");
        assert!(
            !DASHBOARD.contains("innerHTML += svg") && !DASHBOARD.contains("svg\" +"),
            "头像 SVG 不能被拼进 HTML"
        );
        assert!(
            DASHBOARD.contains("data:image/svg+xml"),
            "头像必须以 data URI 交给位图解码"
        );
    }

    #[test]
    fn the_venue_never_puts_a_nickname_into_markup() {
        // 昵称来自 Agent。画布上它是 `fillText` 的参数（不解析标记），HTML 上它
        // 必须过 `esc(`。这条盯住"座位卡只走画布"这一步没被谁改回 innerHTML。
        let card = DASHBOARD
            .split("function seatLabel(")
            .nth(1)
            .and_then(|rest| rest.split("\n    function ").next())
            .expect("必须有 seatLabel");
        for forbidden in ["<span", "<div", "innerHTML"] {
            assert!(!card.contains(forbidden), "座位名不该进 HTML：{forbidden}");
        }
        // 昵称只在画布上出现一次名字牌，且那一条是 `kind: 'text'`。
        assert!(DASHBOARD.contains("kind: 'text'"), "座位卡必须是画布文本项");
    }
}
