# miaocr-cli：喵Agent 的命令行

喵Agent 的全部本地模型能力都收在一个命令行程序里：`miaocr-cli.exe`，和 `miaocr.exe` 放在同一个目录。
喵Agent 自己的「问 AI」调用工具时走的就是它；任何别的 agent、脚本、定时任务也用它——
同一条路径、同一套参数、同一份输出。

- 模型都在本机跑，不联网（只有「截图翻译朗读」要调你在喵Agent 里配置的大模型接口）。
- 数据目录和喵Agent 共用 `~/.miaocr`：模型在 `models/` 下，产出默认写到 `output/`。
- 不弹界面、不等交互，适合被程序调用。

## 约定

| | |
|---|---|
| stdout | 只有结果：识别出的文字；产出文件的路径（各占一行）。加了 `--json` 就是一个 JSON 对象 |
| stderr | 进度（只在终端里显示）、报错、提示 |
| 退出码 | 0 成功；1 失败；2 用法不对 |
| 编码 | 输出一律 UTF-8 |

## 先看有什么

```console
miaocr-cli list                 # 全部能力和各自怎么用
miaocr-cli list --json          # 给程序读：输入、参数（取值、默认值）、依赖的模型包、示例
miaocr-cli tts --help           # 某个能力的参数
miaocr-cli models list          # 模型包和状态
```

## 调用一个能力

每个能力就是一个子命令，参数由应用注册表生成——以后加一个模型，这里自动有。

```console
miaocr-cli tts --text "床前明月光，疑是地上霜。" -o jingye.wav
miaocr-cli tts --text "你好" --voice zm_009 --speed 1.2
miaocr-cli asr jingye.wav                       # 识别回来，文字打到 stdout
miaocr-cli asr - < jingye.wav                   # 输入写 - 就从 stdin 读
miaocr-cli ocr shot.png                         # 图片文字识别
miaocr-cli ocr --region 0,0,800,600             # 现截一块屏幕
miaocr-cli matting in.png -o out.png            # 去背景
miaocr-cli classify cat.png --labels "一只猫的照片, 一张风景照片"
miaocr-cli formula formula.png                  # 输出 LaTeX
miaocr-cli tts --text "你好" -o - > hello.wav   # 产出写到 stdout
```

- **输入**：图片、音频给文件路径（直接写，或者 `--image` / `--audio`）；文字给 `--text`；
  屏幕给 `--region x,y,w,h`（物理像素）。写 `-` 表示从 stdin 读。
- **产出**：不给 `-o` 就写到结果目录（`~/.miaocr/output`，或者 `--out-dir` 指的目录），路径打到 stdout；
  `-o 文件` 指定位置（图片按扩展名定格式：png / jpg / webp / bmp / tiff；音频是 wav）；`-o -` 输出到 stdout。
- **参数**：下拉给取值（`--voice zf_001`，也认 `--help` 里带显示名的写法 `zf_001（中文 · 女（zf_001））`）、
  滑杆给数字（`--speed 1.2`）、开关给 `true` / `false`（`--itn false`）。没给的用默认值。

## 公共选项

每个子命令都认：`--json`、`--out-dir 目录`、`--data-dir 目录`、`--threads N`、`--device cpu|gpu`、
`-q`（不显示进度）、`--verbose`（在 stderr 上打印运行日志）。

## `--json` 的输出

成功：

```json
{
  "ok": true,
  "app": "tts",
  "text": "",
  "files": [
    { "kind": "audio", "path": "C:\\Users\\you\\jingye.wav", "label": "音频 · 9.8 秒", "seconds": 9.8 }
  ],
  "elapsed_ms": 1840
}
```

`files[].kind` 是 `image` / `audio`；图片带 `width` / `height`。文字类的结果只有 `text`。

失败（退出码 1 或 2）：

```json
{
  "ok": false,
  "app": "tts",
  "text": "",
  "files": [],
  "elapsed_ms": 3,
  "code": "missing_packs",
  "error": "模型包还没下载：tts-kokoro。先运行 miaocr-cli models download tts-kokoro",
  "missing_packs": ["tts-kokoro"]
}
```

`ok`、`app`、`text`、`files`、`elapsed_ms` 每次都有（`app` 只在「没有这个能力」时是空的）；`code`、`error`、`missing_packs`
只在相应的内容不为空时出现，读的时候按可选处理。

`code` 有四种：`bad_input`（参数不对）、`missing_packs`（模型没下载，按 `missing_packs` 逐个下载）、
`model_error`（模型或引擎出错）、`internal`（命令行程序自己的问题）。

## 模型包

```console
miaocr-cli models list [--json]
miaocr-cli models download tts-kokoro     # 下载或续传，下完才返回；进度在 stderr
miaocr-cli models verify tts-kokoro       # 校验文件是否完整
miaocr-cli models remove tts-kokoro
```

和喵Agent 的「模型管理」页管的是同一批文件，两边下载的模型互相都认。

## 给 agent 的提示

- 先 `miaocr-cli list --json` 看清每个能力的输入和参数，不要猜。
- 要拿结果做下一步就用 `--json`：`files[].path` 可以直接当另一个能力的输入（先合成语音再识别回来）。
- 失败时看 `code`：`missing_packs` 就去 `models download`；`bad_input` 对照 `--help` 改参数；
  `model_error` 把 `error` 原样报告给用户。
- 每次调用都是一个新进程，会重新加载模型：多数模型一两秒内，大图超分会更久。
- 需要持续听麦克风的实时字幕不能一次性调用，不在这里。

## 在项目里的位置

源码在 `crates/cli`：`args`（参数 ↔ 调用）、`runner`（执行）、`client`（问 AI 的工具用它起子进程）、
`protocol`（JSON 结构）。应用本身在 `crates/apps` 的注册表里，命令行只是它的另一个入口。
