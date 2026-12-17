# 喵OCR / 喵Agent

**以 OCR 为眼睛、LLM 为大脑、工具为手的屏幕智能助手。**

框选屏幕任意区域 → 持续实时识别 → 一键交给 LLM 理解，必要时还能调用鼠标、键盘、剪贴板、文件等工具去「做事」。

从 v1.2 起，它还是一个**本地小模型工具箱**：OCR、语音识别、语音合成、去背景、超分、公式 / 表格识别都在本机运行，
并由这些能力组合出截图翻译朗读、实时字幕、证件照等应用。模型按需下载，用不到的不占磁盘。

界面基于 **[gpui-kit 0.13](https://gpui-kit.com)**（GPUI `gpui-pre` 0.3.16 + gpui-component 0.13），Windows / macOS 双平台；
音频引擎和托盘目前只有 Windows 版。

---

## 核心特性

### 屏幕 OCR

- **动态屏幕选区**：点击「选区」后截图覆盖层接管全屏（Snipaste 风格）：未选中区域压暗、选区内保持原亮度实时跟随拖拽；十字线、8 倍放大镜（坐标 + 取色）、实时尺寸徽标、四角手柄；纯 GDI 脏区重绘无闪烁，支持任意显示器与跨屏；右键 / Esc 取消；单击或选区过小会原地重置。
- **自适应轮询**：选区生效后常驻识别；间隔跟随内容活动——变化时贴回下限快速跟进（120ms+OCR 耗时），不变时逐轮放宽 1.5 倍直到 1260ms，可随时暂停 / 继续。
- **七大 OCR 引擎**：Windows 原生、macOS 原生、PP-OCRv5 (MNN 内置)、PP-OCRv6 (ONNX 内置，单模型 50 语言)、PaddleOCR-json、RapidOCR-json、Tesseract。全部在本机运行；本地引擎支持界面内一键下载安装，下载走多镜像轮询。
- **智能预处理**：小区域（<500×400）自动 2x Catmull-Rom 放大；原生 / Tesseract 引擎自动应用大津法二值化与智能反色，适配深色浅色背景。
- **快捷捕获**：托盘常驻，全局快捷键（默认 `Ctrl+Shift+Q`，可改）随时截屏识别，结果浮窗贴着选区弹出，可以复制，也可以直接「问 AI」；关闭窗口只是缩到托盘。

### 本地小模型工具箱

- **视觉**：图片去背景（IS-Net、U²-Netp）、图像超分（Real-ESRGAN ×4）、图片打标（WD14）、图片分类（中文 CLIP）、公式识别（TexTeller，输出 LaTeX）、表格识别（SLANet-plus + PP-OCR，输出制表符分隔的文本）。
- **音频**：语音识别（SenseVoice-small，中英日韩粤自动识别，带时间戳，可导出 TXT / SRT）、语音合成（Kokoro v1.1，中英日音色，可调语速，保存 WAV）、实时字幕（流式 Zipformer，中英文）。
- **组合应用**：截图翻译朗读（识别 → 大模型翻译 → 朗读）、证件照（人像抠图、换底色、一寸 / 二寸排版）。
- 识别不联网，全在本机完成；模型文件在「模型管理」里一键下载（多镜像、断点续传、SHA-256 校验）。

### 问 AI

- 启动后打开的首页就是这一页：直接对话，模型会去调用工具箱里的各个本地模型。每个应用都会自动登记成工具，模型可以直接「识别这张图」「把这段话合成语音」，界面实时显示每次工具调用，随时可以停。
- 对话页接 OpenAI 兼容接口（DeepSeek 等）。把文件拖到首页上，会交给对应的工具页处理。
- 不配大模型接口也能用所有本地工具；想看对话界面可以把接口地址填成 `mock://` 走模拟接口。

---

## 工作区结构

```
miaocr/
├── crates/ui            界面：侧栏工作台（gpui-kit 0.13），唯一可执行入口，产物 miaocr.exe
├── crates/apps          应用注册表：每个本地模型能力是一个 App，侧栏 / 工具页 / 参数表单 / Agent 工具 schema 都由它生成
├── crates/vision        「眼睛」：7 引擎 OCR + 跑在 ONNX Runtime 上的视觉模型
├── crates/audio         「耳朵和嘴」：音频引擎客户端、解码 / 重采样、录音 / 播放
├── crates/audio-engine  音频引擎子进程（sherpa-onnx；不在 workspace 里，单独构建）
├── crates/infer         ONNX Runtime 初始化、会话缓存
├── crates/modelhub      模型包清单、下载、状态
├── crates/tools         「手」：Agent 工具（每个应用一个 + 系统原语）
├── crates/agent         「脑」：系统提示词组装 + Agent 循环 + 工具注册表
├── crates/llm           模型接缝：OpenAI 兼容 + Mock
├── 3rd_party/           内置 MNN（ocr-rs）与 ONNX（oar-ocr）推理引擎
└── docs/                架构与设计文档
```

依赖方向（单向，无环）：`ui → apps → {vision, audio, modelhub, llm}`；`ui → tools → agent → llm`；`tools → {vision, apps, audio}`。

---

## 构建与运行

### 环境要求

- Rust stable（MSVC 工具链）
- **Windows**：Visual Studio Build Tools（含 C++ 工具）+ Windows SDK + CMake（GPUI 和 MNN 需要）
- **macOS**：Xcode Command Line Tools

### 编译

```powershell
# 推荐：脚本会自动载入 MSVC 环境、处理临时目录并修复产物完整性标签
.\scripts\build.ps1

# 音频引擎：独立 crate，首次会下载 sherpa-onnx 预编译库；用到语音功能才需要
.\scripts\build-audio.ps1

# 或手动
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
cargo build -p miaocr-ui
cargo run -p miaocr-ui
```

```powershell
cargo test -p agent -p tools -p miaocr-ui -p modelhub -p infer -p apps -p vision -p audio   # 单测
```

> 首次编译会从源码编译 MNN，约 10~15 分钟；之后增量秒级。需要真实模型、音频引擎的测试默认跳过，
> 开关见[架构说明](docs/ARCHITECTURE.md)「构建与运行」。

调试启动参数：`--page <home|models|settings|chat|应用 id>`（直接打开某一页）、`--open <文件>`（启动后交给能处理它的页面）、
`--probe`（启动 1 秒后进入选区）、`--settings`（启动后直接打开设置弹窗）。不联网调试：`MIAOCR_LLM_MOCK=1` 让「问 AI」走模拟接口。

### 配置

- 大模型接口 / API Key：`~/.miaocr/agent_config.json`，或在设置弹窗的「模型」页里直接填。
- 引擎、线程数、全局快捷键：`~/.miaocr/settings.json`，线程数和快捷键也可以在设置弹窗里改。
- 模型文件：`~/.miaocr/models/`。
- 日志：默认不记。排查问题时在设置弹窗「关于」里打开「记录调试日志」（或用 `--log` 启动），写到 `~/.miaocr/run.log`；崩溃信息始终写到 `~/.miaocr/panic.log`。

### 打包与发版

```powershell
.\scripts\package.ps1      # release 构建 + 音频引擎 → dist\：散装文件和两个 zip
```

推 `v*` tag 会触发 GitHub Actions 构建并创建 [Release](https://github.com/tsingliuwin/miaocr/releases)，
上传 `miaocr-<版本>-win-x64.zip`（解压即用）和单独的音频引擎包。

---

## 文档

- [架构说明](docs/ARCHITECTURE.md)
- [重构方案](docs/agent-refactor-plan.md)
- [系统提示词设计](docs/system-prompt.md)

## 许可证

MIT
