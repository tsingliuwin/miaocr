//! `miaocr-cli`：喵Agent 所有本地模型能力的命令行入口。
//!
//! 应用注册表（`apps`）是能力的唯一实现；这里把它开放给「命令行调用方」：
//! 解析参数 → 调 `App::run` → 产出文件 + 一段 JSON。问 AI 里的 `app_<id>` 工具
//! （`crates/tools`）和任何别的 agent、脚本走的是同一条路径。
//!
//! - [`protocol`]：结果的 JSON 结构，两边共用
//! - [`args`]：参数 ↔ 一次调用的描述，纯函数
//! - [`runner`]：初始化运行时并执行（命令行程序用）
//! - [`client`]：起子进程、读结果（问 AI 的工具用）
//! - [`paths`]：数据目录的布局（`~/.miaocr` 下有什么、产出文件怎么起名），界面也用它

pub mod args;
pub mod client;
pub mod paths;
pub mod protocol;
pub mod runner;
