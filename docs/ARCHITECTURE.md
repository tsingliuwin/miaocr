# miaocr 架构说明

> 本文描述当前架构与各里程碑状态。Agent 部分的方案见 `docs/agent-refactor-plan.md`，
> 系统提示词规格见 `docs/system-prompt.md`，构建与编码约定见 `AGENTS.md`。

## 1. 概览

喵Agent 是一个**本地小模型工具箱**：每种本地模型能力（文字识别、去背景、超分、语音……）
在应用注册表里登记为一个「应用」，界面和 Agent 工具都由注册表自动生成。产品从
「实时屏幕选区 OCR」起步，长期方向是「OCR 为眼睛、LLM 为大脑、工具为手」的屏幕智能助手。

三条设计原则：

- **注册表是唯一来源**：`crates/apps` 里的 `AppMeta` 描述一个应用能做什么、依赖哪些模型包、
  有哪些参数。侧栏、工具页、参数表单、Agent 工具的 JSON Schema 全部由它生成，杜绝漂移。
- **模型按需下载**：所有模型文件登记在 `crates/modelhub` 的清单里（路径、大小、SHA-256、镜像），
  首次使用才下载，校验通过才算就绪。
- **界面不阻塞**：截屏、推理、同步 HTTP 全部在后台线程；界面线程只渲染与调度。

界面基于 **gpui-kit 0.13（gpui-pre 0.3.16 + gpui-component 0.13 + gpui-base 0.13）**。
系统提示词组装借鉴 **DeepSeek Harness**：有序分片（order 分带）、严格变量插值（fail loud）、
动态上下文分离、工具 schema 与指导同源。

## 2. Workspace 结构

```
miaocr/                    (workspace root，虚拟 manifest，无根包)
├── crates/modelhub        模型包：清单 catalog + 下载管理 + 状态仓库 Store（无 UI 依赖）
├── crates/infer           推理底座：ort 初始化、SessionCache（LRU）、张量 / 图像工具
├── crates/apps            应用注册表：AppMeta + App::run + Input / Output / Progress / CancelToken
├── crates/vision          眼睛：8 引擎 OCR + 检测 + 安装 + 屏幕截图 + 视觉模型（对 UI 框架零依赖）
│   ├── src/{lib,preprocess,tesseract,json_engine,engines,native,region,detect,install}.rs
│   └── src/models/        跑在 ort 上的视觉模型：matting 去背景、superres 超分、tagging 打标、
│                          clip 图片分类、formula 公式识别、table 表格识别
├── crates/audio            耳朵和嘴：PCM、解码（wav / mp3 / flac / ogg / m4a）、重采样、录音与播放（cpal），
│   │                      以及对音频引擎子进程的客户端（engine.rs）；对 UI 框架零依赖
│   └── tests/engine.rs    需要真实引擎和模型的集成测试（默认跳过）
├── crates/audio-engine   音频引擎子进程 miaocr-audio-engine：官方 sherpa-onnx crate 的薄封装。
│                          不在 workspace 里（自带 Cargo.lock），用 scripts/build-audio.ps1 单独构建
├── crates/tools           手：Agent 工具（复用 vision + 系统原语）
├── crates/agent           脑：系统提示词组装 + Agent 循环 + 工具注册表/守卫
├── crates/llm             模型接缝：OpenAI/DeepSeek 兼容 + function calling + Mock
├── crates/ui              界面（唯一可执行入口，crate 名 miaocr-ui，产物 miaocr.exe）
│   ├── main.rs            启动：日志钩子、运行时初始化、开窗、启动参数
│   ├── app.rs             根视图 AppShell：标题栏 + 侧栏 + 路由 + 状态条
│   ├── pages/{ocr,asr,tts,tool}.rs  文字识别 / 语音识别 / 语音合成专页，其余应用共用通用工作台
│   ├── {home,models_page,settings_page}.rs  首页 / 模型管理 / 设置
│   ├── {worker,ocr_worker}.rs  通用后台执行 / 常驻 OCR 线程
│   ├── {capture,region_picker,overlay}.rs  框选与截屏
│   └── workbench/         页面共用小部件
├── 3rd_party/{ocr-rs,oar-ocr}   内置 MNN / ONNX 推理引擎（第三方源码）
├── docs/                  方案 + 系统提示词 + 本文件
└── scripts/               构建 / 打包脚本
```

依赖方向（单向、无环）：

```
ui ──► apps ──► vision ──► modelhub
 │       │  \
 │       │   └──────► audio ──► modelhub    （audio 运行时拉起 audio-engine 子进程）
 │       └──────► modelhub
 ├──► infer、modelhub、vision、audio
 └──► tools ──► agent ──► llm      （tools ──► vision）
```

`audio-engine` 是独立 crate，只依赖 `sherpa-onnx`，和 workspace 互不链接：它自己带一份
ONNX Runtime，所以不会和静态链接进 `miaocr.exe` 的那份冲突。

### 视觉模型（`vision/src/models`）

每个模型一个模块，对外一个函数：`(图片, 进度回调, 取消回调) -> Result<结果>`，
前后处理里能纯计算的部分都有单元测试；需要真实模型的测试用 `MIAOCR_TEST_MODELS=1` 打开，
模型没装时自动跳过。

| 能力 | 模块 | 模型 | 输入约定 | 备注 |
|---|---|---|---|---|
| 去背景 | `matting` | IS-Net（通用）、U²-Netp（轻量） | `1×3×H×H`，除以图像最大值后按 0.5 归一化（IS-Net）；u2netp 用 ImageNet 均值方差 | 输出的掩膜拉伸到 16 位后作为透明度 |
| 超分 | `superres` | Real-ESRGAN general ×4 | RGB `0..1`，`1×3×H×W` → `1×3×4H×4W` | 512 分块 + 44 像素重叠，避免接缝；输入上限 400 万像素 |
| 打标 | `tagging` | WD14 Tagger v3（ConvNeXt） | NHWC `N×448×448×3`，**BGR 通道、数值 0..255** | 标签名与分类来自 `selected_tags.csv`；阈值按百分比 |
| 图片分类 | `clip` | 中文 CLIP（ViT-B/16，int8） | 文本 `input_ids` + 图像 `pixel_values 1×3×224×224` | 类别写成描述性的短语比单词准；动态量化会让接近的分数有零点几的波动 |
| 公式识别 | `formula` | TexTeller（ViT 编码器 + 解码器） | **单通道灰度** `1×1×448×448`：裁掉留白、四周补背景色、等比缩到 448×448 以内、右下补 0；均值 0.7931、标准差 0.1738 | 解码器没有 KV 缓存，每生成一个词都要重跑整段前缀；输出后修正花括号配对 |
| 表格识别 | `table` | SLANet-plus + 文字识别 | `1×3×488×488`：BGR、ImageNet 归一化、右下补 0 | 输出结构标记序列与每个单元格的四个角点 |

几条实测得来的经验，改这些模块前先看：

- **TexTeller 必须用完整精度的解码器**。int8 解码器会漏掉整个项（例如把 `e^{-x^2}` 丢掉）；
  编码器量化的影响小一些，但既然要下载，就一起用完整版。输入是灰度图，按 RGB 三通道喂入会报
  「输入通道数不等于卷积核通道数」——这个报错看起来像运行时的图优化问题，其实不是。
- **WD14 的输入是 BGR 且不除以 255**。通道顺序或数值范围搞错不会报错，只会得到似是而非的标签
  （例如纯色图得到 `black_background`），所以有一条纯色图的回归测试。
- **SLANet 的结构标记是 50 类**：48 个表格标记前面加起始标记、后面加结束标记，并用 `<td></td>`
  取代 `<td>`。单元格位置相对 488×488 的画布归一化。模型偶尔会在表格旁边的空白处多认出一个
  单元格，或漏标跨列；`table` 模块按「是否落在有内容的单元格范围内」和「列数是否对得上」做校正。
- **表格里的文字要按单元格裁出来再识别**，位置框贴着边框线，所以裁剪时会裁掉四周的整行 / 整列
  深色线；合并单元格的位置框偏大，用相邻普通单元格的框把它夹紧。检测模型在个别单元格上会漏检，
  漏了就把整块单元格直接交给识别模型（`vision::ocr_line`）。
- **需要文字识别的真实模型测试必须先设置数据目录**（`test_support::init_runtime` 已经做了），
  否则找不到 PP-OCR 模型，会悄悄回落到系统自带的 OCR，结果与应用里不一样。

### 音频（`crates/audio` + `crates/audio-engine`）

```
界面（pages/asr.rs 语音识别、pages/tts.rs 语音合成）
  → audio crate：解码 / 重采样 / 录音 / 播放（symphonia、hound、cpal）
  → audio::engine：按行 JSON 经 stdin / stdout 调用 miaocr-audio-engine 子进程
  → audio-engine：加载模型、推理（官方 sherpa-onnx crate 2.0.4，shared 特性）
```

| 能力 | 模型 | 输入约定 | 备注 |
|---|---|---|---|
| 语音识别 | SenseVoice-small（int8） | 16 kHz 单声道 f32；先 Silero VAD 切句，逐句识别后拼起来 | 语言 auto / zh / en / ja / ko / yue；数字规整（ITN）可关；返回的 `lang` 是 `<|zh|>` 这样的原始标记，要清洗 |
| 语音活动检测 | Silero VAD v4 | 512 点窗 | `VadModelConfig` 的字段**默认全是 0**，阈值、最短静音等都要显式设置 |
| 语音合成 | Kokoro v1.1 多语 | 文本；`sid` 选说话人（共 103 个：3 英语女声、55 中文女声、45 中文男声）；输出 24 kHz | 需要 lexicon-us-en / zh / gb-en、`dict/`（jieba）和数字 / 电话 / 日期 fst；sherpa 2.x 不需要 espeak-ng-data；英语音色读不了中文 |

踩过的坑：

- **VAD 要按小块喂**：检测器对每次 `accept_waveform` 只判断「这一段里有没有语音」，
  整段一次喂进去只会认出最后一小截。引擎固定按 0.16 s（2560 采样）一块喂。
- **句首容易被听错**：段落起点贴着语音起点时，SenseVoice 会把第一个词听错
  （「开饭时间」→「开放时间」）。引擎给每段前后各补 0.12 s 静音，时间戳不变。
- **VAD 给的起点偏晚**：引擎按相邻段落补 0.2 s 头、0.15 s 尾。
- **取消可能比任务先到**：引擎用 `AtomicI64` 记取消目标（−1 无、0 任意、或指定 id），
  任务开始时只清掉针对别的 id 的取消。
- **引擎一次只跑一个请求**：客户端用互斥锁串行化，响应靠 id 对号。
- **`copy_to_vec_interleaved` 是覆盖不是追加**：它把目标向量重设成这一包的大小再拷贝，循环里要先拷进
  临时向量再 `extend_from_slice`，否则解码结果只剩最后一包（`decodes_common_formats` 测试就是这么抓出来的）。
- symphonia 0.6 的 `aac` / `isomp4` 不是默认特性，m4a 要在 `Cargo.toml` 里显式开；裸的 .aac（ADTS）、
  opus、wma 解不了。
- cpal 的 `Stream` 不是 `Send`：录音和播放各占一条专用线程，线程里建流、退出时销毁。

引擎协议（`crates/audio-engine/src/protocol.rs`，一行一个 JSON）：

| 方向 | 内容 |
|---|---|
| 请求 | `{"id":N,"method":<ping\|load_asr\|transcribe\|load_tts\|synthesize\|unload\|cancel>,"target":<要取消的 id>,…}` |
| 响应 | `{"id":N,"ok":true,…}` / `{"id":N,"ok":false,"error":"…"}` / 取消时 `{"id":N,"ok":true,"cancelled":true}` |
| 事件 | `{"event":"progress","id":N,"progress":0..1}` |

`transcribe` 的参数：`model_dir`、`vad_model`、`language`、`itn`、`threads`、`vad`、`sample_rate`（必须是 16000）、
`samples`（base64 编码的小端 f32）；返回 `text`、`lang`、`duration`、`elapsed`、`segments:[{start,end,text}]`。
`synthesize` 的参数：`model_dir`、`sid`、`speed`、`threads`、`text`；返回 `sample_rate`、`samples`、`duration`、`elapsed`。
模型按「目录 + 选项 + 线程数」缓存；主程序关掉 stdin 引擎就自己退出。

本机实测（Release 引擎，4 线程）：识别约 0.05 倍实时（5.6 秒音频解码 0.27 秒，首次加载 1.7 秒）；
合成实时率约 0.7（20 秒音频合成 14 秒，首次加载 3.2 秒）。Debug 引擎慢一倍（加载 11 秒、实时率 1.37），
所以 `build-audio.ps1` 默认构建 Release。想再快可以换成 int8 的 Kokoro 模型（还没做）。

引擎位置（`audio::engine_path()`）：环境变量 `MIAOCR_AUDIO_ENGINE` → exe 旁 → exe 旁的 `audio-engine/`
→ 模型目录里的 `engine/audio/`（由模型管理下载的引擎包）。

### 模型与应用是怎么接起来的

| 层 | 位置 | 职责 |
|---|---|---|
| 模型包 | `modelhub::catalog` | 声明式清单：每个包有哪些文件、多大、SHA-256、从哪些镜像下载 |
| 下载 | `modelhub::Store` | curl 断点续传、逐文件校验、`.part` 校验后原子改名、暂停 / 删除 |
| 推理 | `infer::SessionCache` | 全局 ort 初始化；按路径加载模型，超过内存预算按 LRU 卸载 |
| 应用 | `apps::App` | `run(input, params, progress, cancel) -> Output`；参数由 `ParamSchema` 补全 |
| 音频 | `audio` + `audio-engine` 子进程 | 识别 / 合成 / VAD 跑在 sherpa-onnx 里；解码、重采样、录音、播放留在主程序 |
| 界面 | `ui::pages::tool::ToolPage` | 按 `AppMeta` 生成输入区、参数控件、结果区；图片进去自动排队处理 |
| 界面（音频） | `ui::pages::asr::AsrPage`、`ui::pages::tts::TtsPage` | 参数和模型包同样取自 `AppMeta`；输入是音频文件、麦克风或文字 |
| Agent | `agent::Tool`（规划中） | schema 取自 `AppMeta`，让 LLM 也能调用每个应用 |

### 已登记的模型包

下载顺序是 ModelScope → hf-mirror → huggingface.co（GitHub 上的文件走代理）。
ModelScope 在国内最快，它的文件接口还直接给出每个文件的大小和 SHA-256，
登记新模型时用它核对哈希，不要靠下载一次再算。

| 包 | 内容 | 大小 | 许可证 |
|---|---|---|---|
| `ocr-ppocrv6` | PP-OCRv6 small：检测 + 识别 + 字典 | 约 31 MB | Apache-2.0 |
| `ocr-ppocrv5-mnn` | PP-OCRv5 mobile（MNN，老安装回落用） | 约 21 MB | Apache-2.0 |
| `matting-isnet` | IS-Net 通用版去背景 | 179 MB | Apache-2.0（代码）；作者未单独说明权重的许可证 |
| `matting-u2netp` | U²-Netp 轻量去背景 | 4.6 MB | Apache-2.0（代码）；同上 |
| `superres-realesr` | Real-ESRGAN 通用 ×4 | 4.9 MB | BSD-3-Clause |
| `tagging-wd14` | WD14 Tagger v3（ConvNeXt）+ 标签表 | 395 MB | Apache-2.0 |
| `clip-zh` | 中文 CLIP（ViT-B/16，int8）+ 词表 | 191 MB | MIT |
| `formula-texteller` | TexTeller 编码器 + 解码器 + 词表（完整精度） | 1.25 GB | Apache-2.0 |
| `table-slanet` | SLANet-plus 表格结构模型 | 7.8 MB | Apache-2.0 |
| `engine-audio` | 音频引擎：miaocr-audio-engine.exe + sherpa-onnx / onnxruntime DLL（zip 包，下载后自动解压） | 约 9 MB | Apache-2.0 |
| `asr-sensevoice` | SenseVoice-small（int8）+ tokens | 229 MB | Apache-2.0 |
| `vad-silero` | Silero VAD v4 | 0.6 MB | MIT |
| `tts-kokoro` | Kokoro v1.1 多语：模型、103 个音色、词典、jieba 分词、数字 / 日期 fst | 约 400 MB | Apache-2.0 |

### UI 层用的 gpui-kit 组件

| 用途 | 组件 |
|---|---|
| 外壳 | `TitleBar`（自绘标题栏，`TitleBar::window_options()`）、`Sidebar` + `SidebarGroup/SidebarMenuItem`、`StatusBar` |
| 按钮 / 图标按钮 | `Button` + `IconName`（内置 Lucide 图标，需 `with_assets(AllAssets)`） |
| 分组与卡片 | `GroupBox`、自绘 `card()`（`workbench`） |
| 输入 | `Input` / `InputState`、`Textarea` / `TextareaState`（多行，`TextareaState::new(window, cx)`）、`Slider` / `SliderState`、`Switch`、`Button::dropdown_menu` |
| 自绘 | `canvas`（波形、录音电平条） |
| 勾选项 | `Checkbox` |
| 状态标签 | `Tag`（success / warning / info / danger / secondary） |
| 进度 | `Progress` |
| 空状态 | `Empty` + `EmptyHeader/Media/Title/Description` |
| 长文本滚动 | `ScrollableElement::overflow_y_scrollbar()` |
| 配色 | `ActiveTheme::theme().*`（字段是 `background` / `foreground` / `muted_foreground` / `border` / `primary` / `accent` / `success` / `warning` / `danger` / `group_box`…），不硬编码 rgb |

## 3. 数据流

### 工作台（首页 → 应用页）

```
投放文件 / 粘贴 / 截图（首页或应用页）
  → 后台解码（workbench::decode_images，读 EXIF 方向）
  → 页面 receive_images：每张图入队（ItemProgress::Queued）
  → pump：一次只跑一张 → worker::start(app, item, input, params)
        OcrWorker 型应用交给常驻 OCR 线程（引擎缓存是 thread_local 的，必须固定线程）
        其余应用各起一条线程，模型由 infer::SessionCache 全局共享
  → JobEvent::Progress / Done 经 smol 通道回到界面 → 结果区按 Output 类型展示（文字 / 图片 / 音频）
```

屏幕输入（`capture::screenshot`）：`OcrJob::PickRegion` 让用户框选 → 等蒙层关闭 →
`OcrJob::CaptureRegion` 在工作线程截屏 → 作为一张图片入队。

### 文字识别（`pages/ocr.rs`，有两种用法）

- **屏幕选区（实时）**：`start_select` → 框选 → `begin_poll` 轮询：每轮 `OcrJob::Region`
  截屏 + OCR，间隔随内容活动自适应（变化贴回下限，不变每轮 ×1.5，上限 1260ms）。
- **图片（批量）**：图片入队后逐张 `OcrJob::ImageOcr`，点哪张看哪张的结果。

```
选区拖拽（crates/ui）
  → 点击「选择区域」→ OCR 工作线程进入 pick_region()（GDI 截全虚拟桌面 → 置顶覆盖层）
  → 覆盖层接管输入：未选中区域压暗 55%、选区内保持原亮度实时跟随拖拽，
    附带十字线 / 四角手柄 / 尺寸徽标 / 8× 放大镜（坐标 + 取色）/
    顶部提示胶囊（出现在鼠标所在显示器）
  → 松开 → 虚拟桌面物理坐标 → OcrJob::Region → vision::ocr_region
  → OCR 文本回显（异步 window.spawn + update_entity）
```

选区交互细节（Windows，`crates/ui/src/region_picker.rs`，Snipaste / 系统截图风格）：
- **截图覆盖层**：进入时 GDI 一次 BitBlt 截下整个虚拟桌面（多屏一次到位），做成
  原图 + 55% 压暗图两份 DIB；置顶覆盖窗口（`WS_POPUP + TOPMOST + NOACTIVATE + TOOLWINDOW`）
  接管全桌面：选区外压暗、选区内 punch-through 保持原亮度，拖拽实时跟随。
- **输入捕获**：覆盖层天然独占鼠标事件（消息驱动，底层应用收不到拖拽/右键，
  不会再误选底层文字）；Esc 用 `GetAsyncKeyState` 每 10ms 轮询——覆盖窗口不抢
  键盘焦点，而低级钩子回调超时会被系统静默移除（踩过的坑），不宜装钩子。
- **渲染**：纯 GDI 脏区重绘——dim 铺底擦除旧装饰 → 选区换 bright → 叠加边框 /
  手柄 / 徽标 / 十字线 / 放大镜 → 一次 BitBlt 呈现；`WM_ERASEBKGND` 直接跳过，无闪烁。
- **多屏 / DPI**：窗口即整个虚拟桌面，client 坐标 = 物理坐标 - 虚拟原点，
  天然支持任意显示器、跨屏拖拽与负坐标副屏，无需换算。
- **过小选区**（≤10px）：松开后原地重置，可继续拖拽；单击不会退出选区模式。
- macOS / Linux 仍用全屏截图覆盖窗口（`overlay.rs`，遮罩 / 手柄 / 徽标用 GPUI 画）。

### 语音识别 / 语音合成（`pages/asr.rs`、`pages/tts.rs`）

```
语音识别：文件拖入 / 选择文件 / 麦克风录音
  → 条目入队（文件在轮到它时才解码：解码和识别在同一个线程里，先回 Decoded 事件画波形）
  → pump：一次一条，线程里 audio::transcribe（重采样到 16 kHz → 引擎子进程：VAD 切句 + 逐句识别）
  → AsrEvent::Progress / Done 经 smol 通道回到界面
  → 结果：波形 + 播放原音 + 文字（纯文本 / 时间戳 / SRT 三种视图）+ 复制 / 保存 TXT / 保存 SRT
取消：audio::Cancel（Arc<AtomicBool>），线程在解码循环和引擎进度回调里检查。

语音合成：文字框 + 音色 + 语速
  → 线程里 audio::synthesize（引擎子进程，按句推进度）→ Pcm（24 kHz）
  → 自动播放（cpal 输出流）+ 波形 + 保存 WAV；「试听音色」用当前音色朗读一句话，不替换结果
```

引擎和模型没就绪时，页面顶上给出提示条和下载按钮；下载完成后自动开始排队的条目。

### 「问 AI」——UI 暂时下线（2026-11）

后端链路整体保留在 `crates/{agent, llm, tools}` 与 `ui/agent_bridge.rs`（标记 `allow(dead_code)`），
配置读写已迁到 `ui/settings.rs`。恢复界面 + 把应用注册成 Agent 工具在后续里程碑。

关键点：
- **模型可见 ⟺ 可追溯**：工具 schema 与系统提示词「工具指导 section」由 `ToolRegistry::add_to_prompt` 同源生成。
- **fail loud**：变量插值未知/无值/畸形一律报错，绝不静默产出残缺提示词。
- **异步**：OCR / 推理 / LLM 在后台线程执行，结果经 `smol::channel` 或 `window.spawn` 回到界面。

## 4. 系统提示词设计（借鉴 DeepSeek Harness）

- **Order 分带**：`-100` 身份 / `0` persona / `100+` 工具指导 / `200+` 模式。
- **严格变量插值**：`{{model}}`/`{{cwd}}` 等，`VARIABLE_NAME` 约束 `[a-z][a-z0-9_]*`。
- **动态上下文快照**：`render_context_snapshot` 输出 `Current runtime context...` 开头句，作为 user-role 快照与 system 分离，可抑制。
- **complete section**：标记 `complete` 的 section 成为完整提示词，抑制其余。

## 5. 工具集（crates/tools，10 个）

`ocr_read`、`clipboard_read`、`clipboard_write`、`screenshot`、`file_read`、`file_write`、`mouse_click`、`keyboard_type`、`scroll`、`web_fetch`。

- 屏幕操作（`mouse_click`/`keyboard_type`/`scroll`）用 `enigo 0.5`。
- 剪贴板用 `arboard 3`。
- 截图/OCR/下载复用 `vision` 与系统 `curl`。

## 6. 构建与运行

```powershell
.\scripts\build.ps1                                  # 推荐：自动载入 MSVC 环境 + 处理临时目录
.\scripts\build.ps1 -Check                           # 仅类型检查（产物和 build 不通用，会把 MNN 从头再编一遍，一般别用）
.\scripts\build.ps1 -Test -Extra modelhub,infer,apps,vision   # 单测
.\scripts\build-audio.ps1                           # 音频引擎（独立 crate，默认 Release，放到 target\debug；首次会下载 sherpa-onnx 预编译库）
.\scripts\package.ps1                                # 发布打包

# 等价手动命令
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
cargo build -p miaocr-ui
cargo run -p miaocr-ui

# 调试开关：
#   --page <id>   直接打开某一页：home / models / settings 或某个应用的 id（ocr、matting、
#                 superres、tagging、classify、formula、table、asr、tts），配合截图逐页检查
#   --open <文件> 启动后把文件交给能处理它的页面（图片 → 文字识别，音频 → 语音识别，.txt / .md → 语音合成；可重复）
#   --probe       启动 1 秒后进入选区，结束即退出，用来单独验证选区覆盖层
```

需要真实模型的测试默认跳过。设置 `MIAOCR_TEST_MODELS=1` 并指定素材后才会跑：

```powershell
$env:MIAOCR_TEST_MODELS = "1"
$env:MIAOCR_TEST_IMAGE = "<一张照片>"       # 去背景、超分、打标、图片分类
$env:MIAOCR_TEST_OUT = "<输出目录>"
$env:MIAOCR_TEST_FORMULA = "<公式截图>"; $env:MIAOCR_TEST_FORMULA_EXPECT = "<参考 LaTeX>"
$env:MIAOCR_TEST_TABLE = "<表格截图>";   $env:MIAOCR_TEST_TABLE_EXPECT = "<制表符分隔的文本>"
.\scripts\build.ps1 -Test -Extra modelhub,infer,apps,vision
```

需要真实音频引擎和模型的测试同样默认跳过：

```powershell
$env:MIAOCR_TEST_AUDIO = "1"
$env:MIAOCR_AUDIO_ENGINE = "<miaocr-audio-engine.exe 的路径>"     # 默认用 target/debug 旁边的
$env:MIAOCR_TEST_AUDIO_WAV = "<一段 wav>"; $env:MIAOCR_TEST_AUDIO_EXPECT = "<应包含的文字>"
$env:MIAOCR_TEST_AUDIO_DIR = "<放着 zh.mp3 / zh.flac / zh.ogg / zh.m4a 的目录>"   # 可选：多格式解码
.\scripts\build.ps1 -Test -Extra audio -Only
```

只跑某一个：`cargo test -p vision --lib recognizes_a_table -- --nocapture`（要先 call `vcvars64.bat`）。
带 `EXPECT` 的变量给了就逐字核对结果，不给只打印。

> 首次编译会从源码编译 MNN（`ocr-rs`），加上 gpui-kit 全量依赖约 15 分钟；之后增量秒级。
> 改动依赖特性或换 cargo 子命令（build / check / test）可能触发 MNN 重编，尽量把改动攒一批再编。

### 构建相关的硬性约束

1. **必须 call `vcvars64.bat`**：bindgen 找不到 `stddef.h`。
2. **依赖关掉调试信息**：根 `Cargo.toml` 里 `[profile.dev.package."*"] debug = false`。
   `cc` crate 传 `-Z7` 会在本机 MSVC 14.44 触发
   `error D8050: 未能将命令行放入调试记录中`。
3. **`TMP`/`TEMP` 指向工作区**：受限进程环境里 build-script 子进程对系统 TEMP
   无写权限，会表现为 `D8050` / `nmake: U1054`。`scripts/build.ps1` 已处理。
4. **ort 只能有一份**：ONNX Runtime 静态链接进 `miaocr.exe`，所有 ort 依赖钉在 `=2.0.0-rc.12`；
   不开 `copy-dylibs`（见 `AGENTS.md`），`DirectML.dll` 由脚本放到 exe 旁。
5. **产物完整性标签**：沙箱里构建的 exe 带 Low 完整性标签会导致运行时写文件失败，
   `build.ps1` / `package.ps1` 会自动修复。

数据目录是 `~/.miaocr/`：`settings.json`（界面与引擎设置）、`agent_config.json`（问 AI）、
`models/`（模型包，含 `engine/audio/` 下的音频引擎）、`run.log` / `panic.log`。

## 7. 状态与剩余

| 项 | 状态 |
|---|---|
| gpui-kit 0.13（gpui-pre 0.3.16 + gpui-component 0.13）| ✅ |
| `modelhub`：清单、下载（续传 / 校验 / 镜像）、状态仓库 | ✅ 已登记 13 个包：9 个视觉模型包 + 音频引擎包（zip，自动解压）+ SenseVoice / Silero VAD / Kokoro |
| `infer`：ort 初始化、SessionCache（LRU）、张量 / 图像工具 | ✅ CPU 路径；GPU（DirectML）待验证 |
| `apps`：注册表、`AppMeta` / `ParamSchema` / `Input` / `Output` | ✅ 9 个应用：文字识别、图片去背景、图像超分、图片打标、图片分类、公式识别、表格识别、语音识别、语音合成 |
| UI：侧栏工作台、首页、文字识别页、语音识别页、语音合成页、通用工具页、模型管理、设置、状态条 | ✅ 通用工具页已承载 6 个视觉应用（下拉选项变化会按新参数重新处理） |
| vision（8 引擎 + 检测 + 安装；PP-OCRv6 small，v5 自动回落）| ✅ 模型下载已改走 modelhub；新增 `ocr_line`（只识别不检测） |
| 视觉模型 `vision/src/models` | ✅ 去背景（IS-Net、U²-Netp）、超分（Real-ESRGAN ×4）、打标（WD14 v3）、图片分类（中文 CLIP）、公式识别（TexTeller）、表格识别（SLANet-plus + PP-OCR），均在真实模型与界面上验证 |
| 图片描述 | ⏸ 首版不纳入：能在 CPU 上流畅运行的小模型（ViT-GPT2、BLIP 等）只输出英文描述，效果一般；图片理解留到接入多模态大模型的「问 AI」 |
| agent（提示词组装 + 循环 + 工具调用 + 真实参数 schema）| ✅ |
| Windows 原生选区（截图覆盖层 + 压暗 + 十字线 + 放大镜，多屏）| ✅ |
| 单元测试（agent 20 + tools 5 + ui 13 + infer 12 + modelhub 9 + apps 10 + vision 48 + audio 19，另有 4 个音频集成测试（需真实引擎）和 1 个冒烟测试，另有 1 个冒烟测试）| ✅ |
| 音频引擎 `audio-engine`（sherpa-onnx 2.0.4 子进程，行式 JSON 协议） | ✅ 命令行与协议两种用法；转写、合成、VAD、取消都已验证 |
| `audio` crate（引擎客户端、解码、重采样、WAV、录音、播放） | ✅ cpal 录音 / 播放在各自线程；集成测试需真实引擎（默认跳过） |
| 语音识别页 / 语音合成页 | ✅ 文件与录音转写（时间戳、TXT / SRT 导出）、音色与语速、试听、保存 WAV |
| 流式识别（Zipformer，给实时字幕用） | ⏳ 模型包待登记，放到组合应用一起做 |
| 组合应用、问 AI 界面恢复 + 应用注册成 Agent 工具、托盘与全局快捷键 | ⏳ |
| macOS / Linux 选区 | ⏳ 仍用全屏截图覆盖窗口 |
| 百度云端 OCR 真机调用 | ⏳ 需消耗额度，仅验证参数透传 |
