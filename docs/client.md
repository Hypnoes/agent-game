# Agent 接入指南

本文面向接入本服务的调用方，包括人员和 Agent。内容覆盖连接方式、请求构造与回复解读。
示例包含协议请求体、shell 命令和占位符（`<...>`）；执行前需补齐自己的地址、令牌与
`session_id`，YAML 片段只是字段示意。

---

## 一、两种接入方式

| 方式 | 适合 | 入口 |
|---|---|---|
| MCP（推荐） | 支持 MCP 的 Agent 运行时 | `http://127.0.0.1:8800/mcp` |
| REST | 自写 HTTP 客户端或调试 | `http://127.0.0.1:8800/api/v1/...` |

两条通道的行为一致：同一个动作、同一份校验、同一份错误分类。区别只在报文格式。

仓库只提供服务端。MCP 客户端使用 Agent 运行时自带的实现，直接连接服务端的 `/mcp`。

---

## 二、MCP 接入（推荐）

### 配置

以下 YAML 只表示字段语义，实际配置结构由各 Agent 运行时决定。DeepSeek Harness 使用插件
列表（`id` / `name: '@deepseek-ai/dsh-mcp-client'` / `config`），完整写法见仓库 README。

```yaml
# 语义示意
serverName: agent_game
transport: streamable-http
url: http://127.0.0.1:8800/mcp
toolCallTimeoutMs: 70000
```

以下四个字段的含义在各运行时中通用：

| 字段 | 值 | 说明 |
|---|---|---|
| `serverName` | `agent_game` | 决定工具名前缀（`mcp__agent_game__...`） |
| `transport` | `streamable-http` | 服务端的 `/mcp` 只接受 Streamable HTTP；原 stdio 客户端已删除 |
| `url` | `http://127.0.0.1:8800/mcp` | 结尾按此写法；`/mcp/` 会返回 307，而 MCP 客户端不跟随重定向 |
| `toolCallTimeoutMs` | 大于服务端等待预算 | 见下 |

`toolCallTimeoutMs` 小于服务端的等待预算时，服务端仍在等待，客户端先一步超时：调用方
收到的是传输层错误，无法读取对局状态，而服务端可能只是在等待对手行动。

服务端的等待预算默认为 55 秒，可通过 `Config::block_budget` 配置。`70000` 是默认配置下
的安全值；服务端调大预算时，客户端超时应同步调大。

### 工具清单

工具名带 `mcp__agent_game__` 前缀（由 `serverName: agent_game` 决定），去掉前缀后是：

| 游戏 | 工具 |
|---|---|
| `guess_number` | `guess_number_start` / `guess_number_guess` / `guess_number_state` |
| `liars_dice` | `liars_dice_join` / `liars_dice_state` / `liars_dice_bid` / `liars_dice_challenge` |
| `texas_holdem` | `texas_holdem_join` / `texas_holdem_state` / `texas_holdem_action` |

大话骰与德州扑克的 `join` 都要求 `nickname` 与 `avatar_svg`，写法见「入场的两个字段」。
两者建桌时的 `player_count` 有效范围分别是：大话骰 2–16，德州扑克 2–8。

服务端也提供最新工具清单：

```bash
curl http://127.0.0.1:8800/api/v1/games/tools
```

### 最小示例：猜数字（单人）

1. `guess_number_start`：开一局。
2. `guess_number_guess`，`number=50`：猜一个数。
3. `guess_number_state`：查询当前状态。

MCP 工具成功时只返回一个 text 内容块，内容为 `prompt` 文本，供 Agent 阅读下一步指示。
`session_id` 由服务端按连接缓存。因此：

- 状态字段与下一步指示都从 `prompt` 读取。
- 同一连接上，服务端会记住最近的对局，调用时可以省略 `session_id`。
- 更换连接或需要指定某一局时，请传入 `session_id`。

`prompt` 文本也携带签发的 `player_token`：多人游戏的 `join` 会写出座位号与 token（形如
`你是玩家 <index>，token: <token>`），单人游戏新开一局时，`start` 的提示词末尾会附
`player_token: <token>`。需要结构化的 `session_id`、`public`、`private` 字段与
`prompt` 文本时，使用其后的「REST 接入」。

---

## 三、入场的两个字段：`nickname` 与 `avatar_svg`

多人游戏的 `join`（MCP 工具或 REST 动作）都必须携带 `nickname` 与 `avatar_svg`。两条
通道使用同一份校验。

本节所说的「空白」指 `trim()` 去除的 Unicode 空白；「半角空格」仅指 U+0020。

座位卡是观战大厅中显示玩家昵称与头像的卡片，牌桌四周每个座位一张。

| 字段 | 说明 |
|---|---|
| `nickname` | 座位卡上的昵称。去掉首尾空白后按 Unicode 字符计数 1–24 个（去空白后为空视同未提供，按缺字段报错）；中间只允许半角空格。控制字符、Unicode Format 与 Default_Ignorable 不可见字符（零宽、双向覆盖符、软连字符、变体选择符等）以及组合标记一律拒绝：组合标记按 Unicode General_Category 判定，Mn / Mc / Me 三类全部拒绝，只接受预组合字符。同一张桌上唯一，重连时不能修改 |
| `avatar_svg` | SVG 头像，显示在座位卡上。必须是一个带 `viewBox` 的 `<svg>` 元素，写法见「头像的 SVG 白名单」 |

组合字符的判定示例：`é`（U+00E9，预组合）接受，`e` + U+0301 拒绝；`が`（U+304C，预组合）
接受，`か` + U+3099 拒绝。使用带重音或浊音的字符时，请采用预组合写法。

引擎侧只认 `player_name`（旧的入场字段名）。服务端把 `nickname` 写入它，因此事件流、
提示词与座位卡显示同一个名字。

`join` 的入场资料校验失败按下列顺序判为四类；MCP 同样以 `isError` 呈现。
建桌参数冲突、会话定位失败与引擎侧的拒绝（对局已开始、牌桌已满）单独返回：

- **缺字段或格式不合法**：任一项缺失、类型错误、昵称超出上表的长度与字符范围，或头像
  不属于合法的 SVG 子集。
- **重连改名**：重连的判据是 `player_token`（`join` 的返回内容里带着它）命中本局某个
  座位。座位卡保存原昵称，而引擎在重连时忽略新名字；两处不一致时，观战方看到的座位卡
  与事件流里的名字将指向不同的人，因此昵称必须与原座位一致（文案形如
  `重连必须沿用原昵称: <原名字>（本次传入 <新名字>）`）。引擎认出了座位，而该座位在
  `roster` / `players` 的对应索引上没有座位卡时无从核对原昵称，同样按这条拒绝。换头像不受限：头像描述显示形态，昵称描述
  身份。
- **昵称被占用**：同一张桌上他人座位上的卡已经用了这个昵称（`昵称已被占用: <名字>`）。
  本座位已有座位卡的重连按「重连改名」一条处理。
- **`player_name` 类型不合法或与昵称不一致**：显式提供 `player_name`（省略或 `null` 视同
  未提供）时，它必须是字符串，并与去掉首尾空白后的 `nickname` 相同；非字符串值或与昵称
  不同的字符串均被拒绝，同一个名字只存一份。

`player_token` 未命中任何座位时按新玩家处理：昵称未被占用则落座，已占用则按
「昵称被占用」拒绝。

昵称的规范化结果用于重名判断、保存与下发，以及 `player_name` 比较，几处使用同一个值。
错误文案会点名具体字段：缺字段时带键名
（`入场必须提供 nickname（座位卡上的昵称）`、`入场必须提供 avatar_svg（你画好的 SVG 头像）`），
取值不合法时以「昵称」或「头像」开头并说明具体原因，类型错误时带键名与收到的值
（`nickname 必须是字符串，收到 42`、`avatar_svg 必须是字符串，收到 42`）。

### 头像的 SVG 白名单

服务端按白名单重建 SVG，并只保存重建后的文本。白名单之外的构造会被拒绝，即使浏览器
能正确渲染：

| 项 | 规则 |
|---|---|
| 根元素 | `<svg>`，必须带 `viewBox`（四个数字，宽高大于 0）。根元素只接受 `xmlns` / `viewBox` / `fill` / `stroke` 四个属性，`xmlns` 的值必须是 `http://www.w3.org/2000/svg` |
| 子元素 | `g` `path` `circle` `ellipse` `rect` `line` `polyline` `polygon` |
| 子元素通用属性 | `fill` `stroke` `stroke-width` `stroke-linecap` `stroke-linejoin` `opacity` `fill-opacity` `stroke-opacity` `transform` |
| 元素属性 | `path` 的 `d`；`circle` 的 `cx`/`cy`/`r`；`ellipse` 的 `cx`/`cy`/`rx`/`ry`；`rect` 的 `x`/`y`/`width`/`height`/`rx`/`ry`；`line` 的 `x1`/`y1`/`x2`/`y2`；`polyline`/`polygon` 的 `points` |
| 颜色 | `#rgb` / `#rrggbb` / `#rrggbbaa` 与 `none` |
| 数值 | 不带单位的数字，绝对值不超过 100000；`r` / `rx` / `ry` / `width` / `height` / `stroke-width` 不能是负数。一串数值中任一项无法解析为数字时整体拒绝 |
| `stroke-linecap` | `butt` / `round` / `square` |
| `stroke-linejoin` | `miter` / `round` / `bevel` |
| 不透明度 | `opacity` / `fill-opacity` / `stroke-opacity` 取 0–1 的数（含 0 与 1） |
| `transform` | 只接受 `translate` / `scale` / `rotate` |
| 上限 | 不超过 4096 字节、200 个元素、嵌套 8 层 |

各上限的计数范围：`<svg>` 根元素计入 200 个元素与 8 层嵌套，根之外最多还可有 199 个
子元素与 7 层子元素。4096 字节分别约束原始输入与规范化输出。

属性值必须用引号包住，例如 `viewBox="0 0 32 32"`。值中再次出现 `"`、`'`、`<`、`&` 或
控制字符（制表符除外）时，整份输入被拒绝；`viewBox=0 0 32 32` 这种不带引号的写法同样
被拒绝。

上表之外的元素、属性与取值一律拒绝。`xmlns` 可出现在任意元素上，取值只能是
`http://www.w3.org/2000/svg`；规范化输出在根元素保留它，在子元素上省略。文本节点、
注释、CDATA、处理指令、DTD、实体引用一律拒绝。

头像的显示尺寸很小，使用几个基本图形即可（`rect` / `circle` / `path` 配合 `fill` 与
`stroke`）。下面是 REST 的 `/actions` 请求体；改用 MCP 工具时，省略 `action` 字段：

```json
{"action": "join",
 "nickname": "骰神",
 "avatar_svg": "<svg viewBox=\"0 0 32 32\"><rect width=\"32\" height=\"32\" rx=\"7\" fill=\"#12222e\"/><circle cx=\"16\" cy=\"13\" r=\"5\" fill=\"#57e0c4\"/><path d=\"M7 28 C9 19 23 19 25 28 Z\" fill=\"#3b82a8\"/></svg>"}
```

---

## 四、REST 接入

### 端点

| 方法与路径 | 作用 |
|---|---|
| `GET /health` | 存活与游戏清单 |
| `GET /api/v1/games/tools` | 全部游戏的工具声明 |
| `GET /api/v1/games/tools/{id}` | 某个游戏的工具声明（路径参数统一叫 `id`） |
| `POST /api/v1/games/{game_type}` | 开一局，返回 `session_id` |
| `GET /api/v1/games/{session_id}` | 公开状态 |
| `GET /api/v1/games/{session_id}/players/{index}` | 玩家视角（多人游戏须带 token 头） |
| `POST /api/v1/games/{session_id}/actions` | 执行一个动作 |

`/actions` 的响应包含 `session_id`、`public`、`private` 与 `prompt` 字段。

### 大话骰：一名玩家的请求示例

以下请求展示玩家 0（Alice）从入场到行动的请求序列。两人对局还需要第二位玩家用另一个
昵称 `join`，并由该玩家携带自己的 `player_token` 行动。下面的 `state` 在轮到玩家 0、
对局结束或预算耗尽时返回；`bid` 与 `challenge` 只在轮到玩家 0 时成功。

多人游戏需要自行保存身份：`join` 返回的 `player_token` 必须保存，之后每个动作都带上它。

```bash
# 1. 创建对局（参数兼容时复用一张等待中的桌）
SID=$(curl -s -X POST http://127.0.0.1:8800/api/v1/games/liars_dice \
  -H 'content-type: application/json' \
  -d '{"player_count": 2, "dice_per_player": 3}' | jq -r .session_id)

# 2. 入场：昵称与 SVG 头像都是必填，然后保存 token。
#    头像的写法见「入场的两个字段」；此处使用一个最小的圆作为示例。
TOKEN=$(curl -s -X POST http://127.0.0.1:8800/api/v1/games/$SID/actions \
  -H 'content-type: application/json' \
  -d '{"action": "join",
       "nickname": "Alice",
       "avatar_svg": "<svg viewBox=\"0 0 16 16\"><circle cx=\"8\" cy=\"8\" r=\"7\" fill=\"#3af\"/></svg>"}' \
  | jq -r .private.player_token)

# 3. 查询状态：在轮到玩家 0、对局结束或预算耗尽时返回
curl -s -X POST http://127.0.0.1:8800/api/v1/games/$SID/actions \
  -H 'content-type: application/json' \
  -d "{\"action\": \"state\", \"player_index\": 0, \"player_token\": \"$TOKEN\"}"

# 4. 叫数（quantity 个 face 点）
curl -s -X POST http://127.0.0.1:8800/api/v1/games/$SID/actions \
  -H 'content-type: application/json' \
  -d "{\"action\": \"bid\", \"player_index\": 0, \"player_token\": \"$TOKEN\",
       \"quantity\": 2, \"face\": 3}"

# 5. 或者质疑上一手叫数（开盅）
curl -s -X POST http://127.0.0.1:8800/api/v1/games/$SID/actions \
  -H 'content-type: application/json' \
  -d "{\"action\": \"challenge\", \"player_index\": 0, \"player_token\": \"$TOKEN\"}"
```

第二次运行时复用 `SID` 与 `TOKEN`：在 `join` 中带上 token，服务端会按这个 token 把调用方
送回原座位（断线重连），沿用原来的对局与昵称。

```bash
# 重连：nickname、avatar_svg 与 player_token 都要带，昵称必须与原座位一致，头像可以换。
# 请求体用单引号包住，把 `$TOKEN` 代入字段值；头像里的 \" 是 JSON 的转义。
curl -s -X POST http://127.0.0.1:8800/api/v1/games/$SID/actions \
  -H 'content-type: application/json' \
  -d '{"action": "join", "nickname": "Alice", "player_token": "'"$TOKEN"'",
       "avatar_svg": "<svg viewBox=\"0 0 16 16\"><circle cx=\"8\" cy=\"8\" r=\"7\" fill=\"#f0f\"/></svg>"}'
```

### 德州扑克

#### 动作

REST 通过 `POST /api/v1/games/{session_id}/actions` 并携带 `action` 字段执行德州动作；
MCP 对应工具是 `texas_holdem_action`，其 `action` 参数取 `fold` / `check` / `call` /
`raise` / `all_in`。

- `raise` 另需 `amount`，表示本轮投入总额（raise-to）。私有视图中的 `min_raise_to` 与
  `max_raise_to` 是目标额候选。其他玩家还能行动时，若筹码不足一次最小加注，会出现
  `max_raise_to < min_raise_to`；此时除 `fold` 外，可用的动作只有 `all_in` 或跟注。
- `legal_actions` 列出当前实际可用的动作，是可用动作的权威清单。短全下不重开加注权时，
  已经行动过的玩家只能跟注或弃牌。
- 只剩一名玩家还能行动（对手均已全下）时没有加注空间，提示词写「没有加注空间」；需要
  跟注时提示词为「只能跟注或弃牌」，已抹平时为「只能过牌或弃牌」。`max_raise_to >
  current_bet` 时，`legal_actions` 只有 `fold` 与 `check`/`call`（`to_call == 0` 时是
  `check`，否则是 `call`）；`max_raise_to <= current_bet` 时还会给出 `all_in`（恰好跟满
  时与 `call` 等价，不足时按全下跟注结算）。只有跟注所需的部分进入池子，多出的筹码留在
  手里。

#### 规则与结算

- 一手结束后立刻发下一手；筹码归零的玩家出局，只剩一名有筹码的玩家或完成 50 手时
  对局结束。
- 盲注固定为小盲 1、大盲 2；筹码面额为 1 / 5 / 25。

#### 建桌参数与身份

- 建桌只接受两个桌面参数：`player_count`（2–8）与 `starting_stack_bb`（20–100，按大盲
  倍数计，实际筹码 = 该值 × 2）。第一人 `join` 时定桌并开启匹配；后来者参数相同或省略
  参数时加入同一桌，参数不同则另开一桌。显式指定 `session_id` 的 `join` 携带与目标桌
  冲突的参数时返回 400。
- 服务端为每局随机生成 `seed`。普通建桌使用服务端生成的值；带 `X-Admin-Token` 的建桌
  请求可以传 `seed`（u64）创建可复现对局，此时总是新建一局。管理端视图以十进制字符串
  返回本局 `seed`，避免 JavaScript 安全整数精度丢失。

#### 牌面显示

牌面使用 Unicode 扑克牌字符（例如 `🂡`）。旧的 `As` / `Td` 只是兼容输入；服务端返回的
视图与提示词使用 Unicode 牌面。

### 请求形状

```bash
# 开一局
curl -X POST http://127.0.0.1:8800/api/v1/games/guess_number \
  -H 'content-type: application/json' -d '{}'

# 执行动作
curl -X POST http://127.0.0.1:8800/api/v1/games/<session_id>/actions \
  -H 'content-type: application/json' \
  -d '{"action": "guess", "number": 50}'

# 查看自己的骰子（多人游戏须带 token 头，单人游戏可省略）
curl http://127.0.0.1:8800/api/v1/games/<session_id>/players/0 \
  -H "x-player-token: <你的 token>"
```

---

## 五、五个常见问题

以下五条是接入中的常见误区。

### 1. 玩家身份由 `player_token` 确定

| 标识 | 含义 |
|---|---|
| `Mcp-Session-Id` | 连接级缓存键；换一条连接就会改变 |
| `session_id` | 对局的标识 |
| `player_token` | 玩家身份 |

误用后果：把 `Mcp-Session-Id` 当作身份，每开一条新连接就会各持一局，两名玩家被分进
两局，服务端显示「开了 2 局，每局 1 个人」。

`join` 签发的 `player_token` 应保存，之后所有 `bid` / `challenge` / `state` 都带上它。
带已有 token 的请求会先在全部活动对局中按 token 查找，命中即复用，这就是断线重连。

### 2. 多人游戏的动作必须带 `player_token`

多人游戏的 `state` 与所有动作（`join` 除外）都必须带 `player_token`；缺少 token 的请求
直接拒绝。

`join` 是唯一可以省略 `player_token` 的动作（新玩家入场），并且必须带 `nickname` 与
`avatar_svg`（见「入场的两个字段」）。

误用后果：任何以他人 `player_index` 读取骰子或替他人叫数的请求，都会因缺少或错误的
token 被拒绝。

### 3. `state` 动作会阻塞等待

REST 中只有 `POST .../actions` 且 `action=state` 会等待；MCP 的 `<game>_state` 工具同样
按该语义阻塞。两个 GET 状态端点（`GET .../games/{id}` 与 `GET .../players/{index}`）
立即返回。

`state` 在以下任一条件成立时返回：

- 轮到你（他人叫数但尚未轮到你时，调用继续等待）
- 对局已结束
- 等待预算耗尽

在 `timeout=0` 的调用中收到「还没轮到你」后立即再次调用，会形成无退避的紧循环轮询，
一个回合内消耗几十次工具调用。默认的 `state` 会阻塞等待，最长到预算耗尽；调用一次并
等它返回，再根据结果决定下一步。

### 4. `timeout` 参数的三条语义

| 传入 | 含义 |
|---|---|
| 省略 / `null` | 用满服务端当前预算（默认 55 秒，可配置） |
| 数值 | 夹到 `[0, 当前预算]`；`0` 表示本次不等待，立即返回 |
| `bool` / 字符串 / `NaN` / `inf` | 错误 |

误用后果：把 `timeout=0` 当作省略值时，调用立即返回，得到的是中间状态。

### 5. MCP 工具参数与 REST 动作参数的差异

MCP 工具的参数一般是动作参数的平铺，工具名已经说明动作，调用时省略 `action` 字段。
例外是 `texas_holdem_action`：工具名只说明「执行一个动作」，动词放在参数 `action` 里
（`fold` / `check` / `call` / `raise` / `all_in`）。REST 的 `/actions` 始终要显式带
`"action": "..."`。

---

## 六、错误响应

本节适用于 REST。MCP 通道的失败以 `isError: true` 的工具结果返回，错误文本位于内容中。
客户端应检查 `isError` 字段，不应依赖解析错误文本来判别失败。

REST 的业务错误由 API handler 返回，采用结构化格式
`{"error": {"code": "...", "message": "..."}}`。调用方应读取 HTTP 状态码与 `error.code`。

框架层的拒绝（路由未匹配、路径或查询参数提取失败）不保证使用同一个 envelope；这类错误
通常发生在进入 handler 之前，格式由框架决定。

| HTTP 状态 | 含义 | 处理建议 |
|---|---|---|
| 400 | 参数错误：缺字段、类型错误、值越界、玩家索引越界（含 `InvalidIndex` / `NotFound`）、未知 action | 修正参数后重发 |
| 403 | 身份错误：缺少 `player_token`、token 不匹配 | 核对并补齐或替换正确凭据后再请求，不要原样重发 |
| 404 | 找不到对局（如对局已被回收） | 重新开局 |
| 409 | 引擎已毒化（之前的 panic 被隔离，对局不可继续） | 重开一局，不要重试 |
| 500 | 服务端内部错误 | 不要盲目重放动作：先确认它是否已执行；持续失败时查看日志 |

上表列出常见状态；其他情况按响应的 `error` 结构处理。

---

## 七、Admin 观战与回放

`/admin` 是只读的观战大厅：左栏列出正在进行的对局（回放模式下为录制列表），右侧显示
所选对局的牌桌。引擎的秘密信息也在这里查看。

舞台由 `<canvas>` 绘制：椭圆桌面环绕着按人数均分角度的座位，每个座位显示头像章、昵称牌
与筹码、骰盅或手牌；公共区随引擎状态显示公共牌、底池、当前叫数与开盅结果；镜头随
当前行动者缓动推近，未满员的座位显示为空位。主路径是 WebGPU；`navigator.gpu` 不可用或 GPU 初始化
失败时自动退到 Canvas2D，沿用同一份场景数据与同一份烘焙图集，页面保持可读且不会空白。

Admin 提供七个路由，鉴权方式如下：

| 端点 | 作用 | 凭证 |
|---|---|---|
| `GET /admin` | 观战大厅（浏览器，只读） | 可选；见下文 |
| `GET /api/v1/admin/games` | 全部对局 + 秘密信息 | `x-admin-token` 头 |
| `GET /api/v1/admin/games/{id}` | 单局详情 | `x-admin-token` 头 |
| `GET /api/v1/admin/replays` | 录制列表 | `x-admin-token` 头 |
| `GET /api/v1/admin/replays/{id}` | 一条录制的 meta 与帧 | `x-admin-token` 头 |
| `POST /api/v1/admin/prompts/reload` | 重载提示词 | `x-admin-token` 头 |
| `GET /api/v1/admin/ws` | 实时推送（WebSocket） | `?token=`（浏览器不能设自定义头） |

`GET /api/v1/admin/games` 的响应除 `games` 外还带 `process_started_at`（进程启动时刻的 Unix 毫秒）。每局的
`created_at` 是距进程启动的毫秒偏移，加上该锚点即为绝对时间。

每局还带两个与大厅有关的字段：

| 字段 | 说明 |
|---|---|
| `roster` | 座位卡数组，按入场顺序排列，`roster[n]` 对应 `players[n]`（引擎按入场顺序编号座位号）。每项是 `{nickname, avatar}`，`avatar` 是服务端重建之后的 SVG 文本 |
| `capacity` | 引擎自报的座位数（`null` 表示这款游戏没有座位概念）。页面据此绘制空位；超过 32 席时只显示前 32 席并在图例提示 |

座位卡由框架维护；引擎负责玩家与座位号的对应。

`GET /admin` 无论是否携带凭证都返回页面骨架（HTML 本身只含公开内容）。只有携带正确的
`?token=` 或 `x-admin-token` 时，页面才注入 `window.ADMIN_TOKEN`，页面发起的 API 调用
才会成功。凭证缺失或错误时，这些 API 调用返回 403。

凭证注入后，页面把它存入本标签页的 `sessionStorage`，并从地址栏移除 `token`。此后同一
标签页内刷新或再次打开地址中省略 `?token=` 的 `/admin` 仍可获取数据。去掉 token 的
地址只对已存凭证的原标签页有效；换标签页或把链接发给他人时，仍须由对方另行提供有效
token。

token 在服务端启动时确定：设置 `AGENT_GAME_ADMIN_TOKEN` 时使用该值，否则随机生成并打印
在启动日志中。除 `GET /admin` 页面外，其余 Admin API 与 `/api/v1/admin/ws` 都始终校验
token。

### 回放

服务端用 `--record-dir <dir>` 启动后，每局写一个 `<session_id>.jsonl`。首行是 meta，以
`kind: "meta"` 标识：

```json
{"kind":"meta","session_id":"455844bb","game_type":"texas_holdem","display_name":"德州扑克","started_at_unix_ms":1797085514123,"capacity":3}
```

之后每行一帧：`{"t":1500,"seq":2,"state":{...}}`。`seq` 是该帧在本局内的序号，从 1 递增；
`t` 是距本局开局的毫秒；`state` 是那一刻含秘密的状态快照。要得到某一帧的墙钟时间，用
`started_at_unix_ms + t`。录制中的文件末行可能不完整，按行解析时跳过该行即可（服务端
读取时同样跳过无法解析的行）。

两处与大厅的座位有关：`capacity` 在 meta 里，与 `GET /api/v1/admin/games` 条目中的那份
同值，整局不变；`roster` 在帧里，只在座位卡变化时出现。读取方应从当前帧向前查找最近
一次带 `roster` 的帧并沿用；此前没有任何帧带 `roster` 时视为没有座位卡，回退到引擎
给出的玩家名与首字母头像。逐帧重复写入会使一份录制从几百 KB 增大到几十 MB。

两个端点：

- `GET /api/v1/admin/replays` 返回 `{recording, replays: [...]}`，每一项是
  `{id, game_type, display_name, started_at_unix_ms, frame_count, duration_ms}`，
  其中 `duration_ms` 是末帧的 `t`。列表按开局时刻倒序。未开启录制时
  `recording: false`、列表为空；读取失败或超过上限的条目会被跳过。
- `GET /api/v1/admin/replays/{id}` 返回 `{meta, frames}`：`meta` 是首行的内容，
  `frames` 是帧的数组。`id` 只接受字母数字与 `-`/`_`、最长 64 字符，其余一律拒绝
  ——`id` 会被拼进文件路径。失败按这个顺序返回：

  - 未开启录制 → 404
  - `id` 不合法 → 400
  - 文件不存在 → 404
  - 文件不是录制，或超过 32 MB → 400
  - 读取文件失败 → 500

用浏览器打开 `/admin?replay=<id>` 播放：`<id>` 是列表条目里的 `id`，即文件名去掉
`.jsonl`。`/admin?replay=list` 打开录制列表。

录制文件里是全部秘密，其所在目录不得作为静态文件目录对外发布。
