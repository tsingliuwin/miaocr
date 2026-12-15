//! 应用的后台执行：把一次 `App::run` 放到合适的线程上，并把进度与结果送回界面。
//!
//! 依赖线程局部引擎缓存的应用（现有 OCR）交给常驻的 OCR 线程串行执行；
//! 其余应用各起一条线程，由 infer 的全局会话缓存保证同一份模型只加载一次。

use std::panic::AssertUnwindSafe;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use apps::{App, CancelToken, Executor, Input, Output, Params, Progress};
use smol::channel::{Receiver, Sender as ChannelSender};

use crate::ocr_worker::OcrJob;

/// 一次运行回传给界面的事件。
#[derive(Debug)]
pub enum JobEvent {
    Progress {
        item: usize,
        fraction: f32,
        message: String,
    },
    Done {
        item: usize,
        result: Result<Output, String>,
        elapsed: Duration,
    },
}

/// 一次运行的手柄：接收事件的通道，以及取消信号。
#[derive(Debug, Clone)]
pub struct JobHandle {
    pub events: Receiver<JobEvent>,
    pub cancel: CancelToken,
}

/// 启动一次运行。`item` 是调用方自己的条目编号，会原样带在事件里。
pub fn start(
    app: &'static dyn App,
    item: usize,
    input: Input,
    params: Params,
    jobs: &Sender<OcrJob>,
) -> JobHandle {
    let (tx, rx) = smol::channel::bounded::<JobEvent>(64);
    let cancel = CancelToken::new();

    if app.meta().executor == Executor::OcrWorker {
        let sent = jobs
            .send(OcrJob::RunApp {
                app,
                item,
                input,
                params,
                cancel: cancel.clone(),
                events: tx.clone(),
            })
            .is_ok();
        if !sent {
            let _ = smol::block_on(tx.send(JobEvent::Done {
                item,
                result: Err("OCR 工作线程已退出".into()),
                elapsed: Duration::ZERO,
            }));
        }
        return JobHandle {
            events: rx,
            cancel,
        };
    }

    let thread_cancel = cancel.clone();
    let thread_tx = tx.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("app-{}", app.meta().id))
        .spawn(move || run_app(app, item, input, params, thread_tx, thread_cancel));
    if let Err(e) = spawned {
        let _ = smol::block_on(tx.send(JobEvent::Done {
            item,
            result: Err(format!("无法启动后台线程: {e}")),
            elapsed: Duration::ZERO,
        }));
    }
    JobHandle {
        events: rx,
        cancel,
    }
}

/// 在调用线程上同步跑完一个应用，把进度和结果写进通道。OCR 常驻线程也用它。
pub fn run_app(
    app: &'static dyn App,
    item: usize,
    input: Input,
    params: Params,
    tx: ChannelSender<JobEvent>,
    cancel: CancelToken,
) {
    let progress = ChannelProgress {
        tx: tx.clone(),
        item,
    };
    let started = Instant::now();
    let mut outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.run(input, &params, &progress, &cancel)
    }))
    .unwrap_or_else(|payload| {
        Err(anyhow!(
            "应用内部错误: {}",
            infer::panic_text(payload.as_ref())
        ))
    })
    .map_err(|e| e.to_string());
    // 取消之后即使跑出了结果也不算数，免得界面闪一下又消失。
    if cancel.is_cancelled() && outcome.is_ok() {
        outcome = Err("已取消".to_string());
    }
    let _ = smol::block_on(tx.send(JobEvent::Done {
        item,
        result: outcome,
        elapsed: started.elapsed(),
    }));
}

/// 把进度写进事件通道的回调。通道满了就丢弃这条进度，绝不阻塞推理。
pub(crate) struct ChannelProgress {
    tx: ChannelSender<JobEvent>,
    item: usize,
}

impl Progress for ChannelProgress {
    fn report(&self, fraction: f32, message: &str) {
        let _ = self.tx.try_send(JobEvent::Progress {
            item: self.item,
            fraction: fraction.clamp(0.0, 1.0),
            message: message.to_string(),
        });
    }
}
