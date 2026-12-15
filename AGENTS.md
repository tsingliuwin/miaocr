# AGENTS.md

喵Agent（喵OCR）— Rust 实现的本地小模型工具箱：以实时屏幕选区 OCR 起步，正在扩展为
「集成多种本地小模型并做成各种应用」的产品，长期方向是「OCR 为眼睛、LLM 为大脑、工具为手」
的屏幕智能助手。界面用 gpui-kit 0.13（gpui-pre 0.3.16 + gpui-component 0.13）。

## 必读文档

- 架构总览：`docs/ARCHITECTURE.md`（分层、数据流、构建约束、各里程碑状态）
- Agent 重构方案：`docs/agent-refactor-plan.md`
- 系统提示词设计规格：`docs/system-prompt.md`

## 工作区结构

Cargo **虚拟 workspace**（无根包），成员：`crates/{vision, ui, agent, llm, tools, modelhub, infer, apps, audio}`。
`crates/audio-engine` 不在 workspace 里（独立构建，见下面「音频引擎」）。

- `crates/modelhub` — 模型包清单（`catalog.rs`）、下载管理（curl 续传 + SHA-256 校验 + 镜像轮换）、状态仓库（`Store`）
- `crates/infer` — ONNX Runtime 初始化、会话缓存（按内存预算 LRU 卸载）、张量与图像预处理工具
- `crates/apps` — **应用注册表**：每个本地模型能力登记为一个 `App`（`AppMeta` + `run`）。侧栏、工具页、参数表单、Agent 工具 schema 都由它生成；新增一个模型 = 在 modelhub 登记模型包 + 在这里加一项
- `crates/audio` — 「耳朵和嘴」：对音频引擎子进程的客户端（`engine.rs`）、解码 / 重采样 / WAV、
  麦克风录音与播放（cpal）；对 UI 框架零依赖
- `crates/vision` — 「眼睛」：OCR 引擎、预处理、检测/安装、屏幕截图（对 UI 框架零依赖）；
  `src/models/` 是跑在 ort 上的视觉模型（去背景、超分、打标、图片分类、公式识别、表格识别），
  各模型的输入约定和踩过的坑见 `docs/ARCHITECTURE.md`「视觉模型」一节
- `crates/agent` — 系统提示词组装注册表 + Agent 循环 + 工具接缝
- `crates/tools` — Agent 工具箱（vision 能力包装）
- `crates/llm` — LLM 客户端接缝（OpenAI 兼容 + Mock）
- `crates/ui` — 唯一可执行入口，crate 名 `miaocr-ui`，产物 `miaocr.exe` / `miaocr`

依赖方向（无环）：`ui → apps → {vision, audio, modelhub}`；`ui → infer / modelhub / vision / audio`；
`vision → {modelhub, infer}`；`audio → modelhub`；`ui → tools → agent → llm`，`tools → vision`。
workspace 里只有 `infer` 直接依赖 `ort`：模型代码通过 `infer::run*` 调用 ONNX Runtime。
`infer::SessionCache` 整体加锁，**同一线程一次只能持有一个模型句柄**，要用下一个模型先放下上一个。

### `crates/ui/src` 模块

- `main.rs` — 入口，只做启动：日志钩子、运行时初始化、开主窗口、解析启动参数
- `app.rs` — 根视图 `AppShell`：标题栏 + 侧栏导航 + 路由 + 状态条；`Route { Home, Tool(id), Models, Settings }`
- `pages/ocr.rs` — 文字识别专页（屏幕选区实时识别 + 图片队列）；`pages/tool.rs` — 其余应用共用的通用工作台；
  `pages/asr.rs` — 语音识别（文件 / 录音 → 带时间戳的文字，TXT / SRT 导出）；`pages/tts.rs` — 语音合成（文字 → 语音）
- `home.rs` / `models_page.rs` / `settings_page.rs` — 首页、模型管理、设置
- `settings.rs`（`~/.miaocr` 配置）、`logging.rs`（run.log / panic.log）、`images.rs`（图片解码与渲染图转换）
- `worker.rs`（把 `App::run` 放到后台线程并回传进度）、`ocr_worker.rs`（常驻 OCR 线程：选区、截屏、OCR）
- `capture.rs` / `region_picker.rs` / `overlay.rs` — 框选与截屏（Windows 原生 GDI 覆盖层；其它平台全屏覆盖窗口）
- `workbench/` — 页面共用小部件：页头、卡片、输入按钮条、拖放目标、线程数步进器、另存为；
  `workbench/audio.rs` 是音频页用的（波形、电平条、状态标签、引擎 / 模型提示条）

## 常用命令

- 编译：`.\scripts\build.ps1`（自动载入 MSVC 环境 + 处理临时目录 + 修复产物完整性标签）
- 等价手动命令：
  ```powershell
  call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
  cargo build -p miaocr-ui
  ```
- 单测：`.\scripts\build.ps1 -Test -Extra modelhub,infer,apps,vision,audio`
  （或手动 `cargo test -p agent -p tools -p miaocr-ui -p modelhub -p infer -p apps -p vision -p audio`）
- 别用 `-Check`：check 和 build 的产物不通用，会从头再编一遍 MNN（15 分钟以上）；要看编译错误直接 build
- 音频引擎（独立 crate；首次会下载 sherpa-onnx 预编译库，也可用 `-LibDir <…/lib>` 指到本地）：
  `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-audio.ps1 -LibDir <sherpa-onnx-…-win-x64-shared-MT-Release-lib/lib>`
  产物复制到 `target\debug\`（`miaocr-audio-engine.exe` + 3 个 DLL）。默认构建 Release（Debug 版慢一倍），
  要调试引擎才加 `-Debug`；打包用 `-Dest release`。只在改了 `crates/audio-engine` 之后才需要重跑
- 需要真实模型的测试默认跳过；设置 `MIAOCR_TEST_MODELS=1` 并指定测试图片后才会跑
  （用到的环境变量见 `docs/ARCHITECTURE.md`「构建与运行」）。改完模型代码要带上真实模型跑一遍。
  音频的集成测试同理：`MIAOCR_TEST_AUDIO=1` + `MIAOCR_AUDIO_ENGINE=<引擎 exe>`（可选 `MIAOCR_TEST_AUDIO_WAV`、
  `MIAOCR_TEST_AUDIO_EXPECT`、`MIAOCR_TEST_AUDIO_DIR`）
- 调试启动参数：`--page <home|models|settings|应用 id>` 直接打开某页（应用 id 如 `ocr`、`matting`、
  `formula`、`table`、`asr`、`tts`）；`--open <文件>`（可重复）启动后交给对应页面
  （图片 → 文字识别，音频 → 语音识别，`.txt` / `.md` → 语音合成）；
  `--probe` 启动 1 秒后进入选区；`--settings` 等同 `--page settings`
- 只跑测试不会更新 `target\debug\miaocr.exe`，验证界面前要先单独执行一次 `.\scripts\build.ps1`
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
6. 沙箱里构建出的 exe 会带 Low 完整性标签，运行时写文件全部 `os error 5`；
   `scripts/build.ps1` 结束时会自动 `icacls /setintegritylevel medium`。

### 音频引擎（sherpa-onnx）

- `crates/audio-engine` 不在 workspace 里：自带 `Cargo.lock`，只依赖官方 `sherpa-onnx` crate（`shared` 特性，
  版本钉死 `=2.0.4`），用 `scripts/build-audio.ps1` 单独构建。主程序通过 `crates/audio` 用行式 JSON
  （stdin / stdout）调它，它自带一份 ONNX Runtime，不和主程序静态链接的那份冲突。
- 引擎位置：环境变量 `MIAOCR_AUDIO_ENGINE` → exe 旁 → exe 旁的 `audio-engine/` → 模型目录 `engine/audio/`。
  开发时引擎就在 `target\debug\` 里，模型管理里的「音频引擎」包显示未下载是正常的。
- symphonia 0.6 的 `aac` / `isomp4` 不是默认特性（m4a 要用），已在 `crates/audio/Cargo.toml` 显式开；
  `copy_to_vec_interleaved` 是覆盖不是追加（`decode.rs` 里有注释）。
- cpal 的 `Stream` 不是 `Send`：录音、播放各占一条线程，别把流搬线程。
- 细节（VAD 分块、句首补静音、取消协议、协议字段）见 `docs/ARCHITECTURE.md`「音频」一节。

### gpui-kit 0.13 的几个坑

- `open_window` 返回 `Task<Result<…>>`，必须 `.detach_and_log_err(cx)`，直接丢弃等于取消开窗。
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
- 程序是无终端的 GUI 子系统，日志走 `~/.miaocr/run.log`（`tail -f` 看）和 `panic.log`。
