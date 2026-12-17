//! Agent 桥接：组装 miaocr 系统提示词并调用 LLM，把「眼睛」与「大脑」接起来。
//!
//! 「问 AI」页面在 `pages/chat.rs`；这里负责提示词组装、模型接口的选择，
//! 以及一轮对话的执行（工具调用逐条回报给界面、中途可以停）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agent::{order, render_context_snapshot, Artifact, PromptContext, PromptSection, SystemPrompt, ToolOutput, ToolRegistry, TurnObserver};
use llm::{ChatMessage, ChatResponse, LlmClient, OpenAiCompatibleClient, ToolCall};
use serde_json::Value;
use smol::channel::Sender;

use crate::settings::AgentConfig;

/// 交给 Agent 的运行时事实（进入 user-role 动态上下文快照）。
#[derive(Clone, Default)]
pub struct AgentContext {
    /// 当前选区 (x, y, w, h)，None 表示尚未选区。
    pub region: Option<(i32, i32, u32, u32)>,
    /// 当前 OCR 引擎的展示名。
    pub backend: String,
    /// 最近一次识别结果。
    pub ocr_text: String,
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
        Some((x, y, w, h)) => lines.push(format!("Selected screen region: x={x}, y={y}, w={w}, h={h}")),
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

/// 交给模型的用户消息：没有附带的识别文字时就是问题本身。
pub fn user_prompt(ctx: Option<&AgentContext>, question: &str) -> String {
    let question = question.trim();
    let Some(ctx) = ctx.filter(|ctx| !ctx.ocr_text.trim().is_empty()) else {
        return question.to_string();
    };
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
        Some("还没有配置大模型接口：请到「设置 → 问 AI」里填好 API Key".to_string())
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
/// （验证图片卡片）；回复里带一点 Markdown（验证排版）。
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

impl LlmClient for MockClient {
    fn chat(&self, req: &llm::ChatRequest) -> Result<ChatResponse, String> {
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
                     1. 语音卡片能放、能暂停\n2. 图片卡片点一下就打开\n\n\
                     ```text\nmiaocr-cli tts --text \"你好\" -o out.wav\n```\n\n\
                     它返回：\n\n> {}\n\n\
                     以上都是模拟的内容。",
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
        assert!(!rendered.contains("{{"));
    }

    #[test]
    fn snapshot_lists_region_and_engine() {
        let ctx = AgentContext {
            region: Some((10, 20, 300, 200)),
            backend: "Tesseract".into(),
            ocr_text: "hello".into(),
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
