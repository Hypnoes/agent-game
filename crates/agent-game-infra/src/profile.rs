//! 玩家名片：入场时自报的昵称与头像。
//!
//! 这张名片是**框架**的财产，不是引擎的：它描述"屏幕上是哪位"，与
//! `player_token` 一样属于身份，因此校验只有一份实现（[`PlayerCard::from_params`]），
//! 引擎永远看不到 SVG——理由见 [`PlayerCard`]。
//!
//! # 头像为什么是"构造"而不是"过滤"
//!
//! 头像来自 Agent，最终会画在观战厅的座位章里、写进回放文件、出现在任何一张
//! 转发出去的截图上。一个 `<script>` 或者 `onload=` 混进去，等于把观战页交给
//! 了被观战方。
//!
//! 旧版处理外部内容的教训（见 AGENTS.md 第 8 条）是：**按名字删危险键，删漏一个
//! 就静默失守**。这里用的是同一套结论的正面写法——[`Avatar::parse`] 从一个极小的
//! 白名单**重建**一份 SVG：
//!
//! - 元素只认 `g` / `path` / `circle` / `ellipse` / `rect` / `line` / `polyline` /
//!   `polygon` 与根元素 `svg`；
//! - 属性按元素逐个列白名单，`on*`、`href`、`xlink:*`、`style`、`class`、`id`
//!   一个都不在里面，因此"漏一个"这件事在结构上不成立；
//! - 属性值再过一道语法：数字、颜色（`#rgb` / `#rrggbb` / `#rrggbbaa` 与 `none`）、
//!   路径命令字符集、点列、`transform` 的三种函数；
//! - 文本节点、注释、CDATA、处理指令、DTD、实体引用一律拒绝（不解析就是最安全的
//!   解析）。
//!
//! 输出是可重复解析的规范形式：`parse(parse(x)) == parse(x)`，所以它可以被存进
//! 录制文件再读回来，不必担心两次规范化得到两份不同的字节。

use serde_json::Value;
use unicode_general_category::{GeneralCategory, get_general_category};

use crate::error::EngineError;
use crate::params::ActionParams;

/// 昵称最大**字符**数（不是字节数：中文昵称按字数算才合理）。
pub const MAX_NICKNAME_CHARS: usize = 24;

/// 头像输入的字节上限。
///
/// 头像是一枚座位章，不是插画。4 KB 足够画几十条路径；放宽它只会让"录制的每一帧
/// 都背着一张几 MB 的图"这种事故变得可能。
pub const MAX_AVATAR_BYTES: usize = 4096;

/// 头像里允许的元素节点上限。
pub const MAX_AVATAR_NODES: usize = 200;

/// 头像允许的最大嵌套深度。
pub const MAX_AVATAR_DEPTH: usize = 8;

/// 名片字段：属于**入场动作**，不属于建桌配置。
///
/// 三处"把动作参数折成建桌参数"的地方（大厅匹配、REST 的 `join` 预校验、MCP 的
/// 会话创建）都要按这份清单剔除它们。漏掉一处的后果是可复现的：第一人带着
/// 昵称建桌，昵称进了匹配配置，第二人的昵称不同 → 判为不兼容 → 各开一桌。
pub const PROFILE_KEYS: [&str; 2] = ["nickname", "avatar_svg"];

/// 属性值的数值上限（坐标、尺寸都在这里）。
const MAX_COORDINATE: f64 = 100_000.0;

/// Unicode `Default_Ignorable_Code_Point` 的范围。
///
/// 名字里这些字符通常没有字形宽度，但能把两个不同的字节串显示成同一个，
/// 或者让座位卡文字在终端、日志、截图里静默变形。双向覆盖符（U+202A–U+202E）
/// 还能把后面的文字反过来显示。这里覆盖完整属性集合，而不是只列举常见的几个；
/// `General_Category::Format` 另外在 `is_forbidden_in_nickname` 中按类别兜底。
const FORBIDDEN_INVISIBLE: &[(char, char)] = &[
    ('\u{00AD}', '\u{00AD}'),   // SOFT HYPHEN
    ('\u{034F}', '\u{034F}'),   // COMBINING GRAPHEME JOINER（组合标记，另行提示）
    ('\u{061C}', '\u{061C}'),   // ARABIC LETTER MARK
    ('\u{115F}', '\u{1160}'),   // HANGUL CHOSEONG / JUNGSEONG FILLER
    ('\u{17B4}', '\u{17B5}'),   // KHMER VOWEL INHERENT
    ('\u{180B}', '\u{180F}'),   // MONGOLIAN FREE VARIATION SELECTOR
    ('\u{200B}', '\u{200F}'),   // ZERO WIDTH SPACE / JOINER 与方向标记
    ('\u{202A}', '\u{202E}'),   // 双向嵌入 / 覆盖 / 隔离
    ('\u{2060}', '\u{206F}'),   // WORD JOINER 与不可见运算符
    ('\u{3164}', '\u{3164}'),   // HANGUL FILLER
    ('\u{FE00}', '\u{FE0F}'),   // VARIATION SELECTOR
    ('\u{FEFF}', '\u{FEFF}'),   // ZERO WIDTH NO-BREAK SPACE
    ('\u{FFA0}', '\u{FFA0}'),   // HALFWIDTH HANGUL FILLER
    ('\u{FFF0}', '\u{FFF8}'),   // 未指派的不可见占位
    ('\u{1BCA0}', '\u{1BCA3}'), // SHORTHAND FORMAT LETTER OVERLAP
    ('\u{1D173}', '\u{1D17A}'), // MUSICAL SYMBOL BEGIN / END PHRASE
    ('\u{E0000}', '\u{E0FFF}'), // TAG、variation selector 与未指派的不可见区
];

/// 头像允许的子元素。
const AVATAR_ELEMENTS: &[&str] = &[
    "g", "path", "circle", "ellipse", "rect", "line", "polyline", "polygon",
];

/// 每个元素都允许的属性。
const COMMON_ATTRIBUTES: &[&str] = &[
    "fill",
    "stroke",
    "stroke-width",
    "stroke-linecap",
    "stroke-linejoin",
    "opacity",
    "fill-opacity",
    "stroke-opacity",
    "transform",
];

/// 根元素允许的属性。
const ROOT_ATTRIBUTES: &[&str] = &["xmlns", "viewBox", "fill", "stroke"];

/// 名片校验失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProfileError {
    /// 昵称不合法。
    #[error("{0}")]
    Nickname(String),
    /// 头像不合法。
    #[error("{0}")]
    Avatar(String),
}

/// 昵称：入场时自报、在观战厅的座位卡上显示。
///
/// 只做"能不能显示"的约束，不做"好不好听"的判断：长度、可见性、不许空白开头
/// 结尾。转义是页面的事（`esc()`），不是这里的——在这一层做 HTML 转义会把
/// 名字本身改掉，写进回放文件之后再也还原不回来。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Nickname(String);

impl Nickname {
    /// 解析一个昵称。首尾空白会被去掉。
    ///
    /// # Errors
    /// 空、超过 [`MAX_NICKNAME_CHARS`] 个字符、含控制字符或不可见字符。
    pub fn parse(raw: &str) -> Result<Self, ProfileError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ProfileError::Nickname("昵称不能为空".to_owned()));
        }
        let length = trimmed.chars().count();
        if length > MAX_NICKNAME_CHARS {
            return Err(ProfileError::Nickname(format!(
                "昵称最长 {MAX_NICKNAME_CHARS} 个字符，收到 {length}"
            )));
        }
        if let Some(ch) = trimmed.chars().find(|ch| is_forbidden_in_nickname(*ch)) {
            let why = if is_combining_mark(ch) {
                "组合附加符号会和预组合字符同形，请用预组合写法"
            } else {
                "控制字符或不可见字符"
            };
            return Err(ProfileError::Nickname(format!(
                "昵称不能包含{why}（U+{:04X}）",
                u32::from(ch)
            )));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// 规范化之后的昵称：首尾空白已去掉，就是入库、下发给观战页的那一份。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_forbidden_in_nickname(ch: char) -> bool {
    ch.is_control()
        || ch.is_whitespace() && ch != ' '
        || get_general_category(ch) == GeneralCategory::Format
        || FORBIDDEN_INVISIBLE
            .iter()
            .any(|(low, high)| *low <= ch && ch <= *high)
        || is_combining_mark(ch)
}

/// Unicode General_Category 的 Mn / Mc / Me 都是组合标记。
///
/// 手写区段会漏：比如 U+0483、U+0591、U+064B、U+3099、U+FE0F、U+1E000
/// 都不在早期只列的五个区段里，却都能让两个字节串在屏幕上同形。改为按
/// Unicode 的类别判，新增的组合标记不会因为表没更新而漏进来。
fn is_combining_mark(ch: char) -> bool {
    matches!(
        get_general_category(ch),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

/// 规范化后的 SVG 头像。
///
/// 持有的是**服务端重建的那一份**，不是调用方给的原文。页面把它放进
/// `data:image/svg+xml` 交给 `ImageBitmap`——`<img>` 里的 SVG 不执行脚本，
/// 这是浏览器给的第二道防线；第一道是这里：原文根本没被保留下来。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Avatar {
    svg: String,
}

impl Avatar {
    /// 解析并规范化一个 SVG 头像。
    ///
    /// # Errors
    /// 不是 SVG、超出体积/节点/深度上限、出现白名单之外的元素或属性、
    /// 根元素缺 `viewBox`、属性值不合语法。
    pub fn parse(raw: &str) -> Result<Self, ProfileError> {
        if raw.len() > MAX_AVATAR_BYTES {
            return Err(ProfileError::Avatar(format!(
                "头像 SVG 最大 {MAX_AVATAR_BYTES} 字节，收到 {}",
                raw.len()
            )));
        }
        let mut parser = Parser {
            bytes: raw.as_bytes(),
            pos: 0,
            nodes: 0,
            out: String::new(),
        };
        parser.document()?;
        // 上限要对**规范化产物**再验一次：根元素总要补 `xmlns="…"`，输出比输入
        // 长。只验输入的话，4062 字节左右的无 `xmlns` 输入会产出超限结果，
        // 二次解析被自己拒绝——`parse(parse(x)) == parse(x)` 就不成立了，
        // 而录制正是把输出存下来再读回来的。
        if parser.out.len() > MAX_AVATAR_BYTES {
            return Err(ProfileError::Avatar(format!(
                "头像 SVG 规范化后最大 {MAX_AVATAR_BYTES} 字节，收到 {}",
                parser.out.len()
            )));
        }
        Ok(Self { svg: parser.out })
    }

    /// 规范化之后的 SVG 文本。
    #[must_use]
    pub fn as_svg(&self) -> &str {
        &self.svg
    }
}

/// 一张座位卡：昵称 + 头像。
///
/// # 为什么引擎看不到头像
///
/// 头像进提示词就是几十个 token 的噪声，而引擎需要知道的只是"这一手轮到谁"。
/// 框架在校验之后把 `nickname` 填进引擎认识的 `player_name`，SVG 只留在
/// [`crate::profile::PlayerCard`] → session → 观战信封这条链上。这样做的另一个
/// 后果是：**新增一款多人游戏不必再实现一遍头像校验**——它不认识名片，也不该认识。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerCard {
    nickname: Nickname,
    avatar: Avatar,
}

impl PlayerCard {
    /// 从动作参数里取 `nickname` 与 `avatar_svg`，两项都必需。
    ///
    /// # Errors
    /// 缺任一项、类型不对、任一项校验失败。错误信息指明是哪一个字段。
    pub fn from_params(params: &ActionParams) -> Result<Self, EngineError> {
        let nickname = match params.get("nickname") {
            None | Some(Value::Null) => {
                return Err(EngineError::invalid(
                    "入场必须提供 nickname（座位卡上的昵称）",
                ));
            }
            Some(Value::String(text)) if text.trim().is_empty() => {
                return Err(EngineError::invalid(
                    "入场必须提供 nickname（座位卡上的昵称）",
                ));
            }
            Some(Value::String(text)) => {
                Nickname::parse(text).map_err(|error| EngineError::invalid(error.to_string()))?
            }
            Some(other) => {
                return Err(EngineError::invalid(format!(
                    "nickname 必须是字符串，收到 {other}"
                )));
            }
        };
        let avatar = match params.get("avatar_svg") {
            None | Some(Value::Null) => {
                return Err(EngineError::invalid(
                    "入场必须提供 avatar_svg（你画好的 SVG 头像）",
                ));
            }
            Some(Value::String(text)) => {
                Avatar::parse(text).map_err(|error| EngineError::invalid(error.to_string()))?
            }
            Some(other) => {
                return Err(EngineError::invalid(format!(
                    "avatar_svg 必须是字符串，收到 {other}"
                )));
            }
        };
        Ok(Self { nickname, avatar })
    }

    /// 座位卡上的昵称，规范化之后的那一份。
    #[must_use]
    pub fn nickname(&self) -> &str {
        self.nickname.as_str()
    }

    /// 座位卡上的头像：白名单重建的规范化结果，不是调用方给的原文。
    #[must_use]
    pub fn avatar(&self) -> &Avatar {
        &self.avatar
    }

    /// 对外 JSON：`{nickname, avatar}`。`avatar` 是规范化之后的 SVG 文本。
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "nickname": self.nickname.as_str(),
            "avatar": self.avatar.as_svg(),
        })
    }
}

/// SVG 白名单解析器。
///
/// 它**不实现 XML**：遇到任何不认识的构造就报错。这是有意的——一个"尽力而为
/// 地理解 XML"的解析器，其边界就是攻击面。
struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    nodes: usize,
    out: String,
}

impl Parser<'_> {
    fn document(&mut self) -> Result<(), ProfileError> {
        self.skip_space();
        if !self.eat(b'<') {
            return Err(Self::reject("头像必须是一个 SVG 元素"));
        }
        let name = self.element_name()?;
        if name != "svg" {
            return Err(Self::reject(format!("头像的根元素必须是 svg，收到 {name}")));
        }
        self.nodes += 1;
        let attributes = self.attributes(ROOT_ATTRIBUTES, false)?;
        if !attributes.iter().any(|(name, _)| name == "viewBox") {
            return Err(Self::reject("头像的 svg 必须带 viewBox"));
        }
        // 自闭合的根（`<svg .../>`）是合法的空头像：它没有子节点，也就不该有
        // 闭合标签。写成"必须有 </svg>"会把一个合法输入报成"没有闭合"。
        if !self.open_tag(&attributes, "svg", true)? {
            self.children("svg", 1)?;
            self.out.push_str("</svg>");
        }
        self.skip_space();
        if self.pos != self.bytes.len() {
            return Err(Self::reject("svg 根元素之后不允许还有内容"));
        }
        Ok(())
    }

    /// 解析 `<name ...>` 之后的子节点，直到 `</name>`。
    fn children(&mut self, parent: &str, depth: usize) -> Result<(), ProfileError> {
        loop {
            self.skip_space();
            if self.pos >= self.bytes.len() {
                return Err(Self::reject(format!("<{parent}> 没有闭合")));
            }
            if self.starts_with(b"</") {
                self.pos += 2;
                let name = self.element_name()?;
                if name != parent {
                    return Err(Self::reject(format!(
                        "闭合标签 </{name}> 与 <{parent}> 不匹配"
                    )));
                }
                self.skip_space();
                if !self.eat(b'>') {
                    return Err(Self::reject("闭合标签缺少 >"));
                }
                return Ok(());
            }
            if !self.starts_with(b"<") {
                return Err(Self::reject("头像里不允许文本节点（只接受绘图元素）"));
            }
            self.pos += 1;
            let name = self.element_name()?;
            if !AVATAR_ELEMENTS.contains(&name.as_str()) {
                return Err(Self::reject(format!("元素 <{name}> 不在头像白名单里")));
            }
            if depth + 1 > MAX_AVATAR_DEPTH {
                return Err(Self::reject(format!("头像嵌套超过 {MAX_AVATAR_DEPTH} 层")));
            }
            self.nodes += 1;
            if self.nodes > MAX_AVATAR_NODES {
                return Err(Self::reject(format!("头像元素超过 {MAX_AVATAR_NODES} 个")));
            }
            let allowed = allowed_attributes(&name);
            let attributes = self.attributes(allowed, true)?;
            let ended = self.open_tag(&attributes, &name, false)?;
            if !ended {
                self.children(&name, depth + 1)?;
                let closing = format!("</{name}>");
                self.out.push_str(&closing);
            }
        }
    }

    /// 写开始标签。返回它是否自闭合（`/>`）。
    fn open_tag(
        &mut self,
        attributes: &[(String, String)],
        name: &str,
        root: bool,
    ) -> Result<bool, ProfileError> {
        self.skip_space();
        let self_closing = if self.starts_with(b"/>") {
            self.pos += 2;
            true
        } else if self.eat(b'>') {
            false
        } else {
            return Err(Self::reject(format!("<{name}> 的属性之后缺少 >")));
        };

        self.out.push('<');
        self.out.push_str(name);
        // 根元素永远带 xmlns：它是"这是一个 SVG"的唯一标记，调用方给了就校验，
        // 没给就补上——补上不会改变语义，缺了却会让某些渲染路径当成未知 XML。
        if root {
            self.out.push_str(" xmlns=\"http://www.w3.org/2000/svg\"");
        }
        for (key, value) in attributes {
            if key == "xmlns" {
                continue;
            }
            self.out.push(' ');
            self.out.push_str(key);
            self.out.push_str("=\"");
            self.out.push_str(value);
            self.out.push('"');
        }
        self.out.push_str(if self_closing { "/>" } else { ">" });
        Ok(self_closing)
    }

    /// 解析属性表：白名单之外的属性直接拒绝（不是忽略）。
    fn attributes(
        &mut self,
        allowed: &[&str],
        common: bool,
    ) -> Result<Vec<(String, String)>, ProfileError> {
        let mut attributes: Vec<(String, String)> = Vec::new();
        loop {
            self.skip_space();
            if self.starts_with(b"/>") || self.starts_with(b">") {
                return Ok(attributes);
            }
            let name = self.attribute_name()?;
            self.skip_space();
            if !self.eat(b'=') {
                return Err(Self::reject(format!("属性 {name} 缺少 =")));
            }
            self.skip_space();
            let value = self.quoted(&name)?;
            if name == "xmlns" {
                if value != "http://www.w3.org/2000/svg" {
                    return Err(Self::reject("xmlns 必须是 http://www.w3.org/2000/svg"));
                }
            } else {
                let known = allowed.contains(&name.as_str())
                    || (common && COMMON_ATTRIBUTES.contains(&name.as_str()));
                if !known {
                    return Err(Self::reject(format!("属性 {name} 不在头像白名单里")));
                }
                check_attribute(&name, &value)?;
            }
            if attributes.iter().any(|(existing, _)| *existing == name) {
                return Err(Self::reject(format!("属性 {name} 重复出现")));
            }
            attributes.push((name, value));
        }
    }

    fn element_name(&mut self) -> Result<String, ProfileError> {
        let start = self.pos;
        while let Some(byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(Self::reject("缺少元素名"));
        }
        Ok(String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned())
    }

    fn attribute_name(&mut self) -> Result<String, ProfileError> {
        let start = self.pos;
        // 首个字符必须是字母：属性名以数字开头就不是属性，是别的东西。
        // 之后允许数字与 `-`——`x1` / `y2` / `stroke-linecap` 都在白名单里。
        if !self
            .bytes
            .get(self.pos)
            .is_some_and(u8::is_ascii_alphabetic)
        {
            return Err(Self::reject("缺少属性名"));
        }
        self.pos += 1;
        while let Some(byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_alphanumeric() || *byte == b'-' {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned())
    }

    /// 读一个带引号的属性值。
    ///
    /// 值里出现 `<`、`&`、引号或控制字符（制表符除外）一律拒绝：`&` 是实体
    /// 引用的入口，而我们不解析实体——拒绝它比"解析但不用"更省事，也更难写错。
    fn quoted(&mut self, attribute: &str) -> Result<String, ProfileError> {
        let quote = match self.bytes.get(self.pos) {
            Some(b'"') => b'"',
            Some(b'\'') => b'\'',
            _ => return Err(Self::reject(format!("属性 {attribute} 的值必须带引号"))),
        };
        self.pos += 1;
        let start = self.pos;
        while let Some(byte) = self.bytes.get(self.pos) {
            if *byte == quote {
                let raw = &self.bytes[start..self.pos];
                self.pos += 1;
                let text = std::str::from_utf8(raw)
                    .map_err(|_| Self::reject(format!("属性 {attribute} 不是合法 UTF-8")))?;
                // 引号必须两种都拒：输入用单引号包住 `points='0,0 " onload="x'`，
                // 值里就带着双引号，而规范化输出用双引号拼属性——那串 `"` 会把
                // 一个属性劈成两个，`onload` 就这样进了最终结果。允许的取值
                // （数字、颜色、路径、点列、transform）都不需要引号。
                //
                // 控制字符只留 `\t`：U+000C（换页）之类不是 XML 1.0 Char，存下来
                // 的"合法 SVG"在 `<img>` 里会解码失败，头像只能退回首字母章。
                if text.contains(['<', '&', '"', '\''])
                    || text.chars().any(|ch| ch.is_control() && ch != '\t')
                {
                    return Err(Self::reject(format!(
                        "属性 {attribute} 的值不能包含引号、<、& 或控制字符"
                    )));
                }
                return Ok(text.trim().to_owned());
            }
            self.pos += 1;
        }
        Err(Self::reject(format!("属性 {attribute} 的引号没有闭合")))
    }

    fn skip_space(&mut self) {
        while let Some(byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn starts_with(&self, prefix: &[u8]) -> bool {
        self.bytes[self.pos..].starts_with(prefix)
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.pos) == Some(&byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn reject(message: impl Into<String>) -> ProfileError {
        ProfileError::Avatar(format!("头像不是合法的 SVG：{}", message.into()))
    }
}

/// 某个元素允许的属性。
fn allowed_attributes(element: &str) -> &'static [&'static str] {
    match element {
        "path" => &["d"],
        "circle" => &["cx", "cy", "r"],
        "ellipse" => &["cx", "cy", "rx", "ry"],
        "rect" => &["x", "y", "width", "height", "rx", "ry"],
        "line" => &["x1", "y1", "x2", "y2"],
        "polyline" | "polygon" => &["points"],
        _ => &[],
    }
}

/// 按属性名挑语法。
fn check_attribute(name: &str, value: &str) -> Result<(), ProfileError> {
    match name {
        "viewBox" => {
            let Some(numbers) = numbers_of(value) else {
                return Err(Parser::reject("viewBox 必须是四个数字"));
            };
            if numbers.len() != 4 {
                return Err(Parser::reject("viewBox 必须是四个数字"));
            }
            if numbers[2] <= 0.0 || numbers[3] <= 0.0 {
                return Err(Parser::reject("viewBox 的宽高必须大于 0"));
            }
            Ok(())
        }
        "d" => check_path_data(value),
        "points" => {
            let Some(numbers) = numbers_of(value) else {
                return Err(Parser::reject("points 必须是成对的坐标（至少两个点）"));
            };
            if numbers.len() < 4 || !numbers.len().is_multiple_of(2) {
                return Err(Parser::reject("points 必须是成对的坐标（至少两个点）"));
            }
            Ok(())
        }
        "transform" => check_transform(value),
        "fill" | "stroke" => check_paint(value),
        "stroke-linecap" => check_enum(value, &["butt", "round", "square"], name),
        "stroke-linejoin" => check_enum(value, &["miter", "round", "bevel"], name),
        "opacity" | "fill-opacity" | "stroke-opacity" => {
            let Some(number) = number_value(value) else {
                return Err(Parser::reject(format!("{name} 必须是数字")));
            };
            if !(0.0..=1.0).contains(&number) {
                return Err(Parser::reject(format!("{name} 必须在 0 到 1 之间")));
            }
            Ok(())
        }
        "stroke-width" => {
            let Some(number) = number_value(value) else {
                return Err(Parser::reject("stroke-width 必须是数字"));
            };
            if number < 0.0 {
                return Err(Parser::reject("stroke-width 不能是负数"));
            }
            Ok(())
        }
        "cx" | "cy" | "x" | "y" | "x1" | "y1" | "x2" | "y2" => {
            require_coordinate(name, value).map(|_| ())
        }
        "r" | "rx" | "ry" | "width" | "height" => {
            let number = require_coordinate(name, value)?;
            if number < 0.0 {
                return Err(Parser::reject(format!("{name} 不能是负数")));
            }
            Ok(())
        }
        other => Err(Parser::reject(format!("属性 {other} 不在头像白名单里"))),
    }
}

fn require_coordinate(name: &str, value: &str) -> Result<f64, ProfileError> {
    number_value(value).ok_or_else(|| Parser::reject(format!("{name} 必须是数字")))
}

/// 数字字面量：可选符号、整数部分可选、小数部分可选，但至少有一位数字。
///
/// 不接受科学计数法、单位（`px` / `%`）与 `inf` / `NaN`——后三者会把"数值"变成
/// 别的语义，而头像画不出来。
fn number_value(raw: &str) -> Option<f64> {
    let bytes = raw.as_bytes();
    let mut index = 0;
    if matches!(bytes.first(), Some(b'-' | b'+')) {
        index += 1;
    }
    let mut digits = 0;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
        digits += 1;
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
            digits += 1;
        }
    }
    if index != bytes.len() || digits == 0 {
        return None;
    }
    let value: f64 = raw.parse().ok()?;
    if !value.is_finite() || value.abs() > MAX_COORDINATE {
        return None;
    }
    Some(value)
}

/// 逗号或空白分隔的一串数字；**任何一个 token 不是数字就整体失败**。
///
/// 旧版用 `filter_map` 静默丢掉落单的 token，于是 `viewBox="0 0 8 8 junk"` 也能
/// 凑够四个数字通过校验，然后原样写进输出——"校验"和"保存"看的是两份东西。
fn numbers_of(raw: &str) -> Option<Vec<f64>> {
    let tokens: Vec<&str> = raw
        .split([',', ' ', '\t', '\n', '\r'])
        .filter(|part| !part.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    tokens.into_iter().map(number_value).collect()
}

fn check_paint(value: &str) -> Result<(), ProfileError> {
    if value.eq_ignore_ascii_case("none") {
        return Ok(());
    }
    let Some(hex) = value.strip_prefix('#') else {
        return Err(Parser::reject(format!(
            "颜色 {value} 只接受 #rgb、#rrggbb、#rrggbbaa 或 none"
        )));
    };
    if !matches!(hex.len(), 3 | 6 | 8) || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(Parser::reject(format!(
            "颜色 {value} 只接受 #rgb、#rrggbb、#rrggbbaa 或 none"
        )));
    }
    Ok(())
}

fn check_enum(value: &str, allowed: &[&str], name: &str) -> Result<(), ProfileError> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(Parser::reject(format!(
            "{name} 只能是 {}，收到 {value}",
            allowed.join(" / ")
        )))
    }
}

/// 路径数据：命令字母 + 数字与分隔符，且必须以命令字母开头。
///
/// 不做逐命令的参数个数校验：`d` 是惰性的（画不出东西也不会执行什么），
/// 危险的是"能表达别的语义"的字符。字符集之外一个都不留。
fn check_path_data(value: &str) -> Result<(), ProfileError> {
    if value.is_empty() {
        return Err(Parser::reject("path 的 d 不能为空"));
    }
    const COMMANDS: &str = "MmZzLlHhVvCcSsQqTtAa";
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err(Parser::reject("path 的 d 不能为空"));
    };
    if !COMMANDS.contains(first) {
        return Err(Parser::reject("path 的 d 必须以命令字母开头"));
    }
    for ch in std::iter::once(first).chain(chars) {
        if ch.is_ascii_alphabetic() {
            if !COMMANDS.contains(ch) {
                return Err(Parser::reject(format!("path 的 d 含未知命令 {ch}")));
            }
        } else if !(ch.is_ascii_digit() || matches!(ch, '.' | '-' | '+' | ',' | ' ' | '\t')) {
            return Err(Parser::reject(format!("path 的 d 含非法字符 {ch:?}")));
        }
    }
    // `d` 里的每个数字也走与坐标属性相同的有限绝对值上限。只查字符集会让
    // `M999999999 1` 溜进去；命令后的数可以紧挨正负号，也可以以点开头。
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_digit() || matches!(byte, b'.' | b'-' | b'+') {
            let start = index;
            if matches!(byte, b'-' | b'+') {
                index += 1;
            }
            let mut digits = 0;
            while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
                digits += 1;
            }
            if bytes.get(index) == Some(&b'.') {
                index += 1;
                while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                    index += 1;
                    digits += 1;
                }
            }
            if digits == 0 || number_value(&value[start..index]).is_none() {
                return Err(Parser::reject(format!(
                    "path 的 d 数字 {:?} 格式不合法或超出范围",
                    &value[start..index]
                )));
            }
        } else {
            index += 1;
        }
    }
    Ok(())
}

/// `transform`：只接受 `translate` / `scale` / `rotate` 三种函数。
///
/// `matrix(...)` 也能表达同样的几何，但它同时能表达"倒置"，而座位章里的头像
/// 倒过来没有正当用途。少一种写法，少一半要验的东西。
fn check_transform(value: &str) -> Result<(), ProfileError> {
    let mut rest = value.trim();
    if rest.is_empty() {
        return Err(Parser::reject("transform 不能为空"));
    }
    while !rest.is_empty() {
        let open = rest
            .find('(')
            .ok_or_else(|| Parser::reject("transform 缺少 ( 或函数名"))?;
        let name = rest[..open].trim();
        let close = rest
            .find(')')
            .ok_or_else(|| Parser::reject("transform 缺少 )"))?;
        if close < open {
            return Err(Parser::reject("transform 的括号顺序不对"));
        }
        let args = &rest[open + 1..close];
        let Some(numbers) = numbers_of(args) else {
            return Err(Parser::reject(format!("{name}(...) 的参数个数或写法不对")));
        };
        let arity_ok = match name {
            "translate" | "scale" => (1..=2).contains(&numbers.len()),
            // SVG 规范：rotate 只有 1 个参数（角度）或 3 个（角度 cx cy）两种写法。
            "rotate" => matches!(numbers.len(), 1 | 3),
            other => {
                return Err(Parser::reject(format!(
                    "transform 只接受 translate / scale / rotate，收到 {other}"
                )));
            }
        };
        if !arity_ok {
            return Err(Parser::reject(format!("{name}(...) 的参数个数或写法不对")));
        }
        rest = rest[close + 1..].trim_start_matches([',', ' ']);
        rest = rest.trim_start();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avatar(svg: &str) -> Result<Avatar, ProfileError> {
        Avatar::parse(svg)
    }

    fn params(pairs: &[(&str, Value)]) -> ActionParams {
        let mut raw = serde_json::Map::new();
        for (key, value) in pairs {
            raw.insert((*key).to_owned(), value.clone());
        }
        ActionParams::new(raw)
    }

    // ── 昵称：边界在"1 个字"与"24 个字"上 ──

    #[test]
    fn a_nickname_is_trimmed_and_kept() {
        assert_eq!(Nickname::parse("  小骰子 ").unwrap().as_str(), "小骰子");
    }

    #[test]
    fn a_nickname_of_exactly_the_limit_is_accepted_and_one_more_is_not() {
        let longest = "骰".repeat(MAX_NICKNAME_CHARS);
        assert_eq!(
            Nickname::parse(&longest).unwrap().as_str().chars().count(),
            MAX_NICKNAME_CHARS
        );
        let longer = "骰".repeat(MAX_NICKNAME_CHARS + 1);
        assert!(Nickname::parse(&longer).is_err());
    }

    #[test]
    fn a_nickname_counts_characters_not_bytes() {
        // 24 个汉字是 72 字节：按字节设限会把它误判成超长。
        let name = "骰".repeat(MAX_NICKNAME_CHARS);
        assert!(name.len() > MAX_NICKNAME_CHARS);
        assert!(Nickname::parse(&name).is_ok());
    }

    #[test]
    fn blank_nicknames_are_rejected() {
        for raw in ["", " ", "\t", "\n  ", "\u{3000}"] {
            assert!(Nickname::parse(raw).is_err(), "{raw:?} 不该被接受");
        }
    }

    #[test]
    fn invisible_and_control_characters_are_rejected() {
        // 双向覆盖符与零宽字符能把两个不同的名字显示成同一个。
        for raw in [
            "ab\u{0}cd",
            "ab\u{061C}cd",
            "ab\u{180E}cd",
            "ab\u{202E}cd",
            "ab\u{200B}cd",
            "ab\u{FEFF}cd",
            "ab\ncd",
            "A\u{00AD}lice",
            "A\u{E0061}lice",
            "A\u{FFF9}lice",
            "A\u{3164}lice",
            "A\u{115F}lice",
            "A\u{1160}lice",
            "A\u{2060}lice",
            "A\u{2065}lice",
            "A\u{206F}lice",
            "A\u{FFA0}lice",
            "A\u{FFF0}lice",
            "A\u{FFF8}lice",
            "A\u{E0000}lice",
            "A\u{E0FFF}lice",
        ] {
            assert!(Nickname::parse(raw).is_err(), "{raw:?} 不该被接受");
        }
        // 中间的空格只允许 U+0020。这些空白若未被 trim 掉，必须单独断言拒绝。
        for raw in ["a\u{3000}b", "a\u{00A0}b", "a\u{2028}b", "a\u{2003}b"] {
            assert!(Nickname::parse(raw).is_err(), "{raw:?} 不该被接受");
        }
        // 普通空格在名字中间是允许的
        assert!(Nickname::parse("a b").is_ok());
    }

    // ── 头像：白名单，不认识就拒绝 ──

    #[test]
    fn a_minimal_avatar_is_accepted_and_canonicalised() {
        let parsed = avatar(
            r"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 10 10'>
                 <circle cx='5' cy='5' r='4' fill='#3AF'/>
               </svg>",
        )
        .unwrap();
        assert_eq!(
            parsed.as_svg(),
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><circle cx="5" cy="5" r="4" fill="#3AF"/></svg>"##
        );
    }

    #[test]
    fn canonicalising_twice_changes_nothing() {
        // 头像会被存进录制再读回来：两次规范化必须是同一串字节。
        let once = avatar(
            r##"<svg viewBox="0 0 100 100"><g fill="#fff"><rect x="0" y="0" width="10" height="10" rx="2"/><path d="M0 0 L10 10 Z" stroke="#000" stroke-width="1"/></g></svg>"##,
        )
        .unwrap();
        let twice = avatar(once.as_svg()).unwrap();
        assert_eq!(once.as_svg(), twice.as_svg());
    }

    #[test]
    fn scripts_and_handlers_are_rejected() {
        for raw in [
            r#"<svg viewBox="0 0 1 1"><script>alert(1)</script></svg>"#,
            r#"<svg viewBox="0 0 1 1" onload="alert(1)"><circle r="1"/></svg>"#,
            r#"<svg viewBox="0 0 1 1"><circle cx="1" cy="1" r="1" onclick="alert(1)"/></svg>"#,
            r#"<svg viewBox="0 0 1 1"><foreignObject><body xmlns="http://www.w3.org/1999/xhtml">x</body></foreignObject></svg>"#,
            r#"<svg viewBox="0 0 1 1"><style>*{display:none}</style></svg>"#,
            r#"<svg viewBox="0 0 1 1"><image href="http://evil/x.png"/></svg>"#,
            r##"<svg viewBox="0 0 1 1"><use xlink:href="#x"/></svg>"##,
            r#"<svg viewBox="0 0 1 1"><a href="javascript:alert(1)"><circle r="1"/></a></svg>"#,
        ] {
            assert!(avatar(raw).is_err(), "{raw} 不该被接受");
        }
    }

    /// 单引号包住的值里可以藏双引号，而规范化输出用双引号拼属性——那串 `"` 会把
    /// 一个属性劈成两个，`onload` 就这样混进最终结果。
    ///
    /// 两道防线各拦一次：取值语法本身只收数字/颜色/路径字符（引号不在任何一条
    /// 里），`quoted` 再单独拒一次。这条用例盯的是**结果**——注入不成立；只看
    /// 哪一行拦住它，会在另一道还活着的时候误判某一行是死代码。
    #[test]
    fn a_quote_inside_a_value_cannot_smuggle_an_attribute() {
        let exploit = r#"<svg viewBox='0 0 8 8'><polyline points='0,0 1,1 2,2 3,3 " onload="alert(1)'/></svg>"#;
        assert!(avatar(exploit).is_err(), "{exploit}");
        for hostile in [
            r#"<svg viewBox='0 0 8 8'><circle r='1" onload="x'/></svg>"#,
            r#"<svg viewBox='0 0 8 8'><rect width='1" onload="x'/></svg>"#,
            r#"<svg viewBox='0 0 8 8'><path d='M0 0 L1 1 " onload="x'/></svg>"#,
        ] {
            assert!(avatar(hostile).is_err(), "{hostile}");
        }
    }

    /// 坐标上限的**两侧**：恰好 100000 通过，再多一个单位就拒。
    ///
    /// 只测"明显越界"挡不住 `>` 写成 `>=`，也挡不住上限被别人调大。
    #[test]
    fn the_coordinate_ceiling_has_two_sides() {
        let at_limit = format!(r#"<svg viewBox="0 0 1 1"><circle r="{MAX_COORDINATE}"/></svg>"#);
        assert!(avatar(&at_limit).is_ok(), "{at_limit}");
        let over = format!(
            r#"<svg viewBox="0 0 1 1"><circle r="{}"/></svg>"#,
            MAX_COORDINATE + 1.0
        );
        assert!(avatar(&over).is_err(), "{over}");
        // viewBox 的数字也走同一道闸
        let wide = format!(
            r#"<svg viewBox="0 0 {} 1"><circle r="1"/></svg>"#,
            MAX_COORDINATE + 1.0
        );
        assert!(avatar(&wide).is_err(), "{wide}");
        // path 的 d 也逐个数字解析，不允许只靠字符白名单绕过坐标上限。
        let path_at_limit =
            format!(r#"<svg viewBox="0 0 1 1"><path d="M{MAX_COORDINATE} 0 L0 0"/></svg>"#);
        assert!(avatar(&path_at_limit).is_ok(), "{path_at_limit}");
        let path_negative_at_limit =
            format!(r#"<svg viewBox="0 0 1 1"><path d="M-{MAX_COORDINATE} 0 L0 0"/></svg>"#);
        assert!(
            avatar(&path_negative_at_limit).is_ok(),
            "{path_negative_at_limit}"
        );
        for path in [
            format!(
                r#"<svg viewBox="0 0 1 1"><path d="M{} 0 L0 0"/></svg>"#,
                MAX_COORDINATE + 1.0
            ),
            format!(
                r#"<svg viewBox="0 0 1 1"><path d="M1 0L0 -{}"/></svg>"#,
                MAX_COORDINATE + 1.0
            ),
        ] {
            assert!(avatar(&path).is_err(), "{path}");
        }
    }

    /// 同形不同码的昵称必须被挡住一半。
    ///
    /// `é`（U+00E9，预组合）与 `e` + U+0301（组合重音）在屏幕上长得一样，
    /// 而按字节比较是两个昵称——两张座位卡外观相同，正是这张名片要消灭的
    /// "同名玩家分不出"。这里只收预组合写法：组合符号一律拒绝，用户改用
    /// 输入法的预组合输出即可。
    #[test]
    fn combining_marks_are_rejected_so_lookalikes_cannot_coexist() {
        let precomposed = "caf\u{00E9}";
        assert!(avatar_ok_nickname(precomposed), "预组合写法应当接受");
        assert!(avatar_ok_nickname("か\u{304C}"), "日文预组合假名应当接受");
        // 覆盖 Mn、Mc、Me 与 variation selector；前五个区段之外的组合标记
        // 曾经漏过，字节不同而屏幕同形的昵称仍能落座。
        for decomposed in [
            "cafe\u{0301}",
            "a\u{0483}",
            "a\u{0591}",
            "a\u{064B}",
            "か\u{3099}",
            "a\u{093E}",
            "a\u{FE0F}",
            "a\u{1E000}",
            "a\u{20DD}",
        ] {
            let error = Nickname::parse(decomposed)
                .expect_err(&format!("组合标记必须拒绝: {decomposed:?}"));
            assert!(
                error.to_string().contains("组合附加符号"),
                "理由要点明是组合符号：{error}"
            );
        }
    }

    fn avatar_ok_nickname(value: &str) -> bool {
        Nickname::parse(value).is_ok()
    }

    /// 三个容量上限也要**两侧**：正好等于上限可以，多一个就拒。
    #[test]
    fn the_size_limits_have_two_sides() {
        // 字节数：上限按**规范化产物**算，不是按输入算。
        //
        // 根元素总会补 `xmlns="…"`，输出比输入长 30 多个字节。只验输入时，
        // 长度刚好落在"输入合规、输出超限"那一小段里的头像会被接受，而它的
        // 规范化结果再解析一次就会被拒——幂等与"存进录制再读回来"同时破。
        let head = r#"<svg viewBox="0 0 8 8"><path d=""#;
        let tail = r#""/></svg>"#;
        // 量出规范化加了多少（xmlns 等），据此造出"输出恰好顶到上限"的输入。
        let probe = format!("{head}M1{tail}");
        let delta = avatar(&probe).unwrap().as_svg().len() - probe.len();
        // 路径数据以命令字母开头，后面全是小数——每个 token 都合规
        // （一个超长数字会被坐标上限挡下来，那是另一条规则）
        let mut body = String::from("M1");
        while head.len() + body.len() + tail.len() + delta < MAX_AVATAR_BYTES - 1 {
            body.push_str(" 1");
        }
        // 步进是 2 字节，差一个字节时把末位数字补成两位数
        if head.len() + body.len() + tail.len() + delta == MAX_AVATAR_BYTES - 1 {
            body.push('0');
        }
        let exact = format!("{head}{body}{tail}");
        let at_limit = avatar(&exact).expect("规范化后正好等于上限应当接受");
        assert_eq!(
            at_limit.as_svg().len(),
            MAX_AVATAR_BYTES,
            "构造的输入应当让规范化产物顶到上限"
        );
        // 幂等：把输出再解析一次，必须一模一样且不再被上限拒绝
        assert_eq!(
            avatar(at_limit.as_svg()).expect("规范化产物必须能再解析一次"),
            at_limit
        );

        // 再多一个字节（末位数字变成两位数）就必须拒绝
        let over = format!("{head}{body}0{tail}");
        assert!(avatar(&over).is_err(), "规范化产物多一个字节必须拒绝");

        // 节点数：`svg` 自己算一个，正好填满到上限
        let nodes_at_limit = format!(
            r#"<svg viewBox="0 0 8 8">{}</svg>"#,
            "<g/>".repeat(MAX_AVATAR_NODES - 1)
        );
        assert!(avatar(&nodes_at_limit).is_ok(), "正好等于节点上限应当接受");

        // 嵌套层数：`svg` 之外还能套 MAX_AVATAR_DEPTH - 1 层
        let depth_at_limit = format!(
            r#"<svg viewBox="0 0 8 8">{}{}</svg>"#,
            "<g>".repeat(MAX_AVATAR_DEPTH - 1),
            "</g>".repeat(MAX_AVATAR_DEPTH - 1)
        );
        assert!(avatar(&depth_at_limit).is_ok(), "正好等于层数上限应当接受");
        let depth_over_limit = format!(
            r#"<svg viewBox="0 0 8 8">{}{}</svg>"#,
            "<g>".repeat(MAX_AVATAR_DEPTH),
            "</g>".repeat(MAX_AVATAR_DEPTH)
        );
        assert!(
            avatar(&depth_over_limit).is_err(),
            "根元素加 {MAX_AVATAR_DEPTH} 层 <g> 恰好越界，必须拒绝"
        );
    }

    #[test]
    fn a_number_list_with_junk_is_rejected() {
        for hostile in [
            r#"<svg viewBox="0 0 8 8 junk"><circle r="1"/></svg>"#,
            r#"<svg viewBox="0 0 8 8"><polyline points="0,0 1,1 2,2 3,3 junk"/></svg>"#,
            r#"<svg viewBox="0 0 8 8"><g transform="translate(1, 2) junk(3)"/></svg>"#,
        ] {
            assert!(avatar(hostile).is_err(), "{hostile}");
        }
    }

    #[test]
    fn entities_doctype_and_comments_are_rejected() {
        for raw in [
            r#"<svg viewBox="0 0 1 1"><circle r="1" fill="&lt;"/></svg>"#,
            r#"<!DOCTYPE svg><svg viewBox="0 0 1 1"/>"#,
            r#"<svg viewBox="0 0 1 1"><!-- hi --><circle r="1"/></svg>"#,
            r#"<svg viewBox="0 0 1 1"><![CDATA[x]]></svg>"#,
            r#"<?xml version="1.0"?><svg viewBox="0 0 1 1"/>"#,
        ] {
            assert!(avatar(raw).is_err(), "{raw} 不该被接受");
        }
    }

    #[test]
    fn text_nodes_are_rejected() {
        // 文本进来就得转义，转义就得有一套 XML 转义实现——不如直接不收。
        assert!(avatar(r#"<svg viewBox="0 0 1 1">hello</svg>"#).is_err());
    }

    #[test]
    fn a_self_closing_root_is_an_empty_avatar() {
        // 空头像（只有画布、什么都没画）是合法输入：观战页会画一枚空圆章。
        let parsed = avatar(r#"<svg viewBox="0 0 8 8"/>"#).unwrap();
        assert_eq!(
            parsed.as_svg(),
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"/>"#
        );
        // 规范化仍然幂等
        assert_eq!(avatar(parsed.as_svg()).unwrap().as_svg(), parsed.as_svg());
    }

    #[test]
    fn the_root_must_be_svg_with_a_viewbox() {
        for raw in [
            r#"<html><circle r="1"/></html>"#,
            r#"<svg><circle r="1"/></svg>"#,
            r#"<svg viewBox="0 0 0 0"><circle r="1"/></svg>"#,
            r#"<svg viewBox="0 0 1 1"><circle r="1"/></svg><svg/>"#,
            r"not markup at all",
        ] {
            assert!(avatar(raw).is_err(), "{raw} 不该被接受");
        }
    }

    #[test]
    fn attribute_values_go_through_a_grammar() {
        for raw in [
            // 颜色只收十六进制与 none
            r#"<svg viewBox="0 0 1 1"><circle r="1" fill="red"/></svg>"#,
            r#"<svg viewBox="0 0 1 1"><circle r="1" fill="url(#g)"/></svg>"#,
            // 坐标必须是数字，不带单位
            r#"<svg viewBox="0 0 1 1"><circle r="1px"/></svg>"#,
            // 半径不能是负数
            r#"<svg viewBox="0 0 1 1"><circle r="-1"/></svg>"#,
            // 不透明的值超出 0..1
            r#"<svg viewBox="0 0 1 1"><circle r="1" opacity="2"/></svg>"#,
            // 路径命令之外的字母
            r#"<svg viewBox="0 0 1 1"><path d="X0 0"/></svg>"#,
            // transform 只收三种函数
            r#"<svg viewBox="0 0 1 1"><g transform="matrix(1,0,0,1,0,0)"/></svg>"#,
            // rotate 只接受 SVG 的 1 或 3 个参数
            r#"<svg viewBox="0 0 1 1"><g transform="rotate(10 20)"/></svg>"#,
            // 白名单之外的属性
            r#"<svg viewBox="0 0 1 1"><circle r="1" class="x"/></svg>"#,
        ] {
            assert!(avatar(raw).is_err(), "{raw} 不该被接受");
        }
    }

    #[test]
    fn rotate_accepts_one_or_three_arguments() {
        for transform in ["rotate(10)", "rotate(10 20 30)"] {
            let raw = format!(r#"<svg viewBox="0 0 1 1"><g transform="{transform}"/></svg>"#);
            assert!(avatar(&raw).is_ok(), "{transform} 应当接受: {raw}");
        }
        for transform in ["rotate(10 20)", "rotate()", "rotate(1 2 3 4)"] {
            let raw = format!(r#"<svg viewBox="0 0 1 1"><g transform="{transform}"/></svg>"#);
            assert!(avatar(&raw).is_err(), "{transform} 应当拒绝: {raw}");
        }
    }

    #[test]
    fn control_characters_inside_attribute_values_are_rejected() {
        // U+000C 不是 XML 1.0 Char：放行它，规范化输出在 `<img>` 里解码失败。
        for raw in [
            "<svg viewBox=\"0 0 8 8\"><path d=\"M1\u{0C}1\"/></svg>",
            "<svg viewBox=\"0 0 8 8\"><polyline points=\"0,0\u{0B}1,1\"/></svg>",
            "<svg viewBox=\"0 0 8 8\"><circle r=\"1\" fill=\"#fff\u{0}\"/></svg>",
            // `check_transform` 的 trim_start 会把两个函数之间的换页符吃掉，
            // 只有取值这一道能拦住它进最终输出。
            "<svg viewBox=\"0 0 8 8\"><g transform=\"translate(1 2)\u{0C}scale(2)\"/></svg>",
        ] {
            assert!(avatar(raw).is_err(), "{raw:?} 不该被接受");
        }
        // 空格与制表符仍是合法的分隔符
        assert!(avatar("<svg viewBox=\"0 0 8 8\"><path d=\"M1\t1\"/></svg>").is_ok());
    }

    #[test]
    fn legitimate_drawings_survive() {
        let drawing = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 96 96">
          <g transform="translate(8 8) scale(0.8)">
            <rect x="0" y="0" width="80" height="80" rx="12" fill="#12222e" stroke="#57e0c4" stroke-width="2"/>
            <circle cx="40" cy="40" r="18" fill="none" stroke="#57e0c4" stroke-width="3"/>
            <path d="M22 62 C30 40 50 40 58 62" fill="#57e0c4" fill-opacity="0.8"/>
            <polyline points="10,70 20,60 30,70" fill="none" stroke="#fff" stroke-linecap="round"/>
            <ellipse cx="30" cy="30" rx="4" ry="6" fill="#fff"/>
            <line x1="0" y1="0" x2="80" y2="80" stroke="#fff" stroke-linejoin="bevel" opacity="0.2"/>
            <polygon points="40,4 44,14 36,14" fill="#ffd166"/>
          </g>
        </svg>"##;
        let parsed = avatar(drawing).unwrap();
        assert!(
            parsed
                .as_svg()
                .contains("transform=\"translate(8 8) scale(0.8)\"")
        );
        assert!(parsed.as_svg().contains("<polygon"));
    }

    #[test]
    fn oversized_inputs_are_rejected() {
        let long_path = format!(
            r#"<svg viewBox="0 0 1 1"><path d="M0 0 {}"/></svg>"#,
            "L1 1 ".repeat(MAX_AVATAR_BYTES)
        );
        assert!(long_path.len() > MAX_AVATAR_BYTES);
        assert!(avatar(&long_path).is_err());

        // 节点数也要有界：一万个小圆点不是头像。
        let mut nodes = String::from(r#"<svg viewBox="0 0 1 1">"#);
        for _ in 0..MAX_AVATAR_NODES {
            nodes.push_str(r#"<circle r="1"/>"#);
        }
        nodes.push_str("</svg>");
        assert!(avatar(&nodes).is_err());
    }

    #[test]
    fn deep_nesting_is_rejected() {
        let mut deep = String::from(r#"<svg viewBox="0 0 1 1">"#);
        for _ in 0..(MAX_AVATAR_DEPTH + 2) {
            deep.push_str("<g>");
        }
        for _ in 0..(MAX_AVATAR_DEPTH + 2) {
            deep.push_str("</g>");
        }
        deep.push_str("</svg>");
        assert!(avatar(&deep).is_err());
    }

    // ── 名片：两项都必需 ──

    #[test]
    fn a_card_needs_both_fields() {
        let missing_nickname = params(&[("avatar_svg", Value::from("<svg viewBox=\"0 0 1 1\"/>"))]);
        let error = PlayerCard::from_params(&missing_nickname).unwrap_err();
        assert!(error.to_string().contains("nickname"), "{error}");

        // 纯空白昵称按未提供处理：与缺键同一类错误，而不是格式错误。
        let blank_nickname = params(&[
            ("nickname", Value::from(" \t ")),
            ("avatar_svg", Value::from("<svg viewBox=\"0 0 1 1\"/>")),
        ]);
        let blank_error = PlayerCard::from_params(&blank_nickname).unwrap_err();
        assert_eq!(blank_error.to_string(), error.to_string());

        let missing_avatar = params(&[("nickname", Value::from("Alice"))]);
        let error = PlayerCard::from_params(&missing_avatar).unwrap_err();
        assert!(error.to_string().contains("avatar_svg"), "{error}");
    }

    #[test]
    fn a_card_rejects_null_and_wrong_types() {
        let nulls = params(&[("nickname", Value::Null), ("avatar_svg", Value::Null)]);
        assert!(PlayerCard::from_params(&nulls).is_err());

        let numeric = params(&[("nickname", Value::from(7)), ("avatar_svg", Value::from(7))]);
        assert!(PlayerCard::from_params(&numeric).is_err());
    }

    #[test]
    fn a_card_serialises_the_sanitised_svg_not_the_input() {
        let card = PlayerCard::from_params(&params(&[
            ("nickname", Value::from("  Alice  ")),
            (
                "avatar_svg",
                Value::from(
                    r##"<svg viewBox="0 0 4 4"><circle cx="2" cy="2" r="2" fill="#f00"/></svg>"##,
                ),
            ),
        ]))
        .unwrap();
        assert_eq!(card.nickname(), "Alice");
        let json = card.to_json();
        assert_eq!(json["nickname"], "Alice");
        assert_eq!(
            json["avatar"],
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 4 4"><circle cx="2" cy="2" r="2" fill="#f00"/></svg>"##
        );
    }
}
