//! Agent 循环：组装系统提示词 → 调 LLM →（可选）执行工具 → 返回回复。

use crate::{render, SystemPrompt, ToolOutput, ToolRegistry};
use llm::{ChatMessage, ChatRequest, LlmClient};
use serde_json::Value;

/// 一轮对话被用户叫停时返回的错误内容。
pub const CANCELLED: &str = "__cancelled__";

/// 一轮对话的观察者：界面用它显示「正在调用哪个工具」，也可以中途叫停。
pub trait TurnObserver: Send + Sync {
    /// 模型请求调用一个工具，执行之前。
    fn on_tool_call(&self, _name: &str, _args: &Value) {}
    /// 工具执行完了。失败也算（`output.text` 以 `error:` 开头）；产出的图片、音频
    /// 在 `output.artifacts` 里，界面拿去画卡片。
    fn on_tool_result(&self, _name: &str, _output: &ToolOutput) {}
    /// 返回 true 表示用户要求停止。每次调模型、每个工具执行之前都会检查。
    fn cancelled(&self) -> bool {
        false
    }
}

/// 什么都不做的观察者。
struct NoObserve;

impl TurnObserver for NoObserve {}

/// 一个 Agent：持有系统提示词组装器与 LLM 客户端。
pub struct Agent<'a> {
    prompt: SystemPrompt,
    client: &'a dyn LlmClient,
}

impl<'a> Agent<'a> {
    pub fn new(prompt: SystemPrompt, client: &'a dyn LlmClient) -> Self {
        Self { prompt, client }
    }

    fn render_system(&self) -> Result<String, String> {
        let assembly = self.prompt.assemble();
        render(&assembly).map_err(|e| e.to_string())
    }

    /// 单轮：组装 system prompt + 用户消息，调 LLM，返回回复文本。
    pub fn run(&self, user_msg: &str, model: &str) -> Result<String, String> {
        let system = self.render_system()?;
        let messages = vec![
            ChatMessage::new("system", system),
            ChatMessage::new("user", user_msg),
        ];
        let req = ChatRequest {
            model: model.to_string(),
            messages,
            tools: Vec::new(),
        };
        let resp = self.client.chat(&req)?;
        Ok(resp.content)
    }

    /// 多轮工具调用：LLM 可请求工具，执行结果回传，直到给出最终回复。
    pub fn run_with_tools(
        &self,
        user_msg: &str,
        model: &str,
        registry: &ToolRegistry,
    ) -> Result<String, String> {
        self.run_with_tools_ctx(user_msg, model, registry, None)
    }

    /// 同 [`Self::run_with_tools`]，但把运行时上下文快照（user-role）前置到首条用户消息。
    pub fn run_with_tools_ctx(
        &self,
        user_msg: &str,
        model: &str,
        registry: &ToolRegistry,
        runtime_context: Option<&str>,
    ) -> Result<String, String> {
        let mut history = Vec::new();
        self.run_turn(&mut history, user_msg, model, registry, runtime_context)
    }

    /// 多轮对话 + 工具调用。
    ///
    /// `history` 是该会话的历史消息（只含 user / assistant / tool，不含 system），
    /// 本轮产生的 user、assistant、tool 消息都会追加进去，供下一轮继续使用。
    /// 返回本轮最终助手回复。
    pub fn run_turn(
        &self,
        history: &mut Vec<ChatMessage>,
        user_msg: &str,
        model: &str,
        registry: &ToolRegistry,
        runtime_context: Option<&str>,
    ) -> Result<String, String> {
        self.run_turn_observed(history, user_msg, model, registry, runtime_context, &NoObserve)
    }

    /// 同 [`Self::run_turn`]，另外把途中的工具调用报告给 `observer`，
    /// 并在它要求停止时以 [`CANCELLED`] 结束。出错或被叫停时 `history` 里
    /// 已经写进去的半截消息不会回滚，调用方想保留干净的旧会话就传克隆。
    pub fn run_turn_observed(
        &self,
        history: &mut Vec<ChatMessage>,
        user_msg: &str,
        model: &str,
        registry: &ToolRegistry,
        runtime_context: Option<&str>,
        observer: &dyn TurnObserver,
    ) -> Result<String, String> {
        let system = self.render_system()?;
        let user_content = match runtime_context {
            Some(ctx) if !ctx.is_empty() => format!("{ctx}\n\n{user_msg}"),
            _ => user_msg.to_string(),
        };

        trim_history(history);
        history.push(ChatMessage::new("user", user_content));

        let tools = registry.to_openai_tools();
        for _ in 0..8 {
            if observer.cancelled() {
                return Err(CANCELLED.to_string());
            }
            let mut messages = Vec::with_capacity(history.len() + 1);
            messages.push(ChatMessage::new("system", system.clone()));
            messages.extend(history.iter().cloned());

            let req = ChatRequest {
                model: model.to_string(),
                messages,
                tools: tools.clone(),
            };
            let resp = self.client.chat(&req)?;
            if !resp.has_tool_calls() {
                history.push(ChatMessage::new("assistant", resp.content.clone()));
                return Ok(resp.content);
            }

            let tool_calls = resp.tool_calls;
            history.push(ChatMessage::assistant_with_tool_calls(tool_calls.clone()));
            for tc in &tool_calls {
                if observer.cancelled() {
                    return Err(CANCELLED.to_string());
                }
                let args: Value =
                    serde_json::from_str(&tc.arguments).unwrap_or_else(|_| serde_json::json!({}));
                observer.on_tool_call(&tc.name, &args);
                let output = registry
                    .execute_output(&tc.name, args)
                    .unwrap_or_else(|e| ToolOutput::error(e));
                observer.on_tool_result(&tc.name, &output);
                history.push(ChatMessage::tool_result(tc.id.clone(), output.text));
            }
        }
        Err("tool loop exceeded max iterations".into())
    }
}

/// 会话历史上限。超出后从最早的一轮 user 消息开始丢弃，保证不会把
/// assistant(tool_calls) 和后续 tool 结果拆散，避免破坏 OpenAI 消息配对。
const MAX_HISTORY_MESSAGES: usize = 40;

fn trim_history(history: &mut Vec<ChatMessage>) {
    if history.len() <= MAX_HISTORY_MESSAGES {
        return;
    }
    let keep_from = history.len() - MAX_HISTORY_MESSAGES;
    if let Some(offset) = history[keep_from..]
        .iter()
        .position(|message| message.role == "user")
    {
        history.drain(..keep_from + offset);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{order, PromptSection};
    use llm::{CaptureClient, ChatResponse, ScriptedClient, ToolCall};
    use serde_json::Value;

    #[test]
    fn agent_assembles_system_prompt_then_calls_client() {
        let mut sp = SystemPrompt::new();
        sp.add_section(PromptSection::new(
            "agent:identity",
            order::IDENTITY,
            "You are Mia Agent.",
        ))
        .unwrap();

        let client = CaptureClient::new("hello from llm");
        let agent = Agent::new(sp, &client);

        let answer = agent.run("what's on screen?", "test-model").unwrap();
        assert_eq!(answer, "hello from llm");

        let req = client.last_request().unwrap();
        assert_eq!(req.model, "test-model");
        assert_eq!(req.messages.len(), 2);
        assert_eq!(req.messages[0].role, "system");
        assert_eq!(req.messages[1].content, "what's on screen?");
    }

    struct EchoTool;

    impl crate::Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Echo back the input"
        }
        fn run(&self, args: Value) -> Result<String, String> {
            Ok(args["text"].as_str().unwrap_or("").to_string())
        }
    }

    #[test]
    fn run_turn_reuses_history_across_turns() {
        let mut sp = SystemPrompt::new();
        sp.add_section(PromptSection::new("agent:identity", -100, "You are Mia."))
            .unwrap();

        let client = CaptureClient::new("answer");
        let agent = Agent::new(sp, &client);
        let registry = ToolRegistry::new();
        let mut history = Vec::new();

        agent
            .run_turn(&mut history, "first question", "test-model", &registry, None)
            .unwrap();
        agent
            .run_turn(
                &mut history,
                "second question",
                "test-model",
                &registry,
                Some("Current runtime context: region x=1"),
            )
            .unwrap();

        assert_eq!(history.len(), 4);
        assert_eq!(history[0].role, "user");
        assert_eq!(history[1].role, "assistant");
        assert_eq!(history[2].role, "user");
        assert_eq!(history[3].role, "assistant");

        let req = client.last_request().unwrap();
        assert_eq!(req.messages.len(), 4); // system + user/assistant/user
        assert_eq!(req.messages[1].content, "first question");
        assert_eq!(req.messages[2].content, "answer");
        assert!(req.messages[3].content.contains("second question"));
        assert!(req.messages[3].content.starts_with("Current runtime context"));
    }

    #[test]
    fn trim_history_starts_at_a_user_message() {
        let mut history: Vec<ChatMessage> = (0..46)
            .map(|i| ChatMessage::new(if i % 2 == 0 { "user" } else { "assistant" }, i.to_string()))
            .collect();
        trim_history(&mut history);
        assert_eq!(history.len(), MAX_HISTORY_MESSAGES);
        assert_eq!(history[0].role, "user");
    }

    #[test]
    fn run_with_tools_executes_tool_then_returns_final() {
        let mut sp = SystemPrompt::new();
        sp.add_section(PromptSection::new("agent:identity", -100, "You are Mia."))
            .unwrap();

        // 第一轮返回 tool_calls，第二轮返回纯文本
        let client = ScriptedClient::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "echo".into(),
                    arguments: r#"{"text":"hi"}"#.into(),
                }],
            },
            ChatResponse {
                content: "final answer".into(),
                tool_calls: Vec::new(),
            },
        ]);

        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(EchoTool));

        let agent = Agent::new(sp, &client);
        let answer = agent
            .run_with_tools("use echo", "test-model", &registry)
            .unwrap();
        assert_eq!(answer, "final answer");

        // 第二轮请求应包含工具结果消息
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let second = &requests[1];
        assert!(second
            .messages
            .iter()
            .any(|m| m.role == "tool" && m.content == "hi"));
    }

    /// 记录工具调用的观察者，并在看到第一个工具之后要求停止。
    struct StopAfterFirstTool {
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl TurnObserver for StopAfterFirstTool {
        fn on_tool_call(&self, name: &str, _args: &Value) {
            self.calls.lock().unwrap().push(name.to_string());
        }
        fn cancelled(&self) -> bool {
            !self.calls.lock().unwrap().is_empty()
        }
    }

    #[test]
    fn observer_sees_tool_calls_and_can_stop_the_turn() {
        let mut sp = SystemPrompt::new();
        sp.add_section(PromptSection::new("agent:identity", -100, "You are Mia."))
            .unwrap();
        // 第一轮请求工具，第二轮本该给出最终回复
        let client = ScriptedClient::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "echo".into(),
                    arguments: r#"{"text":"hi"}"#.into(),
                }],
            },
            ChatResponse {
                content: "never reached".into(),
                tool_calls: Vec::new(),
            },
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(EchoTool));
        let agent = Agent::new(sp, &client);
        let observer = StopAfterFirstTool {
            calls: std::sync::Mutex::new(Vec::new()),
        };

        let mut history = Vec::new();
        let err = agent
            .run_turn_observed(
                &mut history,
                "use echo",
                "test-model",
                &registry,
                None,
                &observer,
            )
            .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert_eq!(*observer.calls.lock().unwrap(), vec!["echo"]);
        // 第一个工具照常执行并记进历史，但模型不会被再问一次
        assert!(history.iter().any(|m| m.role == "tool" && m.content == "hi"));
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }

    /// 工具的产出会交给观察者；进历史的只有回给模型的文字。
    #[test]
    fn observer_receives_artifacts_and_history_gets_only_text() {
        use std::sync::Mutex;

        struct Recorder(Mutex<Vec<(String, ToolOutput)>>);
        impl TurnObserver for Recorder {
            fn on_tool_result(&self, name: &str, output: &ToolOutput) {
                self.0.lock().unwrap().push((name.to_string(), output.clone()));
            }
        }
        struct FileTool;
        impl crate::Tool for FileTool {
            fn name(&self) -> &str {
                "file"
            }
            fn description(&self) -> &str {
                "produces a file"
            }
            fn run(&self, _args: Value) -> Result<String, String> {
                Ok(String::new())
            }
            fn run_output(&self, _args: Value) -> Result<ToolOutput, String> {
                Ok(ToolOutput {
                    text: "已生成音频".into(),
                    artifacts: vec![crate::Artifact {
                        kind: crate::ArtifactKind::Audio,
                        path: std::path::PathBuf::from("out.wav"),
                        label: "音频 · 1.5 秒".into(),
                        ..crate::Artifact::default()
                    }],
                })
            }
        }
        let mut sp = SystemPrompt::new();
        sp.add_section(PromptSection::new("agent:identity", -100, "You are Mia."))
            .unwrap();
        let client = ScriptedClient::new(vec![
            ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "file".into(),
                    arguments: "{}".into(),
                }],
            },
            ChatResponse {
                content: "done".into(),
                tool_calls: Vec::new(),
            },
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(FileTool));
        let agent = Agent::new(sp, &client);
        let observer = Recorder(Mutex::new(Vec::new()));
        let mut history = Vec::new();
        agent
            .run_turn_observed(&mut history, "make one", "test-model", &registry, None, &observer)
            .unwrap();
        let seen = observer.0.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "file");
        assert_eq!(seen[0].1.artifacts.len(), 1);
        // 历史里的工具消息只有文字，不带产出的路径之类
        let tool_message = history.iter().find(|m| m.role == "tool").unwrap();
        assert_eq!(tool_message.content, "已生成音频");
    }

    #[test]
    fn observer_can_stop_before_the_first_request() {
        struct Stop;
        impl TurnObserver for Stop {
            fn cancelled(&self) -> bool {
                true
            }
        }
        let mut sp = SystemPrompt::new();
        sp.add_section(PromptSection::new("agent:identity", -100, "You are Mia."))
            .unwrap();
        let client = CaptureClient::new("unused");
        let agent = Agent::new(sp, &client);
        let mut history = Vec::new();
        let err = agent
            .run_turn_observed(
                &mut history,
                "hello",
                "test-model",
                &ToolRegistry::new(),
                None,
                &Stop,
            )
            .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert!(client.last_request().is_none());
    }
}