//! Agent 桥接：组装 miaocr 系统提示词并调用 LLM，把「眼睛」与「大脑」接起来。
//!
//! 「问 AI」页面在 `pages/chat.rs`；这里负责提示词组装、模型接口的选择，
//! 以及一轮对话的执行（工具调用逐条回报给界面、中途可以停）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agent::{order, render_context_snapshot, Artifact, ArtifactKind, PromptContext, PromptSection, SystemPrompt, ToolOutput, ToolRegistry, TurnObserver};
use llm::{ChatMessage, ChatResponse, LlmClient, OpenAiCompatibleClient, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use smol::channel::Sender;

use crate::settings::AgentConfig;

/// 对话里的一条附件。文件留在本地，交给模型的是路径、基本信息和（图片、选区截图的）识别文字；
/// 它也写进会话记录，重启后消息下面的卡片靠它恢复。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attachment {
    /// 是图片、音频还是普通文件，以及路径、名称、尺寸——和工具产出用的是同一个结构
    #[serde(flatten)]
    pub artifact: Artifact,
    /// 文件大小（字节）
    #[serde(default)]
    pub bytes: u64,
    /// 图片在本机识别出的文字；没识别、没识别出文字或识别失败时为空
    #[serde(default)]
    pub ocr: Option<String>,
    /// 文本类文件的内容（发送时现读，只在这一轮用，不写进会话记录）
    #[serde(skip)]
    pub text: Option<String>,
}

impl Attachment {
    /// 一条附件：`kind` 决定模型消息里怎么介绍它，`label` 是给人看的名字。
    pub fn new(kind: ArtifactKind, path: std::path::PathBuf, label: impl Into<String>) -> Self {
        Self {
            artifact: Artifact {
                kind,
                path,
                label: label.into(),
                width: None,
                height: None,
                seconds: None,
            },
            bytes: 0,
            ocr: None,
            text: None,
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.artifact.path
    }

    pub fn label(&self) -> &str {
        &self.artifact.label
    }
}

/// 绑定的选区在发送这一刻的内容：截下来的图（连同识别文字）和读取失败时的原因。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RegionSnapshot {
    pub region: (i32, i32, u32, u32),
    pub image: Option<Attachment>,
    pub error: Option<String>,
}

/// 交给 Agent 的运行时事实（进入 user-role 动态上下文快照）。
#[derive(Clone, Default)]
pub struct AgentContext {
    /// 当前选区 (x, y, w, h)，None 表示尚未选区。
    pub region: Option<(i32, i32, u32, u32)>,
    /// 当前 OCR 引擎的展示名。
    pub backend: String,
    /// 最近一次识别结果。
    pub ocr_text: String,
    /// 这条消息带的附件（选区截图不在这里，在 `region_snapshot`）。
    pub attachments: Vec<Attachment>,
    /// 绑定了选区时，发送这一刻读到的内容。
    pub region_snapshot: Option<RegionSnapshot>,
}

/// 一条附件的识别文字最多带给模型这么多字；超出的让模型自己按需读文件。
const ATTACHMENT_OCR_CHARS: usize = 6000;
/// 文本类文件的内容最多带这么多字。
const ATTACHMENT_TEXT_CHARS: usize = 20_000;
/// 识别文字按扩展名判断是不是文本类文件。
const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "md", "markdown", "csv", "tsv", "json", "jsonl", "toml", "yaml", "yml", "ini", "cfg", "log", "srt", "vtt",
    "xml", "html", "htm", "rs", "py", "js", "ts", "c", "h", "cpp", "hpp", "cs", "java", "go", "sh", "bat", "ps1", "sql",
];

/// 文件大小给人看的写法：`2.1 MB`、`3 KB`、`512 B`。
pub fn size_label(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{} KB", (bytes / KB).max(1))
    } else {
        format!("{bytes} B")
    }
}

/// 按扩展名判断是不是文本类文件（内容会直接带给模型）。
pub fn is_text_file(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| TEXT_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// 截到前 `max` 个字，超出的加省略号并注明。
fn excerpt(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    let mut out: String = trimmed.chars().take(max).collect();
    if trimmed.chars().count() > max {
        out.push_str(&format!("…（内容太长，只带了前 {max} 个字）"));
    }
    out
}

/// 模拟接口的地址前缀：填它就不联网，走一遍界面流程（调试用）。
pub const MOCK_BASE_URL: &str = "mock://";

pub fn is_mock(config: &AgentConfig) -> bool {
    config.base_url.trim().starts_with(MOCK_BASE_URL)
}

/// 构建 miaocr 的系统提示词（借鉴 deepseek-harness 的 order 分带约定）。
pub fn build_system_prompt(model: &str, backend: &str) -> SystemPrompt {
    let mut sp = SystemPrompt::new();
    sp.add_section(PromptSection::new(
        "agent:identity",
        order::IDENTITY,
        "You are Mia Agent, a screen-intelligence assistant powered by {{model}}.",
    ))
    .unwrap();
    sp.add_section(PromptSection::new(
        "agent:persona",
        order::PERSONA,
         "Your working directory is {{cwd}}. You run on {{os}}, using the {{active_engine}} OCR engine.\n\
         You can SEE the user's screen through OCR and screenshots, and you can run every local \
         tool of the app (OCR, image matting, super resolution, tagging, speech recognition and \
         synthesis, ...) through the `app_*` tools. Ground every statement in what you actually \
         observed; never invent OCR text, pixel positions, or screen content. If you are unsure \
         what is on screen, capture it or say so. Reply concisely in the same language the user used.\n\
         When the user asks you to read something aloud, recite it or say it (朗读 / 读出来 / 背 / 念), \
         give them the text and then call `app_tts` with it: the app plays the audio for them. \
         Images and audio produced by tools are shown to the user directly, so never paste file \
         paths into your reply unless they ask where a file is saved.",
    ))
    .unwrap();
    sp.add_section(PromptSection::new(
        "agent:attachments",
        // 排在各个工具说明的前面
        order::TOOL_BEGIN - 1,
        "Attachments: a user message may carry an [附件] block listing files. The files stay on \
         this machine at the paths given there; pass those paths to the `app_*` tools \
         (`image_path` for images, `audio_path` for audio). Images come with local OCR text, \
         which can be incomplete or wrong for layouts, charts and photos. An [选区] block means \
         the user pinned a region of their screen: call `ocr_read` with the given coordinates to \
         read what that region shows right now.",
    ))
    .unwrap();
    sp.add_section(PromptSection::new(
        "mode:observe",
        order::MODE_BEGIN,
        "Default mode: observe and explain. Do not click, type, scroll, or write files unless the \
         user explicitly asks you to act; when you do act, state your intent in one sentence first.",
    ))
    .unwrap();

    let model = model.to_string();
    sp.add_variable("model", Arc::new(move |_| Some(model.clone())))
        .unwrap();
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string());
    sp.add_variable("cwd", Arc::new(move |_| Some(cwd.clone())))
        .unwrap();
    let os = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    };
    sp.add_variable("os", Arc::new(move |_| Some(os.to_string())))
        .unwrap();
    let backend = backend.to_string();
    sp.add_variable("active_engine", Arc::new(move |_| Some(backend.clone())))
        .unwrap();
    sp
}

/// 运行时上下文快照正文（不含 DSH 开头句，由 render_context_snapshot 添加）。
fn snapshot_body(ctx: &AgentContext) -> String {
    let mut lines = Vec::new();
    match ctx.region {
        Some((x, y, w, h)) => lines.push(format!(
            "Selected screen region: x={x}, y={y}, w={w}, h={h} (pinned by the user; call `ocr_read` with these coordinates to read what it shows now)"
        )),
        None => lines.push("Selected screen region: none (ask the user to select one)".to_string()),
    }
    if !ctx.backend.trim().is_empty() {
        lines.push(format!("Active OCR engine: {}", ctx.backend));
    }
    let text = ctx.ocr_text.trim();
    if !text.is_empty() {
        let mut excerpt: String = text.chars().take(600).collect();
        if text.chars().count() > 600 {
            excerpt.push('…');
        }
        lines.push(format!("Latest OCR text:\n{excerpt}"));
    }
    lines.join("\n")
}

/// 交给模型的用户消息：没有附带的识别文字、附件和选区时就是问题本身。
pub fn user_prompt(ctx: Option<&AgentContext>, question: &str) -> String {
    let question = question.trim();
    let Some(ctx) = ctx else {
        return question.to_string();
    };
    let blocks = attachment_blocks(ctx);
    if !blocks.is_empty() {
        let opening = if question.is_empty() {
            "我发来了一些附件，请看下面的内容。"
        } else {
            question
        };
        return format!("{opening}\n\n{blocks}");
    }
    if ctx.ocr_text.trim().is_empty() {
        return question.to_string();
    }
    let ocr = ctx.ocr_text.trim();
    // 识别结果可能很长，只带前一段，其余的让模型自己按需看
    let mut excerpt: String = ocr.chars().take(4000).collect();
    if ocr.chars().count() > 4000 {
        excerpt.push('…');
    }
    if question.is_empty() {
        format!(
            "以下是我从屏幕上识别到的文字：\n{excerpt}\n\n请简要说明这段内容。\
             若需要识别屏幕上其它区域，可调用 ocr_read 工具（不要臆测未见内容）。"
        )
    } else {
        format!(
            "以下是我从屏幕上识别到的文字：\n{excerpt}\n\n我的问题：{question}\n\n\
             如果现有文字不足以回答，可调用 ocr_read / screenshot 工具补充观察；不要臆测未见内容。"
        )
    }
}

/// 附件清单（`[附件]`）和选区说明（`[选区]`）：两者都没有时是空串。
fn attachment_blocks(ctx: &AgentContext) -> String {
    let mut blocks = Vec::new();
    if !ctx.attachments.is_empty() {
        let mut lines = vec![format!("[附件] 共 {} 个：", ctx.attachments.len())];
        for (index, attachment) in ctx.attachments.iter().enumerate() {
            lines.push(describe_attachment(index + 1, attachment));
        }
        if ctx.attachments.iter().any(|a| a.artifact.kind == ArtifactKind::Image) {
            lines.push(
                "图片需要更仔细的识别、打标或分类时，用 app_ocr / app_tagging / app_classify 等工具，\
                 image_path 填上面的路径。"
                    .to_string(),
            );
        }
        blocks.push(lines.join("\n"));
    }
    if let Some(snapshot) = &ctx.region_snapshot {
        let (x, y, w, h) = snapshot.region;
        let mut lines = vec![format!(
            "[选区] 用户在屏幕上框选了一块区域（x={x}, y={y}, w={w}, h={h}），后面的问题可能和它有关。"
        )];
        if let Some(image) = &snapshot.image {
            lines.push(format!(
                "发送这条消息时它显示的画面：`{}`",
                image.artifact.path.display()
            ));
            match image.ocr.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                Some(text) => lines.push(format!(
                    "本机 OCR 识别到的文字：\n{}",
                    indent(&excerpt(text, ATTACHMENT_OCR_CHARS))
                )),
                None => lines.push("本机 OCR 没有从这块区域识别到文字。".to_string()),
            }
        }
        if let Some(error) = &snapshot.error {
            lines.push(format!("读取这块区域失败了：{error}"));
        }
        lines.push("回答过程中可以用 ocr_read 工具按上面的坐标随时读取这块区域的当前内容。".to_string());
        blocks.push(lines.join("\n"));
    }
    blocks.join("\n\n")
}

/// 清单里的一条：告诉模型这是什么、在哪里、里面有什么。
fn describe_attachment(index: usize, attachment: &Attachment) -> String {
    let artifact = &attachment.artifact;
    let path = artifact.path.display();
    let name = &artifact.label;
    let size = if attachment.bytes > 0 {
        format!("，{}", size_label(attachment.bytes))
    } else {
        String::new()
    };
    match artifact.kind {
        ArtifactKind::Image => {
            let dims = match (artifact.width, artifact.height) {
                (Some(w), Some(h)) => format!("，{w}×{h}"),
                _ => String::new(),
            };
            let ocr = match attachment.ocr.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                Some(text) => format!(
                    "本机 OCR 识别到的文字：\n{}",
                    indent(&excerpt(text, ATTACHMENT_OCR_CHARS))
                ),
                None => "本机 OCR 没有从这张图里识别到文字；它可能是照片、图表或者没有文字的画面。"
                    .to_string(),
            };
            format!("{index}. 图片「{name}」{dims}{size}，文件：`{path}`\n   {ocr}")
        }
        ArtifactKind::Audio => format!(
            "{index}. 音频「{name}」{size}，文件：`{path}`\n   \
             需要它的文字内容时，调用 app_asr 工具，audio_path 填上面的路径。"
        ),
        ArtifactKind::Video => format!("{index}. 视频「{name}」{size}，文件：`{path}`"),
        ArtifactKind::File => match attachment.text.as_deref() {
            Some(text) => format!(
                "{index}. 文本文件「{name}」{size}，文件：`{path}`，内容：\n{}",
                indent(&excerpt(text, ATTACHMENT_TEXT_CHARS))
            ),
            None => format!(
                "{index}. 文件「{name}」{size}，文件：`{path}`\n   \
                 （目前没有能读取这种文件内容的工具，只能看到它的文件名和路径。）"
            ),
        },
    }
}

/// 每一行前面加上 `prefix`（空行不加）。
fn indent(text: &str) -> String {
    text.lines()
        .map(|line| {
            if line.trim().is_empty() {
                String::from("\n")
            } else {
                format!("   {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 模型接口：地址以 [`MOCK_BASE_URL`] 开头时用不联网的模拟客户端。
pub fn client_for(config: &AgentConfig) -> Box<dyn LlmClient> {
    if is_mock(config) {
        Box::new(MockClient::default())
    } else {
        Box::new(OpenAiCompatibleClient::new(
            config.base_url.clone(),
            config.api_key.clone(),
        ))
    }
}

fn assemble(ctx: &AgentContext, config: &AgentConfig) -> Result<(SystemPrompt, ToolRegistry, String), String> {
    let mut sp = build_system_prompt(&config.model, &ctx.backend);
    let registry = tools::build_default_tools();
    registry.add_to_prompt(&mut sp);
    let body = snapshot_body(ctx);
    sp.add_context(PromptContext::new("runtime", 0, body));
    let assembly = sp.assemble();
    let snapshot = render_context_snapshot(&assembly).map_err(|e| e.to_string())?;
    Ok((sp, registry, snapshot))
}

fn config_error(config: &AgentConfig) -> Option<String> {
    if !is_mock(config) && config.api_key.trim().is_empty() {
        Some("还没有配置大模型接口：请到「设置 → 模型」里填好 API Key".to_string())
    } else {
        None
    }
}

/// 把 OCR 文本 + 运行时快照 + 用户问题交给 Agent（多轮 + 工具循环）。
///
/// `history` 是上一轮返回的会话历史；返回 `(本轮回答, 更新后的历史)`。
/// 调用方（UI / worker）负责保存历史，并在重新选区或清空时丢弃它。
#[allow(dead_code)] // 界面走 `chat_turn`；这个同步版本留给脚本和测试
pub fn run_agent(
    ctx: &AgentContext,
    config: &AgentConfig,
    question: &str,
    mut history: Vec<ChatMessage>,
) -> Result<(String, Vec<ChatMessage>), String> {
    if let Some(message) = config_error(config) {
        return Err(message);
    }
    let (sp, registry, snapshot) = assemble(ctx, config)?;
    let client = client_for(config);
    let agent = agent::Agent::new(sp, client.as_ref());
    let prompt = user_prompt(Some(ctx), question);
    let answer = agent.run_turn(&mut history, &prompt, &config.model, &registry, Some(&snapshot))?;
    Ok((answer, history))
}

// ── 一轮对话的事件流 ───────────────────────────────────────────────────────

/// 一轮对话里回传给界面的事件。
#[derive(Debug)]
pub enum ChatEvent {
    /// 模型请求调用工具。
    ToolCall { name: String, detail: String },
    /// 工具执行完了；失败时 `ok` 为 false，被用户停掉时 `cancelled` 为 true。
    /// 产出的图片、音频在 `artifacts` 里，界面画成卡片。
    ToolResult {
        name: String,
        ok: bool,
        cancelled: bool,
        artifacts: Vec<Artifact>,
    },
    /// 这一轮结束了。`answer` 是最终回复和更新后的历史；`stopped` 表示是被用户停掉的。
    Finished {
        answer: Result<(String, Vec<ChatMessage>), String>,
        stopped: bool,
    },
}

/// 工具参数的摘要：给人看的一行——只列取值，不带 JSON 的引号和大括号，路径只留文件名；最多 `max` 个字。
pub fn summarize_args(args: &Value, max: usize) -> String {
    let one = |value: &Value| {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Array(items) if items.iter().all(Value::is_number) => {
                items.iter().map(ToString::to_string).collect::<Vec<_>>().join(",")
            }
            other => other.to_string(),
        };
        // 是个文件路径就只留文件名
        match text.rsplit(['\\', '/']).next() {
            Some(name) if name.len() != text.len() && name.contains('.') => name.to_string(),
            _ => text,
        }
    };
    let compact = match args {
        Value::Object(map) => map
            .iter()
            .map(|(_, value)| one(value))
            .collect::<Vec<_>>()
            .join("，"),
        Value::Null => String::new(),
        Value::String(text) => text.chars().filter(|c| !c.is_whitespace()).collect(),
        other => other.to_string().chars().filter(|c| !c.is_whitespace()).collect(),
    };
    let mut chars = compact.chars();
    let mut head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        head.push('…');
    }
    head
}

/// 把途中的工具调用和取消信号接到界面上的观察者。
struct UiObserver {
    tx: Sender<ChatEvent>,
    cancel: Arc<AtomicBool>,
}

impl TurnObserver for UiObserver {
    fn on_tool_call(&self, name: &str, args: &Value) {
        let _ = self.tx.try_send(ChatEvent::ToolCall {
            name: name.to_string(),
            detail: summarize_args(args, 80),
        });
    }

    fn on_tool_result(&self, name: &str, output: &ToolOutput) {
        let _ = self.tx.try_send(ChatEvent::ToolResult {
            name: name.to_string(),
            ok: !output.is_error(),
            cancelled: tools::was_cancelled(&output.text),
            artifacts: output.artifacts.clone(),
        });
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

/// 跑一轮对话：在调用线程上阻塞到结束，工具调用和最终结果经 `tx` 送出。
/// `cancel` 置位后在下一步之前停手（正在跑的工具会跑完）。
pub fn chat_turn(
    config: &AgentConfig,
    ctx: Option<&AgentContext>,
    question: &str,
    history: Vec<ChatMessage>,
    cancel: Arc<AtomicBool>,
    tx: Sender<ChatEvent>,
) {
    let mut stopped = false;
    let answer = match config_error(config) {
        Some(message) => Err(message),
        None => {
            let ctx = ctx.cloned().unwrap_or_default();
            match assemble(&ctx, config) {
                Err(e) => Err(e),
                Ok((sp, registry, snapshot)) => {
                    let client = client_for(config);
                    let agent = agent::Agent::new(sp, client.as_ref());
                    let observer = UiObserver {
                        tx: tx.clone(),
                        cancel: Arc::clone(&cancel),
                    };
                    let prompt = user_prompt(Some(&ctx), question);
                    let mut history = history;
                    match agent.run_turn_observed(&mut history, &prompt, &config.model, &registry, Some(&snapshot), &observer) {
                        Ok(answer) => Ok((answer, history)),
                        Err(e) if e == agent::CANCELLED => {
                            stopped = true;
                            Err("已停止".to_string())
                        }
                        Err(e) => Err(e),
                    }
                }
            }
        }
    };
    let _ = smol::block_on(tx.send(ChatEvent::Finished { answer, stopped }));
}

/// 不联网的模拟模型：第一次请求调用语音合成工具，之后把工具返回的内容复述一遍。
/// 用来在没有接口的情况下走通「问 AI」的界面流程。
/// 环境变量 `MIAOCR_MOCK_IMAGE` 指向一张图片时，拿到语音的结果后再对这张图调一次超分工具
/// （验证图片卡片）；`MIAOCR_MOCK_DELAY_MS` 让它每次回答前停一会儿（验证「正在思考」）；
/// 回复里带一点 Markdown（验证排版）。
pub struct MockClient {
    calls: Mutex<u32>,
}

impl Default for MockClient {
    fn default() -> Self {
        Self {
            calls: Mutex::new(0),
        }
    }
}

/// 调试时给模拟模型的一张图片（`MIAOCR_MOCK_IMAGE`）。
fn mock_image() -> Option<String> {
    std::env::var("MIAOCR_MOCK_IMAGE")
        .ok()
        .filter(|path| !path.trim().is_empty())
}

/// 调试开关 `MIAOCR_MOCK_DELAY_MS`：模拟模型每次回答前停这么久（最多一分钟），模拟真实模型的延迟。
/// 脚本验证用：不设的话一轮对话瞬间跑完，拍不到「正在思考」和工具运行中的画面。
fn mock_delay() {
    let ms = std::env::var("MIAOCR_MOCK_DELAY_MS")
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0)
        .min(60_000);
    if ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// 模拟模型在回复里原样附上的附件说明最多这么多个字。
const MOCK_ECHO_CHARS: usize = 1200;

/// 用户消息里交给模型的附件说明（从 `[附件]` 或 `[选区]` 开始到结尾），没有时返回 `None`。
/// 模拟模型把它原样附在回复里，界面上就能核对模型实际收到了什么。
pub fn attachment_excerpt(user_message: &str) -> Option<String> {
    let start = user_message
        .find("[附件]")
        .or_else(|| user_message.find("[选区]"))?;
    let block = &user_message[start..];
    let mut text: String = block.chars().take(MOCK_ECHO_CHARS).collect();
    if block.chars().count() > MOCK_ECHO_CHARS {
        text.push('…');
    }
    Some(text)
}

impl LlmClient for MockClient {
    fn chat(&self, req: &llm::ChatRequest) -> Result<ChatResponse, String> {
        mock_delay();
        let call = {
            let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
            *calls += 1;
            *calls
        };
        let tool_result = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "tool")
            .map(|m| m.content.clone());
        let echo = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .and_then(|m| attachment_excerpt(&m.content))
            .map(|block| format!("\n\n模拟模型收到的附件说明：\n\n```text\n{block}\n```"))
            .unwrap_or_default();
        match (call, tool_result) {
            (1, _) | (_, None) => Ok(ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "mock-call-1".into(),
                    name: "app_tts".into(),
                    arguments: r#"{"text":"你好，这是喵Agent 的模拟回复。"}"#.into(),
                }],
            }),
            (2, Some(_)) if mock_image().is_some() => Ok(ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "mock-call-2".into(),
                    name: "app_superres".into(),
                    arguments: serde_json::json!({ "image_path": mock_image() }).to_string(),
                }],
            }),
            (_, Some(result)) => Ok(ChatResponse {
                content: format!(
                    "（模拟回复：接口地址填的是 mock://，没有连接真实模型。）\n\n\
                     我调用了「{}」工具。\n\n\
                     产出**已经摆在上面**，不用再去找文件。\n\n\
                     回复里的 `行内代码` 和下面这个列表用来检查 Markdown 排版：\n\n\
                     1. 语音卡片能放、能暂停\n2. 鼠标停在卡片上，外侧会出现「打开所在文件夹」\n\n\
                     ```text\nmiaocr-cli tts --text \"你好\" -o out.wav\n```\n\n\
                     它返回：\n\n> {}\n\n\
                     以上都是模拟的内容。{echo}",
                    mock_image().map(|_| "语音合成、图像超分").unwrap_or("语音合成"),
                    result
                ),
                tool_calls: Vec::new(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::ArtifactKind;

    #[test]
    fn system_prompt_has_identity_persona_and_mode() {
        let sp = build_system_prompt("test-model", "Windows 原生");
        let rendered = agent::render(&sp.assemble()).unwrap();
        assert!(rendered.contains("powered by test-model"));
        assert!(rendered.contains("Windows 原生"));
        assert!(rendered.contains("Default mode: observe"));
        // 朗读类的请求要调语音合成；产出不要贴路径
        assert!(rendered.contains("call `app_tts`"));
        assert!(rendered.contains("never paste file"));
        // 附件的约定排在各个工具说明的前面
        let attachments_at = rendered.find("[附件] block").expect("attachment guidance");
        assert!(rendered[attachments_at..].contains("`image_path` for images"));
        assert!(rendered[..attachments_at].find("[tool:").is_none(), "附件约定在工具说明之前");
        assert!(!rendered.contains("{{"));
    }

    #[test]
    fn snapshot_lists_region_and_engine() {
        let ctx = AgentContext {
            region: Some((10, 20, 300, 200)),
            backend: "Tesseract".into(),
            ocr_text: "hello".into(),
            ..AgentContext::default()
        };
        let body = snapshot_body(&ctx);
        assert!(body.contains("x=10, y=20, w=300, h=200"));
        assert!(body.contains("Active OCR engine: Tesseract"));
        assert!(body.contains("hello"));
    }

    #[test]
    fn empty_region_is_stated_explicitly() {
        let body = snapshot_body(&AgentContext::default());
        assert!(body.contains("region: none"));
        assert!(!body.contains("Latest OCR text"));
        assert!(!body.contains("Active OCR engine"), "没有引擎时不写这一行");
    }

    #[test]
    fn prompt_is_the_question_when_nothing_is_attached() {
        assert_eq!(user_prompt(None, "  你好 "), "你好");
        let ctx = AgentContext::default();
        assert_eq!(user_prompt(Some(&ctx), "你好"), "你好");
    }

    #[test]
    fn prompt_carries_attached_text() {
        let ctx = AgentContext {
            ocr_text: "开饭时间早上9点".into(),
            ..AgentContext::default()
        };
        let prompt = user_prompt(Some(&ctx), "翻译成英文");
        assert!(prompt.contains("开饭时间早上9点"));
        assert!(prompt.contains("我的问题：翻译成英文"));
        // 不带问题也可以：让模型解释这段文字
        let explain = user_prompt(Some(&ctx), "");
        assert!(explain.contains("请简要说明这段内容"));
    }

    fn attachment(kind: ArtifactKind, name: &str, ext: &str) -> Attachment {
        Attachment::new(kind, std::path::PathBuf::from(format!("C:/data/attachments/s1/{name}.{ext}")), name)
    }

    #[test]
    fn prompt_lists_attachments_by_kind() {
        let mut image = attachment(ArtifactKind::Image, "截图-181520", "png");
        image.artifact.width = Some(1920);
        image.artifact.height = Some(1080);
        image.bytes = 3_145_728;
        image.ocr = Some("文件  编辑  查看".into());
        let mut audio = attachment(ArtifactKind::Audio, "会议", "wav");
        audio.bytes = 2_200_000;
        let mut notes = attachment(ArtifactKind::File, "notes", "md");
        notes.bytes = 900;
        notes.text = Some("# 标题\n正文".into());
        let other = attachment(ArtifactKind::File, "设计稿", "pdf");
        let ctx = AgentContext {
            attachments: vec![image, audio, notes, other],
            ..AgentContext::default()
        };

        let prompt = user_prompt(Some(&ctx), "总结一下");
        assert!(prompt.starts_with("总结一下\n\n[附件] 共 4 个："));
        assert!(prompt.contains("1. 图片「截图-181520」，1920×1080，3.0 MB，文件：`C:/data/attachments/s1/截图-181520.png`"));
        assert!(prompt.contains("   本机 OCR 识别到的文字：\n   文件  编辑  查看"));
        assert!(prompt.contains("2. 音频「会议」，2.1 MB，文件：`C:/data/attachments/s1/会议.wav`"));
        assert!(prompt.contains("调用 app_asr 工具，audio_path 填上面的路径"));
        assert!(prompt.contains("3. 文本文件「notes」，900 B，文件：`C:/data/attachments/s1/notes.md`，内容：\n   # 标题\n   正文"));
        assert!(prompt.contains("4. 文件「设计稿」，文件：`C:/data/attachments/s1/设计稿.pdf`"));
        assert!(prompt.contains("没有能读取这种文件内容的工具"));
        assert!(prompt.contains("用 app_ocr / app_tagging / app_classify 等工具，image_path 填上面的路径"));

        // 不写问题也行：让模型看附件
        let opening = user_prompt(Some(&ctx), "  ");
        assert!(opening.starts_with("我发来了一些附件，请看下面的内容。\n\n[附件]"));
        // 没识别出文字的图片如实说明
        let blank = AgentContext {
            attachments: vec![attachment(ArtifactKind::Image, "照片", "jpg")],
            ..AgentContext::default()
        };
        let prompt = user_prompt(Some(&blank), "这是什么");
        assert!(prompt.contains("1. 图片「照片」，文件：`C:/data/attachments/s1/照片.jpg`"));
        assert!(prompt.contains("没有从这张图里识别到文字"));
    }

    /// 识别文字和文件内容太长时只带前面一段，并注明截断
    #[test]
    fn long_attachment_content_is_cut() {
        let mut image = attachment(ArtifactKind::Image, "长图", "png");
        image.ocr = Some("字".repeat(ATTACHMENT_OCR_CHARS + 10));
        let mut text = attachment(ArtifactKind::File, "长文", "txt");
        text.text = Some("行".repeat(ATTACHMENT_TEXT_CHARS + 5));
        let ctx = AgentContext {
            attachments: vec![image, text],
            ..AgentContext::default()
        };
        let prompt = user_prompt(Some(&ctx), "");
        assert!(prompt.contains(&format!("只带了前 {ATTACHMENT_OCR_CHARS} 个字")));
        assert!(prompt.contains(&format!("只带了前 {ATTACHMENT_TEXT_CHARS} 个字")));
        assert!(!prompt.contains(&"字".repeat(ATTACHMENT_OCR_CHARS + 1)));
    }

    #[test]
    fn prompt_describes_the_pinned_region() {
        let mut image = attachment(ArtifactKind::Image, "选区-182001", "png");
        image.ocr = Some("晚上好".into());
        let ctx = AgentContext {
            region: Some((10, 20, 300, 200)),
            region_snapshot: Some(RegionSnapshot {
                region: (10, 20, 300, 200),
                image: Some(image),
                error: None,
            }),
            ..AgentContext::default()
        };
        let prompt = user_prompt(Some(&ctx), "这是什么");
        assert!(prompt.contains("[选区] 用户在屏幕上框选了一块区域（x=10, y=20, w=300, h=200）"));
        assert!(prompt.contains("发送这条消息时它显示的画面：`C:/data/attachments/s1/选区-182001.png`"));
        assert!(prompt.contains("本机 OCR 识别到的文字：\n   晚上好"));
        assert!(prompt.contains("用 ocr_read 工具按上面的坐标随时读取"));

        // 读取失败时如实告诉模型，不影响发出
        let failed = AgentContext {
            region_snapshot: Some(RegionSnapshot {
                region: (0, 0, 10, 10),
                image: None,
                error: Some("屏幕上没有这块区域".into()),
            }),
            ..AgentContext::default()
        };
        let prompt = user_prompt(Some(&failed), "看看");
        assert!(prompt.contains("读取这块区域失败了：屏幕上没有这块区域"));
        assert!(prompt.starts_with("看看\n\n[选区]"));
        // 快照里也说明这块区域可以随时再读
        let body = snapshot_body(&ctx);
        assert!(body.contains("call `ocr_read` with these coordinates"));
    }

    #[test]
    fn attachment_round_trips_and_skips_the_transient_text() {
        let mut attachment = attachment(ArtifactKind::Image, "a", "png");
        attachment.bytes = 12;
        attachment.ocr = Some("你好".into());
        attachment.text = Some("不落盘".into());
        let json = serde_json::to_string(&attachment).unwrap();
        assert!(json.contains("\"kind\":\"image\""), "{json}");
        assert!(json.contains("\"path\""));
        assert!(!json.contains("不落盘"));
        let back: Attachment = serde_json::from_str(&json).unwrap();
        assert_eq!(back.artifact.kind, ArtifactKind::Image);
        assert_eq!(back.bytes, 12);
        assert_eq!(back.ocr.as_deref(), Some("你好"));
        assert_eq!(back.text, None);
        // 旧记录里的附件没有 bytes / ocr 字段也能读
        let old = r#"{"kind":"file","path":"C:/x/a.pdf","label":"a.pdf","width":null,"height":null,"seconds":null}"#;
        let back: Attachment = serde_json::from_str(old).unwrap();
        assert_eq!(back.bytes, 0);
        assert_eq!(back.ocr, None);
    }

    #[test]
    fn sizes_and_text_files_are_classified() {
        assert_eq!(size_label(512), "512 B");
        assert_eq!(size_label(3_145_728), "3.0 MB");
        assert_eq!(size_label(2_200_000), "2.1 MB");
        assert_eq!(size_label(900), "900 B");
        assert!(is_text_file(std::path::Path::new("C:/x/NOTES.MD")));
        assert!(is_text_file(std::path::Path::new("a.srt")));
        assert!(!is_text_file(std::path::Path::new("a.pdf")));
        assert!(!is_text_file(std::path::Path::new("a.png")));
    }

    /// 模拟模型把交给模型的附件说明原样附在回复里；没有附件时回复里没有这一段
    #[test]
    fn mock_client_echoes_the_attachment_block() {
        let client = MockClient::default();
        let messages = |user: &str| {
            vec![
                ChatMessage::new("user", user),
                ChatMessage::tool_result("mock-call-1", "已生成音频：x.wav"),
            ]
        };
        let plain = client
            .chat(&llm::ChatRequest {
                model: String::new(),
                messages: messages("你好"),
                tools: Vec::new(),
            })
            .unwrap();
        assert!(!plain.content.contains("附件说明"));

        let user = "看看\n\n[附件] 共 1 个：\n1. 图片「a.png」，文件：`C:/a.png`";
        let with = client
            .chat(&llm::ChatRequest {
                model: String::new(),
                messages: messages(user),
                tools: Vec::new(),
            })
            .unwrap();
        assert!(with.content.contains("模拟模型收到的附件说明"));
        assert!(with.content.contains("```text\n[附件] 共 1 个：\n1. 图片「a.png」，文件：`C:/a.png`\n```"));
        assert_eq!(attachment_excerpt("问题"), None);
        assert!(attachment_excerpt("问题\n\n[选区] 用户在屏幕上框选了一块区域").is_some());
    }

    #[test]
    fn mock_is_selected_by_base_url() {
        let config = AgentConfig {
            base_url: "mock://x".into(),
            ..AgentConfig::default()
        };
        assert!(is_mock(&config));
        assert!(config_error(&config).is_none(), "模拟接口不需要 API Key");
        assert!(config_error(&AgentConfig::default()).is_some());
    }

    /// 模拟模型第一次调工具，拿到结果后复述。
    #[test]
    fn mock_client_calls_a_tool_then_echoes() {
        let client = MockClient::default();
        let first = client
            .chat(&llm::ChatRequest {
                model: String::new(),
                messages: vec![ChatMessage::new("user", "hi")],
                tools: Vec::new(),
            })
            .unwrap();
        assert_eq!(first.tool_calls[0].name, "app_tts");
        let second = client
            .chat(&llm::ChatRequest {
                model: String::new(),
                messages: vec![
                    ChatMessage::new("user", "hi"),
                    ChatMessage::tool_result("mock-call-1", "已生成音频：x.wav"),
                ],
                tools: Vec::new(),
            })
            .unwrap();
        assert!(second.tool_calls.is_empty());
        assert!(second.content.contains("已生成音频：x.wav"));
    }

    #[test]
    fn args_are_summarized() {
        let args = serde_json::json!({ "text": "你好 世界", "image_path": "C:\\shots\\a.png" });
        assert_eq!(summarize_args(&args, 80), "你好 世界，a.png");
        assert_eq!(summarize_args(&serde_json::json!({ "region": [0, 0, 800, 600] }), 80), "0,0,800,600");
        assert_eq!(summarize_args(&serde_json::json!({ "speed": 1.2, "fast": true }), 80), "1.2，true");
        assert_eq!(summarize_args(&serde_json::json!({}), 80), "");
        assert_eq!(summarize_args(&serde_json::json!("a b"), 80), "ab");
        assert_eq!(summarize_args(&args, 10), "你好 世界，a.pn…");
        assert_eq!(summarize_args(&args, 10).chars().count(), 11);
    }

    /// 没配置接口时，一轮对话以明确的错误结束，不会去发请求。
    #[test]
    fn turn_without_api_key_finishes_with_a_hint() {
        let (tx, rx) = smol::channel::unbounded();
        chat_turn(
            &AgentConfig::default(),
            None,
            "你好",
            Vec::new(),
            Arc::new(AtomicBool::new(false)),
            tx,
        );
        let event = smol::block_on(rx.recv()).unwrap();
        match event {
            ChatEvent::Finished { answer, stopped } => {
                assert!(!stopped);
                assert!(answer.unwrap_err().contains("API Key"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
