# 028 观战回放：jsonl 录制与播放器

GitHub Issue：[#32](https://github.com/Hypnoes/agent-game/issues/32)

## 背景

观战页能看到"正在发生什么"，看不到"刚才发生了什么"。一局打完之后对局被回收，
回收前最后一份 `admin_view` 只剩终局与上一手摊牌；想知道"那一手为什么这么叫"，
只能翻查 Agent 的日志，而日志里没有牌面与桌面。

## 目标

1. **录制**：`--record-dir <dir>` 开启后，每局一个 `<session_id>.jsonl`。
2. **回放**：`/admin?replay=<id>` 按原始节奏播放，桌面、座位、事件流与实时模式
   一致，并带播放 / 暂停 / 倍速 / 进度条。

## 验收

- 写帧与去重：每次轮询里状态没变就不写帧；每个 session 一个文件。
- 路径安全：`id` 只接受字母数字与 `-`/`_`，`../`、带点号、超长一律拒绝。
- 两个端点都要 `X-Admin-Token`；没开录制时列表 `recording: false`、详情 404。
- 回放模式不发起 `/api/v1/admin/games` 或 WS 请求；`?replay=list` 只读录制列表。
- 遮挡开关在回放里同样生效（录制文件含全部秘密）。
- `cargo test --workspace`、`node tools/verify-admin-ui.js` 全绿。

## 设计取舍

录制侧：

- **录快照，不录动作**。动作重放要求引擎确定性，而现在只有德州有 `seed`（大话骰
  与猜数字直接 `rand`），且规则一改，旧日志在新规则下无法复原。快照记的是"当时
  看到的事实"，代价是体积（每帧约 2 KB），换的是不受规则变更影响。
- **帧的时间相对开局**。`created_at` 是距进程启动的偏移，存盘后换进程回放，
  墙钟时间会错位。每帧只存 `t`（距开局毫秒），绝对开局时刻写在首行 meta 里。
- **录制在状态变化时触发**。每个 session 的写入端各自记着上一次写下的状态签名，
  一样就不再写帧，另一局的变化也不会触发本局重写。轮询每轮都会调一次 `capture`，
  重复的一轮只多一次快照、不多一帧。
- **抓帧排在超时结算之前**。超时的对局会被 `check_timeouts` 当场回收，回收之后
  `snapshots()` 里就没有它了；先结算再抓，超时那一局的录制会停在更早的某一轮，
  丢的是超时前最后一份桌面。超时终局那一帧两种顺序都拿不到：引擎在结算里被判负
  并随 session 一起移除，从未以快照形式存在——这是录制口径的边界。
- **录制显式开启**。不传 `--record-dir` 就不录：往磁盘写文件不该是默认行为。

回放侧：

- **回放是另一个数据源**。页面已有唯一入口 `applyGames(games, anchorMs)`，
  播放器按时间轴把每一帧交给它即可。
  回放帧的 `created_at` 给 0、锚点给该局开局时刻，于是"已经过"正好等于播放游标。
- **虚拟时钟**。页面里所有"现在"改走 `nowMs()`：实时返回墙钟，回放返回
  "开局时刻 + 游标"。否则"已经过"会显示成"录制到现在多久"。
- **控制条放在 topbar 与内容之间**，不放进舞台：舞台上每播一帧都会重建，
  滑块会被反复销毁，拖动会中断。

## 实施结果

- `crates/agent-game-server/src/recorder.rs`（新）：`Recorder` 与 `read_replay` /
  `list_recordings` / `replay_id_is_valid`。
- `crates/agent-game-domain/src/supervisor.rs`：`GameManager::started_at_unix_ms` 与
  `elapsed_ms`——录制的帧时间与 meta 都从这条时间轴派生。
- `crates/agent-game-server/src/poller.rs`：轮询接上录制器；抓帧排在超时结算之前，
  并为"超时被回收"这条路径留了 `refresh_once_at` 这一可注入时间的入口。
- `crates/agent-game-server/src/admin.rs`：`list_replays` / `get_replay`（32 MB 上限）。
- `crates/agent-game-server/src/{state,app,main}.rs`：`AppState.recorder` 字段与
  `record_dir()` 访问器、两条路由、`--record-dir` 参数与 `wire_recorder`。
- `crates/agent-game-server/src/templates/admin.html`：回放模式（虚拟时钟、播放器、录制列表左栏、控制条）、
  `?replay=<id>` 入口、回放时隐藏"自动跟随"并把连接指示改成"回放中"。
- `tools/verify-admin-ui.js`：新增回放用例（游标找帧的边界、时长格式化、虚拟时钟、
  播放推进与倍速、控制条文本、回放不写地址栏、回放里遮挡同样生效），并让桩记录
  网络动作——"回放模式不请求实时接口"由此可证。
  脚本的断言数从 165 增至 254（`node tools/verify-admin-ui.js` 输出里 ok 行的条数）。
- `crates/agent-game-server/tests/http_contract.rs`：回放端点的 token 门、未开录制
  时的空列表、列表与详情的返回、路径穿越被挡成 400。
- `README.md`、`docs/client.md`、`docs/issues/README.md`：录制格式、两个端点、
  `--record-dir`、回放入口与清单同步。
