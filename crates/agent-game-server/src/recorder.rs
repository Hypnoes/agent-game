//! 观战录制：把每个 session 的 admin 快照按帧追加进 `<dir>/<session_id>.jsonl`。
//!
//! 三处刻意的选择：
//!
//! 1. **录快照，不录动作**。动作重放要求引擎确定性，而现在只有德州有 `seed`
//!    （大话骰与猜数字直接 `rand`），且规则一改旧日志就走样。快照记的是"当时
//!    看到的事实"，免疫这两件事。代价是体积，换的是可信。
//! 2. **帧的时间相对本局开局**。`created_at_ms` 是距**进程启动**的偏移，存盘
//!    换进程回放会算出离谱的墙钟；每帧只存 `t`（距开局毫秒），绝对开局时刻
//!    写在首行 meta 里。
//! 3. **只在整体状态变化时抓帧**（调用方决定），并按 per-session 签名去重：
//!    另一局动了不该让这一局多写一帧。
//!
//! 写盘失败只记日志、不返回错误：录制是旁观功能，磁盘写满不该影响对局本身。

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use agent_game_server_core::{GameManager, SessionSnapshot};
use serde_json::{Value, json};

/// 单个录制文件的后缀。
pub const REPLAY_SUFFIX: &str = "jsonl";

/// 一个 session 的写入端。
#[derive(Debug)]
struct Sink {
    writer: BufWriter<File>,
    /// 上次写下的签名（状态 + 座位卡）：一样就不再写帧。
    signature: String,
    /// 上次写进帧里的座位卡（JSON 文本）。头像换了一张也是变化，但座位卡不该
    /// 每帧都重抄一遍——一套 8 张头像有几十 KB，几百帧就是几十 MB。
    roster: Option<String>,
    seq: u64,
}

/// 录制器。每个 session 一条 [`Sink`]，各自记住上一次写下的状态签名。
#[derive(Debug)]
pub struct Recorder {
    dir: PathBuf,
    sinks: Mutex<HashMap<String, Sink>>,
    /// 文件名已被占用的 session：只警告一次，这一局之后都不再尝试。
    ///
    /// 对局 id 是 8 位十六进制，跨进程运行会撞上历史录制。撞上了宁可整局不录，
    /// 也不能往别人的文件后面续写——那会把两份 meta 混进一条录制里，回放出来
    /// 的开局时刻与展示名来自旧局，帧序也是乱的。
    rejected: Mutex<HashSet<String>>,
}

impl Recorder {
    /// 打开一个录制目录。目录不存在时创建。
    ///
    /// # Errors
    /// 目录建不出来（权限、磁盘）。
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            sinks: Mutex::new(HashMap::new()),
            rejected: Mutex::new(HashSet::new()),
        })
    }

    /// 当前打开的写入端数量（测试用：验证被回收的对局会把文件收尾并摘掉）。
    #[doc(hidden)]
    #[must_use]
    pub fn open_sinks_for_test(&self) -> usize {
        self.sinks.lock().map_or(0, |sinks| sinks.len())
    }

    /// 录制目录。
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 抓一轮：对每个存活 session，状态变了就追加一帧。
    ///
    /// 资源契约（决定了它必须**每轮**调用，不能只在"看起来变了"时调）：
    /// 本轮没出现的 session 视为已回收，它的写入端会被 flush 并摘掉——不摘的话
    /// 文件句柄与内存会随对局数一直长。反过来，某个 session 文件名已被占用时，
    /// 它会被记进拒绝名单，之后整局都不再尝试写。
    pub async fn capture(&self, manager: &GameManager) {
        let rows = manager.snapshots().await;
        let elapsed = manager.elapsed_ms();
        let anchor = manager.started_at_unix_ms();

        let mut alive = Vec::with_capacity(rows.len());
        for row in rows {
            alive.push(row.session_id.clone());
            let Ok(body) = serde_json::to_string(&row.state) else {
                // 序列化失败（比如引擎塞了会 panic 的 Debug）只影响这一帧
                tracing::warn!(session_id = %row.session_id, "录制跳过：状态无法序列化");
                continue;
            };
            let roster = row.roster_json();
            let roster_text = serde_json::to_string(&roster).unwrap_or_default();
            let t = elapsed.saturating_sub(row.created_at_ms);
            if let Err(error) = self.append(&row, t, anchor, (&body, &roster_text)) {
                tracing::warn!(
                    session_id = %row.session_id,
                    %error,
                    "录制写入失败，跳过这一帧"
                );
            }
        }

        // 被回收的对局：收尾并把写入端摘掉（文件留在磁盘上，那就是录制）
        if let Ok(mut sinks) = self.sinks.lock() {
            let gone: Vec<String> = sinks
                .keys()
                .filter(|id| !alive.contains(id))
                .cloned()
                .collect();
            for id in gone {
                if let Some(mut sink) = sinks.remove(&id) {
                    let _ = sink.writer.flush();
                }
            }
        }
    }

    /// 追加一帧；首次见到这个 session 时先写 meta 行。
    ///
    /// `body` 是 `(state 文本, 座位卡文本)`。座位卡的文本只在与上一帧不同时
    /// 写进帧里——读取方沿用上一帧的那一份（见 `docs/client.md`）。
    fn append(
        &self,
        row: &SessionSnapshot,
        t: u128,
        anchor_ms: u128,
        (body, roster_text): (&str, &str),
    ) -> std::io::Result<()> {
        let mut sinks = self
            .sinks
            .lock()
            .map_err(|_| std::io::Error::other("录制器被毒化"))?;

        if self
            .rejected
            .lock()
            .map_err(|_| std::io::Error::other("录制器被毒化"))?
            .contains(&row.session_id)
        {
            return Ok(());
        }

        if !sinks.contains_key(&row.session_id) {
            let path = self
                .dir
                .join(format!("{}.{}", row.session_id, REPLAY_SUFFIX));
            // `create_new`：同名文件已存在就拒绝，绝不往后追加。追加会写出第二行
            // meta，而读取端只把首行当 meta，于是开局时刻与展示名来自旧局，
            // 第二行 meta 混进帧序列——一份看起来正常、回放起来全错的录制。
            let file = match OpenOptions::new().create_new(true).append(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    tracing::warn!(
                        session_id = %row.session_id,
                        dir = %self.dir.display(),
                        "已有同名录制文件，这一局不录"
                    );
                    self.rejected
                        .lock()
                        .map_err(|_| std::io::Error::other("录制器被毒化"))?
                        .insert(row.session_id.clone());
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            let mut writer = BufWriter::new(file);
            let meta = json!({
                "kind": "meta",
                "session_id": row.session_id,
                "game_type": row.game_type,
                "display_name": row.display_name,
                // 该局的绝对开局时刻：观察者靠它把 `t` 换算成墙钟
                "started_at_unix_ms": anchor_ms.saturating_add(row.created_at_ms),
                // 座位数是这张桌子的常量，一次说清；座位卡会变，所以住在帧里。
                "capacity": row.capacity,
            });
            writeln!(writer, "{meta}")?;
            sinks.insert(
                row.session_id.clone(),
                Sink {
                    writer,
                    signature: String::new(),
                    roster: None,
                    seq: 0,
                },
            );
        }

        let Some(sink) = sinks.get_mut(&row.session_id) else {
            return Ok(());
        };
        // 签名覆盖状态与座位卡：只换头像不改变牌局，观战方却该看到新的座位卡。
        let signature = format!("{body}\u{1f}{roster_text}");
        if sink.signature == signature {
            // 状态没变：这一轮不写。否则每次轮询都会多一帧同样的画面。
            return Ok(());
        }
        // 签名要等写成功之后才提交：写盘失败（磁盘满、句柄失效）时若先把
        // 签名记成"写过"，同一个状态从此再也不会落盘——丢的不是这一帧，
        // 而是这个状态的整条后续。
        let next_seq = sink.seq + 1;
        let mut frame = json!({ "t": t, "seq": next_seq, "state": row.state });
        if sink.roster.as_deref() != Some(roster_text)
            && let Value::Object(ref mut map) = frame
        {
            // 座位卡只在变化时出现：它是"谁能看到谁"的事实，不随牌局每帧重抄。
            map.insert("roster".to_owned(), row.roster_json());
        }
        let line = serde_json::to_string(&frame).map_err(std::io::Error::other)?;
        writeln!(sink.writer, "{line}")?;
        sink.writer.flush()?;
        sink.signature = signature;
        sink.roster = Some(roster_text.to_owned());
        sink.seq = next_seq;
        Ok(())
    }
}

/// 录制文件的 id 是否合法：只允许字母数字、`-`、`_`，长度有界。
///
/// 回放的 id 直接来自 URL，拼进路径前必须过这一关——否则 `../` 就能读到
/// 进程能读的任何文件。
#[must_use]
pub fn replay_id_is_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

/// 读一个录制文件，返回 `(meta, frames)`。
///
/// `frames` 是**原始行**拼出的数组（`{t, seq, state}`，座位卡变化时多一个
/// `roster`），由调用方决定怎么用。
/// 单文件上限 `max_bytes`：录制是给复盘用的，不是给日志归档用的，读一个
/// 几百 MB 的文件只会把服务卡住。
///
/// 中间某一行不是合法 JSON 时**不算失败**：那一行记一条 warn 后被跳过，
/// 其余帧照读。正在写的对局随时可能被读到一半，尾部的半行是常态；
/// 为它把整条录制判死，比丢一帧糟糕得多。
///
/// # Errors
/// id 非法、文件不存在、超过 `max_bytes`、文件为空、首行不是 `meta`。
pub fn read_replay(dir: &Path, id: &str, max_bytes: u64) -> std::io::Result<(Value, Vec<Value>)> {
    if !replay_id_is_valid(id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "非法的录制 id",
        ));
    }
    let path = dir.join(format!("{id}.{REPLAY_SUFFIX}"));
    let size = std::fs::metadata(&path)?.len();
    if size > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("录制文件 {size} 字节，超过上限 {max_bytes}"),
        ));
    }
    // 按字节读再逐行解码：写盘崩溃可能让尾行断在多字节字符中间，
    // `read_to_string` 会因为整文件不是合法 UTF-8 而把整条录制判死。
    // 这里让坏行变成一行 `U+FFFD`（随后被 JSON 解析挡掉），好帧照读。
    let bytes = std::fs::read(&path)?;
    let mut lines = bytes
        .split(|byte| *byte == b'\n')
        .map(|line| String::from_utf8_lossy(line).trim().to_owned())
        .filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "录制文件是空的",
        ));
    };
    // 首行坏掉（写 meta 时进程被杀，留下半行）是"这不是一份可用的录制"，
    // 不是磁盘故障：serde 对截断的 JSON 会给 `UnexpectedEof`，直传出去会被
    // 端点报成 500，让运维去查磁盘。统一归成 `InvalidData`，端点据此回 400。
    let meta: Value = serde_json::from_str(&first).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("录制文件首行不是合法 JSON：{error}"),
        )
    })?;
    if meta["kind"] != "meta" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "录制文件首行不是 meta",
        ));
    }
    let mut frames = Vec::new();
    for (offset, line) in lines.enumerate() {
        match serde_json::from_str::<Value>(&line) {
            Ok(frame) => frames.push(frame),
            // 尾部半行是常态：正在写的对局随时可能被读到一半。一行坏掉就
            // 让整条录制"消失"（列表里 `continue` 跳过）比丢一帧糟糕得多。
            Err(error) => tracing::warn!(
                id,
                line = offset + 2,
                %error,
                "录制里有一行不是合法 JSON，跳过它"
            ),
        }
    }
    Ok((meta, frames))
}

/// 扫一遍录制目录，给每条录制一份摘要（列表接口用）。
#[must_use]
pub fn list_recordings(dir: &Path, max_bytes: u64) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some(REPLAY_SUFFIX) {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let (meta, frames) = match read_replay(dir, id, max_bytes) {
            Ok(parsed) => parsed,
            Err(error) => {
                // 坏文件跳过，但要说一声：静默跳过会让"这一局去哪了"无从查起
                tracing::warn!(id, %error, "录制不可读，列表里跳过它");
                continue;
            }
        };
        let duration = frames
            .last()
            .and_then(|frame| frame["t"].as_u64())
            .unwrap_or(0);
        out.push(json!({
            "id": id,
            "game_type": meta["game_type"],
            "display_name": meta["display_name"],
            "started_at_unix_ms": meta["started_at_unix_ms"],
            // 列表给**帧数**，详情给**帧数组**：两者同名会让客户端按数组解析它
            "frame_count": frames.len(),
            "duration_ms": duration,
        }));
    }
    // 新的排前面：复盘时最想先看刚打完的那一局
    out.sort_by(|left, right| {
        let l = left["started_at_unix_ms"].as_u64().unwrap_or(0);
        let r = right["started_at_unix_ms"].as_u64().unwrap_or(0);
        r.cmp(&l)
            .then_with(|| left["id"].as_str().cmp(&right["id"].as_str()))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agent-game-recorder-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn replay_ids_reject_path_traversal() {
        for bad in [
            "",
            "../etc/passwd",
            "a/b",
            "a.b",
            "a b",
            "中文",
            &"x".repeat(65),
        ] {
            assert!(!replay_id_is_valid(bad), "{bad:?} 不该通过");
        }
        for good in ["abc123", "ABCDEF12", "a-b_c"] {
            assert!(replay_id_is_valid(good), "{good:?} 该通过");
        }
        // 长度上限要两侧都钉住：只测 65 拒绝的话，把上限改成 8 也照样绿。
        assert!(replay_id_is_valid(&"a".repeat(64)), "64 字符该通过");
        assert!(!replay_id_is_valid(&"a".repeat(65)), "65 字符该拒绝");
    }

    #[test]
    fn read_replay_rejects_a_missing_or_oversized_file() {
        let dir = temp_dir("read");
        let missing = read_replay(&dir, "nope", 1024).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);

        std::fs::write(dir.join("big.jsonl"), "x".repeat(64)).unwrap();
        let oversized = read_replay(&dir, "big", 8).unwrap_err();
        assert_eq!(oversized.kind(), std::io::ErrorKind::InvalidData);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_size_limit_is_inclusive() {
        // 上限的边界两侧都要钉住："正好等于上限"必须能读，多一个字节才拒绝。
        // 只测"远超"的话，`>` 写成 `>=` 或者把上限调小都看不出来。
        let dir = temp_dir("limit");
        let body =
            "{\"kind\":\"meta\",\"session_id\":\"edge\"}\n{\"t\":0,\"seq\":1,\"state\":{}}\n";
        std::fs::write(dir.join("edge.jsonl"), body).unwrap();
        let exact = u64::try_from(body.len()).unwrap();

        let (meta, frames) = read_replay(&dir, "edge", exact).expect("正好等于上限应当可读");
        assert_eq!(meta["session_id"], "edge");
        assert_eq!(frames.len(), 1);

        let too_big = read_replay(&dir, "edge", exact - 1).unwrap_err();
        assert_eq!(
            too_big.kind(),
            std::io::ErrorKind::InvalidData,
            "多一个字节就该拒绝"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_replay_needs_a_meta_first_line() {
        let dir = temp_dir("meta");
        std::fs::write(dir.join("plain.jsonl"), "{\"t\":0}\n").unwrap();
        let error = read_replay(&dir, "plain", 1024).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_file_is_not_a_recording() {
        // 空文件是"录制还没开始就断了"，与半行 meta 同属"这不是可用的录制"，
        // 必须是 400 而不是 500——否则运维会去查磁盘。
        let dir = temp_dir("empty");
        std::fs::write(dir.join("nothing.jsonl"), "").unwrap();
        let error = read_replay(&dir, "nothing", 1024).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_truncated_meta_line_is_a_client_error_not_a_disk_problem() {
        // 写 meta 时进程被杀，留下半行 JSON。serde 对截断输入给的是
        // `UnexpectedEof`，直传出去端点会把它报成 500——运维就会去查磁盘，
        // 而它只是一份没写完的录制。必须是 `InvalidData`（→ 400）。
        let dir = temp_dir("half-meta");
        std::fs::write(dir.join("half.jsonl"), "{\"kind\":\"meta\",\"session_i\n").unwrap();
        let error = read_replay(&dir, "half", 1024).unwrap_err();
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::InvalidData,
            "半行 meta 应当归成 InvalidData，实际：{error:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_replay_splits_meta_and_frames() {
        let dir = temp_dir("split");
        let body = concat!(
            "{\"kind\":\"meta\",\"session_id\":\"abc\",\"game_type\":\"g\",\"display_name\":\"G\",\"started_at_unix_ms\":10}\n",
            "{\"t\":0,\"seq\":1,\"state\":{\"phase\":\"waiting\"}}\n",
            "\n",
            "{\"t\":120,\"seq\":2,\"state\":{\"phase\":\"bidding\"}}\n"
        );
        std::fs::write(dir.join("abc.jsonl"), body).unwrap();
        let (meta, frames) = read_replay(&dir, "abc", 4096).unwrap();
        assert_eq!(meta["session_id"], "abc");
        assert_eq!(frames.len(), 2, "空行要跳过");
        assert_eq!(frames[1]["t"], 120);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_tail_line_does_not_lose_the_whole_recording() {
        // 正在写的对局随时可能被读到一半：尾部半行只该丢那一帧。
        let dir = temp_dir("tail");
        let body = concat!(
            "{\"kind\":\"meta\",\"session_id\":\"t1\",\"game_type\":\"g\",\"display_name\":\"G\",\"started_at_unix_ms\":1}\n",
            "{\"t\":0,\"seq\":1,\"state\":{}}\n",
            "{\"t\":120,\"seq\":2,\"stat"
        );
        std::fs::write(dir.join("t1.jsonl"), body).unwrap();
        let (_meta, frames) = read_replay(&dir, "t1", 4096).unwrap();
        assert_eq!(frames.len(), 1, "坏行被跳过，好帧还在");
        let rows = list_recordings(&dir, 4096);
        assert_eq!(rows.len(), 1, "这条录制仍在列表里");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tail_truncated_inside_a_multibyte_character_still_reads() {
        // 写到一半被杀掉，尾行可能断在 UTF-8 三字节序列中间。整文件
        // `read_to_string` 会因此失败——那是"尾部半行只丢一帧"的反例。
        let dir = temp_dir("utf8tail");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"{\"kind\":\"meta\",\"session_id\":\"u1\",\"game_type\":\"g\",\"display_name\":\"G\",\"started_at_unix_ms\":1}\n",
        );
        bytes.extend_from_slice(b"{\"t\":0,\"seq\":1,\"state\":{}}\n");
        // 「大话骰」的 UTF-8 前两字节 —— 第三个字节缺失
        bytes.extend_from_slice(b"{\"t\":9,\"seq\":2,\"state\":{\"name\":\"\xe5\xa4");
        std::fs::write(dir.join("u1.jsonl"), &bytes).unwrap();
        let (_meta, frames) = read_replay(&dir, "u1", 4096).unwrap();
        assert_eq!(frames.len(), 1, "断在多字节字符中间的尾行只该丢自己");
        assert_eq!(list_recordings(&dir, 4096).len(), 1, "这条录制仍在列表里");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_recordings_surfaces_meta_and_duration() {
        let dir = temp_dir("list");
        let body = concat!(
            "{\"kind\":\"meta\",\"session_id\":\"b1\",\"game_type\":\"g\",\"display_name\":\"G\",\"started_at_unix_ms\":200}\n",
            "{\"t\":0,\"seq\":1,\"state\":{}}\n",
            "{\"t\":900,\"seq\":2,\"state\":{}}\n"
        );
        std::fs::write(dir.join("b1.jsonl"), body).unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
        let rows = list_recordings(&dir, 4096);
        assert_eq!(rows.len(), 1, "只认 .jsonl");
        assert_eq!(rows[0]["id"], "b1");
        assert_eq!(rows[0]["frame_count"], 2);
        assert_eq!(rows[0]["duration_ms"], 900);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_recordings_skips_what_it_cannot_read() {
        // 文档写明"读不出或超限的条目会被跳过"：一个坏文件不该把整个列表带崩，
        // 也不该让运维以为这台机器上一条录制都没有。
        let dir = temp_dir("skipbad");
        let body = concat!(
            "{\"kind\":\"meta\",\"session_id\":\"good\",\"game_type\":\"g\",\"display_name\":\"G\",\"started_at_unix_ms\":1}\n",
            "{\"t\":0,\"seq\":1,\"state\":{}}\n"
        );
        std::fs::write(dir.join("good.jsonl"), body).unwrap();
        std::fs::write(dir.join("bad.jsonl"), "{\"t\":0}\n").unwrap();
        let rows = list_recordings(&dir, 4096);
        assert_eq!(rows.len(), 1, "坏文件被跳过，好文件还在");
        assert_eq!(rows[0]["id"], "good");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_recordings_puts_the_newest_first() {
        let dir = temp_dir("order");
        for (id, started) in [("old", 100), ("new", 900)] {
            let body = format!(
                "{{\"kind\":\"meta\",\"session_id\":\"{id}\",\"game_type\":\"g\",\"display_name\":\"G\",\"started_at_unix_ms\":{started}}}\n\
                 {{\"t\":0,\"seq\":1,\"state\":{{}}}}\n"
            );
            std::fs::write(dir.join(format!("{id}.jsonl")), body).unwrap();
        }
        let rows = list_recordings(&dir, 4096);
        assert_eq!(rows[0]["id"], "new");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
