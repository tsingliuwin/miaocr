# AGENTS.md

喵Agent（喵OCR）— Rust 实现的本地小模型工具箱：以实时屏幕选区 OCR 起步，正在扩展为
「集成多种本地小模型并做成各种应用」的产品，长期方向是「OCR 为眼睛、LLM 为大脑、工具为手」
的屏幕智能助手。界面用 gpui-kit 1.0（官方 gpui 0.3.0 + gpui-component 1.0 + gpui-base 1.0；2026-12-18 从 0.13 升上来，
依赖只写 `gpui-kit = "~1.0"`，以后升小版本前先读它的发版说明——官方 GPUI 的升级只出现在 1.x 的小版本里，会连带改接口）。

## 必读文档

- 架构总览：`docs/ARCHITECTURE.md`（分层、数据流、构建约束、各里程碑状态）
- 命令行 `miaocr-cli`：`docs/cli.md`（命令、参数、`--json` 的输出；人和 agent 都照它用）
- Agent 重构方案：`docs/agent-refactor-plan.md`
- 系统提示词设计规格：`docs/system-prompt.md`

## 工作区结构

Cargo **虚拟 workspace**（无根包），成员：`crates/{vision, ui, agent, llm, tools, modelhub, infer, apps, audio, cli}`。
`crates/audio-engine` 不在 workspace 里（独立构建，见下面「音频引擎」）。

- `crates/modelhub` — 模型包清单（`catalog.rs`）、下载管理（curl 续传 + SHA-256 校验 + 镜像轮换）、状态仓库（`Store`）
- `crates/infer` — ONNX Runtime 初始化、会话缓存（按内存预算 LRU 卸载）、张量与图像预处理工具
- `crates/apps` — **应用注册表**：每个本地模型能力登记为一个 `App`（`AppMeta` + `run`），是能力的唯一实现。
  侧栏、工具页、参数表单、Agent 工具 schema、命令行的子命令都由它生成；新增一个模型 = 在 modelhub 登记模型包 + 在这里加一项
  （界面、问 AI、命令行就都有了）。`AppMeta::one_shot` 判断能不能当成一次性的调用来跑（实时字幕不行）。
  组合应用也在这里：`translate.rs`（截图翻译朗读：识别 / 翻译 / 朗读三个函数，翻译要的大模型配置由界面用 `set_llm_config` 写进来）、
  `idphoto.rs`（证件照）、`caption.rs`（实时字幕：`run` 只给提示，实际工作在界面页里）
- `crates/audio` — 「耳朵和嘴」：对音频引擎子进程的客户端（`engine.rs`、`stream.rs` 流式识别）、解码 / 重采样
  （`resample.rs` 里的 `ChunkResampler` 边收边重采样）、WAV、麦克风录音与播放（cpal）；对 UI 框架零依赖
- `crates/vision` — 「眼睛」：OCR 引擎、预处理、检测/安装、屏幕截图（对 UI 框架零依赖）；
  `src/models/` 是跑在 ort 上的视觉模型（去背景、超分、打标、图片分类、公式识别、表格识别），
  各模型的输入约定和踩过的坑见 `docs/ARCHITECTURE.md`「视觉模型」一节
- `crates/agent` — 系统提示词组装注册表 + Agent 循环 + 工具接缝（`Tool::run_output` 返回回给模型的文字 + 给人看的产出 `Artifact`）
- `crates/tools` — Agent 工具箱（vision 能力包装 + `app_<id>` 应用工具）。应用工具不在进程内跑模型：
  每个都是 `miaocr-cli` 的客户端（拼参数、起子进程、读 JSON），和别的 agent 走同一条路径
- `crates/llm` — LLM 客户端接缝（OpenAI 兼容 + Mock）
- `crates/cli` — **命令行 `miaocr-cli`**：库（`protocol` JSON 结构、`args` 参数 ↔ 调用、`client` 起子进程、`runner` 执行、
  `paths` 数据目录的布局和产出文件的起名）+ 可执行程序（薄薄的 `main`）。所有 agent（包括问 AI 自己）调用本地能力都走它；
  用法见 `docs/cli.md`
- `crates/ui` — 图形程序，crate 名 `miaocr-ui`，产物 `miaocr.exe` / `miaocr`（命令行是另一个可执行程序 `miaocr-cli`）

依赖方向（无环）：`ui → apps → {vision, audio, modelhub, llm}`；`ui → infer / modelhub / vision / audio`；
`vision → {modelhub, infer}`；`audio → modelhub`；`ui → tools → agent → llm`，`tools → {vision, apps, miaocr-cli}`，
`miaocr-cli → {apps, vision, audio, modelhub, infer}`，`ui → miaocr-cli`（只用库：`paths`，界面和命令行写出来的东西才在同一个地方）
（`tools/src/app_tools.rs` 把注册表里每个应用包装成 `app_<id>` 工具，执行时调 `miaocr_cli::client::run`）。
workspace 里只有 `infer` 直接依赖 `ort`：模型代码通过 `infer::run*` 调用 ONNX Runtime。
`infer::SessionCache` 整体加锁，**同一线程一次只能持有一个模型句柄**，要用下一个模型先放下上一个。

**agent 只走命令行**（用户 2026-12-17 定的）：问 AI 的工具和任何别的 agent 都用 `miaocr-cli`，同一条路径、同一套参数、同一份输出；
要改「agent 能做什么、参数怎么给」，改 `apps` 的注册表或 `crates/cli`，不要在 `tools` 里另写一套进程内的执行。
各工具页仍然在进程内直接调 `App::run`（要进度、能取消、结果直接拿在手里）。`miaocr-cli.exe` 必须和 `miaocr.exe` 放在同一个目录
（问 AI 的工具按同目录找它；环境变量 `MIAOCR_CLI` 可以指到别处，留给测试）。

**数据目录**（`~/.miaocr`，布局定义在 `miaocr_cli::paths`，界面和命令行共用；2026-12-17 用户定的）：

```text
~/.miaocr/
├── settings.json   设置，含「问 AI」的大模型接口（agent 一项）
├── logs/           run.log、panic.log
├── sessions/       <会话id>.jsonl，一次对话一个文件
├── attachments/    对话里发出去的附件（截图、选区每一刻的画面、图片、文件）：<会话id>/<名字-时分秒>.<扩展名>
├── output/         产出，按日期分目录：<日期>/<会话id->模块-时分秒[-序号].<扩展名>
├── tmp/            临时文件（问 AI 截的整屏图、命令行从 stdin 读进来的输入、还没发出去的附件）；界面启动时清掉放了 10 分钟以上的
└── models/         模型包
```

- 配置只有 `settings.json` 一份：大模型接口在 `agent` 里（原来单独放的 `agent_config.json` 由启动时的 `AppSettings::migrate()` 并进来，
  写成功后删掉旧文件）。读取规则是「设置里有 `agent` 就用它，没有就回落到旧的 `agent_config.json`」，界面和命令行一致。
  没有「结果保存目录」这个设置了：产出固定在 `output/` 下，各页「另存为」的对话框从当天的日期目录开始（文件名仍按内容起）
- 自动产出的文件名是 `会话id-模块-唯一串`：会话 id 是会话开始的时刻（`20261217-154102`），「问 AI」调工具时用 `--session` 带上，
  不在对话里产生的没有这一段；模块是能力的 id；唯一串是产出时刻的时分秒，同一秒里同一个能力再产出一个就加 `-2`、`-3`。
  时间都按本地时间算，不在会话里的产出直接是 `tts-160233.wav`
- 截图这类中间文件放 `tmp/`，不算产出、不进资产库。对话里发出去的附件例外：它们要在重启后还能显示、模型还要按路径调用工具，
  所以发送时从 `tmp/` 挪进 `attachments/<会话id>/`（不进资产库、不自动清理，和会话记录一起保留；布局在 `miaocr_cli::paths`）

### `crates/ui/src` 模块

- `main.rs` — 入口，只做启动：日志钩子、把旧的大模型接口配置并进 `settings.json`（`AppSettings::migrate`）、清 `tmp/`、
  运行时初始化、开主窗口、解析启动参数
- `app.rs` — 根视图 `AppShell`：标题栏 + 侧栏导航 + 路由；`Route { Home, Tool(id), Models, Assets }`（设置是弹窗，不占路由）。
  侧栏从标题栏下面一直通到窗口底，底部是品牌区（`Sidebar::footer`，现在只放版本号；折叠时太窄，不显示）；没有状态条。
  标题栏左边只有折叠按钮和产品名，不再跟页面名（侧栏的高亮和各页自己的页头已经说明了）。
  **不要往标题栏、侧栏的品牌区里加汇总信息**（用户 2026-12-17 逐项定下来的）：逐个列能力的就绪状态、下载进度、设备和线程数
  都不在这里显示（分类有一个就多一格，默认窗口宽度下 11 个已经放不下；各工具页的页头和模型管理页有各自的提示，
  下载进度在模型管理页里看，设备和线程数在设置里）。快捷键注册失败这类一句话的提醒走组件的浮出通知（`AppShell::toast_error`）。
  外壳的标题栏、侧栏**不画边框线**，共用 `chrome_bg` 这一档比内容区深的底色来分隔（用户 2026-12-17 要求；组件默认给这两处画 1 像素边框，
  用 `.border_b_0()` / `.border_r_0()` 去掉，再 `.bg(..)` 换底色）。侧栏的要点：`Sidebar` 的所有子项必须同一种类型
  （`SidebarBlock` 适配菜单和分组）；分组没有标题也会占 32 像素一行，所以首页单独放一个菜单；导航项统一 `.h_7()`，
  折叠和展开时高度、首页的位置才一致
- **「问 AI」只有首页这一个入口**（用户 2026-12-17 定的）：工具页的页头、截图识别的结果浮窗都不放「问 AI」按钮，
  对话页顶上「已附上识别文字」的横幅也一并删了（`agent_bridge` 里给提示词带运行时上下文的接口还在，只是现在没有来源）；
  以后别在别的页面加入口
- `pages/ocr.rs` — 文字识别专页（屏幕选区实时识别 + 图片队列）；`pages/tool.rs` — 其余应用共用的通用工作台；
  `pages/asr.rs` — 语音识别（文件 / 录音 → 带时间戳的文字，TXT / SRT 导出）；`pages/tts.rs` — 语音合成（文字 → 语音）
- `pages/chat.rs` — 首页：「问 AI」对话页（启动就停在这一页，侧栏第一项；拖进来的文件一律作为附件，`--open` 启动参数
  交给工具页的行为不变）；
  空状态是猫头 logo +「你好，我是喵Agent」+ 两行说明 + 三个点一下就能发的例子；
  底部输入框是白底圆角细边框，不套灰色卡片，聚焦时边框也不变色（用户 2026-12-18 要求）；下面那一行从左到右是「截图」「选区」「附件」「新对话」（都是 `ghost().compact()`
  的按钮，没有对话时「新对话」是灰的），右边是模型名和发送；这一行不显示「Enter 发送」这类操作提示（用户 2026-12-18 要求，
  回车发送、Shift+回车换行的行为不变），页面顶部不再有工具栏，模型名是输入框里的纯文字。
  **附件**（用户 2026-12-17 定的）：输入框上方有一条附件栏（有内容才出现）。「截图」收起主窗口、让用户在屏幕上框一块区域，
  截下来的图作为这条消息的一次性附件（用户 2026-12-18 定的：一开始截的是整块显示器，用户要求也改成框选）；
  「选区」收起主窗口让用户框一块屏幕，之后一直绑着（标签「选区 · 宽×高」，点 × 解除），每发一条消息都带上这块区域此刻的
  画面和识别文字，模型也能用 `ocr_read` 按坐标随时再读；「附件」弹文件选择框；拖进首页的文件、在输入框里粘贴的图片和文件
  也作为附件。只有附件、没有文字也能发。图片先在本机识别成文字（`OcrJob::ImageOcr`，引擎用设置里选的），文件把路径告诉
  模型、文本类文件直接带内容——原图直接发给模型以后再做（`crates/llm` 的消息现在只有文字）。
  交给模型的排版和 `Attachment` 类型在 `agent_bridge`（`user_prompt`）；模拟接口会把附件说明原样附在回复里，方便核对。
  工具产出的语音、图片直接摆在对话里：工具行下面是卡片（音频能放、图片能看，`workbench/media.rs`），
  用户消息带的附件用同一套卡片摆在气泡下面（`render_artifact`，键是（消息序号，附件序号））；
  **音频卡和图片卡不调用系统的程序打开**（用户 2026-12-18 定的）：鼠标停在卡片上时，卡片外侧出现一条操作区——
  卡片靠左（工具产出）就在右边、靠右（用户的附件）就在左边——现在只有「打开所在文件夹」一个图标按钮（`HoverBar`，
  以后加操作往 `actions` 里放），图片的说明（选区尺寸、文件名）也只在悬停时显示在操作区里，图片下面不常驻文字；
  操作区的位置一直留着，出现时卡片不挪动。文件卡（含视频）没有别的看法，仍带「打开」（图标是外链）。
  调试开关 `MIAOCR_HOVER_CARD=消息序号,产出序号[;…]` 让这几张卡片一直按悬停画（脚本截图用：测试窗口弹出来时
  真实的鼠标可能正落在里面，合成的鼠标移动会被 Windows 补发的真实位置盖掉）；
  **点图片卡是预览**（用户 2026-12-18 要求的）：组件没有现成的看图界面，`pages/chat.rs` 里自己铺了一层
  （`open_preview`、`render_preview_layer`），**沉浸式**（用户 2026-12-18 定的）：没有弹窗的边框和标题栏，遮罩盖住整个窗口
  （标题栏和侧栏也在内），图在正中，文件名和原始尺寸是顶上居中的一行小字，所有操作都在底下居中浮着的一条操作条上
  （`render_preview_toolbar`；**上面只放图标、名字放在提示里**，用户 2026-12-18 定的：缩小 / 比例 / 放大、适应窗口、实际大小、
  打开所在文件夹、关闭）。图先按窗口大小完整显示
  （「适应窗口」，本来就不大的图按原尺寸）；滚轮缩放以鼠标为中心，每格 1.25 倍，相对适应窗口最多 8 倍；按住拖动平移；
  双击回到适应窗口；Esc、点遮罩、点操作条上的 × 都能关。整张图在后台解码（最长边压到 4096），解码好之前先放卡片上的缩略图。
  实现上的几个要点：
  - 这一层由外壳在最后铺（`AppShell::render` 里 `chat.update(.., render_preview_layer)`）：对话页自己那一块盖不住标题栏和侧栏；
    外壳是窗口的根视图，每帧都重画，所以页面里改了缩放只要 `cx.notify()`，不用另外通知外壳
  - 层上加了 `occlude()`，盖住的页面收不到滚轮、点击和悬停；层上 `track_focus`，打开时把焦点挪过来（按键不再进输入框，
    Esc 在 `on_key_down` 里关），关掉时还给原来那一处（`ImagePreview::resume_focus`）
  - 层自己的 `on_click` 是「点遮罩关闭」：图（`on_mouse_down` / `on_mouse_up` 里 `stop_propagation`）和操作条自己
    （`chat-preview-bar` 上的 `on_mouse_down` / `on_mouse_up`）要把事件拦下，不然点图、点按钮都会被当成点了遮罩。
    拦截的监听器别挂在操作条底下那条通栏的定位容器上，否则操作条两边的遮罩点了关不掉
  - 「所在文件夹」一律走 `images::reveal_path`，别直接调 `cx.reveal_path`：调试开关 `MIAOCR_NO_REVEAL=1` 时它什么都不做，
    验证脚本启动的实例都带着（脚本点偏一下就会在用户屏幕上弹出资源管理器，2026-12-18 踩过）
  - 遮罩是 `theme.overlay` 叠两层（`alpha` 设成 1 − (1 − a)²）：预览原来是组件的 `Dialog`，组件那一层自己铺一层、我们再铺一层，
    改成自己铺之后照原样叠，深浅不变。注意 `Hsla::opacity(系数)` 是把透明度**乘**上系数，要直接设透明度用 `alpha(值)`
  - 图能占的范围是窗口里居中的一块（`preview_band`：左右各 24，顶上 48 给文件名、底下 96 给操作条，有单测）。
    视口（显示图的那一块）的大小跟着图长、长到这块的边界为止，而且在这一块里居中，所以缩放时视口会在窗口里挪——
    以鼠标为准要把这份挪动算进去（几何换算在 `PreviewGeometry`，有单测；图还没超出视口的方向挪不了，那一步只能跟着视口走）；
    视口的中心位置每帧由一块 `canvas` 在布局时记下来（`ImagePreview::centre`）；
  - 预览开着时窗口拖不动（标题栏被盖住，遮罩没做成拖拽区：做成拖拽区以后真实鼠标点遮罩就不是客户端点击、关不了了）；
  缩略图和波形在后台解码、按文件路径缓存在页面上；同一时间只放一段音频，新开对话时停掉。
  助手回复用组件的 `TextView::markdown` 排版（每条带唯一 id，元素 id 重复 debug 构建会 panic），外面不套带边框的气泡：
  用 `BubbleVariant::Ghost`（组件给的「没有边框、底色和内边距」的样式，文字占满整栏），左右各留 `px_3`，
  文字和下面工具行的图标、卡片的左边对齐（用户 2026-12-18 要求去掉回复的边框；「正在思考…」的提示块和出错的红底块没动）。
  回复里的公式（`$…$` 行内、`$$…$$` 独占一行）由 `math` 的两个 Markdown 插件排成图显示；文字在排版前先经 `reply_text::for_display`
  整理（`Entry::answered`，新来的回复和恢复的会话都走），会话文件里记的仍是模型的原话。
  工具行显示应用的中文名，
  状态只用行首的图标表示（完成是绿色对勾、失败是红叉、已停止是灰色禁止符、调用中是转圈的加载图标 `Spinner`），
  不写状态字、不画边框（用户 2026-12-18 要求）；音频卡也不画边框，用 `muted` 底色衬出来（同一天要求）。
  「正在思考…」那条（`Entry::Assistant { pending: true }`）是发消息时就加在列表最后、整轮都在的，工具行插在它前面；
  **工具还在跑的时候不画它**（`thinking_visible`：这时模型在等工具的结果，并没有在思考。2026-12-18 用户发现工具转圈时
  它还显示在最底下），工具都结束了、再去问模型时才出现在工具行下面；它和工具行里的加载图标都是 `Spinner`。
  一轮结束时还转圈的工具行标成已停止（`stop_running_tools`：对话线程中途异常退出时会有这种行）。
  消息列表的滚动区域是自己搭的（`render_scroller`，原因见下面 gpui 一节里 `overflow_y_scrollbar()` 那条）：
  新消息到了滚到底，卡片解码完把内容顶高时、用户还停在底部就再跟一次；往上翻了就不打扰。
  点「停止」会结束正在跑的命令行子进程（`tools::abort_app_tool`），被打断的工具行图标是灰色的禁止符；
  每一轮都记进会话文件（见下面 `session.rs`），启动时恢复上一次的对话；
  `pages/compose/translate.rs` — 截图翻译朗读（流水线）；
  `pages/compose/live.rs` — 实时字幕（自己的线程管录音、重采样、流式识别）
- `session.rs` — 会话记录：一个会话一个 JSONL（`sessions/<会话id>.jsonl`，一行一条：meta / user / region / tool_call / tool_result /
  assistant / notice / history），只管读写、不认识界面。发第一句话时才建文件（空对话不落盘），「新对话」收掉当前文件。
  `user` 记录带着这句话的附件（`attachments`，缺省为空，旧文件照常能读），`region` 记录绑定或解除的选区。
  启动时 `ChatPage::restore` 读最新的一份（按修改时间）重放成消息列表、把交给模型的历史和绑定的选区接上，再接着写进同一个文件；
  文件已经不在的产出和附件不带回来，没答完的那一轮补一句说明、没等到结果的工具图标是禁止符。
  `history` 记录只记这一轮新加进模型历史的消息（对话太长、最早几轮被丢掉时整份记，`full: true`）。会话文件不清理、没有列表界面
- `agent_bridge.rs` — 问 AI 的界面桥：系统提示词快照、`chat_turn`（后台线程跑一轮对话，工具调用经 `TurnObserver` 发事件）、
  交给模型的消息（`user_prompt`：问题 + `[附件]` 清单 + `[选区]` 说明；`Attachment` 类型在这里，`AgentContext.region` 填绑定的选区，
  运行时快照会告诉模型可以随时 `ocr_read` 这块区域）。系统提示词里的 `agent:attachments` 一节排在各个工具说明之前
- `math.rs` — 对话里的公式：两个 Markdown 插件（`InlineMath` 认领 `$…$`，`DisplayMath` 认领 `$$…$$`）。LaTeX 用 RaTeX 排版
  （KaTeX 排版规则的纯 Rust 实现，字体编在程序里，不依赖系统里的数学字体），输出自带字形轮廓的 SVG，GPUI 当图片画：
  行内的和周围文字按基线对齐，独占一行的居中，比内容区还宽时缩小到放得下。公式的 em 是正文字号乘 `SCALE`
  （数学字形的 x 高度约 0.43 em，界面字体约 0.52 em，不放大就显得小一号）。同一个公式（同样的字号、颜色）只排一次，图缓存在进程里。
  排不出来的公式（括号不配对、不认识的命令）不认领，组件原样显示源码；「花了 $5 又花了 $10」这种美元符没贴着内容的文字
  也不认领（Pandoc 的规定，Markdown 解析器会把这两个美元符之间当成公式）。RaTeX 很新（2026 年 3 月才发布第一个版本，
  单个维护者），版本钉在 `~0.1.16`，升之前先看它的更新记录
- `reply_text.rs` — 模型回复在排版前的整理（`for_display`）：`\[…\]`、`\(…\)` 换成 `$$…$$`、`$…$`；独占一行的 `$$…$$`
  前后补空行（不补的话会并进上一段文字里显示）；段落开头的 `**1. 标题**：` 改成 `1. **标题**：`（文本库会把前一种写法
  误排成列表项、星号叠在字上）。代码块和行内代码里的内容不动
- `capture.rs` — 截图输入：`screenshot`（框选 + 截图，主窗口留在屏幕上，文字识别 / 工具 / 翻译页用）；
  `pick_region_hidden`（对话页的「截图」「选区」都用它：先 `win_top::hide` 收起主窗口，框选、截图，截完由调用方 `AppShell::reveal` 恢复，
  这样才截得到被窗口挡住的内容）。调试开关 `MIAOCR_NO_HIDE=1` 让它们不收窗口，`MIAOCR_SNIP_REGION=x,y,w,h` 让框选直接用这块区域
- `tray.rs` — 托盘图标 + 全局快捷键（独立线程，动作写进全局队列由 `AppShell::tick` 轮询）；`popup.rs` — 截图识别结果浮窗
  （独立窗口，贴着选区放）；`platform.rs` — 磁盘剩余空间、显示器缩放（`monitor_of`）
  托盘和「缩到托盘」是自研的过渡实现，以后要换成组件，见下面「gpui 在 Windows 上没有隐藏窗口的接口」一条
- `models_page.rs` — 模型管理（没有单独的首页文件：首页就是 `pages/chat.rs`）
- `assets_page.rs` — 资产库（侧栏「管理」组里「模型管理」下面；`--page assets`）：递归扫描 `output/`，左边列表
  （图标、文件名、类型 · 大小 · 时间，新的在前；右上按 全部 / 音频 / 图片 / 文档 筛选），右边是选中那一项的预览：
  音频是带波形的播放卡、图片是缩略图、文本文档显示开头 500 行、其它是文件卡；打开 / 所在文件夹 / 删除（点两下确认，
  只删 `output/` 里的文件）。扫描和预览的解码都在后台做，只给选中的那一项解码；停在这一页时每 5 秒重扫一次（`AppShell::tick` 调 `AssetsPage::tick`）
- `settings_page.rs` — 设置弹窗的内容：gpui-component 的 `Dialog` 里放组件自带的 `Settings`（左侧导航 + 右侧分组设置项，
  页面是 通用 / 模型 / 关于，快捷键在「通用」里，外观是分段按钮）。从标题栏的设置图标打开，
  不占侧栏位置；改动即时保存。标题栏的主题、置顶按钮保留，弹窗里的「主题」「窗口置顶」和它们是同一份状态；
  标题栏的主题按钮只在深色 / 浅色之间切换，「跟随系统」只在设置里选。
  弹窗不用 `Dialog` 自带的标题行（它横跨全宽，导航就通不了顶；右侧每一页自带页头，第一行就是页面名），左 / 上 / 下内边距归零：
  左侧导航贴着弹窗的左上角一直到底，底色是外壳那一档 `chrome_bg`（左边两个角跟着弹窗圆角），右侧内容是白 / 黑，
  两栏靠底色分隔、不画线（用户 2026-12-17 要求）。`Settings` 组件会在两栏之间画一条 1 像素的拖拽分隔线，没有接口关掉，
  页面渲染函数也是私有的、拆不出单独的导航或内容区：所以把导航宽度固定成 `NAV_WIDTH`，再用两条和两侧底色相同的细条把线盖住，
  改导航宽度时细条的位置要跟着改。
  左侧导航只列页面、不折叠：分组的 `title` 一旦设了，导航里那一页就会变成能折叠的子菜单，所以分组都不设标题，
  用 `SettingsPage::heading` 在每组开头放一行标题。导航顶上组件自带的搜索框用 `Settings::searchable(false)` 收起了
  （只有三页用不上，用户 2026-12-18 说「搜索也暂时隐藏」；要恢复就去掉这一句）。
  「模型」页的三个输入框边输入边检查，有问题时输入框下面显示一行红字带图标的说明（组件的 `Field::error`，和输入框同宽）：
  检查规则在 `AgentConfig::base_url_error` / `api_key_error` / `model_error`——地址必须是 `http://` 或 `https://` 开头的完整地址
  （空着和 `mock://` 开头的调试地址不算错，空着保存时换成默认值），密钥和模型名中间不能夹空白；内容照常保存，检查只管提示。
  提示文字要控制在一行以内（输入框 256 像素宽，一行大约 18 个汉字），句子长了最后一个字会单独掉到第二行。
  项目主打本地模型：百度 AI Studio 云端 OCR 引擎已经整套删掉
  （2026-12-17：`vision` 里的云端调用和 `BackendType::BaiduAiStudio`、`settings.json` 的 `baidu_*` 字段、
  Agent 的 OCR 工具里的 `baidu`），以后不要再加云端模型的配置入口。旧设置文件里残留的 `baidu_token` 读取时被忽略，
  `selected_backend` 还指着它的话回落到默认引擎
- `settings.rs`（`~/.miaocr` 配置：`AppSettings`、`AgentConfig`、旧配置迁移，以及设置页用的三个输入框检查函数）、`logging.rs`（`logs/run.log`、`logs/panic.log`）、
  `images.rs`（图片解码与渲染图转换；`logo()` 是编进程序的猫头图标，源文件是仓库根目录的 `assets/logo.png`，和 exe、托盘图标是同一个；
  `reveal_path` 是各页「所在文件夹」共用的入口）
- `worker.rs`（把 `App::run` 放到后台线程并回传进度）、`ocr_worker.rs`（常驻 OCR 线程：选区、截屏、OCR）
- `capture.rs` / `region_picker.rs` / `overlay.rs` — 框选与截屏（Windows 原生 GDI 覆盖层；其它平台全屏覆盖窗口）
- `workbench/` — 页面共用小部件：页头、卡片、输入按钮条、拖放目标、线程数步进器、另存为；
  `workbench/audio.rs` 是音频页用的（波形、电平条、状态标签、引擎 / 模型提示条），里面的 `AudioPlayer` / `AudioHost`
  是首页卡片和资产库共用的播放器（同一时间只放一段，页面实现 `AudioHost`、点卡片时调 `toggle`，进度它自己轮询）；
  `workbench/media.rs` 是对话里展示工具产出的卡片（音频卡、图片卡、文件卡，只管画，数据由页面传进来），
  音频卡和图片卡的悬停操作区 `HoverBar` 也在这里；资产库的预览用这两个卡片时不传操作区（那一页的「打开 / 所在文件夹」在页头上）；
  图片卡给了 `on_open` 才能点（对话页用它打开预览，资产库的缩略图不给）

## 常用命令

- 编译：`.\scripts\build.ps1`（自动载入 MSVC 环境 + 处理临时目录 + 修复产物完整性标签；主程序和命令行 `miaocr-cli` 一起构建）
- 等价手动命令：
  ```powershell
  call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
  cargo build -p miaocr-ui -p miaocr-cli
  ```
- `miaocr-ui` 默认带着 `driver` 特性（`gpui-kit/driver`，界面验证用的 `gpui_kit::driver`，见下面 gpui 一节）。debug 构建和单测
  都带着它；**手工构建 release 要加 `--no-default-features`**（`package.ps1` 已经带了），正式包里不要有它——它会把 GPUI 的
  `test-support` 编进来。就算忘了关也不会出事：driver 只在 debug 构建里、并且设了 `GPUI_KIT_DRIVER` 时才启动。
  别用 `[target.'cfg(debug_assertions)']` 之类的写法想让它只进 debug：这台机器的 Cargo 1.100 不分 profile，release 里也会启用（试过）
- **不要用 `-Only -Extra cli` 单独构建命令行**：选中的包不一样，共享依赖的特性集合也跟着变，会把半棵依赖树重编一遍
  （2026-12-17 踩过，好在各套产物互不覆盖，回到默认的构建不丢东西）。要编命令行就用默认的 `.\scripts\build.ps1`。
- 命令行程序本身：`target\debug\miaocr-cli.exe list`、`miaocr-cli <能力> --help`、`miaocr-cli tts --text "…" -o out.wav`；
  用法、`--json` 的输出、退出码见 `docs/cli.md`。它读真实的 `~/.miaocr`（模型、`settings.json` 里的线程数和大模型接口），
  不给 `-o` 时产出会写进用户的 `output/<今天>/`：手工试的时候给 `-o`、`--out-dir` 或 `--data-dir` 指到 `.tmp`，
  别把试出来的东西混进用户的产出
- 单测：`.\scripts\build.ps1 -Test -Extra modelhub,infer,apps,vision,audio`
  （或手动 `cargo test -p agent -p tools -p miaocr-cli -p miaocr-ui -p modelhub -p infer -p apps -p vision -p audio`）
- 别用 `-Check`：check 和 build 的产物不通用，会从头再编一遍 MNN（15 分钟以上）；要看编译错误直接 build
- 音频引擎（独立 crate；首次会下载 sherpa-onnx 预编译库，也可用 `-LibDir <…/lib>` 指到本地）：
  `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-audio.ps1 -LibDir <sherpa-onnx-…-win-x64-shared-MT-Release-lib/lib>`
  产物复制到 `target\debug\`（`miaocr-audio-engine.exe` + 3 个 DLL）。默认构建 Release（Debug 版慢一倍），
  要调试引擎才加 `-Debug`；打包用 `-Dest release`。只在改了 `crates/audio-engine` 之后才需要重跑。
  没传 `-LibDir` 时脚本会把 `SHERPA_ONNX_LIB_DIR` 从环境变量里**删掉**，不能设成空字符串：Windows PowerShell 5.1 里
  设成空值等于删掉，PowerShell 7（发版 CI 用的）里却留下一个值为空的变量，`sherpa-onnx-sys` 的构建脚本
  一看到它就去检查这个目录，空路径直接报错（2026-12-22 发版时踩过；本地是 5.1，复现不出来）
- 发布打包：`.\scripts\package.ps1`（release 构建两个程序 + 音频引擎 + `dist\` 里的散装文件和两个 zip；
  `-SkipBuild` 只打包不构建，`-SkipAudioEngine` 不带引擎，`-OutputDir` 换输出目录）。
  发版是推 `v*` tag 触发 `.github/workflows/release.yml`，它调 `package.ps1 -SkipBuild`，上传 `dist/*.zip`。
  版本号在 `crates/ui/Cargo.toml` 和 `crates/cli/Cargo.toml` 两处，**发新版时一起改**（`package.ps1` 会核对两边一致）；
  `crates/modelhub/src/catalog.rs` 里 `engine-audio` 的下载地址写着某个 Release 的 tag，发新版时也要一起改；
  发布说明放 `docs/release-notes/<tag>.md`。
  **打 tag 之前先在本地把 `package.ps1 -OutputDir .tmp\dist-check` 完整跑一遍**（约 15 分钟，期间占着构建目录锁）：
  当前代码在 release 配置下能不能编过、打包脚本能不能跑、包里的程序能不能启动，都在这一步暴露，比让 CI 去撞强。
  脚本在本地由 Windows PowerShell 5.1 解析，数字和单位之间不能留空格（写 `1MB`，不能写 `1 MB`；发版 CI 用的是 pwsh 7，
  写错了 CI 不报错、本地却跑不起来，2026-12-18 踩过）；本地打包前先用 `--no-default-features` 的构建参数和 CI 保持一致
- 需要真实模型的测试默认跳过；设置 `MIAOCR_TEST_MODELS=1` 并指定测试图片后才会跑
  （用到的环境变量见 `docs/ARCHITECTURE.md`「构建与运行」）。改完模型代码要带上真实模型跑一遍。
  音频的集成测试同理：`MIAOCR_TEST_AUDIO=1` + `MIAOCR_AUDIO_ENGINE=<引擎 exe>`（可选 `MIAOCR_TEST_AUDIO_WAV`、
  `MIAOCR_TEST_AUDIO_EXPECT`、`MIAOCR_TEST_AUDIO_DIR`；流式识别的期望值单独给 `MIAOCR_TEST_LIVE_EXPECT`，
  它比离线模型弱，同一句话听出来的字可能不一样）
  GPU 对比测试另加 `MIAOCR_TEST_GPU=1`，并且要让测试进程找得到 `DirectML.dll`（把 `target\debug` 加进
  `PATH`）；它会切换全局推理设备，必须单独跑：`cargo test -p vision --lib gpu_ -- --test-threads=1 --nocapture`
- 调试启动参数：`--page <home|models|assets|settings|应用 id>` 直接打开某页（`home` 是「问 AI」对话页，`chat` 是它的别名；
  `assets` 是资产库；应用 id 如 `ocr`、`matting`、
  `formula`、`table`、`asr`、`tts`、`snap-translate`、`idphoto`、`live-caption`）；`--open <文件>`（可重复）启动后交给对应页面
  （图片 → 文字识别，音频 → 语音识别，`.txt` / `.md` → 语音合成）；`--attach <文件>`（可重复）启动后把文件加到首页
  输入框的附件栏（验证附件用，点一下「发送」就能走完整条链）；
  `--probe` 启动 1 秒后进入选区；`--settings`（等同 `--page settings`）启动后直接打开设置弹窗；
  `--no-focus` 开窗但不抢焦点；`--no-tray` 不启动托盘和快捷键（调试脚本必须带，免得抢走用户自己那份程序的快捷键）；
  `--popup <文字>` 弹一个结果浮窗；`--snip` 启动后直接走一遍截图识别（配 `MIAOCR_SNIP_REGION=x,y,w,h` 不弹选区；
  首页的「选区」也认这个开关，而且这时不收起窗口）；
  `--ask "<问题>"` 启动后直接在首页把这句话发出去（配 `MIAOCR_LLM_MOCK=1` 和截图脚本，不碰真实鼠标就能验证
  「问 AI → 工具 → 命令行 → 产出卡片」整条链；测试实例旁边要放一份 `miaocr-cli.exe`）；
  `--log` 打开调试日志（默认不记日志，见下面 gpui 一节；验证脚本要看日志就带上）；
  要看某段回复排出来是什么样，不必真去问模型：往测试配置的 `sessions/` 里放一份会话文件（`meta`、`user`、`assistant`
  三种记录就够），`--page home` 启动后会恢复它并显示出来
- 不联网的调试开关：`MIAOCR_LLM_MOCK=1` 让「问 AI」和翻译走模拟接口（接口地址 `mock://…`，不需要 API Key；
  模拟模型第一次请求调语音合成工具，设了 `MIAOCR_MOCK_IMAGE=<图片>` 时再对这张图调一次超分工具，回复里带几种 Markdown 写法，
  用来验证对话里的音频卡、图片卡和排版；用户消息里带附件或选区时，模拟回复会把交给模型的附件说明原样附在最后；
  `MIAOCR_MOCK_DELAY_MS=<毫秒>` 让模拟模型每次回答前停一会儿（最多一分钟），脚本才拍得到「正在思考」和工具运行中的画面）；
  `MIAOCR_NO_HIDE=1` 让首页的「截图」「选区」不收起主窗口（脚本验证用：恢复窗口会抢一下前台）；
  设了 `MIAOCR_NO_REVEAL`（=`1`）时各页的「所在文件夹 / 打开所在目录」什么都不做（脚本验证用：点偏了也不往用户屏幕上弹资源管理器）；
  `MIAOCR_HOVER_CARD=消息序号,产出序号[;…]` 让对话里这几张音频卡、图片卡一直按「鼠标停在卡片上」画（脚本验证悬停
  操作区的排版用）；
  `GPUI_KIT_DRIVER=stdin` 让 debug 构建从标准输入读 `gpui_kit::driver` 的命令来驱动窗口（按元素点击、输入、查询状态，
  见下面 gpui 一节；不设就没有这一套）；
  `MIAOCR_LIVE_WAV=<音频>` 让实时字幕页不碰麦克风、按实时速度回放这个文件；
  `MIAOCR_DEVICE=gpu` 让 ONNX 模型走 DirectML（实验开关，界面上没有：GT 730 上真实模型跑不了，
  结论见 `docs/ARCHITECTURE.md`「推理设备」）；`MIAOCR_LOG=1` 等同 `--log`，`MIAOCR_LOG=0` 用来压掉设置里的日志开关
- 只跑测试不会更新 `target\debug\miaocr.exe`，验证界面前要先单独执行一次 `.\scripts\build.ps1`
- **开发迭代用 debug 构建，不要每次构建 release**：改完就 `.\scripts\build.ps1`（只动了 ui crate 时 10–40 秒），
  然后直接启动 `target\debug\miaocr.exe` 给用户看。release 构建（改一行也要约 2.5 分钟重新链接）、`package.ps1`
  和全量测试只在要安装包、要发版、改了逻辑或提交之前才做。
- `3rd_party/` 下的 ocr-rs / oar-ocr 是第三方源码依赖，谨慎改动

### 构建前置（Windows / MSVC）

1. bindgen 需要 MSVC 环境，普通 shell 直接 `cargo` 会报 `stddef.h not found`，
   必须先 call `vcvars64.bat`。
2. **`cc` crate 会传 `-Z7`**，本机 MSVC 14.44 下触发
   `error D8050: 无法执行 c1xx.dll / 未能将命令行放入调试记录中`。
   已在根 `Cargo.toml` 用 `[profile.dev.package."*"] debug = false` 关掉，
   依赖（ring / ocr-rs / oar-ocr 等）不再带调试信息。
3. **受限进程环境**（如 agent 沙箱）里，cargo 派生的 build-script 子进程
   对系统 TEMP 无写权限，会导致 `cl: D8050` 与 `nmake: U1054 无法创建内联文件`。
   `scripts/build.ps1` 会把 `TMP`/`TEMP` 指到工作区内 `.tmp` 规避。
4. `3rd_party/ocr-rs/build.rs` 原来监听不存在的 `MNN/CMakeLists.txt`，
   导致 ocr-rs 每次构建都被判 dirty 重编；已改为监听真实路径。
5. **ort 版本必须钉在 `=2.0.0-rc.12`**：ONNX Runtime 静态链接进 `miaocr.exe`，全工程只能有一份。
   oar-ocr 声明的是 `2.0.0-rc.10`，它在 `3rd_party/oar-ocr/Cargo.toml` 里的依赖已改成本地版本，
   新增的 ort 依赖照 `crates/infer/Cargo.toml` 的写法。**不要开 `copy-dylibs`**：
   ort-sys rc.12 的拷贝逻辑在 cargo ≥1.91 的构建目录布局下会 panic；
   `DirectML.dll` 由 `scripts/build.ps1` / `package.ps1` 手动放到 exe 旁。
   `crates/infer` 开着 ort 的 `directml` 特性（特性是全工程统一的，oar-ocr 不用改）；
   要换 ort 的特性就改 `crates/infer/Cargo.toml` 这一处。
6. 沙箱里构建出的 exe 会带 Low 完整性标签，运行时写文件全部 `os error 5`；
   `scripts/build.ps1` 结束时会自动 `icacls /setintegritylevel medium`。别的测试用 exe（examples 等）
   没人修：Low 级进程里 `Shell_NotifyIconW` 会报拒绝访问（错误 5），托盘图标加不上，
   测托盘前要先手动给那个 exe 提标签（每次重新构建后都要再提）。
7. `target\debug\miaocr.exe` 正在运行时链接会失败（`failed to remove file …miaocr.exe`，拒绝访问 os error 5），
   运行中的实例还锁着同目录的 `DirectML.dll`。`build.ps1` 发现 `DirectML.dll` 已经是同一份就不再拷贝，
   不会因为它被占用而中断；要一边开着程序一边重新构建，先把运行中的 exe 改个名再构建。

### 音频引擎（sherpa-onnx）

- `crates/audio-engine` 不在 workspace 里：自带 `Cargo.lock`，只依赖官方 `sherpa-onnx` crate（`shared` 特性，
  版本钉死 `=2.0.4`），用 `scripts/build-audio.ps1` 单独构建。主程序通过 `crates/audio` 用行式 JSON
  （stdin / stdout）调它，它自带一份 ONNX Runtime，不和主程序静态链接的那份冲突。
- 引擎位置：环境变量 `MIAOCR_AUDIO_ENGINE` → exe 旁 → exe 旁的 `audio-engine/` → 模型目录 `engine/audio/`。
  开发时引擎就在 `target\debug\` 里，模型管理里的「音频引擎」包显示未下载是正常的。
- symphonia 0.6 的 `aac` / `isomp4` 不是默认特性（m4a 要用），已在 `crates/audio/Cargo.toml` 显式开；
  `copy_to_vec_interleaved` 是覆盖不是追加（`decode.rs` 里有注释）。
- cpal 的 `Stream` 不是 `Send`：录音、播放各占一条线程，别把流搬线程。
- 流式识别（`stream` 子命令，协议 `stream_open` / `stream_push` / `stream_close`，实现在 `src/live.rs`）
  只支持中英文；断句靠 VAD 和端点检测两个信号，它们会错位，坑见 `docs/ARCHITECTURE.md`「音频」一节。
  改了引擎记得用 `build-audio.ps1` 重编，否则主程序调 `stream_open` 会报「未知方法」。
- 细节（VAD 分块、句首补静音、取消协议、协议字段）见 `docs/ARCHITECTURE.md`「音频」一节。

### gpui-kit 1.0（从 0.13 升上来，下面各条仍然成立）的几个坑

- 升级本身（2026-12-18）：1.0.0 把默认后端从 `gpui-pre` 0.3.16 换成 Zed 官方独立发布的 `gpui` 0.3.0，本项目代码一行没改就编过了；
  新旧构建 15 组页面截图逐像素一致。发版说明里和我们有关的破坏性变更：`IconName` 变成不可穷举匹配、`Colorize::mix` 的系数
  改成「另一种颜色占的比重」、`SidebarMenu::children` 从替换变成追加（我们只用 `.child(..)`，没受影响）、
  `Sheet::title` 要 `'static`（没用它）。以后升小版本先对照发版说明里的 Breaking changes 和 Behavior changes。
  1.0 起 Kit 自己的接口承诺语义化版本，不再变；会变的是它转出来的 GPUI 接口，所以依赖写 `~1.0`。
- `open_window` 返回 `Task<Result<…>>`，必须 `.detach_and_log_err(cx)`，直接丢弃等于取消开窗。
- 弹窗（`WindowExt::open_dialog` 这类窗口级覆盖层）挂在窗口的组件根节点上，那个节点要等 `open_window` 的构建闭包返回后才建好：
  在构建闭包里直接开弹窗会 panic（`component window state is missing`），要用 `window.defer` 推迟到这次更新之后。
  弹窗的内容闭包每次重画都会被调用，里面只搭界面，不要在里面创建实体。
- 组件的 `Dialog`：`child(..)` 放进去的东西外面包着一层滚动区域，要自己处理滚轮的内容得放进 `content(..)`；
  它自带一层很淡的遮罩（`theme.overlay`），`Dialog::overlay_visible` 是组件私有的、改不了，要更暗只能在弹窗底下再铺一层
  （`AppShell::render`）；点弹窗外面关闭、Esc 关闭是组件自带的，`.on_close` 在这几处关闭时都会被调用。
  首页的图片预览试过用它做：要「没有边框、操作浮在窗口底下居中」时，它那个居中的面板套不进去，最后改成外壳里自己铺的一层
  （见上面 `pages/chat.rs` 一节）。
- 实体在自己的构造过程中不能被读：`cx.new(|cx| AppShell::new(..))` 期间别的代码 `read` 它会 panic
  （`cannot read … while it is already being updated`）。构造时只存对方的 `WeakEntity`，需要的状态等构造完成后由对方推过来
  （如 `SettingsPage::set_topmost`）。
- 组件自带的文字默认是英文（下拉的「请选择」、设置导航里的搜索框）：`gpui_kit::init` 之后调 `gpui_kit::component::set_locale("zh-CN")`。
- `SettingItem` 里放自定义字段（`SettingField::render`）时组件不给宽度，`Input` 会缩成一条缝：照组件自带文本字段的写法来——
  横排 `w_64()`、竖排 `w_full()`，并带上 `options.is_disabled()` 和 `options.size()`（要引入 `Sizable`、`AxisExt`）。
- `Settings` 的左侧导航没有「关闭折叠」的开关：一页里有两个以上分组、且分组带 `title` 时，这一项会带箭头，
  点开能展开成分组子项。要纯列表就别给分组设 `title`（用户 2026-12-16 要求导航不折叠），标题用 `SettingItem::render`
  的一行文字放在分组开头代替（这种行在搜索时不显示）。
- 「外层容器自己画边框」的文本区（首页输入框就是这样）：`Textarea::new(..).appearance(false)` 去掉文本区自己的
  底色、边框和聚焦环。首页输入框的边框是固定的，聚焦时不变色（用户 2026-12-18 要求，以前聚焦会换成主色）；
  以后别处真要跟着聚焦状态画东西，用 `state.focus_handle(cx).is_focused(window)` 读，并在收到 `InputEvent::Focus` / `Blur`
  时 `cx.notify()`，不然样式变了也不会重画。
- `ToggleGroup` 会接管每个 `Toggle` 自己的 `on_click`：判断点的是哪一项要用分组级的 `.on_click(|各选中状态, window, cx|)`；
  `.single()` 模式下点已经选中的那一项，回调里会全部变成未选中。
- **`overflow_y_scrollbar()` 用不了自己的滚动句柄**：组件的这个方法把传进去的元素当成「被滚动的内容」，
  另建一个滚动区域，用的是它内部按调用位置生成的句柄。元素上写的 `track_scroll(&自己的句柄)` 挂在了内容上，
  `set_offset` / `max_offset` 都对不上真正的滚动容器——内容不溢出时看不出来，一长就滚不动、「新消息滚到底」失效
  （2026-12-17 在首页踩到，当时 `max_offset` 一直是 0）。要程序控制滚动位置就照它的结构自己搭：
  外层 `relative` 容器占位，里层 `div().id(..).size_full().overflow_y_scroll().track_scroll(&句柄)` 放内容，
  再放一个 `gpui_kit::component::scroll::Scrollbar::new(&句柄).viewport_from_layout()` 当滚动条
  （`pages/chat.rs` 的 `render_scroller`）。只展示、不用程序滚动的页面用它没问题。
- `Sidebar` 自己的 `padding` 在渲染时会被组件清掉，想给内容加上边距要加在 `SidebarMenu` 上；折叠状态下组件给内容
  写死了 8 像素上边距，展开时想对齐就得自己补；导航项只有展开时被限定成 28 像素高，折叠后是 30，要一致就自己 `.h_7()`。
- 浮出通知用组件的 `WindowExt::push_notification`（通知列表由组件挂在每个窗口上，不用自己画）：`Notification::error(文字)`
  默认 5 秒自动消失、固定在右上角（标题栏下方）；`.id::<某个标记类型>()` 让同类通知只留一条，新的替换旧的。它要 `Window`，
  在 `tick` 这类没有窗口参数的地方用 `AppShell` 存的窗口句柄：`self.window.update(cx, |_, window, cx| …)`。
- 组件的样式与交互方法（`w`、`on_click`、`hover`、`on_drop`…）都**按值接收 `self`**：
  用链式调用或 `x = x.method(..)`，当语句调用会把值移走。
- **渲染过程中不能读页面自己的实体**：在 `render` 里 `cx.entity().read(cx)` 会 panic
  （`cannot read … while it is already being updated`）。需要什么直接从 `&self` 取，
  或者让调用方把值算好传进辅助函数。
- `cx.theme()` 返回借用；后面还要可变使用 `cx` 时先 `let theme = cx.theme().clone();`。
- **在 glob 引入了 `gpui_kit` 的模块里写单测，测试模块不要 `use super::*`**：gpui 导出了一个叫 `test` 的
  宏（给异步界面测试用的），glob 进来会盖掉内置的 `#[test]`，报 `recursion limit reached while expanding #[test]`。
  只导入要测的函数（`use super::foo;`）。
- `App::prompt_for_paths` / `prompt_for_new_path` 的接收器 `await` 结果是两层 `Result`
  （`Result<Result<Option<..>, Error>, Canceled>`）。
- 程序是无终端的 GUI 子系统。**默认不记日志**（每条日志都是一次写文件，还会把日志越撑越大）：
  排查问题时用 `--log`、`MIAOCR_LOG=1` 或设置页「关于」里的「记录调试日志」打开，日志走 `~/.miaocr/logs/run.log`
  （`tail -f` 看），同时也写 stderr（从脚本启动时把输出重定向到文件就能拿到）；panic 始终写 `~/.miaocr/logs/panic.log`
  （数据目录根下如果有旧版本留下的 `run.log` / `panic.log`，那是以前的，程序不再往里写）。
  所有日志都经过 `logging::safe_eprint`，新加日志别直接 `eprintln!`。gpui 等依赖经 `log` 门面打的
  Info 及以上日志也接在同一个开关上（`logging::install_dependency_logger`）：gpui 内部出错只走 `log`
  （比如窗口更新途中平台回调要画一帧，报 `RefCell already borrowed`），不接上就无声无息。
- **元素 ID 重复会让 debug 构建直接 panic**：`Duplicate a11y node id … In a release build, this node would be
  silently discarded`。gpui 只在无障碍树被激活时（有屏幕阅读器或别的无障碍客户端在监听）才检查，所以时有时无；
  release 构建只是悄悄丢掉那个节点。同一段代码渲染多份时，ID 要带上能区分实例的前缀
  （比如消息列表里的条目用 `("chat-entry", 行号)`）。
- **退出要两步**：`cx.shutdown()` 只收掉窗口和退出回调，消息循环还在；要真正结束进程得再 `cx.quit()`。
- **gpui 在 Windows 上没有隐藏窗口的接口**（`App::hide()` 是空实现），`minimize_window()` 之后任务栏上还占着一个按钮。
  「缩到托盘」用 `win_top::hide`（Win32 `ShowWindow(SW_HIDE)`）。叫回来的流程在 `AppShell::reveal`：
  `win_top::refresh_hover` → `window.refresh()` → `win_top::cloak(开)` → `win_top::unhide` → `activate_window()`
  → 两次 `on_next_frame` 之后 `win_top::cloak(关)`（另有 300 ms 的兜底定时器）。三处坑：
  - **悬停缓存是旧的**：gpui 给每个元素缓存的「鼠标是否悬停」只在鼠标移动事件里更新，窗口藏着的时候收不到任何
    鼠标事件。点关闭按钮藏窗口时鼠标正停在按钮上，恢复后按旧缓存画（关闭按钮用悬停色，近白的 X 落在近白的
    标题栏上看不见），直到鼠标动一下。所以显示之前按鼠标的真实位置补派发一次鼠标移动。
  - **先闪一帧旧画面**：交换链里留着的那一帧还是藏之前的样子，窗口一显示 DWM 先把它合成出来（红色的关闭按钮），
    新的一帧要等下一次垂直同步。gpui 的 `present` 是私有的，藏着的窗口也不会被驱动绘制，所以先 cloak
    （DWM 不合成，但窗口照常绘制、能激活），等新的一帧提交了再放开。
  - **`on_next_frame` 的回调必须在 `unhide` / `activate_window` 之后注册**：gpui 处理帧请求时先把已注册的回调
    取出来再执行，而这两个调用会在本次更新途中同步触发一次取帧，那次取帧更新不了正被借用的 App，取出来的回调
    就丢了（现象：窗口 cloak 到兜底定时器才露出来）。回调在一帧的开头跑，要「提交之后」就嵌套两层。
  `ShowWindow` 的返回值是「调用之前窗口是否可见」，不是「这次显示成功了」：把藏着的窗口显示出来它返回 false，
  `unhide` 一度因此永远返回 false，`refresh_hover` 一次都没被执行到。
  验证这类问题要保证鼠标真实位置在窗口**外**（鼠标正好落在窗口上时 Windows 会自己补发鼠标移动事件，把问题盖住），
  并且拿旧构建做对照。要看恢复后的头几帧得连拍屏幕（PowerShell 自己的循环一帧要 ~30 ms，太慢，要写进 `Add-Type`
  的 C# 里，用 DIB 段 `BitBlt`，这台机器上一帧 ~33 ms、每帧是一个真实合成帧），按「关闭按钮那块是不是红的」分类；
  被 cloak 的窗口 `WindowFromPoint` 取不到，要到撤掉 cloak 之后才截得到。
  **这一整套是自研的过渡办法，不要在上面继续加功能**：gpui-kit 1.0.0（gpui-component 1.0.0、上游 gpui 0.3.0；0.13 也一样）
  都没有托盘、全局快捷键、隐藏窗口；社区 crate `gpui-tray`（0.3.0）只做托盘图标和菜单，没有气泡、快捷键、隐藏窗口。
  以后组件提供了这些能力，就换成组件，并把 `tray.rs` / `win_top.rs` 里对应的部分和上面这些补丁一起删掉；
  在那之前遇到问题只做最小改动。
- 自绘标题栏的关闭按钮在 Windows 上走原生 `WM_CLOSE`，用 `window.on_window_should_close(cx, |window, cx| -> bool)`
  就能拦下来（返回 false 不关）；组件的 `on_close_window` 只在 Linux 上生效。
- gpui 0.3.0 的 `Display` 上还取不到缩放（带 `scale_factor()` 的 `PlatformDisplay` trait 没有对外公开），按显示器换算坐标
  仍用 `platform::monitor_of`（Win32 `MonitorFromPoint` + `GetDpiForMonitor`）；选区坐标是物理像素，窗口位置是逻辑像素。
- **验证界面优先用 `gpui_kit::driver`**（gpui-kit 1.0 的新能力；2026-12-18 起），按元素定位，不用截图量坐标：
  - 启动 debug 构建时设 `GPUI_KIT_DRIVER=stdin`，程序从标准输入一行读一条命令、往标准输出回一行 JSON。脚本用 `.tmp/drive.ps1`
    （临时脚本，丢了按这里的要点重写；用法：`-AppArgs`、`-Steps`、`-OutDir`，步骤之间用 `;` 隔开）：
    `find:<选择器>`、`click:<目标>`（目标和 `find` 同一种写法）、`type:<文字>`、`key:<键>`、`move`、`drag`、`appearance:light|dark`、
    `resize:<宽>,<高>`、`frame:<n>`、`wait:毫秒`、`shot:名字`（PrintWindow 截图存 PNG）、`drv:<原始命令>`（如 `drv:scroll 542 471 0 120 pixel`）。
    选择器：`id:<元素 id>`、`label:"<无障碍名字>"`、`role:<button|switch|dialog|treeitem|slider|multilinetextinput…>`、
    `within=<祖先 id>`、`nth=<序号>`；返回里有 `bounds`（客户区逻辑像素）、`focused`、`disabled`、`checked`、`expanded`、`value`、`label`，
    结论直接从 JSON 读。例：`find:role:multilinetextinput` 能看到输入框的 `value` 和 `focused`，`find:id:chat-preview-zoom` 的 `label`
    就是当前缩放比例，`find:id:chat-preview-layer` 的 `count` 是不是 0 就是预览开没开。
  - 能被查到的只有组件自带的控件（按钮、输入框、开关、侧栏菜单项、设置项……）和我们自己登记过的元素。自己写的、验证时要点或要读的
    元素在 `.id(..)` 之后调 `.test_support()`（`gpui_kit::TestSupportExt`，要放在 `track_focus` 前面才看得到焦点；没开 `test-support`
    特性时是空操作，release 不受影响）。已登记的：图片卡 `chat-art-<消息>-<产出>-open`、`chat-preview-layer` / `-view` / `-zoom`。
  - Windows 上 driver 截不了图（没有离屏渲染器），像素级的检查仍然 `shot:` + `png_px.py`；socket 传输也只支持 Unix，这里只用 stdin。
    往 stdin 管道里写中文前要把 `[Console]::InputEncoding` 设成 UTF-8（`drive.ps1` 已经做了）。
  - 它**不解决**「真实鼠标正好落在测试窗口里」的问题：Windows 照样会把真实位置补发给窗口，悬停类的验证仍然用调试开关强制状态。
  - 自己画的控件没有无障碍名字就读屏念不出来，也查不到：图标按钮给 `.tooltip(..)`（1.0 起名字取自提示），`Switch` / `ToggleGroup` /
    `Slider` / `Button` 给 `.accessibility_label(..)`（2026-12-18 用 driver 把各页查了一遍，没有名字的都补上了；新加控件时照做）。
    审查的办法：各页跑一遍 `find:role:button;find:role:switch;…`，看 `label=` 为空的有哪几个。
- **给 Markdown 排版加自定义节点用 `MarkdownPlugin`**（`gpui_kit::base::text`，`math.rs` 是现成的例子）：`parse` 认领 mdast 节点、
  包进 `MarkdownNode`（返回 `None` 就交给组件按默认方式显示）；行内节点用 `render_inline` 返回 `InlineElement`
  （`.with_baseline` 对齐基线，它的值是元素**顶边到基线**的距离，不是基线以下的那一段——2026-12-18 写反过，
  行内公式整体偏下；周围文字的字号、颜色从 `InlineRenderContext` 取）；块级节点把 `is_block` 设成 true、用 `render`
  返回整块元素（这里拿不到周围文字的样式，字号、颜色由页面通过插件自己的字段传进来）。mdast 类型的公开路径是
  `gpui_kit::base::text::markdown_ast`（`markdown_ext` 模块本身是私有的）。文本库有一处误排：段落以 `**1. 标题**：` 开头时
  会被当成列表项、星号叠在字上，所以回复的文字先经 `reply_text` 整理再拿去排版。
- **把 SVG 当图片画**：`Image::from_bytes(ImageFormat::Svg, 字节)` → `img(Arc<Image>)`。GPUI 按 SVG 自带的大小栅格化成 2 倍的位图
  （根元素上的 `pt` 按 96 dpi 换算成像素），所以要让 SVG 的固有大小正好等于要显示的大小，不要靠给图片元素设更大的宽高去放大。
  **图片元素的宽、高都写成具体像素**，要限制宽度用 `.max_w_full()`，别把宽度设成百分比（`w_full()`）或留成自动：
  图片加载后元素会带上图片的宽高比，布局引擎据此把高度取「宽度 ÷ 宽高比」，内容区一宽，图片那一块就被撑得很高；
  撑高的范围里 `.object_fit(ObjectFit::ScaleDown)` 又会把 SVG 按栅格化的 2 倍尺寸画出来（2026-12-18 公式被放大一倍、
  上下多出大块空白、滚不到底，就是这样来的）。
- 在 glob 引入了 `gpui_kit` 的模块里写单测，断言里比较 `&str` 时注意迭代切片得到的 `&&str` 要先解引用。
