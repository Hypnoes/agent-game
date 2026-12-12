//! 后台轮询：结算超时 + 状态有变就广播。
//!
//! 这是周期性地对**所有**对局结算超时的地方（REST 的 state 分支也会就地结算一次，
//! 那是为了不让调用方等后台轮询）。循环一旦退出，所有对局都不再超时、session
//! 永不回收、admin 页面永远不再更新，而且悄无声息。
//!
//! 所以这里的防线不是 `catch_unwind`：整个 workspace 禁止 `unsafe`，
//! 请求路径上的 `unwrap`/`expect`/`panic` 也被 clippy 禁掉，能 panic 的地方
//! 只剩下"库内部 bug"。防线是这样两层：
//!
//! 1. 每条引擎的 `check_timeout` 返回 `Result`，错误逐 session 隔离（manager 里做）。
//! 2. 轮询任务由一个监督者持有：任务一旦退出就记 `error!` 并重启，而不是让
//!    服务静默失去超时结算能力。见 [`spawn`]。

use std::sync::Arc;
use std::time::Duration;

use agent_game_server_core::GameManager;

use crate::broadcast::AdminBroadcast;
use crate::recorder::Recorder;

/// 结算所有超时，返回产生的事件。
pub async fn settle_timeouts(manager: &Arc<GameManager>) -> Vec<serde_json::Value> {
    settle_timeouts_at(manager, std::time::Instant::now()).await
}

/// 按给定的"现在"结算超时。
///
/// 超时判定要等真实的几十秒，测试等不起；把时间点做成参数后，"超时被回收"
/// 这一类路径可以当场造出来。
pub async fn settle_timeouts_at(
    manager: &Arc<GameManager>,
    now: std::time::Instant,
) -> Vec<serde_json::Value> {
    manager
        .check_timeouts(now)
        .await
        .into_iter()
        .map(|record| record.to_json())
        .collect()
}

/// 一轮完整的刷新：抓帧 → 结算超时 → 算签名 → 有变就广播。
///
/// 返回本轮的签名（`None` 表示序列化失败），以及是否真的广播了。
///
/// 抓帧排在结算之前：`check_timeouts` 见到超时是把对局**当场回收**，回收之后
/// `snapshots()` 里就没有它了。先结算再抓，超时那一局的录制会停在更早的某一轮
/// （`finished_retention` 之内还可观察，超时是立即消失），丢的是超时前最后一份
/// 桌面——复盘最想看的那一段。代价是每轮都调一次录制器，但录制器按每个 session
/// 自己的签名去重，重复的一轮只多一次快照、不会多一帧。
///
/// 超时**终局**那一帧仍然拿不到：引擎在 `check_timeouts` 里被判负并连同 session
/// 一起移除，从未以快照形式存在过。这是这套录制口径的边界，不是本函数的疏漏。
pub async fn refresh_once(
    manager: &Arc<GameManager>,
    broadcast: &AdminBroadcast,
    recorder: Option<&Recorder>,
) -> (Option<String>, bool) {
    refresh_once_at(manager, broadcast, recorder, std::time::Instant::now()).await
}

/// 按给定的"现在"跑一轮刷新。生产路径走 [`refresh_once`]，这里只为让
/// "超时被回收"这类要等真实时长的路径能在测试里当场发生。
pub async fn refresh_once_at(
    manager: &Arc<GameManager>,
    broadcast: &AdminBroadcast,
    recorder: Option<&Recorder>,
    now: std::time::Instant,
) -> (Option<String>, bool) {
    if let Some(recorder) = recorder {
        recorder.capture(manager).await;
    }
    settle_timeouts_at(manager, now).await;
    let signature = manager.state_signature().await;

    let unchanged = match (&signature, broadcast.last_signature()) {
        (Some(current), Some(previous)) => *current == previous,
        // 序列化失败（`None`）时强制广播：一次失败不能让页面永久静默
        (None, _) | (Some(_), None) => false,
    };
    if unchanged {
        return (signature, false);
    }
    broadcast.set_last_signature(signature.clone());
    broadcast.notify();
    (signature, true)
}

/// 轮询循环本体。
pub async fn run_loop(
    manager: Arc<GameManager>,
    broadcast: Arc<AdminBroadcast>,
    interval: Duration,
    recorder: Option<Arc<Recorder>>,
) {
    let mut ticker = tokio::time::interval(interval);
    // 错过的拍子延期处理，而不是一次性补发一串（补发会让结算瞬间跑很多次）
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        refresh_once(&manager, &broadcast, recorder.as_deref()).await;
    }
}

/// 启动轮询任务。
///
/// 返回值是监督任务：循环若因 panic 退出，监督者记 `error!` 并重启它。
/// 这是"单点静默失效"的唯一防线——没有它，一次库内部 panic 会让整个服务
/// 悄悄不再结算超时。
#[must_use]
pub fn spawn(
    manager: Arc<GameManager>,
    broadcast: Arc<AdminBroadcast>,
    interval: Duration,
    recorder: Option<Arc<Recorder>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let handle = tokio::spawn(run_loop(
                Arc::clone(&manager),
                Arc::clone(&broadcast),
                interval,
                recorder.clone(),
            ));
            match handle.await {
                Ok(()) => {
                    // 循环正常返回只可能是任务被取消；退出监督
                    return;
                }
                Err(error) if error.is_cancelled() => return,
                Err(error) => {
                    tracing::error!(%error, "admin 轮询任务异常退出，重启它");
                    // 重启前给一点间隔，避免 panic 循环把日志刷爆
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_game_server_core::games::GuessNumberEngine;
    use agent_game_server_core::{Config, GameMeta, PlayerMode, Registry};

    fn manager() -> Arc<GameManager> {
        manager_with(Config::default())
    }

    fn manager_with(config: Config) -> Arc<GameManager> {
        let mut registry = Registry::new();
        registry.register(GameMeta::new(
            "guess_number",
            PlayerMode::Single,
            |params, config| {
                GuessNumberEngine::new(params, config)
                    .map(|engine| Box::new(engine) as agent_game_server_core::BoxedEngine)
            },
        ));
        Arc::new(GameManager::new(registry, config))
    }

    #[tokio::test]
    async fn the_first_round_broadcasts() {
        let manager = manager();
        let broadcast = AdminBroadcast::new();
        let (signature, announced) = refresh_once(&manager, &broadcast, None).await;
        assert!(signature.is_some());
        assert!(announced, "第一次没有历史签名，必须广播");
    }

    #[tokio::test]
    async fn an_unchanged_state_is_not_rebroadcast() {
        let manager = manager();
        let broadcast = AdminBroadcast::new();
        refresh_once(&manager, &broadcast, None).await;
        let (_signature, announced) = refresh_once(&manager, &broadcast, None).await;
        assert!(!announced, "状态没变就不该重复推送");
    }

    #[tokio::test]
    async fn a_new_session_changes_the_signature() {
        let manager = manager();
        let broadcast = AdminBroadcast::new();
        refresh_once(&manager, &broadcast, None).await;

        manager
            .create(
                "guess_number",
                agent_game_server_core::CreateParams::default(),
                std::time::Instant::now(),
            )
            .await
            .unwrap();

        let (_signature, announced) = refresh_once(&manager, &broadcast, None).await;
        assert!(announced, "新建对局必须触发一次推送");
    }

    #[tokio::test]
    async fn recording_follows_state_changes() {
        // 录制挂在"状态真的变了"这一刻：没有变化时连文件都不该出现，
        // 有变化时每次都该多一帧。
        let dir = std::env::temp_dir().join("agent-game-poller-record");
        let _ = std::fs::remove_dir_all(&dir);
        let recorder = Recorder::open(&dir).unwrap();
        let manager = manager();
        let broadcast = AdminBroadcast::new();

        refresh_once(&manager, &broadcast, Some(&recorder)).await;
        assert!(
            crate::recorder::list_recordings(&dir, 1 << 20).is_empty(),
            "没有对局时不该写文件"
        );

        manager
            .create(
                "guess_number",
                agent_game_server_core::CreateParams::default(),
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        refresh_once(&manager, &broadcast, Some(&recorder)).await;
        let rows = crate::recorder::list_recordings(&dir, 1 << 20);
        assert_eq!(rows.len(), 1, "新对局应当开一个录制文件");
        assert_eq!(rows[0]["frame_count"], 1);

        refresh_once(&manager, &broadcast, Some(&recorder)).await;
        let rows = crate::recorder::list_recordings(&dir, 1 << 20);
        assert_eq!(rows[0]["frame_count"], 1, "状态没变不该多写一帧");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn one_table_moving_does_not_rewrite_the_other() {
        // 全局签名只说"有东西变了"。per-session 去重负责不让另一局跟着多写一帧——
        // 少了它，每局都会以同样的速度长胖，帧里全是重复画面。
        let dir = std::env::temp_dir().join("agent-game-poller-two-tables");
        let _ = std::fs::remove_dir_all(&dir);
        let recorder = Recorder::open(&dir).unwrap();
        let manager = manager();
        let broadcast = AdminBroadcast::new();

        let first = manager
            .create(
                "guess_number",
                agent_game_server_core::CreateParams::default(),
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        manager
            .create(
                "guess_number",
                agent_game_server_core::CreateParams::default(),
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        refresh_once(&manager, &broadcast, Some(&recorder)).await;
        assert_eq!(crate::recorder::list_recordings(&dir, 1 << 20).len(), 2);

        manager
            .act(
                &first,
                "guess",
                agent_game_server_core::ActionParams::new(
                    serde_json::json!({ "number": 50 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap();
        refresh_once(&manager, &broadcast, Some(&recorder)).await;

        let mut frames: Vec<(String, u64)> = crate::recorder::list_recordings(&dir, 1 << 20)
            .into_iter()
            .map(|row| {
                (
                    row["id"].as_str().unwrap_or_default().to_owned(),
                    row["frame_count"].as_u64().unwrap_or(0),
                )
            })
            .collect();
        frames.sort();
        let first_frames = frames
            .iter()
            .find(|(id, _)| *id == first.id)
            .map(|(_, count)| *count);
        assert_eq!(first_frames, Some(2), "动了的那局应当多一帧：{frames:?}");
        assert_eq!(
            frames.iter().filter(|(_, count)| *count == 1).count(),
            1,
            "另一局不该跟着重写：{frames:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recorded_frames_are_relative_to_the_game_not_the_process() {
        // 帧的形状是回放的输入契约：`t` 必须是**距开局**的毫秒（不是距进程启动），
        // `seq` 从 1 递增，`state` 是那一刻的 admin 视图。
        let dir = std::env::temp_dir().join("agent-game-poller-frames");
        let _ = std::fs::remove_dir_all(&dir);
        let recorder = Recorder::open(&dir).unwrap();
        let manager = manager();
        let broadcast = AdminBroadcast::new();

        // 先让"进程已运行"明显大于 0：否则 created_at_ms ≈ 0，"距开局"与
        // "距进程启动"两种写法给出的数一模一样，这条用例就分不出对错。
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let session = manager
            .create(
                "guess_number",
                agent_game_server_core::CreateParams::default(),
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        refresh_once(&manager, &broadcast, Some(&recorder)).await;
        manager
            .act(
                &session,
                "guess",
                agent_game_server_core::ActionParams::new(
                    serde_json::json!({ "number": 50 })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .unwrap();
        refresh_once(&manager, &broadcast, Some(&recorder)).await;

        let (meta, frames) = crate::recorder::read_replay(&dir, &session.id, 1 << 20).unwrap();
        assert_eq!(frames.len(), 2, "两次变化两帧");
        assert_eq!(frames[0]["seq"], 1);
        assert_eq!(frames[1]["seq"], 2);
        let first_t = frames[0]["t"].as_u64().unwrap();
        let second_t = frames[1]["t"].as_u64().unwrap();
        assert!(
            second_t >= first_t,
            "帧时间必须单调：{first_t} → {second_t}"
        );
        // 核心契约：`t` 是**距本局开局**，不是距进程启动。
        //
        // 断言写成关系式而不是绝对阈值：这一局的 `created_at_ms`（相对进程起点）
        // 已经大于 0，而帧距开局应当远小于它——写成 `elapsed` 就会立刻越界，
        // 又不会因为机器负载高而偶发变红。
        let created_at = manager
            .snapshots()
            .await
            .first()
            .map_or(0, |row| row.created_at_ms);
        assert!(created_at > 0, "这一局应当在进程启动之后才建：{created_at}");
        assert!(
            u128::from(first_t) < created_at,
            "帧时间必须是距开局而不是距进程启动：t={first_t}，created_at={created_at}"
        );
        assert!(
            frames[0]["state"]["status"].is_string(),
            "帧里必须带那一刻的 admin 视图"
        );
        // 录制文件里是**全部秘密**：回放的价值一半在这里，泄漏面也在这里。
        assert!(
            frames[0]["state"]["target"].is_number(),
            "录制必须带上秘密字段（猜数字的 target）：{}",
            frames[0]["state"]
        );

        // meta 四个字段都得在，而且开局时刻要是"现在附近"的绝对时间
        assert_eq!(meta["session_id"], session.id);
        assert_eq!(meta["game_type"], "guess_number");
        assert_eq!(meta["display_name"], "guess_number");
        let started = meta["started_at_unix_ms"]
            .as_u64()
            .expect("meta 要有开局时刻");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(
            started <= now + 1_000 && now - started < 60_000,
            "开局时刻必须是绝对时间且就在刚才：{started} vs {now}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_turn_that_times_out_still_records_the_state_before_it_was_reclaimed() {
        // 超时的对局会被 `check_timeouts` 当场回收。抓帧若排在结算之后，这一局
        // 在 `snapshots()` 里已经没了，录制里一帧都不会有——复盘时连"超时之前
        // 桌上是什么样"都看不到。
        let dir = std::env::temp_dir().join("agent-game-poller-timeout");
        let _ = std::fs::remove_dir_all(&dir);
        let recorder = Recorder::open(&dir).unwrap();
        let manager = manager();
        let broadcast = AdminBroadcast::new();

        let session = manager
            .create(
                "guess_number",
                agent_game_server_core::CreateParams::default(),
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        // 把"现在"推到闲时上限之后：这一轮就会撞上超时结算，对局当场被回收。
        let long_after = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        refresh_once_at(&manager, &broadcast, Some(&recorder), long_after).await;

        assert!(
            manager.snapshots().await.is_empty(),
            "超过闲时上限后，这一局应当已被超时结算回收"
        );
        let rows = crate::recorder::list_recordings(&dir, 1 << 20);
        assert_eq!(rows.len(), 1, "回收不能让这一局的录制消失");
        assert!(
            rows[0]["frame_count"].as_u64().unwrap_or(0) >= 1,
            "回收之前那一刻必须已经写进录制：{}",
            rows[0]["frame_count"]
        );
        assert_eq!(
            rows[0]["id"].as_str(),
            Some(session.id.as_str()),
            "留下的应当是这一局的 id"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_existing_recording_is_never_appended_to() {
        // 对局 id 是 8 位十六进制，跨进程运行会撞上历史录制。撞上了必须整局不录：
        // 往后追加会写出第二行 meta，而读取端只把首行当 meta——开局时刻与展示名
        // 来自旧局，两份录制混成一份，回放出来是错的时间轴。
        let dir = std::env::temp_dir().join("agent-game-poller-collision");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let recorder = Recorder::open(&dir).unwrap();
        let manager = manager();
        let broadcast = AdminBroadcast::new();

        let session = manager
            .create(
                "guess_number",
                agent_game_server_core::CreateParams::default(),
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        let stolen = dir.join(format!("{}.jsonl", session.id));
        let existing = "{\"kind\":\"meta\",\"session_id\":\"old\"}\n".to_owned();
        std::fs::write(&stolen, &existing).unwrap();

        refresh_once(&manager, &broadcast, Some(&recorder)).await;
        refresh_once(&manager, &broadcast, Some(&recorder)).await;

        assert_eq!(
            std::fs::read_to_string(&stolen).unwrap(),
            existing,
            "同名文件一个字节都不能多：追加会让首行 meta 与后续帧来自两局"
        );
        assert_eq!(
            recorder.open_sinks_for_test(),
            0,
            "撞了文件名的那一局不该留下写入端"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_reclaimed_session_closes_its_sink() {
        // 对局被回收后写入端要摘掉：留着它，文件句柄和内存都会随对局数一直长。
        let dir = std::env::temp_dir().join("agent-game-poller-sink");
        let _ = std::fs::remove_dir_all(&dir);
        let recorder = Recorder::open(&dir).unwrap();
        let manager = manager();
        let broadcast = AdminBroadcast::new();

        let session = manager
            .create(
                "guess_number",
                agent_game_server_core::CreateParams::default(),
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        refresh_once(&manager, &broadcast, Some(&recorder)).await;
        assert_eq!(recorder.open_sinks_for_test(), 1, "在播的对局有一个写入端");

        manager.remove(&session.id);
        refresh_once(&manager, &broadcast, Some(&recorder)).await;
        assert_eq!(recorder.open_sinks_for_test(), 0, "回收后写入端被摘掉");
        assert!(
            !crate::recorder::list_recordings(&dir, 1 << 20).is_empty(),
            "文件留在磁盘上，那就是录制"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_serialisation_failure_forces_a_broadcast() {
        let manager = manager();
        let broadcast = AdminBroadcast::new();
        // 直接塞一个"上次签名存在但与当前不同"的状态，模拟上一轮失败后恢复
        broadcast.set_last_signature(Some("stale".to_owned()));
        let (_signature, announced) = refresh_once(&manager, &broadcast, None).await;
        assert!(announced);
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_runs_until_cancelled() {
        let manager = manager();
        let broadcast = AdminBroadcast::new();
        let handle = spawn(
            manager,
            Arc::new(broadcast),
            Duration::from_millis(10),
            None,
        );
        tokio::time::advance(Duration::from_millis(5)).await;
        handle.abort();
        let _ = handle.await;
    }
}
