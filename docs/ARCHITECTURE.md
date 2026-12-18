# miaocr 架构说明

> 本文描述当前架构与各里程碑状态。Agent 部分的方案见 `docs/agent-refactor-plan.md`，
> 系统提示词规格见 `docs/system-prompt.md`，构建与编码约定见 `AGENTS.md`，命令行的用法见 `docs/cli.md`。

## 1. 概览

喵Agent 是一个**本地小模型工具箱**：每种本地模型能力（文字识别、去背景、超分、语音……）
在应用注册表里登记为一个「应用」，界面、命令行和 Agent 工具都由注册表自动生成。产品从
「实时屏幕选区 OCR」起步，长期方向是「OCR 为眼睛、LLM 为大脑、工具为手」的屏幕智能助手。

四条设计原则：

- **注册表是唯一来源**：`crates/apps` 里的 `AppMeta` 描述一个应用能做什么、依赖哪些模型包、
  有哪些参数。侧栏、工具页、参数表单、命令行子命令、Agent 工具的 JSON Schema 全部由它生成，杜绝漂移。
- **模型按需下载**：所有模型文件登记在 `crates/modelhub` 的清单里（路径、大小、SHA-256、镜像），
  首次使用才下载，校验通过才算就绪。
- **界面不阻塞**：截屏、推理、同步 HTTP 全部在后台线程；界面线程只渲染与调度。
- **agent 只走命令行**：问 AI 的工具和任何别的 agent、脚本都用 `miaocr-cli` 调本地能力——同一条路径、
  同一套参数、同一份 JSON。要改「agent 能做什么、参数怎么给」，改注册表或 `crates/cli`，不在别处另写一套。
  各工具页仍然在进程内直接调 `App::run`（要进度、能取消、结果直接拿在手里）。

界面基于 **gpui-kit 1.0（官方 gpui 0.3.0 + gpui-component 1.0 + gpui-base 1.0）**；2026-12-18 从 0.13 升上来，
代码没有改动，新旧构建的页面截图逐像素一致。debug 构建带着 `gpui_kit::driver`（按元素驱动窗口做界面验证），正式包不带。
系统提示词组装借鉴 **DeepSeek Harness**：有序分片（order 分带）、严格变量插值（fail loud）、
动态上下文分离、工具 schema 与指导同源。

## 2. Workspace 结构

```
miaocr/                    (workspace root，虚拟 manifest，无根包)
├── crates/modelhub        模型包：清单 catalog + 下载管理 + 状态仓库 Store（无 UI 依赖）
├── crates/infer           推理底座：ort 初始化、SessionCache（LRU）、张量 / 图像工具
├── crates/apps            应用注册表：AppMeta + App::run + Input / Output / Progress / CancelToken
│   ├── src/{ocr,matting,superres,tagging,clip,formula,table,asr,tts}.rs   基础工具，一个文件一个应用
│   └── src/translate.rs    截图翻译朗读（OCR → 大模型翻译 → 语音合成，三步各是一个函数）
│       src/idphoto.rs      证件照（抠图 → 按人像位置裁切 → 换底色 → 排到相纸）
│       src/caption.rs      实时字幕（只登记元信息和字幕导出；它要持续听麦克风，工作在界面页里做）
├── crates/vision          眼睛：7 引擎 OCR + 检测 + 安装 + 屏幕截图 + 视觉模型（对 UI 框架零依赖）
│   ├── src/{lib,preprocess,tesseract,json_engine,engines,native,region,detect,install}.rs
│   └── src/models/        跑在 ort 上的视觉模型：matting 去背景、superres 超分、tagging 打标、
│                          clip 图片分类、formula 公式识别、table 表格识别
├── crates/audio            耳朵和嘴：PCM、解码（wav / mp3 / flac / ogg / m4a）、重采样、录音与播放（cpal），
│   │                      以及对音频引擎子进程的客户端（engine.rs）；对 UI 框架零依赖
│   ├── src/stream.rs      流式识别客户端 LiveRecognizer（stream_open / push / close）
│   └── tests/engine.rs    需要真实引擎和模型的集成测试（默认跳过）
├── crates/audio-engine   音频引擎子进程 miaocr-audio-engine：官方 sherpa-onnx crate 的薄封装。
│                          不在 workspace 里（自带 Cargo.lock），用 scripts/build-audio.ps1 单独构建
│   └── src/live.rs        流式识别会话：VAD + 端点检测一起断句，给实时字幕用
├── crates/tools           手：Agent 工具（复用 vision + 系统原语）
│   └── src/app_tools.rs   把应用注册表里的每个应用包装成 app_<id> 工具（schema 取自 AppMeta）；
│                          执行时不跑模型，而是当 miaocr-cli 的客户端：拼参数、起子进程、读 JSON
├── crates/agent           脑：系统提示词组装 + Agent 循环 + 工具注册表/守卫；工具结果 = 文字 + 产物（Artifact）
├── crates/llm             模型接缝：OpenAI/DeepSeek 兼容 + function calling + Mock
├── crates/cli             命令行 miaocr-cli（库 miaocr_cli + 可执行程序）：所有 agent 调本地能力的入口
│   ├── src/protocol.rs    --json 时 stdout 上的那个对象、list --json 的能力清单（问 AI 的工具按同一份结构读）
│   ├── src/args.rs        参数 ↔ 调用描述（Invocation / Global），两边共用；子命令和开关由 AppMeta 生成
│   ├── src/runner.rs      初始化运行时、调 App::run、把产出存成文件
│   ├── src/paths.rs       数据目录的布局（logs / sessions / output / tmp 各在哪）、本地时间、产出文件怎么起名；界面也用它
│   ├── src/client.rs      起子进程读结果（问 AI 的工具用这一块），能中止
│   └── src/main.rs        薄薄的一层：解析 → 执行 → 输出
├── crates/ui              界面（图形程序，crate 名 miaocr-ui，产物 miaocr.exe）
│   ├── main.rs            启动：日志钩子、旧配置迁移、清临时目录、运行时初始化、开窗、启动参数
│   ├── app.rs             根视图 AppShell：标题栏 + 通栏侧栏（底部品牌区）+ 路由
│   ├── pages/{ocr,asr,tts,tool}.rs  文字识别 / 语音识别 / 语音合成专页，其余应用共用通用工作台
│   ├── pages/chat.rs      首页：「问 AI」对话页，工具产出的语音、图片直接摆在对话里；pages/compose/{translate,live}.rs  截图翻译朗读 / 实时字幕
│   ├── session.rs         会话记录：一个会话一个 JSONL（sessions/<会话id>.jsonl），只管读写，不认识界面
│   ├── assets_page.rs     资产库：递归扫 output/，列表 + 预览（音频能放、图片能看、文档显示开头）
│   ├── agent_bridge.rs    问 AI 的界面桥：系统提示词快照、一轮对话的执行与事件（TurnObserver）
│   ├── models_page.rs    模型管理
│   ├── settings_page.rs  设置弹窗（标题栏的设置图标打开；Dialog + 组件的 Settings）
│   ├── {worker,ocr_worker}.rs  通用后台执行 / 常驻 OCR 线程
│   ├── {capture,region_picker,overlay}.rs  框选与截屏
│   ├── {tray,popup}.rs    托盘图标 + 全局快捷键（独立线程）、截图识别结果浮窗（独立窗口）
│   └── workbench/         页面共用小部件（media.rs 是对话里的音频卡、图片卡、文件卡；audio.rs 里有首页和资产库共用的播放器）
├── 3rd_party/{ocr-rs,oar-ocr}   内置 MNN / ONNX 推理引擎（第三方源码）
├── docs/                  方案 + 系统提示词 + 命令行用法 + 本文件
└── scripts/               构建 / 打包脚本
```

依赖方向（单向、无环）：

```
ui ──► apps ──► vision ──► modelhub
 │       │  \
 │       │   └──────► audio ──► modelhub    （audio 运行时拉起 audio-engine 子进程）
 │       └──────► llm                       （截图翻译朗读要调大模型）
 ├──► infer、modelhub、vision、audio
 └──► tools ──► agent ──► llm      （tools ──► vision、miaocr-cli）

miaocr-cli ──► apps、vision、audio、modelhub、infer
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
| 流式识别 | 中英双语 Zipformer（int8 编码器 + 连接器，浮点解码器） | 16 kHz 单声道 f32，一小块一小块喂；每块返回「说到目前为止的字」和断句时的最终结果 | 只支持中英文，不带标点，比离线的 SenseVoice 弱一点（同一句话「开饭时间」它听成「开放时间」）；断句靠 VAD 和识别器自带的端点检测（停顿 0.8 s）谁先到按谁 |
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
- **流式识别的两个断句信号会错位**：识别器的端点检测有时比 VAD 先断句（停顿里有呼吸声时 VAD 不认），
  VAD 随后交出来的语音段是从上一句里开始的。引擎记着上次断句的位置，起点早于它的段不能算作新一句的起点，
  否则后一句的时间戳会错到前一句头上。断句后 VAD 又立刻交出一个空段时不要发空句子。
- **流式识别在噪声里会「幻听」**：VAD 没听到语音时识别器攒下的字一律丢弃；2.5 秒没人说话就把识别器复位。
- **流式识别要小块喂**：界面每攒 0.2 s 送一次，并按 0.16 s 切开（和 VAD 的块一致）；模型加载期间攒下的
  声音也是这样一块块补送，时间戳才准。麦克风是 44.1k / 48k 时用 `ChunkResampler` 边收边重采样
  （结果和整段一次算的一样，有测试）。

引擎协议（`crates/audio-engine/src/protocol.rs`，一行一个 JSON）：

| 方向 | 内容 |
|---|---|
| 请求 | `{"id":N,"method":<ping\|load_asr\|transcribe\|load_tts\|synthesize\|unload\|cancel>,"target":<要取消的 id>,…}` |
| 流式 | `{"method":"stream_open","model_dir":…,"vad_model":…,"threads":N}` 新建一路；`{"method":"stream_push","samples":"<base64 f32>"}` 喂一块 16 kHz 采样；`{"method":"stream_close"}` 收尾 |
| 响应 | `{"id":N,"ok":true,…}` / `{"id":N,"ok":false,"error":"…"}` / 取消时 `{"id":N,"ok":true,"cancelled":true}` |
| 事件 | `{"event":"progress","id":N,"progress":0..1}` |

`transcribe` 的参数：`model_dir`、`vad_model`、`language`、`itn`、`threads`、`vad`、`sample_rate`（必须是 16000）、
`samples`（base64 编码的小端 f32）；返回 `text`、`lang`、`duration`、`elapsed`、`segments:[{start,end,text}]`。
`synthesize` 的参数：`model_dir`、`sid`、`speed`、`threads`、`text`；返回 `sample_rate`、`samples`、`duration`、`elapsed`。
`stream_push` / `stream_close` 返回 `partial`（当前这句说到目前为止的字）、`final`（断句时的最终文字，否则 null）、
`start` / `end`（秒，从打开这一路算起）。同一时间只有一路流，再 `stream_open` 就换掉前一路；`unload` 也会把它清掉。
模型按「目录 + 选项 + 线程数」缓存；主程序关掉 stdin 引擎就自己退出。

流式识别本机实测（Release 引擎，2 线程）：int8 模型加载 1.7 秒，实时率约 0.07（5.6 秒音频识别 0.4 秒）。
命令行单测：`miaocr-audio-engine stream <zipformer 目录> <silero_vad.onnx> <16 kHz 的 wav> [--threads N]`。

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
| 界面（组合应用） | `ui::pages::compose::translate::TranslatePage`、`compose::live::LiveCaptionPage` | 按步骤显示中间结果（识别 → 翻译 → 朗读）；实时字幕页自己管录音和流式识别线程 |
| 命令行 | `miaocr-cli`（`crates/cli`） | 每个能一次跑完的应用是一个子命令，开关由 `AppMeta` 生成；`--json` 时 stdout 永远是一个对象（文字 + 产出文件），失败带 `code`；`list --json` 是给 agent 读的能力清单 |
| Agent | `tools::AppToolAdapter`（`app_<id>`） | schema 取自 `AppMeta`；先在本地校验输入，再去调 `miaocr-cli`（同目录的 `miaocr-cli.exe`），把 JSON 里的文件变成对话里的卡片 |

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
| `asr-zipformer` | 流式中英识别 Zipformer：int8 编码器、浮点解码器、int8 连接器、tokens | 199 MB | Apache-2.0 |
| `tts-kokoro` | Kokoro v1.1 多语：模型、103 个音色、词典、jieba 分词、数字 / 日期 fst | 约 400 MB | Apache-2.0 |

### UI 层用的 gpui-kit 组件

| 用途 | 组件 |
|---|---|
| 外壳 | `TitleBar`（自绘标题栏，`TitleBar::window_options()`）、`Sidebar` + `SidebarGroup/SidebarMenuItem`、`Sidebar::footer`（底部品牌区） |
| 按钮 / 图标按钮 | `Button` + `IconName`（内置 Lucide 图标，需 `with_assets(AllAssets)`）；分段按钮用 `ToggleGroup::new(..).segmented().single()` + `Toggle`（设置里的主题选择） |
| 分组与卡片 | `GroupBox`、自绘 `card()`（`workbench`） |
| 输入 | `Input` / `InputState`、`Textarea` / `TextareaState`（多行，`TextareaState::new(window, cx)`）、`Slider` / `SliderState`、`Switch`、`Button::dropdown_menu` |
| 自绘 | `canvas`（波形、录音电平条） |
| 页头 | 自绘 `page_header`（`workbench`）：左边标题 + 说明（弹性基准 300px、可增长），右边操作区不收缩。放不下时说明先折行，再放不下右边整块换到下一行靠右。gpui 没有 auto margin，靠「左边可增长 + `justify_end`」实现 |
| 勾选项 | `Checkbox` |
| 对话 | `Message` + `MessageAlignment`、`Bubble`（`BubbleVariant`：Filled / Secondary / Muted / Outline…） |
| 多行输入 | `TextareaState::new(window, cx)`：`submit_on_enter(true)` 后回车只发 `InputEvent::PressEnter { shift, .. }` |
| 独立小窗口 | `WindowKind::PopUp`（无边框）+ `track_focus` + `on_key_down`（结果浮窗按 Esc 关闭） |
| 状态标签 | `Tag`（success / warning / info / danger / secondary） |
| 进度 | `Progress` |
| 空状态 | `Empty` + `EmptyHeader/Media/Title/Description` |
| 设置弹窗 | `WindowExt::open_dialog(cx, \|dialog, window, cx\| dialog.title(..).w(..).child(..))` + `setting::{Settings, SettingPage, SettingGroup, SettingItem, SettingField}`（左侧可搜索的导航 + 右侧分组设置项）。弹窗挂在窗口的组件根节点上，不能在 `open_window` 的构建闭包里开；`Settings` 的根节点是 `size_full()`，外层要给定高度。坑见 `AGENTS.md` |
| 长文本滚动 | `ScrollableElement::overflow_y_scrollbar()`（只展示、不用程序滚动时够用）；要自己控制滚动位置的（首页的消息列表）照它的结构搭：`div().overflow_y_scroll().track_scroll(&自己的句柄)` + `Scrollbar::new(&句柄)`，原因见 `AGENTS.md` |
| 配色 | `ActiveTheme::theme().*`（字段是 `background` / `foreground` / `muted_foreground` / `border` / `primary` / `accent` / `success` / `warning` / `danger` / `group_box`…），不硬编码 rgb |

## 3. 数据流

### 工作台（对话首页 → 应用页）

```
投放文件 / 粘贴 / 截图（应用页；拖到首页的对话页上会作为那条消息的附件，见下面「问 AI」）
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

### 实时字幕（`pages/compose/live.rs`）

```
点「开始聆听」→ 后台打开麦克风（Recorder）
  → 这页自己的线程：打开流式识别（引擎 stream_open，第一次 1～2 秒）
  → 每 60 ms 取新录音 → ChunkResampler 重采样到 16 kHz → 攒够 0.2 s 就按 0.16 s 一块 stream_push
  → CaptionEvent（中间结果 / 一句话 / 电平）经 std mpsc 回到界面，页面每 60 ms 轮询
  → 字幕区一句一行（时间 + 文字），最后一条是说到目前为止的字；复制、导出 TXT / SRT
停止：共享的 AtomicBool；线程把剩下的声音送完、stream_close 拿到最后半句再退出，麦克风随 Recorder 一起放开。
```

调试：`MIAOCR_LIVE_WAV=<音频文件>` 时不动麦克风，把文件按实时速度回放给识别线程。

### 截图翻译朗读（`pages/compose/translate.rs`）

三步各自可以重做：换了目标语言从第一步重来，换了音色只重做第三步。三个步骤函数在 `apps::translate`
（`recognize` / `translate` / `speak`），`App::run` 把它们串起来给 Agent 工具用。
大模型接口配置由界面用 `apps::set_llm_config` 写进去（启动时和设置改动后各同步一次）；
接口地址以 `mock://` 开头是不联网的模拟接口（`MIAOCR_LLM_MOCK=1`），模拟翻译只在原文前加一行说明。

### 「问 AI」（`pages/chat.rs` + `agent_bridge.rs`）

```
输入框（Enter 发送，Shift+Enter 换行）
  → 线程里 agent_bridge::chat_turn：系统提示词 = 人设 + 工具列表 + 当前运行环境（引擎、模型、时间）
  → Agent 循环（agent::run_turn_observed）：每调一个工具、每拿到一个结果都通过 TurnObserver 发事件
  → ChatEvent::ToolCall / ToolResult / Finished 经 smol 通道回到界面
  → 助手回复按 Markdown 排版（文字先经 reply_text::for_display 整理公式的写法；`$…$`、`$$…$$` 里的公式由 math.rs 的
    两个 Markdown 插件用 RaTeX 排版、输出自带字形的 SVG 当图片显示，排不出来的原样显示源码）；
    工具行下面是产出的卡片（音频能放、图片能看，点一下图片是沉浸式预览：遮罩盖住整个窗口，
    图在正中，操作浮在底下居中，滚轮缩放、拖动平移；
    鼠标停在卡片上时，卡片外侧出现「打开所在文件夹」，不再用系统的程序打开）
停止：cancel 标志，观察者在每次请求和每个工具前检查；正在跑的命令行子进程当场结束（tools::abort_app_tool）；
      旧一轮的迟到事件按轮次编号丢弃。
```

工具：原来的 10 个 + 应用注册表里每个能「一次输入一次输出」的应用（`app_ocr`、`app_matting`、`app_tts`、
`app_snap_translate`…；要持续听麦克风的实时字幕不算）。应用工具不在进程里跑模型，而是 `miaocr-cli` 的客户端：

```
模型填结构化参数 → AppToolAdapter 校验输入（路径存在、区域是四个正整数）
  → miaocr_cli::args 拼出同一条命令行 → miaocr_cli::client 起子进程（CREATE_NO_WINDOW，读 JSON）
  → 文字回给模型（超过 4000 字截断）+ 文件变成 Artifact（图片 / 音频）→ 对话里画成卡片
```

- `Tool::run_output` 返回 `ToolOutput { text, artifacts }`：进对话历史的只有 `text`，产物只给界面。
  产物已经在对话里直接展示给用户，提示词里要求模型不要在回复里贴文件路径；用户要「朗读 / 背 / 念」时，
  模型先给文字、再调 `app_tts`。
- 命令行程序按「和喵Agent同目录的 `miaocr-cli.exe`」找（环境变量 `MIAOCR_CLI` 可以指到别处，留给测试）；
  找不到就明确报错，不悄悄退回进程内。
- 产出不用界面指定目录：命令行程序自己放进数据目录下当天的 `output/<日期>/`，文件名以当前的会话 id 开头
  （`tools::set_session` → `--session`，见下面「数据目录」）。
- 每一轮都记进会话文件（`session.rs`）：发第一句话时才建 `sessions/<会话id>.jsonl`（会话 id 是会话开始的时刻），
  之后每条消息、每次工具调用和结果、每轮新加进模型历史的消息各记一行，写完就 flush。「新对话」收掉当前文件，
  下一句再开新的。启动时读回最新的一个会话，把记录重放成消息列表、把历史接上，然后接着写进同一个文件
  （所以恢复之后工具产出的文件名还是同一个会话 id）；文件已经不在的产出不带回来，程序中途被关掉的那一轮
  补一句「没有答完」，没等到结果的工具图标是禁止符。会话文件不清理，也没有列表界面。
- 附件（截图 / 选区 / 图片 / 文件，2026-12-17 加的）：输入框上的「截图」「选区」「附件」三个按钮，拖进首页的文件、
  在输入框里粘贴的图片和文件也都作为附件。交给模型的是文字——`user_prompt` 在问题后面排一份 `[附件]` 清单：
  图片 = 文件路径 + 本机 OCR 识别出的文字（`OcrJob::ImageOcr`，引擎用设置里选的；每张最多 6000 字），
  音频 = 路径 + 提示用 `app_asr`，文本类文件 = 路径 + 内容（最多 2 万字），其它文件 = 文件名、大小和路径；
  绑定了选区时再加一段 `[选区]`：坐标、发送这一刻的画面（存成图片）和识别文字，运行时快照里也带着坐标，
  模型随时可以用 `ocr_read` 再读。原图直接发给模型这次没做（`ChatMessage` 的内容还是纯文字）。
  「截图」「选区」都先收起主窗口、再让用户框选一块区域（`capture::pick_region_hidden`，用 `win_top::hide`），
  截完由页面调 `AppShell::reveal` 恢复，这样才截得到被窗口挡住的内容。两者的差别：「截图」截一次，图作为这条消息的附件；
  选区是绑定的：直到用户点 × 去掉，每发一条消息都重新截一次。
  附件文件先暂存在 `tmp/`，发送时挪进 `attachments/<会话id>/`（选区的画面直接存进去）；`user` 记录里带着附件，
  重启后消息下面的卡片靠它恢复。模拟接口会把附件说明原样附在回复里（`attachment_excerpt`），方便核对。
- 代价：每次调用多出「起进程 + 加载模型」的时间（语音合成约 3.8 秒，几乎全在加载 390 MB 的 Kokoro 模型；
  OCR 一张图 0.5 秒）。好处：原生模型代码出问题只废掉这一次调用，不会带崩界面；子进程能杀，「停止」第一次
  真正能打断正在跑的工具。以后嫌慢，加一个常驻服务让 `miaocr-cli` 自动连过去，调用方式不变。

### 快捷捕获：托盘 → 全局快捷键 → 结果浮窗

```
tray.rs：独立线程里一个看不见的窗口，Shell_NotifyIconW 放图标、RegisterHotKey 注册快捷键
  → 左键点图标 / 菜单「显示主窗口」/ 菜单「截图识别」/ 快捷键 / 菜单「退出」
  → 写进全局动作队列；AppShell 每 300 ms 轮询取走
  → 显示：win_top::refresh_hover（补悬停状态）→ window.refresh → win_top::cloak（先不让 DWM 合成）
    → win_top::unhide → window.activate_window() → 下一帧提交后 win_top::cloak 撤销
  → 截图识别：OcrPage::start_snip → 框选 → OcrJob::Region 识别一次 → popup::show
  → 退出：tray::stop() + cx.shutdown() + cx.quit()
```

- 点标题栏的关闭走 `window.on_window_should_close`：设置里「关闭窗口时缩到托盘」开着且托盘在，就用 `win_top::hide`
  （Win32 `ShowWindow(SW_HIDE)`）把窗口藏起来——屏幕上和任务栏上都不留——并发一个气泡提示；否则真的关。
  gpui 在 Windows 上只有最小化（任务栏上还占着一个位置，`App::hide()` 是空实现），没有隐藏窗口的接口。
  显示回来时接着 `win_top::refresh_hover`：按鼠标的真实位置给 gpui 补派发一次鼠标移动。gpui 给每个元素
  缓存的「鼠标是否悬停」只在鼠标移动事件里更新，窗口藏着的时候一个都收不到；不补的话，点关闭按钮藏窗口
  （鼠标正停在按钮上）再恢复，第一帧里关闭按钮按悬停色（近白）画图标、却没有悬停背景，X 在浅色标题栏上看不见，
  要等鼠标动一下才回来。
  显示之前还要先 `win_top::cloak`（DWM 的 `DWMWA_CLOAK`）：交换链里留着藏之前的最后一帧，窗口一显示 DWM 先把它
  合成出来——红色的关闭按钮闪一下，下一帧才换掉。cloak 让窗口照常绘制、能激活，只是不合成到屏幕；等新的一帧
  提交了（两次 `on_next_frame`）再撤掉，屏幕上出现的第一帧就是新的。回调必须在显示之后注册，原因见 `AGENTS.md`。
  托盘和快捷键的线程与界面线程之间只有「共享状态 + 轮询」。
  托盘和这一整套「藏起来 / 显示回来」都是自研的过渡实现：gpui-kit、gpui-component 目前都没有这些能力。
  以后组件提供了就换成组件，把 `tray.rs` / `win_top.rs` 里对应的部分删掉，在那之前不在自研实现上加新功能。
- 结果浮窗（`popup.rs`）是独立的 `WindowKind::PopUp` 窗口：贴着选区放（下面放不下放上面），同一时间只留一个；
  复制、Esc 关闭。选区坐标是物理像素，窗口位置要逻辑像素，
  中间按 `platform::monitor_of` 查到的显示器缩放换算。
- 快捷键在设置弹窗「通用」页的「快捷键」分组里下拉选（默认 Ctrl+Shift+Q；QQ 的 Ctrl+Alt+A、微信的 Alt+A、Snipaste 的 F1 这些常见的都避开），
  被别的程序占用时弹一条浮出的通知（右上角，5 秒后自动消失；`AppShell::toast_error`）。

关键点：
- **模型可见 ⟺ 可追溯**：工具 schema 与系统提示词「工具指导 section」由 `ToolRegistry::add_to_prompt` 同源生成。
- **fail loud**：变量插值未知/无值/畸形一律报错，绝不静默产出残缺提示词。
- **异步**：OCR / 推理 / LLM 在后台线程执行，结果经 `smol::channel` 或 `window.spawn` 回到界面。

## 4. 系统提示词设计（借鉴 DeepSeek Harness）

- **Order 分带**：`-100` 身份 / `0` persona / `100+` 工具指导 / `200+` 模式。
- **严格变量插值**：`{{model}}`/`{{cwd}}` 等，`VARIABLE_NAME` 约束 `[a-z][a-z0-9_]*`。
- **动态上下文快照**：`render_context_snapshot` 输出 `Current runtime context...` 开头句，作为 user-role 快照与 system 分离，可抑制。
- **complete section**：标记 `complete` 的 section 成为完整提示词，抑制其余。

## 5. 工具集（crates/tools，10 个通用工具 + 每个应用一个）

`ocr_read`、`clipboard_read`、`clipboard_write`、`screenshot`、`file_read`、`file_write`、`mouse_click`、`keyboard_type`、`scroll`、`web_fetch`。

- 屏幕操作（`mouse_click`/`keyboard_type`/`scroll`）用 `enigo 0.5`。
- 剪贴板用 `arboard 3`。
- 截图/OCR/下载复用 `vision` 与系统 `curl`。
- `app_<id>` 工具（`tools/src/app_tools.rs`）由应用注册表生成：schema = 应用的参数 + `image_path` / `region` / `text` /
  `audio_path`。执行时不在进程里跑模型，而是拼出 `miaocr-cli <id> …` 起子进程（见上面「问 AI」）：
  返回文字（超过 4000 字截断），产出的图片、音频写成结果目录里的文件，变成对话里的卡片。
- `screenshot` 的截图同样作为图片产物直接展示给用户。

任何别的 agent、脚本不走工具注册表，直接用命令行：`miaocr-cli list --json` 读能力清单，
`miaocr-cli tts --text "…" -o out.wav` 这样的子命令就是一次调用。用法和约定见 `docs/cli.md`。

## 6. 构建与运行

```powershell
.\scripts\build.ps1                                  # 推荐：自动载入 MSVC 环境 + 处理临时目录；主程序和命令行 miaocr-cli 一起构建
.\scripts\build.ps1 -Check                           # 仅类型检查（产物和 build 不通用，会把 MNN 从头再编一遍，一般别用）
.\scripts\build.ps1 -Test -Extra modelhub,infer,apps,vision,audio   # 单测（默认带 agent、tools、miaocr-cli、ui）
.\scripts\build-audio.ps1                           # 音频引擎（独立 crate，默认 Release，放到 target\debug；首次会下载 sherpa-onnx 预编译库）
.\scripts\build-audio.ps1 -Dest release             # 打包用：引擎放到 target\release
.\scripts\package.ps1                               # 发布打包：release 构建两个程序 + 音频引擎 + dist\ 里的散装文件和两个 zip（见下面「打包与发版」）

# 等价手动命令
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
cargo build -p miaocr-ui -p miaocr-cli
cargo run -p miaocr-ui

# 命令行（读真实的 ~/.miaocr：模型、settings.json；产出默认进 ~/.miaocr/output/<日期>/，
#            试的时候给 --data-dir .tmp\… 或 -o 指到别处，别写进用户的产出目录）
target\debug\miaocr-cli list --json
target\debug\miaocr-cli tts --text "床前明月光" -o .tmp\jingye.wav
target\debug\miaocr-cli ocr shot.png --json

# 调试开关：
#   --page <id>   直接打开某一页：home / models / assets（资产库）/ settings 或某个应用的 id（ocr、matting、
#                 superres、tagging、classify、formula、table、asr、tts），配合截图逐页检查
#   --open <文件> 启动后把文件交给能处理它的页面（图片 → 文字识别，音频 → 语音识别，.txt / .md → 语音合成；可重复）
#   --probe       启动 1 秒后进入选区，结束即退出，用来单独验证选区覆盖层
#   --page chat   同样打开首页（「问 AI」对话页）；--page 的应用 id 还可以是 snap-translate、idphoto、live-caption
#   --ask <问题>  启动后直接在首页把这句话发出去（配 MIAOCR_LLM_MOCK=1，不碰真实鼠标就能验证
#                 「问 AI → 工具 → 命令行 → 产出卡片」整条链；测试实例旁边要放一份 miaocr-cli.exe）
#   --no-focus    窗口照常打开但不抢前台焦点（后台启动、脚本验证时用）
#   --no-tray     不启动托盘和全局快捷键（调试脚本用，免得抢走用户自己那份程序的快捷键）
#   --popup <文字>  启动后弹一个显示这段文字的结果浮窗（验证浮窗用）
#   --snip        启动后直接走一遍截图识别；配合环境变量 MIAOCR_SNIP_REGION=x,y,w,h（物理像素）就不弹选区
#   --log         打开调试日志（默认不记日志），写到 ~/.miaocr/logs/run.log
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

其它调试用的环境变量：`MIAOCR_LLM_MOCK=1`（问 AI 和翻译走不联网的模拟接口，不需要 API Key）、
`MIAOCR_LIVE_WAV=<音频>`（实时字幕页不碰麦克风，按实时速度回放这个文件）。
音频测试里流式识别的期望值单独给：`MIAOCR_TEST_LIVE_EXPECT=<应包含的文字>`。
推理设备：`MIAOCR_DEVICE=gpu` 让 ONNX 模型走 DirectML，`MIAOCR_DEVICE=cpu` 强制 CPU；不设就是默认的 CPU
（见下面「推理设备」）。
调试日志：默认不记；`MIAOCR_LOG=1`（或启动参数 `--log`、设置页「关于」里的「记录调试日志」开关）打开后写
`~/.miaocr/logs/run.log`，`MIAOCR_LOG=0` 用来压掉设置里的开关。优先级是 `--log` > `MIAOCR_LOG` > 设置。

只跑某一个：`cargo test -p vision --lib recognizes_a_table -- --nocapture`（要先 call `vcvars64.bat`）。
带 `EXPECT` 的变量给了就逐字核对结果，不给只打印。

> 首次编译会从源码编译 MNN（`ocr-rs`），加上 gpui-kit 全量依赖约 15 分钟；之后增量秒级。
> 改动依赖特性或换 cargo 子命令（build / check / test）可能触发 MNN 重编，尽量把改动攒一批再编。

### 推理设备：默认 CPU，GPU 只留了实验开关

`infer` 里有一个全局的推理设备（`Device::Auto | Cpu | Gpu`；`set_device` 切换后会卸掉已加载的模型，
下次用时按新设备加载）。Windows 上的 GPU 走 DirectML（`ort` 的 `directml` 特性，预编译的 `onnxruntime.lib`
里本来就带着这部分代码），不挑显卡品牌；运行时要求 exe 旁有 `DirectML.dll`。

**GPU 没有在界面上开放**，只能用环境变量 `MIAOCR_DEVICE=gpu` 打开。依据是在一台 GT 730
（驱动 30.0.14.7514）上的验证结果（2026-12-15，`vision` 里的 `gpu_*` 对比测试）：

| 模型 | CPU | GPU（DirectML） |
|---|---|---|
| 去背景 IS-Net | 正常 | 建会话就失败：`DmlGraphFusionHelper.cpp(588) … 80070057`（E_INVALIDARG） |
| 超分 Real-ESRGAN ×4 | 正常 | 运行时在 `Add` 节点上失败：`MLOperatorAuthorImpl.cpp(2508)` |
| 探测用的最小模型（单个 Identity 节点，`infer::probe_gpu`） | 正常 | 能跑，建会话 + 推理 147–418 毫秒 |

DirectML 能初始化、极简模型能跑，说明接法本身是对的；真实模型跑不了，推测是这块显卡或驱动的问题，
没有再深究。像样的显卡上是否更快、结果和 CPU 是否一致都还没验证过，所以设置页里没有这个选项。
换一台机器试：

```powershell
$env:PATH = "target\debug;$env:PATH"       # 进程要能找到 DirectML.dll（build.ps1 会把它放到这儿）
$env:MIAOCR_DEVICE = "gpu"; .\target\debug\miaocr.exe --no-tray --log  # 界面上不显示推理设备；logs\run.log 里有「推理设备：…」一行

# 跑 CPU / GPU 对比测试（要真实模型；切换了全局设备，必须单独跑、单线程）
$env:MIAOCR_TEST_MODELS = "1"; $env:MIAOCR_TEST_IMAGE = "<一张照片>"; $env:MIAOCR_TEST_GPU = "1"
cargo test -p vision --lib gpu_ -- --test-threads=1 --nocapture
```

GPU 跑不起来时测试只打印原因、不算失败；GPU 和 CPU 的结果平均每个像素差超过 4 才算失败。
GPU 模式下加载或推理失败会直接报错，并提示「去掉环境变量 `MIAOCR_DEVICE` 再启动就回到 CPU」，不悄悄退回 CPU。

### 构建相关的硬性约束

1. **必须 call `vcvars64.bat`**：bindgen 找不到 `stddef.h`。
2. **依赖关掉调试信息**：根 `Cargo.toml` 里 `[profile.dev.package."*"] debug = false`。
   `cc` crate 传 `-Z7` 会在本机 MSVC 14.44 触发
   `error D8050: 未能将命令行放入调试记录中`。
3. **`TMP`/`TEMP` 指向工作区**：受限进程环境里 build-script 子进程对系统 TEMP
   无写权限，会表现为 `D8050` / `nmake: U1054`。`scripts/build.ps1` 已处理。
4. **ort 只能有一份**：ONNX Runtime 静态链接进 `miaocr.exe`，所有 ort 依赖钉在 `=2.0.0-rc.12`；
   不开 `copy-dylibs`（见 `AGENTS.md`）。`crates/infer` 开着 ort 的 `directml` 特性
   （特性是全工程统一的，改这一处就够）；`DirectML.dll` 由脚本放到 exe 旁，只有
   `MIAOCR_DEVICE=gpu` 时才会被加载。
5. **产物完整性标签**：沙箱里构建的 exe 带 Low 完整性标签会导致运行时写文件失败，
   `build.ps1` / `package.ps1` 会自动修复。

### 数据目录

数据目录是 `~/.miaocr/`，布局定义在 `crates/cli/src/paths.rs`（`miaocr_cli::paths`，界面和命令行共用这一份；
命令行的 `--data-dir` 可以指到别处）：

```text
~/.miaocr/
├── settings.json   设置，含「问 AI」的大模型接口（agent 一项：接口地址、API Key、模型）
├── logs/           run.log（调试日志，默认不写）、panic.log（崩溃信息，始终写）
├── sessions/       <会话id>.jsonl，一次对话一个文件（见 §3「问 AI」）
├── attachments/    对话里发出去的附件：<会话id>/<名字-时分秒>.<扩展名>（截图、选区每一刻的画面、图片、文件）
├── output/         产出，按日期分目录：<日期>/<会话id->模块-时分秒[-序号].<扩展名>
├── tmp/            临时文件：问 AI 截的整屏图、命令行从 stdin 读进来的输入、还没发出去的附件；界面启动时清掉放了 10 分钟以上的
└── models/         模型包，含 engine/audio/ 下的音频引擎
```

- **配置合并**：大模型接口原来单独放在 `agent_config.json`，现在在 `settings.json` 的 `agent` 里。
  界面启动时调一次 `AppSettings::migrate()`：`agent` 还没有、旧文件在，就导入、写回 `settings.json`，
  写成功后删掉旧文件（里面有 API Key，不留第二份）；设置里已经有 `agent`、旧文件读不懂、或者
  `settings.json` 读不懂时什么都不动。读取规则两边一致：设置里有 `agent` 就用它，没有就回落到旧的
  `agent_config.json`（界面 `AgentConfig::load()`，命令行 `runner.rs`）——只升级了命令行、界面还没启动过时靠它。
  旧设置文件里残留的 `output_dir`（原来的「结果保存目录」）读取时被忽略。
- **产出的文件名**是 `会话id-模块-唯一串`：会话 id 是会话开始的时刻（`20261217-154102`），「问 AI」调工具时
  通过 `--session` 带上；不在对话里产生的（命令行直接调用）没有这一段。模块是能力的 id（`tts`、`snap-translate`），
  唯一串是产出时刻的时分秒，同一秒里同一个能力再产出一个就加 `-2`、`-3`。时间都按本地时间算。
  各工具页手动「另存为」的对话框从当天的产出目录开始，文件名还是按内容起的（`静夜思.wav`）。
- **资产库**（`assets_page.rs`）递归扫描 `output/`，所以旧版本平铺在 `output/` 根下的文件照样看得到。

### 打包与发版

`.\scripts\package.ps1` 做三件事：release 构建（`--offline`，主程序和命令行一起）、调 `build-audio.ps1 -Dest release`
构建音频引擎、在 `dist\` 里生成产物——散装的 `miaocr.exe` + `miaocr-cli.exe` + `DirectML.dll` + `audio-engine\`
（解压即用；两个程序必须放在一起，问 AI 的工具按同目录找命令行），以及两个 zip：

- `miaocr-<版本>-win-x64.zip`：完整包；
- `miaocr-audio-engine-<sherpa-onnx 版本>-win-x64.zip`：只有引擎，给「模型管理」里的 `engine-audio` 包
  按需下载，文件名和清单里的下载地址对得上。

开关：`-SkipBuild`（不重新构建，只打包 `target\release` 里现成的）、`-SkipAudioEngine`（不带引擎）、
`-LibDir` / `-ArchiveDir`（传给 `build-audio.ps1`）、`-OutputDir`。版本号写在 `crates/ui/Cargo.toml` 和
`crates/cli/Cargo.toml` 两处（打包时会核对两边一致），zip 名从那里读；`catalog.rs` 里引擎包的下载地址写着某个
Release 的 tag，发新版时要一起改。

发版（`.github/workflows/release.yml`）：推 `v*` tag → `cargo build --release --locked -p miaocr-ui -p miaocr-cli` →
`package.ps1 -SkipBuild`（和本地打包是同一条路径，会构建音频引擎、下载 sherpa-onnx 预编译库）→
把 `dist/*.zip` 传到 Release，说明取自 `docs/release-notes/<tag>.md`。手动触发（workflow_dispatch）
不打 tag，产物作为 artifact 上传，用来先验证一遍。CI 机器上没有 VS BuildTools 的固定路径，
所以 `build-audio.ps1` 用 vswhere 找 vcvars，环境里已经有编译器（`msvc-dev-cmd` 配好的）时直接用。

## 7. 状态与剩余

| 项 | 状态 |
|---|---|
| gpui-kit 1.0（官方 gpui 0.3.0 + gpui-component 1.0；2026-12-18 从 0.13 升级）| ✅ |
| `modelhub`：清单、下载（续传 / 校验 / 镜像）、状态仓库 | ✅ 已登记 14 个包：9 个视觉模型包 + 音频引擎包（zip，自动解压）+ SenseVoice / Silero VAD / Kokoro / 流式 Zipformer |
| `infer`：ort 初始化、SessionCache（LRU）、张量 / 图像工具 | ✅ CPU 路径；GPU（DirectML）已接线但没进界面：GT 730 上真实模型跑不了，只留 `MIAOCR_DEVICE=gpu` 实验开关（见 §6「推理设备」） |
| 打包与发版（`package.ps1`、`release.yml`） | ✅ 本地 `package.ps1` 全量跑通（约 16 分钟）：release 构建 + 音频引擎 + 两个 zip；打包目录里的程序启动后能找到 `audio-engine\` 里的引擎。GitHub Actions 的工作流改了，还没在远端跑过 |
| `apps`：注册表、`AppMeta` / `ParamSchema` / `Input` / `Output` | ✅ 12 个应用：文字识别、图片去背景、图像超分、图片打标、图片分类、公式识别、表格识别、语音识别、语音合成、截图翻译朗读、证件照、实时字幕 |
| UI：侧栏工作台、首页、各工具页、组合应用页、问 AI、模型管理、资产库、设置弹窗 | ✅ 通用工具页承载 6 个视觉应用 + 证件照；截图翻译朗读和实时字幕有专用页；问 AI 是对话页；资产库在侧栏「管理」里，列表 + 预览，音频能放、图片能看、文档显示开头，能打开 / 找到所在文件夹 / 删除（浅色 / 深色截图核对过） |
| vision（7 引擎 + 检测 + 安装；PP-OCRv6 small，v5 自动回落）| ✅ 模型下载已改走 modelhub；新增 `ocr_line`（只识别不检测） |
| 视觉模型 `vision/src/models` | ✅ 去背景（IS-Net、U²-Netp）、超分（Real-ESRGAN ×4）、打标（WD14 v3）、图片分类（中文 CLIP）、公式识别（TexTeller）、表格识别（SLANet-plus + PP-OCR），均在真实模型与界面上验证 |
| 图片描述 | ⏸ 首版不纳入：能在 CPU 上流畅运行的小模型（ViT-GPT2、BLIP 等）只输出英文描述，效果一般；图片理解留到接入多模态大模型的「问 AI」 |
| agent（提示词组装 + 循环 + 工具调用 + 真实参数 schema）| ✅ `run_turn_observed` 让界面能看到每次工具调用并随时停止；工具结果带产物（`ToolOutput` / `Artifact`），进历史的只有文字 |
| 命令行 `miaocr-cli`（`crates/cli`） | ✅ 每个能一次跑完的应用一个子命令，由注册表生成；`list`、`models list/download/remove/verify`、`--json`、`-` 读 stdin、`-o -` 写 stdout、缺模型时报 `missing_packs` 并给出下载命令。实测（debug 构建、真实模型）：`models list` 76 毫秒，OCR 一张图 0.5 秒，去背景 2.3 秒，语音识别 5.7 秒音频 2.2 秒，语音合成 5.7 秒音频 7.6 秒（其中加载模型约 3 秒） |
| 问 AI 界面 + 应用注册成 Agent 工具（`tools::AppToolAdapter`） | ✅ 应用工具是 `miaocr-cli` 的客户端；工具产出的音频、图片在对话里是能放、能看的卡片（鼠标停在卡片上时外侧出现「打开所在文件夹」，不再用系统的程序打开；2026-12-18 改），助手回复按 Markdown 排版，新消息到了滚到底。模拟接口下端到端验证（2026-12-17：问 AI → `app_tts` / `app_superres` → 命令行 → 卡片，浅色 / 深色截图都核对过；点「停止」后命令行子进程被结束、不留孤儿进程）。每一轮都记进 `sessions/<会话id>.jsonl`，启动时恢复上一次的对话并接着写：模拟接口下验证过（对话 → 会话文件里的各种记录 → 产出文件名带会话 id → 重启后对话和卡片原样恢复 → 再问一轮续写进同一个文件）。真实大模型接口还没用真 Key 跑过 |
| Windows 原生选区（截图覆盖层 + 压暗 + 十字线 + 放大镜，多屏）| ✅ |
| 单元测试 | ✅ 2026-12-18 全量 259 项通过（单测 253：agent 24、apps 32、tools 14、ui 56、miaocr-cli 32、infer 14、modelhub 9、vision 50、audio 22；另有 5 个音频集成测试（含流式识别）和 1 个冒烟测试） |
| 音频引擎 `audio-engine`（sherpa-onnx 2.0.4 子进程，行式 JSON 协议） | ✅ 命令行与协议两种用法；转写、合成、VAD、取消都已验证 |
| `audio` crate（引擎客户端、解码、重采样、WAV、录音、播放） | ✅ cpal 录音 / 播放在各自线程；集成测试需真实引擎（默认跳过） |
| 语音识别页 / 语音合成页 | ✅ 文件与录音转写（时间戳、TXT / SRT 导出）、音色与语速、试听、保存 WAV |
| 流式识别（Zipformer）+ 实时字幕页 | ✅ 只支持中英文；用回放音频文件端到端验证，真实麦克风还没试 |
| 组合应用：截图翻译朗读、证件照 | ✅ 截图翻译朗读三步在模拟翻译下验证；证件照只试过合成的人像，没试过真实照片 |
| 托盘、全局快捷键、截图识别结果浮窗 | ✅ 图标、注册、点关闭后窗口隐藏（屏幕和任务栏上都不留，程序继续运行）、重新显示、退出、固定区域的截图识别都验证过；托盘菜单的点击和真实快捷键触发需要真人操作，没有自动验证；从托盘恢复后关闭按钮显示正常、也不会先闪一帧旧画面都验证过（让关闭按钮停在悬停状态下藏窗口，再走和托盘左键相同的「显示 + 激活」路径恢复，连拍屏幕上实际画面逐帧核对，并拿旧构建对照） |
| 调试日志 | ✅ 默认不记（连 `logs/run.log` 都不创建）；`--log` / `MIAOCR_LOG=1` / 设置页开关打开后才写，心跳也只在这时跑；五种组合都用空数据目录实测过。日志和崩溃信息在 `logs/` 下 |
| macOS / Linux 选区 | ⏳ 仍用全屏截图覆盖窗口 |

### 这次不做（记下来，免得重复讨论）

- **常驻服务 / MCP**：模型常驻内存，`miaocr-cli` 自动连过去，外部 agent 调用不用每次重新加载（语音合成 7.6 秒里约 3 秒是加载模型）。
- **语音输入**（输入框加麦克风按钮，接本地识别）、**对话里带图片 / 音频提问**（要多模态消息）、**视频内嵌播放**（gpui 没有视频元素，现在是卡片 + 系统播放器打开）。
- **让模型自己拼命令行的通用命令工具**：现在是每个能力一个工具，模型填结构化参数更稳；外部 agent 直接用命令行。
