# 029 观战大厅：WebGPU 立体牌桌与入场昵称、头像

GitHub Issue：[#34](https://github.com/Hypnoes/agent-game/issues/34)

## 背景

027 将 `/admin` 做成只读观战大厅，028 增加了回放。此前的牌桌由 HTML 与 CSS 方框构成：
座位是卡片，牌面是字符，骰面是九宫格。这些元素只表达座位与牌面本身，缺少座位与轮次
的空间关系，满足排查用途；回放复用同一套牌桌，投屏与转播在两处受到同样的限制。

Agent 入场只带 `player_name` 字符串：所有座位外观相同，缺少头像与昵称牌；昵称由
Agent 自行填写，同名玩家在屏幕上无法区分。等待中的桌子只画已入场的名字，观战信封
也没有座位数，无法看出还缺几个座位。

## 目标

1. 舞台改为以 WebGPU 为主路径的椭圆牌桌：环绕座位有头像章、昵称牌与筹码堆、骰盅或
   手牌；舞台公共区与信息层随引擎状态显示公共牌、底池、当前叫数与开盅结果；镜头随
   当前行动者缓动；未满员的座位显示为空位。`navigator.gpu` 不可用或 GPU 初始化失败时
   自动退回 Canvas2D，沿用同一份场景数据与同一份烘焙图集，舞台保持非空白。禁止引入
   glTF 或贴图文件；牌桌、座位与装饰几何由页面代码生成。
2. 多人游戏的 `join`（REST 与 MCP）要求 `nickname` 与 `avatar_svg`；缺任一项时在等待
   之前拒绝并点名字段。头像由服务端按白名单重建成规范化 SVG。
3. 昵称在同一张桌上唯一：并发同名入场只有一人落座；带已认 `player_token`（经引擎
   `find_player_by_token` 命中本桌已有座位）的重连沿用原昵称，可以换头像，改名被拒。
   观战信封的 `roster` 按入场顺序与引擎 `players` 对应，
   `capacity` 给出座位数，页面据此画出空位。
4. 引擎只从框架接收 `player_name`；座位卡、头像与容量由框架保存并下发。观战页保持
   只读，页面上的操作不发起写请求。

## 规格

### 入场座位卡与校验顺序

多人游戏的 `join` 必须提供 `nickname` 与 `avatar_svg` 两个字符串字段。`GameManager::act`
在调用引擎之前由 `admit` 与 `PlayerCard::from_params` 完成校验：缺键与 `null` 返回
`EngineError::Invalid`，错误文案点名 `nickname` 或 `avatar_svg`（如
`入场必须提供 nickname（座位卡上的昵称）`、`入场必须提供 avatar_svg（你画好的 SVG 头像）`）；
类型错误与取值非法同样以对应字段的理由拒绝。REST 将其映射为 400，MCP 映射为工具
错误；两条通道的 `join` 都在进入等待前失败。REST 与 MCP 都经过 `act`，REST 的
预校验与 MCP 的会话创建按 `profile::PROFILE_KEYS` 剔除这两项，因此新增的多人引擎
自动沿用这组校验，建桌匹配只比较建桌字段。

每个座位一张 `PlayerCard { nickname, avatar }`。`PlayerCard::to_json` 输出
`{nickname, avatar}`，其中 `avatar` 是重建后的 SVG 文本。`SessionSnapshot` 在 `state`
之外新增 `roster` 与 `capacity`：单人局的 `roster` 为空数组，`capacity` 为 `null`。

### 昵称

`Nickname::parse` 先对输入执行 `trim()`（去掉首尾空白），再按 Unicode 字符计数，长度
上限为 24。`PlayerCard::from_params` 对纯空白字符串先判为未提供 `nickname`：它与缺键、
`null` 同属缺字段，错误文案为 `入场必须提供 nickname（座位卡上的昵称）`，REST 返回
400。`Nickname::parse` 自身对空串仍返回 `昵称不能为空`。中间只允许半角空格 U+0020；
其余空白和控制字符一律拒绝。

此外拒绝 Unicode `General_Category::Format` 类别、完整的 `Default_Ignorable_Code_Point`
范围，以及 `General_Category` 为 Mn / Mc / Me 的组合标记。组合标记只接受预组合写法：
`é`（U+00E9）与 `が`（U+304C）可用，`e` + U+0301 与 `か` + U+3099 被拒。

规范化结果是比较、存储与下发的唯一昵称：重名判断、`player_name` 比较与 `roster`
都使用 `trim()` 后的值。`profile.rs` 的单元测试覆盖边界：恰好 24 个字符通过、25 个
拒绝（`a_nickname_of_exactly_the_limit_is_accepted_and_one_more_is_not`）；24 个汉字
按字符计数（`a_nickname_counts_characters_not_bytes`）；空串、空格、制表符、
换行与全角空格被拒（`blank_nicknames_are_rejected`）；Format、`Default_Ignorable_Code_Point`
与控制字符被拒（`invisible_and_control_characters_are_rejected`）；Mn / Mc / Me 与
异体选择符被拒而预组合字符通过（`combining_marks_are_rejected_so_lookalikes_cannot_coexist`）。

### 头像：白名单重建

`Avatar::parse` 按白名单把调用方输入解析为一份重新拼出的规范化 SVG。构造规则如下：

- 根元素为 `svg` 且必须带 `viewBox`；子元素只接受 `g`、`path`、`circle`、`ellipse`、
  `rect`、`line`、`polyline`、`polygon`。
- 属性按元素逐个列入白名单。子元素的通用属性为 `fill`、`stroke`、`stroke-width`、
  `stroke-linecap`、`stroke-linejoin`、`opacity`、`fill-opacity`、`stroke-opacity`、
  `transform`，另有各自的几何属性（如 `path` 的 `d`、`circle` 的 `cx`、`cy`、`r`）；
  根元素只接受 `xmlns`、`viewBox`、`fill`、`stroke`。`on*`、`href`、`xlink:*`、
  `style`、`class`、`id` 与白名单之外的属性一律拒绝；重复属性与不匹配的标签同样拒绝。
- 属性值必须由引号包围，并满足各自语法：数字（绝对值不超过 100000）、`#rgb` /
  `#rrggbb` / `#rrggbbaa` 或 `none`、路径命令字符集与 `d` 中逐个解析的数字（同受
  绝对值上限）、点列、`translate` / `scale` /
  `rotate` 三种 `transform`（前两者取 1–2 个参数，`rotate` 只取 1 或 3 个）。数字列
  中出现任何非数字 token 时整条拒绝。属性值正文里
  出现 `"`、`'`、`<`、`&` 或控制字符（制表符除外）时整条拒绝；这同时阻止单引号值里
  夹带 `" onload="…` 把属性拆开。
- 文本节点、注释、CDATA、处理指令、DTD、实体引用一律拒绝。
- 输入与规范化产物都不超过 4096 字节，元素节点不超过 200 个，嵌套深度不超过 8。
  体积上限对规范化产物再验一次，再次解析规范化输出的结果与上一次相同（幂等）。

拒绝用例：`<script>`、`on*` 属性、`<foreignObject>`、`<use>`、`<style>`、`<image>`、
实体引用、外部 URL、超长输入、非 `<svg>` 根元素。`profile.rs` 用
`scripts_and_handlers_are_rejected`、`entities_doctype_and_comments_are_rejected`、
`text_nodes_are_rejected`、`the_root_must_be_svg_with_a_viewbox`、
`the_size_limits_have_two_sides`、`the_coordinate_ceiling_has_two_sides`、
`canonicalising_twice_changes_nothing` 与
`control_characters_inside_attribute_values_are_rejected` 覆盖；REST 侧
`a_hostile_avatar_is_refused_at_the_door` 另有四个恶意样本与一张符合规范的头像作为
正面对照。

### 昵称唯一、重连与并发

每个 `Session` 有 `join_gate: AsyncMutex<()>` 与 `roster: Mutex<Vec<PlayerCard>>`。多人
`join` 在 `GameManager::act` 中先取得 `join_gate`，直至 `record_card` 完成才释放；
其它动作不取这把锁。锁内 `admit` 完成座位卡校验与重名判断，引擎成功落座后在持有引擎锁
的同时调用 `record_card`，因此座位卡追加顺序与引擎分配座位的顺序一致。

`admit` 用 `player_token` 经 `engine.find_player_by_token(token)` 判断重连：

- 重连：`roster[index]` 已有卡时，昵称必须与该卡相同，头像可以更换；`record_card` 对
  同昵称的卡就地替换。昵称不同时以「重连必须沿用原昵称: …」拒绝；该下标上没有座位卡时
  以「重连必须沿用原昵称: 座位 N 上没有座位卡（本次传入 …）」拒绝，明确说明缺卡、
  无从核对。后一分支正常路径不可达，是防止绕过 `act` 记卡导致 `roster` 与 `players`
  错位的防线。
- 非重连：`card_taken(nickname)` 为真时以「昵称已被占用: <昵称>」拒绝；否则在引擎
  成功返回后追加新卡。

`Session.roster` 按入场顺序记录，`roster[n]` 对应引擎 `players[n]`。用例
`the_admin_envelope_carries_the_roster_and_the_capacity` 断言三人入场后把信封
`roster` 的昵称投影与 `state.players` 比较，结果均为 `["Alice", "Bob", "Carol"]`；
`a_taken_nickname_cannot_be_claimed_by_someone_else` 断言陌生人同名被拒、本人带 token
改名被拒、本人换头像被接受且只有一张卡；
`concurrent_joins_with_one_nickname_leave_exactly_one_seat` 一次发送 8 个同名 `join`，
断言只有一人落座；`a_reconnect_without_a_stored_card_is_rejected_instead_of_renaming`
断言没有原卡的重连被拒。

`join` 响应里的 `reconnected` 只在请求的 `player_token` 命中该桌已有座位时为 `true`；
未知的非空 token 会新开座位并返回 `false` 与新 token，不能当作重连。

### 引擎看到的名字：`player_name`

`admit` 校验完成后按 `profile::PROFILE_KEYS` 从动作参数中移除 `nickname` 与
`avatar_svg`，再写入 `player_name`（值为规范化昵称）。引擎看到的名字字段只有
`player_name`；SVG 只保存在 `PlayerCard` → `Session.roster` → 实时观战信封与录制帧
的 `roster` 中。显式 `player_name` 的规则如下：

- 省略与 `null` 同义，由框架填入规范化昵称；
- 字符串必须等于规范化昵称（`nickname: " Alice "` 与 `player_name: "Alice"` 通过）；
- 与昵称不一致的字符串、以及非字符串值，均以 `player_name` 为理由返回 400。

用例 `an_explicit_player_name_may_equal_the_normalized_nickname` 覆盖两条成功路径
（等于去空白昵称、显式 `null`），`a_conflicting_player_name_is_rejected` 覆盖不一致
与非字符串两类拒绝。内置多人引擎的 `join` 工具 schema 把 `nickname` 与 `avatar_svg`
列为必填字段，`required` 为 `["nickname", "avatar_svg"]`。

### 座位数、容量与显示上限

`GameEngine::seat_capacity()` 默认返回 `None`；大话骰与德州扑克分别返回建桌时的
`player_count` 与 `config.player_count`。`SessionSnapshot.capacity` 取该值并随
`/api/v1/admin/games` 的每局条目下发；单人对局为 `null`（`the_admin_list_uses_the_envelope`
断言 `capacity: null` 与 `roster: []`）。用例
`every_multiplayer_engine_reports_its_seat_count` 遍历注册表，要求每个多人引擎都自报
至少两个座位；`admin_capacity_matches_the_configured_table_size_for_both_games` 断言
大话骰 4 人桌与德州扑克 8 人桌的 `seat_capacity()` 与 Admin 信封的 `capacity`。

`player_count` 的建桌校验：大话骰 2–16（`MAX_PLAYER_COUNT = 16`），德州扑克 2–8；
MCP 工具 schema 同步声明 `minimum` 与 `maximum`。观战页对容量驱动的席位设固定上限
`VENUE_MAX_SLOTS = 32`：`slotCount`、`seatLayout` 与 `buildScene` 都把超过 32 的容量
截断到 32，`slotsCapped` 在图例显示「容量超过显示上限，仅显示 32 席」；
`verify-admin-ui.js` 断言 `capacity: 1_000_000` 的 `slotCount` 与 `seatLayout` 长度
都为 32，而 `capacity: 32` 不标记超限。

页面计算席位数的来源有三项：`seatsOf(state).length`（即 `state.players.length`）、
`game.capacity` 的正数值、`rosterOf(game).length`，取其中最大值（`requestedSlotCount`）。
`capacity` 为 `null` 或缺省时该项按 0 计。单人对局没有 `players`、`capacity` 为
`null` 且 `roster` 为空，三项均为 0，因此不画座位。等待中的桌子因此能按 `capacity`
画出空位。

### 录制里的座位卡

录制 `meta` 写 `capacity`，该值整局不变。帧里的 `roster` 只在座位卡变化时出现
（新入场或换头像）。读取方 `rosterAt(frames, index)` 从当前帧向前查找最近一个带
`roster` 的帧；此前没有任何帧带 `roster` 时返回空表，页面回退到引擎 `players[i]` 的
名字与按座位配色的首字母章。`recorded_frames_carry_the_roster_only_when_it_changes`
断言：第一帧写下 Alice 的卡，第二帧追加 Bob，仅换头像的第三帧带上新卡，只有牌局变化
的第四帧不带 `roster`；`meta.capacity == 2`。`verify-admin-ui.js` 第 25 节断言向前
沿用、回拖还原与无帧时返回空表；第 13 节断言缺卡时 `seatLabel` 退回引擎名。

### 舞台：场景数据与两条渲染路径

`buildScene(game)` 返回 `{ items, camera, seats, focus, slots, slotsCapped, finished }`。
`items` 是按绘制顺序排列的纯数据；`buildScene` 不读 DOM、不访问 GPU 上下文。
`verify-admin-ui.js` 在没有浏览器的 Node 进程中加载页面脚本并直接调用它。

场景由以下规则生成：

- `seatLayout(slots)` 把座位沿椭圆均分，从正下方起顺时针排列，`slot.scale` 在
  0.82–1 之间、越靠下越大。入座座位画头像章（`avatar`）或按座位配色的首字母章
  （`circle` + `text:initial`；头像位图解码失败时同一章位也退回首字母）、昵称牌
  （`plate` 与 `text:name`；超过约 7.2 个全角宽度单位时以省略号适配）、行动者光晕与
  思考时长；有正筹码的座位另画 `chips:seat:<index>` 筹码堆（最多 5 层），有骰子的
  座位画 `cup:seat:<index>` 骰盅；副行 `seatSubline` 给出筹码、下注、手牌张数或骰子
  颗数与最近动作；手牌用
  `card:hand:<rank><suit>`、骰面用 `die:<face>` 画在座位内侧（中心比座位向内
  `66*slot.scale`，避开昵称牌底边与头像），遮挡时用 `card:back`
  画牌背。空位画虚线圈与「等待入场」。
- 桌面公共区取自 `state`：`state.board` 画 `card:board:<rank><suit>` 与未发的
  `board-slot`；`state.pot` 与 `state.pots` 画底池与边池拆分；`state.current_call`
  画当前叫数（叫数者、数量与面、场上骰子总数、留言）。`state.call_history` 中
  最近一条 `challenge` 或 `timeout` 记录经 `describeHistoryEvent` 生成舞台文本项
  `text:settled:<文案>`，显示实际数量与成立/不成立判定；该结果同时保留在信息层事件流。
- `camera` 以 `focusSeat` 为目标：无行动者时 `zoom = 1` 且居中；有行动者时向该座位
  偏移并把 `zoom` 提到 1.06，同时夹在缩放后的可见范围内。`animateCamera` 每帧以
  0.12 的比例向目标插值并调用 `requestPaint`，`renderStage` 经 `nudgeCamera` 启动
该循环。`sceneScale(width, height)` 取宽除以 1000 与高除以 560 的较小值，两条路径
都等比缩放并居中。

公共牌与手牌使用各自的图集 `id`：公共牌为 `card:board:<rank><suit>`，尺寸 34×48；
手牌为 `card:hand:<rank><suit>`，尺寸 22×30.8。两者点数与花色相同时分属两个键，
第 7 节的用例先断言两处尺寸，再断言同一 `id` 的几何一致。

公共区与开盅信息的证据来自页面用例本身：第 7 节的「公共牌画成牌面」「没发的公共牌
补成空槽」「底池写数字，多池时标出边池、单池不拆分」，第 8 节的「叫数横幅显示谁
喊的」「叫数横幅显示数量与面」「叫数横幅给出场上骰子总数」「舞台公共区显示最近
开盅结果与判定」「舞台只显示最近一条有判定的记录」，以及第 17 节对 `detailHtml` 的
「信息层事件流：开盅行」「信息层事件流：判定」。这些断言只向 `buildScene` 或
`detailHtml` 输入含 `board`、`pot`、`pots`、`current_call`、`call_history` 的
`state`。

`bakeAtlas(items)` 把需要贴图的场景项画进一张离屏画布（`venue.atlas.canvas`），并
记录每个 `item` 的矩形（`venue.atlas.rects`）。相同 `id` 只烘一次；头像由
`paintAvatar` 裁成透明圆章。`loadAvatar` 先把 SVG `<img>` 画进 128×128 离屏 canvas 再
`createImageBitmap(canvas)`，避免 Chromium 对 SVG 直接传 resize 参数时得到全透明位图。
`venue.atlasKey` 是 `items` 的 `id` 串，key 改变才重烘；
`venue.atlas` 是最近一次烘焙结果，两条路径共用这一份对象。文字项宽度上限为
`ATLAS_WIDTH - 4 = 2044`，`fillText` 同时带 `maxWidth`；300 字叫数留言也不会让矩形
越出 2048 宽的图集。

- WebGPU：`drawGpu` 把 `venue.atlas.canvas` 上传为纹理，按 `rects` 生成实例化四边形
  （`instancesOf` 为每个有图集格子的 `item` 生成一个实例），逐帧提交绘制。
- Canvas2D：`paintCpu(scene, venue.atlas)` 按 `rects` 逐项 `ctx.drawImage`。图集未变时
  走同步快路径；需要重烘时走 `paintCpuAtlas`。
- `kind === 'line'` 的项没有图集格子（`measureItem` 返回 `null`），由 `paintCpu` 直接
  `stroke` 画地面网格；线段只出现在 Canvas2D 路径。

`paintScene` 每次调用 `pruneAvatarCache(scene)`，按当前场景保留仍被引用的
`venue.avatarCache` 项与 `venue.bornAt` 项，其余删除。入场时刻的键固定为
`seat:<index>:<scale>`（avatar、首字母章与 ring 共用），行动者或弃牌状态变化不会因
ring 的显示 id 改变而重播入场。只有显式 `seekTo` 与 `enterReplay` 调用
`applyReplayFrame(..., true)` 清空 `bornAt`；顺序 `stepReplay` 即使倍速跨过四帧也不清。

后端选择与降级：`startGpu` 的整个函数体包在一层 `try/catch` 里，`navigator.gpu`
缺失、适配器或设备为 `null`、`configure`、管线创建与 `popErrorScope` 抛错都返回
`null`。`paintOnce` 把结论写入 `venue.gpu` 与 `venue.status`；为 `null` 时调用
`switchToCpuCanvas`：新建 canvas 替换旧节点、重新 `ResizeObserver.observe`、清掉 GPU
状态，再走 Canvas2D。`paintGpu` 捕获绘制期异常后也执行同样的降级；`drawGpu` 在异步操作
外包 validation / out-of-memory error scope 并 `await popErrorScope()`，非空错误抛给同一条
`failOverFromGpu`。`watchGpuDevice` 监听 `device.lost` 的 Promise 与 `uncapturederror`
事件，也调用 `failOverFromGpu`，用 `venue.scene` 的最新场景重画。窗口尺寸变化时
`ResizeObserver` 回调仍调用 `requestPaint`，降级后的新画布继续重绘。WebGPU 初始化成功
时 `venue.status = 'gpu'`，后续走 `drawGpu`。

思考时长：`buildScene` 只为当前行动者生成带 `thinking` 字段的文本项。`observed.turnAt`
为空时文本为「行动中」；本页观察到轮转后，`tick()` 每秒把 `text` 改为「行动 N 秒」
并同步 `id`（`id` 进入 `atlasKey`），然后 `paintScene(scene)` 重绘。该项只出现在行动者
座位。

### 绘制调度：`generation`

`venue.generation` 是重绘请求的序号：每次 `requestPaint()` 都执行
`venue.generation += 1`。`paintScene(scene)` 更新 `venue.scene`、`venue.target` 并按
当前场景裁剪缓存后，调用 `requestPaint()`。`requestPaint()` 在已有绘制链
（`venue.painting` 为真）时返回同一个 Promise；否则启动一条 `while` 链：每轮记下
当前 `generation`，`await paintOnce(generation)`，若计数已变则再画一轮，直到
`generation` 未变。同一时刻只有这一条绘制链在运行。

链内的异步步骤在 `await` 返回后比较 `generation`；不相等就丢弃该结果：

- `paintOnce` 只在 `venue.gpu == null` 且 `venue.status` 仍为初始状态时调用一次
  `startGpu`。`startGpu` 返回后先写入 `venue.gpu` 与 `venue.status`（为 `null` 时
  调用 `switchToCpuCanvas`），再比较 `generation`；等待期间到达的新场景由同一条链的
  下一轮使用已有的后端。`venue.status` 变为 `cpu` 或 `failed` 后，后续的 `paintOnce`
  直接使用 Canvas2D 后端；GPU 初始化在整个页面生命周期内只执行一次。
- `drawGpu` 在 `bakeAtlas` 返回后同时检查 `generation` 未变且 `venue.gpu` 仍是同一个
  对象，才上传纹理或提交绘制。
- `paintCpuAtlas` 在 `bakeAtlas` 返回后检查 `generation`，再写入 `venue.atlas` 与
  `venue.atlasKey` 并调用 `paintCpu`。
- `animateCamera` 每帧调用 `requestPaint()`；`ResizeObserver` 回调与 `resetReplayStage`
  也走同一规则：前者调用 `requestPaint()`，后者置空 `venue.scene` 并递增
  `venue.generation`，使在途结果被丢弃。

`tools/verify-admin-ui.js` 第 36b 节用可手动释放的适配器闸门断言重叠的 `paintScene`
只初始化一套 GPU、只提交最新场景；第 36c 节用 `createImageBitmap` 闸门断言图集等待
返回后只上传并提交最新场景。

### 页面只读

观战页只使用三个接口字面量：`/api/v1/admin/games`、`/api/v1/admin/ws`、
`/api/v1/admin/replays`（回放详情由 `replays` 前缀拼接）。页面上的按钮只改本地视图
状态：遮挡、跟随、回放播放与倍速、深链回写等，不发起写请求。`admin.rs` 的
`the_spectator_page_never_writes` 与 `verify-admin-ui.js` 第 20 节约束这一点；只读
断言按带引号的 HTTP 方法字面量匹配。

### 收尾边界与调用方裁决

CI 收尾只允许补测试、精确既有断言、修复 Clippy 告警与登记真正等价的变异体，不改变
产品行为。另有四项由规范澄清明确纳入 #34 实现范围的边界加固：昵称拒绝
Format / Default_Ignorable / 组合标记；大话骰 `player_count` 2–16；观战页 32 席显示
上限；公共牌与手牌分用图集 id。文档同步修订（含 README 架构图补上既有的
`TexasHoldemEngine`）也获准进行。这些不属于 CI 收尾的产品行为改动。

## 验收

- 舞台：`buildScene` 输出椭圆桌面、均分座位（头像章或首字母章、昵称牌、有正筹码时的筹码堆、有骰子时的骰盅、筹码/下注/手牌/骰子数量副行、手牌或骰面）、空位与「等待入场」、按 `state` 的公共区（含最近开盅结果与判定）与朝行动者缓动的镜头。`verify-admin-ui.js` 第 4–8、13、17、37、39 节断言，1–8 个座位推近后均完整在画面内。
- 场景数据与两条渲染路径：`buildScene` 不读 DOM、不访问 GPU；WebGPU 与 Canvas2D 共用 `items` 与 `venue.atlas`，线段只由 Canvas2D 绘制；`startGpu` 全程 `try/catch`，无 GPU、初始化抛错、异步 validation / out-of-memory 错误以及 `device.lost` / `uncapturederror` 都退回 Canvas2D，新画布重新绑定 `ResizeObserver`，窗口变化仍重绘；并发重绘只初始化一次 GPU、只提交最新场景（第 32–36d 节，模板入口另有 `the_venue_renders_on_the_gpu_and_falls_back_to_the_cpu`）。
- 遮挡：开启后 `hole_cards`、`all_dice`、`deck`、`seed`、`target` 的取值不进入场景项与标签（第 12、25 节）。
- 入场字段：缺 `nickname` 或缺 `avatar_svg` 的 `join` 在 REST 与 MCP 上都于等待前失败；REST 返回 400 并点名字段，MCP 返回工具错误。合法头像放行，恶意头像被拒（`joining_without_a_profile_is_rejected`、`a_hostile_avatar_is_refused_at_the_door`、`a_join_without_a_profile_fails_fast_over_mcp`）。
- 头像：脚本、事件属性、外链、实体与白名单之外的构造被拒，规范化幂等，4096 字节 / 200 节点 / 8 层上限生效（`profile.rs` 用例与 `a_hostile_avatar_is_refused_at_the_door`）。
- 昵称与座位卡：长度 24 字符上限、按字符计数、`trim()`、纯空白视同未提供 nickname（按缺字段返回 400 并点名 `nickname`）、中间仅半角空格、控制字符与 Format / 完整 `Default_Ignorable_Code_Point` / Mn–Mc–Me 被拒；同名唯一、并发同名仅一人落座、重连沿用原昵称且可换头像、`roster[n]` 与 `players[n]` 同序；`player_name` 的显式 `null`、等于规范化昵称与冲突三类边界（见「昵称」「昵称唯一、重连与并发」「`player_name`」的用例）。
- 容量与录制：大话骰 `player_count` 2–16、德州扑克 2–8，schema 声明上下界；`capacity` 随 Admin 条目与录制 `meta` 下发，单人局为 `null`；观战页超过 `VENUE_MAX_SLOTS = 32` 截断并在图例提示；帧只在 `roster` 变化时写，读取方从当前帧向前查找，无帧时回退引擎名与首字母（见「座位数、容量与显示上限」「录制里的座位卡」的用例）。
- 只读：页面只使用 `/api/v1/admin/games`、`/api/v1/admin/ws`、`/api/v1/admin/replays` 三个接口字面量；`the_spectator_page_never_writes` 与第 20 节约束。座位名牌由画布文本项承载；进入 HTML 的昵称一律经 `esc` 转义，由 `the_venue_never_puts_a_nickname_into_markup` 与第 11/13 节约束。

## 实现落点

- `crates/agent-game-infra/src/profile.rs`（新增）：`Nickname`、`Avatar`、`PlayerCard`
  与单遍白名单解析器 `Parser`；解析器只用 `std` 的字节处理，另加
  `unicode-general-category` 判定组合标记与 Format 类别。
- `crates/agent-game-domain/src/{session,snapshot,game,supervisor}.rs`：
  `Session.join_gate`、`Session.roster`、`SessionSnapshot.roster`、
  `SessionSnapshot.capacity`、`GameEngine::seat_capacity()` 与
  `GameManager::admit`。
- `crates/agent-game-core/src/games/liars_dice.rs` 与
  `crates/agent-game-core/src/games/texas_holdem/engine.rs`：`seat_capacity()`、
  `player_count` 上界与 `join` 工具 schema。
- `crates/agent-game-domain/src/lobby.rs`、`crates/agent-game-server/src/games.rs` 与
  `crates/agent-game-mcp/src/lib.rs`：建桌参数按 `profile::PROFILE_KEYS` 剔除座位卡
  字段。
- `crates/agent-game-server/src/recorder.rs`：录制帧按变化带 `roster`，`meta` 带
  `capacity`。
- `crates/agent-game-server/src/templates/admin.html`：整页重写。`<canvas>` 舞台之后
  依次是指标条、事件流与摊牌明细；`buildScene`、`sceneScale`、`bakeAtlas`、
  `startGpu`、`drawGpu`、`paintCpu`、`paintCpuAtlas`、`paintScene`、`requestPaint`、
  `animateCamera`、`tick` 与 `resetReplayStage` 承载上述规则。左栏、侧栏、回放、
  遮挡、深链与断线轮询沿用 028 的行为。
- `crates/agent-game-server/src/admin.rs`、`crates/agent-game-server/tests/http_contract.rs`、
  `crates/agent-game-server/tests/mcp_transport.rs`、
  `crates/agent-game-server/tests/invariants.rs` 与 `tools/verify-admin-ui.js`：页面
  断言、入场与 MCP 合同、多人引擎座位数不变量，以及 Node 中执行的页面场景断言。
- `README.md`、`docs/client.md`：入场的两个字段、头像白名单、列表条目的 `roster`
与 `capacity`、录制帧的座位卡规则；`AGENTS.md` 新增第 20–23 条。

## 验证记录

验证环境：Rust 1.100.1。

- `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`：通过。
- `cargo test --workspace`：807 passed，0 failed，1 ignored（唯一 ignored 是
  `crates/agent-game-domain/src/lib.rs:21` 的既有 `ignore` rustdoc 示例，非能力验收）。
- `node tools/verify-admin-ui.js`：465 条断言全部通过（`ALL PASS`）。
- `play_liars_dice` 示例的每个 `join` 已改用 `nickname` 与 `avatar_svg`；对本地真实
  MCP 服务运行 3 人整局，113 次调用，约 75 秒，退出码 0。
- `http_contract::the_state_action_reads_as_a_snapshot_not_as_a_fresh_guess` 的随机
  假失败：仅在直接命中（文案为「猜对」）时最多重开 5 局，仍保留 `state` 与 `guess`
  的快照断言；仅测试改动。
- 入口级 `PROFILE_KEYS` 过滤由 `rest_profile_keys_never_reach_validate_conflict_or_engine`
  与 `mcp_profile_keys_stay_out_before_new_matching_conflict_and_engine` 用自定义探针引擎/
  校验器覆盖：REST 新建、REST join 的校验与 `setup_conflict`、MCP 新建与已有会话、
  两位不同名片玩家同桌；记录的 `CreateParams`、冲突参数与动作参数均不含任何名片字段。
- `the_coordinate_ceiling_has_two_sides` 覆盖 `path d` 的 100000 两侧与负数；昵称用例
  加入真正的 Me 样例 U+20DD，以及 U+1160 / U+2065 / U+FFF0..FFF8 / U+E0000 等
  仅靠 `FORBIDDEN_INVISIBLE` 拦截的字符边界。

### 真实浏览器端到端截图

2026-12-27 在本机 Windows Edge 159 的独立临时 profile 中实际操作：启动真实服务，用 REST
开 3 人大话骰并完成两次叫数与一次开盅，再开 3 人德州扑克；在 1600×1100 浏览器窗口打开
`/admin`，用 DevTools 读取页面图例并截图。WebGPU 路径图例为「渲染 WebGPU」，舞台的
头像章、昵称牌、骰盅/手牌、筹码堆、公共牌空槽、底池与开盅结果均可见；`--disable-gpu`
的同一 URL 由「渲染 Canvas2D」完整绘制。该检查发现并修复了两个 Node 桩未覆盖的问题：
Chromium 对 SVG `<img>` 直接 `createImageBitmap({resize...})` 得到全透明头像（改为先画
离屏 canvas），以及上方座位的手牌压住昵称牌与副行（手牌内移 `66*slot.scale` 并补断言）。

### 变异测试

- 定向复跑：相关的 59 个变异体中 56 个被捕获（caught），3 个为不可用（unviable）。
  这 3 个由 cargo-mutants 生成后未通过编译（`last_settled_event` 与 `last_challenge`
  的 `Some(Box::leak(...))`，以及 `Card::from_glyph` 的 `Some(Default)`）；它们不在
  原 29 个 missed 之内，属于 cargo-mutants 的 unviable 结果。新增的 6 个
  `seat_capacity` 变异体来自另一次独立定向运行，不在上述 59 个之内，全部被捕获。
- 原 CI 报告的 29 个 core missed 逐项处置如下。合计为 28 个由新增断言捕获、1 个显式
  等价登记：

| 原始 missed | 数量 | 处置 |
|---|---:|---|
| `GuessNumberEngine::build_state_prompt` 中的 `-`→`+` 与 `/` | 2 | 新增「剩余 N 次」断言捕获 |
| `HistoryEvent::bidder` 返回 `Some(0)` | 1 | 新增非 0 号座位叫数断言捕获 |
| `last_settled_event` 改为 `None` 或删除 `!`；`last_challenge` 改为 `None` | 3 | 终局断言分别锚定 `⚖️ 开盅判定:` 与 `🎲 最后事件:` 文案，3 个均捕获 |
| `Suit::symbol` 改为 `Default`；`rank_text` 删除各分支 | 1 + 9 | 四花色 `symbol` 与全部点数标签表的循环断言捕获 |
| `Card::from_glyph` 删除 Knight 的 `12 => return None` | 1 | 与 `_ => return None` 行为相同，显式等价登记（`.config/mutants.toml`） |
| `hand_seed` 的 9 个位运算变异 | 9 | splitmix64 固定向量断言捕获 |
| `TableConfig::small_blind` 改为 `1` | 1 | 自定义 10 盲注的访问器断言捕获 |
| `TexasHoldemEngine::stacks_text` 改为空串或 `xyzzy` | 2 | 终局「最终筹码」完整文本断言捕获 |
| 合计 | 29 | 28 个由新增断言捕获，1 个显式等价登记 |

- 完整复跑：本地未重跑全部 987 个 core 变异体。PR 的 GitHub Actions「变异测试」job
  是完整复跑的入口，结果记录在该 PR 的检查项中。本记录只报告已完成的定向复跑。

## 附录：修订史

- 布局与镜头：`sceneScale` 改为双轴等比并居中；镜头推近后夹在可见范围内，1–8 席逐个断言。
- 渲染器与图集：修复 uniform 偏移、图集去重、同尺寸图集重传条件与顶点 layout；字号与座位缩放进入图集 `id`，公共牌与手牌分用不同的键并断言几何一致。
- 并发与资源：`Session.join_gate` 串行并发 `join` 并保证座位卡与座位同序；`venue.avatarCache` 与 `venue.bornAt` 按当前场景回收。
- 后端与异步：`startGpu` 全程 `try/catch`，降级换新画布并重新绑定 `ResizeObserver`；`paintScene` 的 `generation` 队列、镜头缓动与回放重置共用过期结果丢弃规则。
- 思考时长与回放：`tick()` 更新 `thinking` 项的 `text` 与 `id`；读不出录制的失败、空录制与切回列表三类分支共用 `resetReplayStage` 清场。
- 校验边界：组合标记按 `General_Category` 判定，补齐 Format 与完整 `Default_Ignorable_Code_Point`，属性值拒绝控制字符；补 `player_name` 成功路径用例。
- 测试可靠性：只读断言匹配带引号的 HTTP 方法字面量；场景签名比较只改头像或昵称的两份数据；猜数字状态快照用例在直接命中时最多重开 5 局（单次 1%）。
