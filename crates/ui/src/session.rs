//! 会话记录：一个会话一个 JSONL 文件（`~/.miaocr/sessions/<会话id>.jsonl`），一行一条记录。
//! 这里只管记录的读写，不认识界面；首页（`pages/chat.rs`）把对话写成记录，启动时读回最新的一份。
//!
//! 会话 id 是会话开始的时刻（`20261217-154102`），也是文件名；「问 AI」里工具产出的文件名以它开头
//!（见 `miaocr_cli::paths`）。记录的种类见 [`Record`]，一行长这样：
//!
//! ```text
//! {"type":"meta","version":1,"id":"20261217-154102","created":"2026-12-17 15:41:02","model":"deepseek-chat"}
//! {"type":"user","text":"这张图里写了什么","attachments":[{"kind":"image","path":"…","label":"截图-181520.png","width":1920,"height":1080,"bytes":3145728,"ocr":"…"}]}
//! {"type":"region","region":[0,0,1280,720]}
//! {"type":"tool_call","name":"app_tts","detail":"文字：你好"}
//! {"type":"tool_result","name":"app_tts","state":"done","artifacts":[{"kind":"audio","path":"…","label":"音频 · 1.2 秒",…}]}
//! {"type":"assistant","text":"读好了。"}
//! {"type":"history","messages":[…],"full":false}
//! {"type":"notice","kind":"stopped","text":"已停止"}
//! ```
//!
//! 文件一直开着，每条记录写完就 flush，程序随时被关都不丢已经记下的。最后一行可能没写完：
//! 读的时候丢掉它，接着写之前先补上换行。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::SystemTime;

use agent::Artifact;
use llm::ChatMessage;
use miaocr_cli::paths;
use serde::{Deserialize, Serialize};

use crate::agent_bridge::Attachment;

/// 记录格式的版本；以后改了结构就加一。
pub const VERSION: u32 = 1;

/// 屏幕上的一块区域（物理像素）。
pub type Region = (i32, i32, u32, u32);

/// 会话文件里的一行。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    /// 第一行：版本、会话 id、开始时刻、用的模型。
    Meta {
        version: u32,
        id: String,
        created: String,
        model: String,
    },
    /// 用户发的一句话和它带的附件（截图、选区的画面、图片、文件）。之后到回答之前是这个工具、那个工具的调用。
    /// `attachments` 是后来加的，旧记录里没有它。
    User {
        text: String,
        #[serde(default)]
        attachments: Vec<Attachment>,
    },
    /// 用户框选了屏幕上的一块区域（之后每条消息都带上它的当前内容），或者取消了选区。
    Region { region: Option<Region> },
    ToolCall { name: String, detail: String },
    ToolResult {
        name: String,
        state: ToolEnd,
        /// 这次调用产出的文件。
        artifacts: Vec<Artifact>,
    },
    /// 模型的回答（这一轮正常结束）。
    Assistant { text: String },
    /// 这一轮没有回答：被停了，或者出错了。
    Notice { kind: NoticeKind, text: String },
    /// 这一轮结束后，交给模型的历史怎么变了，见 [`history_update`]。
    History {
        messages: Vec<ChatMessage>,
        full: bool,
    },
}

/// 工具调用的结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEnd {
    Done,
    Failed,
    /// 被用户点了「停止」。
    Stopped,
}

/// 没有回答的那一轮是怎么回事。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Stopped,
    Error,
}

/// 一轮结束后，交给模型的历史从 `before` 变成了 `after`。多数时候只是往后加了消息：记下新加的那几条
///（`full = false`）。对话太长时最早的几轮会被丢掉，前面对不上了：那就整份记下来（`full = true`）。
pub fn history_update(before: &[ChatMessage], after: &[ChatMessage]) -> Record {
    if before.len() <= after.len() && after[..before.len()] == *before {
        Record::History {
            messages: after[before.len()..].to_vec(),
            full: false,
        }
    } else {
        Record::History {
            messages: after.to_vec(),
            full: true,
        }
    }
}

/// 记录里交给模型的全部历史：`full` 的整份替换，其余往后接。
pub fn history_of(records: &[Record]) -> Vec<ChatMessage> {
    let mut history = Vec::new();
    for record in records {
        if let Record::History { messages, full } = record {
            if *full {
                history = messages.clone();
            } else {
                history.extend(messages.iter().cloned());
            }
        }
    }
    history
}

/// 记录里最后生效的选区：`None` 表示没有绑定（或者绑定后又取消了）。
pub fn region_of(records: &[Record]) -> Option<Region> {
    records
        .iter()
        .rev()
        .find_map(|record| match record {
            Record::Region { region } => Some(*region),
            _ => None,
        })
        .flatten()
}

/// 一个会话的写入端：文件一直开着，每条记录写完就 flush。
pub struct SessionWriter {
    file: File,
    id: String,
}

impl SessionWriter {
    /// 新开一个会话：文件名是现在的时刻，第一行是 meta。同一秒里已经开过一次（新开对话后马上又发）
    /// 文件名后面就多一个 `-2`。
    pub fn create(data_dir: &Path, model: &str) -> io::Result<Self> {
        let path = paths::unused_path_in(
            &paths::sessions_dir_in(data_dir),
            &paths::now_local().stamp(),
            "jsonl",
        )?;
        let mut writer = Self {
            file: File::create(&path)?,
            id: file_stem(&path),
        };
        let now = paths::now_local();
        writer.append(&Record::Meta {
            version: VERSION,
            id: writer.id.clone(),
            created: now.display(),
            model: model.to_string(),
        })?;
        Ok(writer)
    }

    /// 接着写一个已有的会话（启动时恢复上一次）。`torn_tail`：文件最后一行没写完，先补上换行，
    /// 新的一行才是新的一行。
    pub fn open(data_dir: &Path, id: &str, torn_tail: bool) -> io::Result<Self> {
        let path = paths::session_file_in(data_dir, id);
        let mut file = OpenOptions::new().append(true).open(&path)?;
        if torn_tail {
            file.write_all(b"\n")?;
        }
        Ok(Self {
            file,
            id: id.to_string(),
        })
    }

    /// 会话 id（也是文件名）。
    pub fn id(&self) -> &str {
        &self.id
    }

    /// 追加一行：整行一次写进去，再 flush。
    pub fn append(&mut self, record: &Record) -> io::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.flush()
    }
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("session")
        .to_string()
}

/// 读回来的一个会话。
#[derive(Debug)]
pub struct Loaded {
    /// 会话 id（文件名）。
    pub id: String,
    /// 文件里的记录，按顺序。空行跳过。
    pub records: Vec<Record>,
    /// 最后一行没写完（程序中途被关），已经丢掉了。
    pub torn_tail: bool,
    /// 中间读不懂的行数：写文件的时候出了岔子，跳过了。
    pub damaged: usize,
}

/// 最新的一个会话：`sessions/` 里最近改过的那个文件。目录没有、或者还没有会话，就是 `None`。
pub fn load_latest(data_dir: &Path) -> Option<Loaded> {
    let latest = std::fs::read_dir(paths::sessions_dir_in(data_dir))
        .ok()?
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .max_by_key(|entry| {
            // 时间要打开文件去问：目录项里带着的那份可能还是旧的
            (
                std::fs::metadata(entry.path())
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH),
                entry.file_name(),
            )
        })?
        .path();
    let id = latest.file_stem()?.to_str()?.to_string();
    let text = std::fs::read_to_string(&latest).ok()?;
    let Parsed {
        records,
        torn_tail,
        damaged,
    } = parse(&text);
    Some(Loaded {
        id,
        records,
        torn_tail,
        damaged,
    })
}

struct Parsed {
    records: Vec<Record>,
    torn_tail: bool,
    damaged: usize,
}

/// 一行一条记录。读不懂的行丢掉：中间的记一条数，最后一行是程序中途被关，正常现象。
fn parse(text: &str) -> Parsed {
    let lines: Vec<&str> = text.lines().collect();
    let mut parsed = Parsed {
        records: Vec::new(),
        torn_tail: false,
        damaged: 0,
    };
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Record>(line) {
            Ok(record) => parsed.records.push(record),
            Err(_) if index + 1 == lines.len() => parsed.torn_tail = true,
            Err(_) => parsed.damaged += 1,
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::ArtifactKind;
    use llm::ToolCall;
    use std::path::PathBuf;

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("miaocr-session-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_turn(question: &str, answer: &str, tool: &str) -> Vec<Record> {
        let artifact = Artifact {
            kind: ArtifactKind::Audio,
            path: PathBuf::from("output/2026-12-17/20261217-154102-tts-154105.wav"),
            label: "音频 · 1.2 秒".into(),
            width: None,
            height: None,
            seconds: Some(1.2),
        };
        let call = ToolCall {
            id: "call_1".into(),
            name: "app_tts".into(),
            arguments: "{\"text\":\"你好\"}".into(),
        };
        vec![
            Record::User {
                text: question.into(),
                attachments: Vec::new(),
            },
            Record::ToolCall {
                name: "app_tts".into(),
                detail: format!("文字：{tool}"),
            },
            Record::ToolResult {
                name: "app_tts".into(),
                state: ToolEnd::Done,
                artifacts: vec![artifact],
            },
            Record::Assistant {
                text: answer.into(),
            },
            history_update(
                &[],
                &[
                    ChatMessage::new("user", question),
                    ChatMessage::assistant_with_tool_calls(vec![call.clone()]),
                    ChatMessage::tool_result("call_1", "已合成"),
                    ChatMessage::new("assistant", answer),
                ],
            ),
        ]
    }

    /// 各种记录写进去再读出来是同一份；文件在 `sessions/<会话id>.jsonl`，第一行是 meta
    #[test]
    fn records_round_trip_through_jsonl() {
        let dir = temp_data_dir("round-trip");
        let mut writer = SessionWriter::create(&dir, "deepseek-chat").unwrap();
        let id = writer.id().to_string();
        assert!(
            paths::session_file_in(&dir, &id).is_file(),
            "文件在 sessions/<会话id>.jsonl"
        );
        assert_eq!(id.len(), 15, "20261217-154102：{id}");
        assert_eq!(&id[8..9], "-");

        let mut written = sample_turn("把「你好」读出来", "读好了。", "你好");
        written.push(Record::Notice {
            kind: NoticeKind::Stopped,
            text: "已停止".into(),
        });
        written.push(Record::Notice {
            kind: NoticeKind::Error,
            text: "接口返回 401".into(),
        });
        // 对话长了，最早的一轮被丢掉：整份历史记下来
        let before = vec![
            ChatMessage::new("user", "第一问"),
            ChatMessage::new("assistant", "第一答"),
            ChatMessage::new("user", "第二问"),
            ChatMessage::new("assistant", "第二答"),
        ];
        let mut after = before[2..].to_vec();
        after.push(ChatMessage::new("user", "第三问"));
        after.push(ChatMessage::new("assistant", "第三答"));
        assert_eq!(
            history_update(&before, &after),
            Record::History {
                messages: after.clone(),
                full: true
            }
        );
        // 只是往后加：只记新加的
        let mut longer = before.clone();
        longer.push(ChatMessage::new("user", "再问"));
        assert_eq!(
            history_update(&before, &longer),
            Record::History {
                messages: vec![ChatMessage::new("user", "再问")],
                full: false
            }
        );
        // 历史没变（这一轮没答完）：什么都不记
        assert_eq!(
            history_update(&before, &before),
            Record::History {
                messages: vec![],
                full: false
            }
        );
        written.push(history_update(&before, &after));
        for record in &written {
            writer.append(record).unwrap();
        }

        let loaded = load_latest(&dir).unwrap();
        assert_eq!(loaded.id, id);
        assert!(!loaded.torn_tail);
        assert_eq!(loaded.damaged, 0);
        assert_eq!(loaded.records.len(), written.len() + 1);
        assert!(matches!(loaded.records[0], Record::Meta { version: VERSION, .. }));
        assert_eq!(loaded.records[1..], written[..]);
        assert_eq!(history_of(&loaded.records), after, "整份历史替换了前面记的");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 接着写的那一份是「最新」的；同一秒里开两个会话，文件名也不一样
    #[test]
    fn latest_session_is_the_one_written_last() {
        let dir = temp_data_dir("latest");
        let mut first = SessionWriter::create(&dir, "m").unwrap();
        let second_id = {
            let second = SessionWriter::create(&dir, "m").unwrap();
            second.id().to_string()
        };
        let first_id = first.id().to_string();
        assert_ne!(first_id, second_id, "两个会话两个文件");
        assert!(paths::session_file_in(&dir, &second_id).exists());
        assert!(paths::session_file_in(&dir, &first_id).exists());
        first
            .append(&Record::User {
                text: "后来又写了一行".into(),
                attachments: Vec::new(),
            })
            .unwrap();
        // 启动时读到的是程序关掉之后的状态：文件都关了，修改时间才是准的
        drop(first);
        assert_eq!(load_latest(&dir).unwrap().id, first_id);

        // 接着写第二个：它又成了最新的
        let mut reopened = SessionWriter::open(&dir, &second_id, false).unwrap();
        reopened
            .append(&Record::Assistant {
                text: "接着写".into(),
            })
            .unwrap();
        drop(reopened);
        let loaded = load_latest(&dir).unwrap();
        assert_eq!(loaded.id, second_id);
        assert_eq!(loaded.records.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 最后一行没写完：读的时候丢掉，接着写之前补上换行，新的一行不受牵连
    #[test]
    fn torn_last_line_is_dropped_and_writing_goes_on() {
        let dir = temp_data_dir("torn");
        let file = paths::session_file_in(&dir, "20261217-154102");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            concat!(
                "{\"type\":\"meta\",\"version\":1,\"id\":\"20261217-154102\",\"created\":\"2026-12-17 15:41:02\",\"model\":\"m\"}\n",
                "{\"type\":\"user\",\"text\":\"第一问\"}\n",
                "{\"type\":\"assistant\",\"text\":\"答到一",
            ),
        )
        .unwrap();
        let loaded = load_latest(&dir).unwrap();
        assert_eq!(loaded.id, "20261217-154102");
        assert!(loaded.torn_tail);
        assert_eq!(loaded.damaged, 0);
        assert_eq!(loaded.records.len(), 2);

        let mut writer = SessionWriter::open(&dir, &loaded.id, loaded.torn_tail).unwrap();
        writer.append(&Record::Assistant { text: "新的一行".into() }).unwrap();
        let loaded = load_latest(&dir).unwrap();
        assert!(!loaded.torn_tail);
        assert_eq!(loaded.records.len(), 3);
        assert_eq!(loaded.records[2], Record::Assistant { text: "新的一行".into() });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 中间有一行坏了：跳过它，前后的都还在
    #[test]
    fn damaged_line_in_the_middle_is_skipped() {
        let dir = temp_data_dir("damaged");
        let file = paths::session_file_in(&dir, "20261217-154102");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            concat!(
                "{\"type\":\"user\",\"text\":\"第一问\"}\n",
                "{\"type\":\"user\",\"text\":\n",
                "{\"type\":\"user\",\"text\":\"第二问\"}\n",
                "\n",
                "{\"type\":\"notice\",\"kind\":\"error\",\"text\":\"坏了\"}\n",
            ),
        )
        .unwrap();
        let loaded = load_latest(&dir).unwrap();
        assert!(!loaded.torn_tail);
        assert_eq!(loaded.damaged, 1);
        assert_eq!(loaded.records.len(), 3);
        assert_eq!(
            loaded.records[1],
            Record::User {
                text: "第二问".into(),
                attachments: Vec::new()
            }
        );
        assert_eq!(
            loaded.records[2],
            Record::Notice { kind: NoticeKind::Error, text: "坏了".into() }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 带附件的用户记录和选区记录写进去再读出来是同一份；旧文件里没有 attachments 的 user 行照样能读，
    /// 选区以最后一条记录为准
    #[test]
    fn attachments_and_the_pinned_region_round_trip() {
        let dir = temp_data_dir("attachments");
        let mut writer = SessionWriter::create(&dir, "m").unwrap();
        let mut shot = Attachment::new(ArtifactKind::Image, "C:/data/attachments/s/截图-181520.png".into(), "截图-181520.png");
        shot.artifact.width = Some(1920);
        shot.bytes = 3_145_728;
        shot.ocr = Some("文件  编辑".into());
        writer
            .append(&Record::Region {
                region: Some((0, 0, 1280, 720)),
            })
            .unwrap();
        writer
            .append(&Record::User {
                text: "这是什么".into(),
                attachments: vec![shot.clone()],
            })
            .unwrap();
        writer
            .append(&Record::Region {
                region: Some((10, 20, 300, 200)),
            })
            .unwrap();
        drop(writer);
        let loaded = load_latest(&dir).unwrap();
        assert_eq!(loaded.records[1], Record::Region { region: Some((0, 0, 1280, 720)) });
        assert_eq!(
            loaded.records[2],
            Record::User {
                text: "这是什么".into(),
                attachments: vec![shot]
            }
        );
        assert_eq!(region_of(&loaded.records), Some((10, 20, 300, 200)), "最后一条选区记录生效");

        // 旧版本的文件：user 行没有 attachments，也没有 region 记录
        let file = paths::session_file_in(&dir, "20261217-154102");
        std::fs::write(
            &file,
            concat!(
                "{\"type\":\"meta\",\"version\":1,\"id\":\"20261217-154102\",\"created\":\"2026-12-17 15:41:02\",\"model\":\"m\"}\n",
                "{\"type\":\"user\",\"text\":\"第一问\"}\n",
                "{\"type\":\"assistant\",\"text\":\"答\"}\n",
            ),
        )
        .unwrap();
        let older = load_latest(&dir).unwrap();
        assert_eq!(
            older.records[1],
            Record::User {
                text: "第一问".into(),
                attachments: Vec::new()
            }
        );
        assert_eq!(region_of(&older.records), None);
        // 取消选区记成 null
        let cleared: Record = serde_json::from_str(r#"{"type":"region","region":null}"#).unwrap();
        assert_eq!(cleared, Record::Region { region: None });
        assert_eq!(region_of(&[cleared, Record::Region { region: None }]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 还没有会话目录、目录是空的、文件是空的：都没有可恢复的记录
    #[test]
    fn nothing_to_load_when_there_is_no_session() {
        let dir = temp_data_dir("empty");
        assert!(load_latest(&dir).is_none());
        std::fs::create_dir_all(paths::sessions_dir_in(&dir)).unwrap();
        assert!(load_latest(&dir).is_none());
        std::fs::write(paths::session_file_in(&dir, "20261217-154102"), "").unwrap();
        let loaded = load_latest(&dir).unwrap();
        assert!(loaded.records.is_empty());
        assert!(!loaded.torn_tail);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 不认识的记录类型（以后新版本写的）跳过，别的照读
    #[test]
    fn unknown_record_types_are_skipped() {
        let parsed = parse(concat!(
            "{\"type\":\"user\",\"text\":\"第一问\"}\n",
            "{\"type\":\"something_new\",\"x\":1}\n",
            "{\"type\":\"assistant\",\"text\":\"答\"}\n",
        ));
        assert_eq!(parsed.records.len(), 2);
        assert_eq!(parsed.damaged, 1);
        assert!(!parsed.torn_tail);
    }
}
