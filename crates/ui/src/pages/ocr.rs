//! 文字识别页：左边选屏幕区域或放入图片，右边看识别结果。
//!
//! 两种用法共用一个结果区，做完哪个动作就切到哪一种：
//! - **屏幕选区**：框一块区域后持续识别，内容变了会自动更新（沿用旧版的轮询逻辑）。
//! - **图片**：拖入、粘贴、截图得到的图片排队逐张识别，点哪张看哪张。

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::{Disableable as _, Icon};
use gpui_kit::{prelude::FluentBuilder as _, *};
use image::DynamicImage;
use smol::Timer;
use vision::{BackendType, InstallState};

use crate::app::{h_flex, v_flex, AppShell};
use crate::logging::tlog;
use crate::mac_perm;
use crate::ocr_worker::{BaiduCfg, OcrJob, Region};
use crate::popup::PopupKind;
use crate::settings::AppSettings;
use crate::workbench::{
    card, divider, drop_placeholder, input_actions, page_header, save_text, segmented, state_tag,
    thumb, track_drops, ImageInput, ItemProgress, LoadedImage, Segmented, HINT_WINDOW,
};

/// 左栏（输入区）的宽度。
const LEFT_WIDTH: f32 = 312.;
/// 拖放高亮在最后一次拖动事件之后保留这么久。
const DRAG_AFTERGLOW: Duration = Duration::from_millis(400);

/// 识别引擎在下拉菜单里的选项，按推荐程度排列。
fn engine_options() -> Vec<(&'static str, BackendType)> {
    let mut list = Vec::new();
    if cfg!(target_os = "macos") {
        list.push(("macOS 原生（系统自带）", BackendType::MacNative));
    }
    if cfg!(target_os = "windows") {
        list.push(("Windows 原生（系统自带）", BackendType::WindowsNative));
    }
    list.extend([
        ("PP-OCRv6（内置模型，高精度）", BackendType::OarOcr),
        ("PP-OCRv5（内置模型，极速）", BackendType::OcrRs),
        ("Tesseract（传统多语言）", BackendType::Tesseract),
        ("PaddleOCR-json（外置）", BackendType::PaddleOcr),
        ("RapidOCR-json（外置）", BackendType::RapidOcr),
        ("百度 AI Studio（云端）", BackendType::BaiduAiStudio),
    ]);
    list
}

/// 平台默认引擎：macOS 用系统原生，其余回落到 Windows 原生。
pub(crate) fn default_backend() -> BackendType {
    if cfg!(target_os = "macos") {
        BackendType::MacNative
    } else {
        BackendType::WindowsNative
    }
}

/// 从 settings.json 的 `selected_backend`（BackendType::log_name）还原引擎。
pub(crate) fn backend_from_name(name: &str) -> BackendType {
    match name {
        "MacNative" => BackendType::MacNative,
        "WindowsNative" => BackendType::WindowsNative,
        "Tesseract" => BackendType::Tesseract,
        "PaddleOcr" => BackendType::PaddleOcr,
        "RapidOcr" => BackendType::RapidOcr,
        "BaiduAiStudio" => BackendType::BaiduAiStudio,
        "OcrRs" => BackendType::OcrRs,
        "OarOcr" => BackendType::OarOcr,
        _ => default_backend(),
    }
}

/// 右侧结果区当前显示哪一种来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Live,
    Images,
}

/// 屏幕选区的实时识别状态。
struct LiveOcr {
    text: String,
    /// 一轮识别进行中（防重入）。
    busy: bool,
    paused: bool,
    region: Option<Region>,
    /// 轮询代号：重新选区时 +1，旧轮询任务检测到代号变化即退出。
    poll_gen: u64,
    last_ms: Option<u128>,
    interval_ms: u64,
}

/// 队列里的一张图片。
struct OcrItem {
    id: u64,
    label: String,
    image: Arc<DynamicImage>,
    state: ItemProgress,
    text: String,
}

/// 正在识别的那一张。
struct ActiveOcr {
    id: u64,
    started: Instant,
}

pub struct OcrPage {
    jobs: Sender<OcrJob>,
    settings: Entity<AppSettings>,
    backend: BackendType,
    /// 各引擎的安装状态，键是 BackendType::log_name。
    engine_states: HashMap<&'static str, InstallState>,
    /// 上次看到的模型中心版本号：变了就重新检测内置引擎。
    hub_version: u64,
    mode: Mode,
    live: LiveOcr,
    /// 刚选完、等下一次渲染来启动轮询的区域。
    pending_region: Option<Region>,
    selecting: bool,
    status_hint: String,
    items: Vec<OcrItem>,
    active: Option<ActiveOcr>,
    selected: Option<u64>,
    next_id: u64,
    /// 最近一次有文件拖过的时间。拖离时没有事件，靠超时把高亮收掉。
    drag_over: Option<Instant>,
    /// 页脚的临时提示与出现时间。
    hint: Option<(String, Instant)>,
    /// 根视图，用来点「问 AI」时跳到对话页。
    shell: Option<WeakEntity<AppShell>>,
}

/// 把 `x,y,w,h` 这样的文字解析成屏幕区域（调试参数用）。
fn parse_region(text: &str) -> Option<Region> {
    let mut numbers = text.split(',').map(|part| part.trim().parse::<i32>().ok());
    let (x, y, w, h) = (
        numbers.next()??,
        numbers.next()??,
        numbers.next()??,
        numbers.next()??,
    );
    (w > 0 && h > 0).then_some((x, y, w as u32, h as u32))
}

/// 安装状态的彩色标签。
fn engine_tag(state: &InstallState) -> Tag {
    let tag = match state {
        InstallState::Available => Tag::success(),
        InstallState::NotInstalled => Tag::warning(),
        InstallState::Checking | InstallState::Installing(_) => Tag::info(),
        InstallState::Failed(_) => Tag::danger(),
        InstallState::Unchecked => Tag::secondary(),
    };
    let label = match state {
        InstallState::Unchecked => "检测…".to_string(),
        InstallState::Checking => "检测中…".to_string(),
        InstallState::Available => "已就绪".to_string(),
        InstallState::NotInstalled => "未安装".to_string(),
        InstallState::Installing(m) => m.clone(),
        InstallState::Failed(_) => "安装失败".to_string(),
    };
    tag.child(label)
}

impl OcrPage {
    pub fn new(
        jobs: Sender<OcrJob>,
        settings: Entity<AppSettings>,
        cx: &mut Context<Self>,
    ) -> Self {
        let backend = settings
            .read(cx)
            .selected_backend
            .as_deref()
            .map(backend_from_name)
            .unwrap_or_else(default_backend);
        let mut engine_states = HashMap::new();
        for b in [
            BackendType::Tesseract,
            BackendType::PaddleOcr,
            BackendType::RapidOcr,
            BackendType::OcrRs,
            BackendType::OarOcr,
        ] {
            engine_states.insert(b.log_name(), InstallState::Unchecked);
        }
        Self {
            jobs,
            settings,
            backend,
            engine_states,
            hub_version: modelhub::version(),
            mode: Mode::Live,
            live: LiveOcr {
                text: String::new(),
                busy: false,
                paused: false,
                region: None,
                poll_gen: 0,
                last_ms: None,
                interval_ms: 200,
            },
            pending_region: None,
            selecting: false,
            status_hint: String::new(),
            items: Vec::new(),
            active: None,
            selected: None,
            next_id: 0,
            drag_over: None,
            hint: None,
            shell: None,
        }
    }

    pub(crate) fn attach_shell(&mut self, shell: WeakEntity<AppShell>) {
        self.shell = Some(shell);
    }

    /// 带着当前的识别文字去「问 AI」：选中的图片条目优先，其次是实时识别的结果。
    fn ask_ai(&mut self, cx: &mut Context<Self>) {
        let text = self
            .selected
            .and_then(|id| self.items.iter().find(|item| item.id == id))
            .map(|item| item.text.clone())
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| self.live.text.clone());
        let text = (!text.trim().is_empty()).then_some(text);
        if let Some(shell) = self.shell.as_ref().and_then(WeakEntity::upgrade) {
            shell.update(cx, |shell, cx| shell.ask_ai(text, cx));
        }
    }

    /// 首页或其它页面把一组文件交给这里。
    pub(crate) fn add_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        self.receive_paths(paths, cx);
    }

    /// 首页或其它页面把一张图片交给这里。
    pub(crate) fn add_image(&mut self, image: DynamicImage, label: &str, cx: &mut Context<Self>) {
        self.receive_image(image, label, cx);
    }

    /// 显示一条会自动消失的提示。
    fn show_hint(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.hint = Some((message.into(), Instant::now()));
        cx.notify();
        cx.spawn(async move |this, cx| {
            Timer::after(HINT_WINDOW).await;
            let _ = this.update(cx, |_this, cx| cx.notify());
        })
        .detach();
    }

    // ── 引擎 ────────────────────────────────────────────────────────────────

    /// 百度云端 OCR 参数（来自 settings.json）。
    fn baidu_cfg(&self, cx: &App) -> BaiduCfg {
        let s = self.settings.read(cx);
        BaiduCfg {
            token: s.baidu_token.clone(),
            model: s.baidu_model().to_string(),
            use_orientation: s.baidu_use_orientation,
            use_unwarping: s.baidu_use_unwarping,
            use_chart: s.baidu_use_chart,
        }
    }

    fn set_backend(&mut self, backend: BackendType, cx: &mut Context<Self>) {
        self.backend = backend;
        tools::set_current_backend(backend);
        self.settings.update(cx, |s, _| {
            s.selected_backend = Some(backend.log_name().to_string());
            s.save();
        });
        tlog(&format!("set_backend: {}", backend.log_name()));
        cx.notify();
    }

    fn state_of(&mut self, b: BackendType) -> &mut InstallState {
        self.engine_states
            .entry(b.log_name())
            .or_insert(InstallState::Unchecked)
    }

    fn current_state(&self) -> InstallState {
        match self.backend {
            // 系统原生 / 云端引擎无需安装检测：直接视为可用，
            // 否则状态永远停在 Unchecked，标签会一直显示「检测…」。
            BackendType::Tesseract
            | BackendType::PaddleOcr
            | BackendType::RapidOcr
            | BackendType::OcrRs
            | BackendType::OarOcr => self
                .engine_states
                .get(self.backend.log_name())
                .cloned()
                .unwrap_or(InstallState::Unchecked),
            _ => InstallState::Available,
        }
    }

    /// 若当前引擎尚未检测，则异步检测并刷新状态。
    fn ensure_backend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend;
        let needs_check = matches!(
            backend,
            BackendType::Tesseract
                | BackendType::PaddleOcr
                | BackendType::RapidOcr
                | BackendType::OcrRs
                | BackendType::OarOcr
        ) && *self.state_of(backend) == InstallState::Unchecked;
        if !needs_check {
            return;
        }
        *self.state_of(backend) = InstallState::Checking;
        let entity = cx.entity();
        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                let available = cx
                    .background_executor()
                    .spawn(async move {
                        match backend {
                            BackendType::Tesseract => vision::detect_tesseract(),
                            BackendType::PaddleOcr => vision::detect_paddle(),
                            BackendType::RapidOcr => vision::detect_rapid(),
                            BackendType::OcrRs => vision::detect_ocr_rs(),
                            BackendType::OarOcr => vision::detect_oar_ocr(),
                            _ => true,
                        }
                    })
                    .await;
                cx.update_entity(&entity, |state: &mut Self, cx: &mut Context<Self>| {
                    let slot = state.state_of(backend);
                    *slot = if available {
                        InstallState::Available
                    } else {
                        InstallState::NotInstalled
                    };
                    cx.notify();
                });
            })
            .detach();
    }

    /// 模型中心有变化时（比如在「模型管理」页下载了模型），重新检测显示为未安装的内置引擎。
    fn sync_modelhub(&mut self) {
        if self.hub_version == modelhub::version() {
            return;
        }
        self.hub_version = modelhub::version();
        for (key, pack) in [("OcrRs", "ocr-ppocrv5-mnn"), ("OarOcr", "ocr-ppocrv6")] {
            let not_installed = self
                .engine_states
                .get(key)
                .is_some_and(|s| *s == InstallState::NotInstalled);
            if not_installed && modelhub::is_ready(pack) {
                self.engine_states.insert(key, InstallState::Unchecked);
            }
        }
    }

    /// 触发当前引擎的一键安装（vision 安装器写 Arc<Mutex>，这里轮询回写）。
    fn install_backend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend;
        let state_arc = Arc::new(std::sync::Mutex::new(InstallState::Installing(
            "开始安装...".into(),
        )));
        match backend {
            BackendType::Tesseract => vision::start_tesseract_install(state_arc.clone()),
            BackendType::PaddleOcr => vision::start_paddle_install(state_arc.clone()),
            BackendType::RapidOcr => vision::start_rapid_install(state_arc.clone()),
            BackendType::OcrRs => vision::start_ocr_rs_install(state_arc.clone()),
            BackendType::OarOcr => vision::start_oar_ocr_install(state_arc.clone()),
            _ => return,
        }
        let entity = cx.entity();
        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| loop {
                Timer::after(Duration::from_millis(300)).await;
                let snapshot = state_arc.lock().unwrap().clone();
                let done = matches!(snapshot, InstallState::Available | InstallState::Failed(_));
                cx.update_entity(&entity, |state: &mut Self, cx: &mut Context<Self>| {
                    *state.state_of(backend) = snapshot.clone();
                    cx.notify();
                });
                if done {
                    break;
                }
            })
            .detach();
    }

    // ── 屏幕选区 ────────────────────────────────────────────────────────────

    /// 点击「选择区域」：让用户框一块屏幕，随后开始实时识别。
    pub(crate) fn start_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        tlog("start_select: 入口");
        if !mac_perm::ensure() {
            self.show_hint(
                "缺少屏幕录制权限，请到 系统设置 → 隐私与安全性 → 屏幕录制 中授权后重试",
                cx,
            );
            return;
        }
        if self.selecting {
            return;
        }
        let was_paused = self.live.paused;
        let entity = cx.entity();
        let jobs = self.jobs.clone();
        self.selecting = true;
        self.live.paused = true;
        self.status_hint = "请在屏幕上拖拽选择区域（右键 / Esc 取消）".into();
        self.mode = Mode::Live;
        cx.notify();

        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                let result = crate::capture::pick_region(cx, &jobs).await;
                cx.update_entity(&entity, |s: &mut Self, cx: &mut Context<Self>| {
                    s.selecting = false;
                    s.status_hint.clear();
                    match result {
                        Ok(Some(region)) => {
                            tlog(&format!("start_select: 收到选区 {region:?}"));
                            s.pending_region = Some(region);
                        }
                        Ok(None) => {
                            tlog("start_select: 用户取消了选区");
                            s.live.paused = was_paused;
                        }
                        Err(e) => {
                            tlog(&format!("start_select: 选区失败 {e}"));
                            s.live.paused = was_paused;
                            s.show_hint(format!("选区失败：{e}"), cx);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
    }

    /// 截图识别：框选一块屏幕，识别一次，结果在选区旁弹出来。
    /// 托盘菜单和全局快捷键走这条流程，主窗口缩在托盘里时也能用；不碰这个页面的实时识别。
    pub(crate) fn start_snip(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        popup_focus: bool,
    ) {
        if !mac_perm::ensure() {
            return;
        }
        let entity = cx.entity();
        let jobs = self.jobs.clone();
        let (backend, baidu) = (self.backend, self.baidu_cfg(cx));
        tlog("start_snip: 等待选区");
        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                // 调试用：`MIAOCR_SNIP_REGION=x,y,w,h` 直接给一块区域，不弹选区
                let debug_region = std::env::var("MIAOCR_SNIP_REGION")
                    .ok()
                    .and_then(|text| parse_region(&text));
                let picked = match debug_region {
                    Some(region) => Ok(Some(region)),
                    None => crate::capture::pick_region(cx, &jobs).await,
                };
                let (x, y, w, h) = match picked {
                    Ok(Some(region)) => region,
                    Ok(None) => {
                        tlog("start_snip: 用户取消了选区");
                        return;
                    }
                    Err(e) => {
                        tlog(&format!("start_snip: 选区失败 {e}"));
                        let _ = cx.update(|_, cx| {
                            crate::popup::show(
                                format!("选区失败：{e}"),
                                PopupKind::Notice,
                                None,
                                popup_focus,
                                cx,
                            )
                        });
                        return;
                    }
                };
                // 等选区蒙层完全关闭，免得把它截进图里
                Timer::after(Duration::from_millis(150)).await;
                let (tx, rx) = smol::channel::bounded::<anyhow::Result<String>>(1);
                if jobs
                    .send(OcrJob::Region {
                        x,
                        y,
                        w,
                        h,
                        backend,
                        baidu,
                        resp: tx,
                    })
                    .is_err()
                {
                    return;
                }
                let result = rx
                    .recv()
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("OCR 工作线程已退出")));
                let _ = cx.update_entity(&entity, |_: &mut Self, cx: &mut Context<Self>| {
                    let (text, kind) = match result {
                        Ok(text) if text.trim().is_empty() => {
                            ("这块区域里没有识别到文字".to_string(), PopupKind::Notice)
                        }
                        Ok(text) => (text, PopupKind::Text),
                        Err(e) => (format!("识别失败：{e}"), PopupKind::Notice),
                    };
                    tlog(&format!("start_snip: {kind:?}，{} 字", text.chars().count()));
                    crate::popup::show(text, kind, Some((x, y, w, h)), popup_focus, cx);
                });
            })
            .detach();
    }

    /// 「截图」：框一块屏幕，把截图当成一张图片放进队列。
    fn capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selecting {
            return;
        }
        self.selecting = true;
        self.status_hint = "请在屏幕上拖拽选择要截图的区域（右键 / Esc 取消）".into();
        cx.notify();
        let jobs = self.jobs.clone();
        crate::capture::screenshot(window, cx, &jobs, |this, shot, cx| {
            this.selecting = false;
            this.status_hint.clear();
            match shot {
                Ok(Some(image)) => this.receive_image(image, "屏幕截图", cx),
                Ok(None) => {}
                Err(e) => this.show_hint(format!("截图失败：{e}"), cx),
            }
            cx.notify();
        });
    }

    /// 选区完成后启动常驻轮询：每轮按实际耗时自适应下一次间隔。
    fn begin_poll(&mut self, region: Region, window: &mut Window, cx: &mut Context<Self>) {
        tlog(&format!("begin_poll: 选区 {region:?}"));
        self.live.region = Some(region);
        self.live.paused = false;
        self.live.poll_gen = self.live.poll_gen.wrapping_add(1);
        let gen = self.live.poll_gen;
        let entity = cx.entity();
        let jobs = self.jobs.clone();
        cx.notify();
        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                // 等覆盖窗口完全关闭，避免把选区蒙层截进去
                Timer::after(Duration::from_millis(120)).await;
                loop {
                    let snap = cx.update_entity(&entity, |s: &mut Self, cx: &mut Context<Self>| {
                        (
                            s.live.poll_gen,
                            s.live.paused,
                            s.live.busy,
                            s.live.region,
                            s.backend,
                            s.baidu_cfg(cx),
                        )
                    });
                    let (cur_gen, paused, busy, region, backend, baidu) = snap;
                    if cur_gen != gen {
                        break;
                    }
                    let Some((x, y, w, h)) = region else {
                        break;
                    };
                    if paused || busy {
                        Timer::after(Duration::from_millis(120)).await;
                        continue;
                    }
                    cx.update_entity(&entity, |s: &mut Self, cx: &mut Context<Self>| {
                        s.live.busy = true;
                        cx.notify();
                    });
                    let (resp_tx, resp_rx) = smol::channel::bounded::<anyhow::Result<String>>(1);
                    let started = Instant::now();
                    if jobs
                        .send(OcrJob::Region {
                            x,
                            y,
                            w,
                            h,
                            backend,
                            baidu,
                            resp: resp_tx,
                        })
                        .is_err()
                    {
                        cx.update_entity(&entity, |s: &mut Self, cx: &mut Context<Self>| {
                            s.live.busy = false;
                            s.live.text = "识别失败: OCR 工作线程不可用".into();
                            cx.notify();
                        });
                        break;
                    }
                    let result = resp_rx
                        .recv()
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("OCR 工作线程已退出")));
                    let elapsed = started.elapsed().as_millis();
                    // 间隔跟随内容活动：变化 → 贴回下限（快速跟进连续变化）；
                    // 不变 → 每轮放宽 1.5 倍，上限 1260ms，静态内容下省 CPU。
                    // 下限与 OCR 耗时挂钩（慢引擎不会背靠背满速重识别）。
                    let next = cx.update_entity(&entity, |s: &mut Self, cx: &mut Context<Self>| {
                        let new_text = match result {
                            Ok(t) => t,
                            Err(e) => format!("识别失败: {e}"),
                        };
                        let base = (elapsed as u64).clamp(120, 1200) + 60;
                        let changed = s.live.text != new_text;
                        s.live.text = new_text;
                        s.live.busy = false;
                        s.live.last_ms = Some(elapsed);
                        s.live.interval_ms = if changed {
                            base
                        } else {
                            (s.live.interval_ms * 3 / 2).clamp(base, 1260)
                        };
                        cx.notify();
                        s.live.interval_ms
                    });
                    Timer::after(Duration::from_millis(next)).await;
                }
            })
            .detach();
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        if self.live.region.is_none() {
            tlog("toggle_pause: 尚未选区, 忽略");
            return;
        }
        self.live.paused = !self.live.paused;
        tlog(&format!("toggle_pause: paused={}", self.live.paused));
        cx.notify();
    }

    /// 结束实时识别：轮询任务自己退出，文字保留在结果区。
    fn stop_live(&mut self, cx: &mut Context<Self>) {
        self.live.poll_gen = self.live.poll_gen.wrapping_add(1);
        self.live.region = None;
        self.live.paused = false;
        self.live.busy = false;
        self.live.last_ms = None;
        cx.notify();
    }

    fn live_status(&self) -> String {
        if !self.status_hint.is_empty() {
            return self.status_hint.clone();
        }
        let Some((_, _, w, h)) = self.live.region else {
            return "框选后自动开始识别，内容变化时自动更新".to_string();
        };
        if self.live.paused {
            return format!("{w} × {h} · 已暂停");
        }
        let last = match self.live.last_ms {
            Some(ms) => format!("{ms} ms"),
            None => "—".to_string(),
        };
        format!(
            "{w} × {h} · 上次 {last} · 间隔 {} ms",
            self.live.interval_ms.max(1)
        )
    }

    // ── 图片队列 ────────────────────────────────────────────────────────────

    fn unique_label(&self, base: &str) -> String {
        let taken = |label: &str| self.items.iter().any(|it| it.label == label);
        if !taken(base) {
            return base.to_string();
        }
        (2..)
            .map(|n| format!("{base} {n}"))
            .find(|label| !taken(label))
            .unwrap_or_else(|| base.to_string())
    }

    /// 队列里有排队中的图片且当前没有在跑的任务时，启动下一张。
    /// 逐张跑：识别本身串行，也让结果按顺序出现。
    fn pump(&mut self, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        let Some(item) = self
            .items
            .iter()
            .find(|it| it.state == ItemProgress::Queued)
        else {
            return;
        };
        let id = item.id;
        let image = (*item.image).clone();
        if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
            item.state = ItemProgress::Running {
                fraction: 0.0,
                message: "识别中…".into(),
            };
        }
        self.active = Some(ActiveOcr {
            id,
            started: Instant::now(),
        });

        let jobs = self.jobs.clone();
        let backend = self.backend;
        let baidu = self.baidu_cfg(cx);
        let (tx, rx) = smol::channel::bounded::<anyhow::Result<String>>(1);
        let sent = jobs
            .send(OcrJob::ImageOcr {
                image,
                backend,
                baidu,
                resp: tx,
            })
            .is_ok();
        cx.spawn(async move |this, cx| {
            let result = if sent {
                rx.recv()
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("OCR 工作线程已退出")))
            } else {
                Err(anyhow::anyhow!("OCR 工作线程不可用"))
            };
            let _ = this.update(cx, |this, cx| this.on_item_done(id, result, cx));
        })
        .detach();
        cx.notify();
    }

    fn on_item_done(&mut self, id: u64, result: anyhow::Result<String>, cx: &mut Context<Self>) {
        let elapsed = self
            .active
            .as_ref()
            .filter(|a| a.id == id)
            .map(|a| a.started.elapsed())
            .unwrap_or_default();
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            self.active = None;
        }
        if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
            match result {
                Ok(text) => {
                    item.text = text;
                    item.state = ItemProgress::Done(elapsed);
                }
                Err(e) => item.state = ItemProgress::Failed(e.to_string()),
            }
        }
        self.pump(cx);
        cx.notify();
    }

    fn remove_item(&mut self, id: u64, cx: &mut Context<Self>) {
        self.items.retain(|it| it.id != id);
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            // 识别中途删掉：结果回来时找不到这一张，自然丢弃。
            self.active = None;
        }
        if self.selected == Some(id) {
            self.selected = self.items.last().map(|it| it.id);
        }
        self.pump(cx);
        cx.notify();
    }

    fn retry_item(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
            if matches!(item.state, ItemProgress::Running { .. }) {
                return;
            }
            item.state = ItemProgress::Queued;
        }
        self.selected = Some(id);
        self.pump(cx);
        cx.notify();
    }

    /// 取消当前这一张，排队中的退回未处理。
    fn cancel_queue(&mut self, cx: &mut Context<Self>) {
        self.active = None;
        for item in &mut self.items {
            if matches!(
                item.state,
                ItemProgress::Queued | ItemProgress::Running { .. }
            ) {
                item.state = ItemProgress::Idle;
            }
        }
        cx.notify();
    }

    fn clear_images(&mut self, cx: &mut Context<Self>) {
        self.items.clear();
        self.active = None;
        self.selected = None;
        cx.notify();
    }

    fn images_summary(&self) -> String {
        let total = self.items.len();
        let done = self
            .items
            .iter()
            .filter(|it| matches!(it.state, ItemProgress::Done(_)))
            .count();
        let failed = self
            .items
            .iter()
            .filter(|it| matches!(it.state, ItemProgress::Failed(_)))
            .count();
        let mut text = format!("{total} 张图片 · 完成 {done}");
        if failed > 0 {
            text.push_str(&format!(" · 失败 {failed}"));
        }
        text
    }

    // ── 结果区 ──────────────────────────────────────────────────────────────

    /// 结果区当前显示的（来源说明，文字）。
    fn result(&self) -> (String, String) {
        match self.mode {
            Mode::Live => ("屏幕选区".to_string(), self.live.text.clone()),
            Mode::Images => match self
                .selected
                .and_then(|id| self.items.iter().find(|it| it.id == id))
            {
                Some(item) => (item.label.clone(), item.text.clone()),
                None => (String::new(), String::new()),
            },
        }
    }

    fn copy_result(&mut self, cx: &mut Context<Self>) {
        let (_, text) = self.result();
        if text.is_empty() {
            self.show_hint("没有可复制的内容", cx);
            return;
        }
        tlog(&format!("copy_result: {} 字", text.chars().count()));
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.show_hint("已复制到剪贴板", cx);
    }

    fn save_result(&mut self, cx: &mut Context<Self>) {
        let (source, text) = self.result();
        if text.is_empty() {
            self.show_hint("没有可保存的内容", cx);
            return;
        }
        let stem: String = source
            .chars()
            .take(24)
            .map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c })
            .collect();
        let name = if stem.is_empty() {
            "识别结果.txt".to_string()
        } else {
            format!("{stem} 识别结果.txt")
        };
        save_text(&self.settings, text, &name, cx);
    }

    fn clear_result(&mut self, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Live => {
                self.live.text.clear();
                self.stop_live(cx);
            }
            Mode::Images => self.clear_images(cx),
        }
        cx.notify();
    }
}

impl ImageInput for OcrPage {
    fn receive_images(&mut self, images: Vec<LoadedImage>, cx: &mut Context<Self>) {
        let mut last_id = None;
        let mut failed = 0usize;
        for image in images {
            match image.image {
                Ok(img) => {
                    self.next_id += 1;
                    let id = self.next_id;
                    let label = self.unique_label(&image.label);
                    self.items.push(OcrItem {
                        id,
                        label,
                        image: Arc::new(img),
                        state: ItemProgress::Queued,
                        text: String::new(),
                    });
                    last_id = Some(id);
                }
                Err(e) => {
                    failed += 1;
                    tlog(&format!("receive_images: {} 无法解码: {e}", image.label));
                }
            }
        }
        if failed > 0 {
            self.show_hint(format!("{failed} 张图片无法打开"), cx);
        }
        if let Some(id) = last_id {
            self.mode = Mode::Images;
            self.selected = Some(id);
        }
        self.pump(cx);
        cx.notify();
    }

    fn input_hint(&mut self, message: String, cx: &mut Context<Self>) {
        self.show_hint(message, cx);
    }

    fn capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        OcrPage::capture(self, window, cx);
    }

    fn wants_capture(&self) -> bool {
        true
    }

    fn drag_over(&mut self, cx: &mut Context<Self>) {
        self.drag_over = Some(Instant::now());
        cx.notify();
    }
}

impl Segmented for OcrPage {
    fn pick_segment(&mut self, index: usize, cx: &mut Context<Self>) {
        let mode = match index {
            0 => Mode::Live,
            _ => Mode::Images,
        };
        if self.mode != mode {
            self.mode = mode;
            cx.notify();
        }
    }
}

impl OcrPage {
    // ── 渲染 ────────────────────────────────────────────────────────────────

    /// 页头右侧：引擎下拉 + 状态标签 +（需要时的）安装按钮。
    fn render_engine_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let entity = cx.entity();
        let current = self.backend;
        let label = format!("{}  ▾", self.backend.display_name());
        let state = self.current_state();

        let mut row = h_flex().flex_wrap().justify_end().gap_2();
        row = row.child(
            Button::new("ocr-engine")
                .outline()
                .icon(IconName::ScanText)
                .label(label)
                // 下拉菜单走 Popover 浮层（默认 TopLeft 锚 = 在按钮下方展开、左对齐）：
                // 不占布局空间，点击外部自动收起，选中项带勾选态。
                .dropdown_menu(move |menu, _window, _cx| {
                    let mut menu = menu;
                    for (name, b) in engine_options() {
                        let e = entity.clone();
                        menu = menu.item(PopupMenuItem::new(name).checked(b == current).on_click(
                            move |_ev, _w, cx| {
                                e.update(cx, |s: &mut OcrPage, cx| s.set_backend(b, cx));
                            },
                        ));
                    }
                    menu
                }),
        );
        row = row.child(engine_tag(&state));
        match state {
            InstallState::NotInstalled => {
                row = row.child(
                    Button::new("ocr-install")
                        .primary()
                        .compact()
                        .icon(IconName::Download)
                        .label("安装")
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            this.install_backend(window, cx)
                        })),
                );
            }
            InstallState::Failed(_) => {
                row = row.child(
                    Button::new("ocr-install")
                        .outline()
                        .compact()
                        .icon(IconName::RefreshCw)
                        .label("重试安装")
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            this.install_backend(window, cx)
                        })),
                );
            }
            _ => {}
        }
        row.into_any_element()
    }

    /// 左栏：顶部分段切换，下面是当前模式的输入区。
    fn render_input(&self, cx: &mut Context<Self>) -> AnyElement {
        let segments = segmented(
            cx,
            &[
                (
                    "ocr-live",
                    "屏幕选区",
                    IconName::Crop,
                    self.mode == Mode::Live,
                ),
                (
                    "ocr-images",
                    "图片",
                    IconName::Image,
                    self.mode == Mode::Images,
                ),
            ],
        );
        let body = match self.mode {
            Mode::Live => self.render_live_panel(cx),
            Mode::Images => self.render_images_panel(cx),
        };
        v_flex()
            .w(px(LEFT_WIDTH))
            .flex_none()
            .h_full()
            .gap_3()
            .child(segments)
            .child(v_flex().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_live_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let has_region = self.live.region.is_some();
        let selecting = self.selecting;
        let dims = self.live.region.map(|(_, _, w, h)| format!("{w} × {h}"));

        let title = if has_region {
            "正在识别这块区域"
        } else {
            "还没有选择区域"
        };
        let description = if has_region {
            "内容变化时会自动重新识别，切到别的窗口也照常工作。"
        } else {
            "框选屏幕上的一块区域，喵Agent 会持续识别其中的文字。"
        };

        let mut actions = h_flex().gap_2();
        actions = actions.child(
            Button::new("ocr-select")
                .primary()
                .flex_1()
                .icon(IconName::Crop)
                .label(if has_region {
                    "重新选区"
                } else {
                    "选择区域"
                })
                .disabled(selecting)
                .on_click(
                    cx.listener(|this, _ev: &ClickEvent, window, cx| this.start_select(window, cx)),
                ),
        );
        if has_region {
            actions = actions.child(
                Button::new("ocr-stop")
                    .outline()
                    .icon(IconName::X)
                    .label("停止")
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.stop_live(cx))),
            );
        }

        card(cx)
            .w_full()
            .gap_3()
            .p_3()
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div()
                            .flex_none()
                            .size(px(44.))
                            .rounded_lg()
                            .bg(if has_region {
                                theme.accent
                            } else {
                                theme.muted
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(IconName::Crop)
                                    .size_5()
                                    .text_color(if has_region {
                                        theme.primary
                                    } else {
                                        theme.muted_foreground
                                    }),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(title.to_string()),
                            )
                            .children(dims.map(|d| {
                                div().text_xs().text_color(theme.muted_foreground).child(d)
                            })),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(description.to_string()),
            )
            .child(actions)
            .child(divider(&theme))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("框选时右键或按 Esc 可以取消；切到别的窗口也照常识别。"),
            )
            .into_any_element()
    }

    fn render_images_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let drag_over = self.drag_over.is_some_and(|t| t.elapsed() < DRAG_AFTERGLOW);
        let actions = input_actions::<OcrPage>("ocr", self.wants_capture(), cx);
        let summary = self.images_summary();
        let busy =
            self.active.is_some() || self.items.iter().any(|it| it.state == ItemProgress::Queued);

        let list = if self.items.is_empty() {
            drop_placeholder("把图片拖到这里，或用上面的按钮添加", drag_over, cx)
        } else {
            let mut list = v_flex().w_full().gap_1();
            for item in &self.items {
                list = list.child(self.render_item(item, cx));
            }
            list.into_any_element()
        };

        // 整块卡片都是拖放目标；图片多的时候列表自己滚动。
        let body = v_flex()
            .id("ocr-drop")
            .w_full()
            .flex_1()
            .min_h_0()
            .gap_2()
            .when(drag_over, |this| this.bg(theme.drop_target))
            .rounded_md()
            .child(list);
        let body = track_drops(body, cx).overflow_y_scrollbar();

        let mut footer = h_flex().w_full().justify_between().gap_2();
        footer = footer.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(if busy {
                    format!("{summary} · 识别中…")
                } else {
                    summary
                }),
        );
        if busy {
            footer = footer.child(
                Button::new("ocr-cancel")
                    .ghost()
                    .compact()
                    .label("取消")
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.cancel_queue(cx))),
            );
        }

        card(cx)
            .w_full()
            .h_full()
            .gap_3()
            .p_3()
            .child(actions)
            .child(body)
            .child(divider(&theme))
            .child(footer)
            .into_any_element()
    }

    fn render_item(&self, item: &OcrItem, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let selected = self.selected == Some(item.id);
        let id = item.id;
        let is_running = matches!(item.state, ItemProgress::Running { .. });
        let is_failed = matches!(item.state, ItemProgress::Failed(_));
        let chars = item.text.chars().count();

        let mut detail = h_flex().gap_1p5().flex_wrap().child(state_tag(&item.state));
        match (&item.state, item.state.detail()) {
            (ItemProgress::Done(elapsed), _) => {
                detail = detail.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("{chars} 字 · {} ms", elapsed.as_millis())),
                );
            }
            (_, Some(message)) => {
                detail = detail.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .truncate()
                        .child(message),
                );
            }
            _ => {}
        }

        let main = h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .p_1p5()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |this| this.bg(theme.accent))
            .child(thumb(&item.image, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .truncate()
                            .child(item.label.clone()),
                    )
                    .child(detail),
            )
            .id(SharedString::from(format!("ocr-item-{id}")))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                this.selected = Some(id);
                this.mode = Mode::Images;
                cx.notify();
            }));

        let small_button = |suffix: &str, icon: IconName, tooltip: &'static str| {
            Button::new(SharedString::from(format!("ocr-item-{suffix}-{id}")))
                .ghost()
                .compact()
                .icon(icon)
                .tooltip(tooltip)
        };
        let mut tail = h_flex().gap_0p5().flex_none();
        if is_failed {
            tail = tail.child(small_button("retry", IconName::RefreshCw, "重试").on_click(
                cx.listener(move |this, _ev: &ClickEvent, _w, cx| this.retry_item(id, cx)),
            ));
        }
        tail = tail.child(
            small_button(
                if is_running { "cancel" } else { "remove" },
                IconName::X,
                if is_running { "取消" } else { "移除" },
            )
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| this.remove_item(id, cx))),
        );

        h_flex()
            .w_full()
            .gap_1()
            .child(main)
            .child(tail)
            .into_any_element()
    }

    /// 右栏：结果卡片。
    fn render_result(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (source, text) = self.result();
        let has_text = !text.is_empty();
        let live = self.mode == Mode::Live;
        let has_region = self.live.region.is_some();
        let paused = self.live.paused;
        let hint = self
            .hint
            .as_ref()
            .filter(|(_, at)| at.elapsed() < HINT_WINDOW)
            .map(|(message, _)| message.clone());

        let mut buttons = h_flex().gap_1();
        if live && has_region {
            buttons = buttons.child(
                Button::new("ocr-pause")
                    .ghost()
                    .compact()
                    .icon(if paused {
                        IconName::Play
                    } else {
                        IconName::Pause
                    })
                    .label(if paused { "继续" } else { "暂停" })
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.toggle_pause(cx))),
            );
        }
        buttons = buttons
            .child(
                Button::new("ocr-copy")
                    .ghost()
                    .compact()
                    .icon(IconName::Copy)
                    .label("复制")
                    .disabled(!has_text)
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.copy_result(cx))),
            )
            .child(
                Button::new("ocr-save")
                    .ghost()
                    .compact()
                    .icon(IconName::Save)
                    .label("保存")
                    .disabled(!has_text)
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.save_result(cx))),
            )
            .child(
                Button::new("ocr-clear")
                    .ghost()
                    .compact()
                    .icon(IconName::Eraser)
                    .label(if live { "清空" } else { "清空列表" })
                    .disabled(if live {
                        !has_text
                    } else {
                        self.items.is_empty()
                    })
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.clear_result(cx))),
            );

        let header = h_flex()
            .w_full()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                v_flex()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child("识别结果"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(if source.is_empty() {
                                "还没有选择图片".to_string()
                            } else {
                                source
                            }),
                    ),
            )
            .child(buttons);

        let body: AnyElement = if has_text {
            div()
                .id("ocr-output")
                .flex_1()
                .min_h_0()
                .p_3()
                .text_sm()
                .text_color(theme.foreground)
                .overflow_y_scrollbar()
                .child(text)
                .into_any_element()
        } else {
            let (title, description) = match self.mode {
                Mode::Live if self.selecting => {
                    ("等待选区", "在屏幕上拖拽框选一块区域，右键或 Esc 取消")
                }
                Mode::Live if self.live.region.is_some() => (
                    "暂无识别内容",
                    "正在识别选中的区域，里面出现文字就会显示在这里",
                ),
                Mode::Live => (
                    "暂无识别内容",
                    "点击左侧「选择区域」，识别到的文字会显示在这里",
                ),
                _ => (
                    "暂无识别内容",
                    "在左侧添加图片，点某一张即可查看它的识别结果",
                ),
            };
            Empty::new()
                .flex_1()
                .min_h_0()
                .header(
                    EmptyHeader::new()
                        .media(EmptyMedia::new().child(Icon::new(IconName::ScanText)))
                        .title(EmptyTitle::new().child(title))
                        .description(EmptyDescription::new().child(description)),
                )
                .into_any_element()
        };

        let footer_text = if live {
            self.live_status()
        } else {
            self.images_summary()
        };
        let footer = h_flex()
            .w_full()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(footer_text),
            )
            .children(hint.map(|message| div().text_xs().text_color(theme.success).child(message)));

        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.group_box)
            .child(div().flex_none().child(header))
            .child(divider(&theme))
            .child(body)
            .child(divider(&theme))
            .child(div().flex_none().child(footer))
            .into_any_element()
    }
}

impl Render for OcrPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 选区结果由异步任务写入，这里启动常驻轮询（需要真实的 Window 来派发任务）。
        if let Some(region) = self.pending_region.take() {
            tlog("render: 选区就绪, 启动轮询");
            self.begin_poll(region, window, cx);
        }
        self.sync_modelhub();
        self.ensure_backend(window, cx);

        let has_text = self
            .selected
            .and_then(|id| self.items.iter().find(|item| item.id == id))
            .map(|item| !item.text.trim().is_empty())
            .unwrap_or(!self.live.text.trim().is_empty());
        let header = page_header(
            "文字识别",
            "框选屏幕区域持续识别，或把图片拖进来批量识别",
            h_flex()
                .gap_2()
                .child(
                    Button::new("ocr-ask-ai")
                        .outline()
                        .compact()
                        .icon(IconName::Sparkles)
                        .label("问 AI")
                        .tooltip(if has_text {
                            "带着识别到的文字去对话"
                        } else {
                            "去对话"
                        })
                        .on_click(cx.listener(|this, _ev, _w, cx| this.ask_ai(cx))),
                )
                .child(self.render_engine_picker(cx))
                .into_any_element(),
            cx,
        );
        let input = self.render_input(cx);
        let result = self.render_result(cx);

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_none().px_5().pt_5().pb_4().child(header))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_5()
                    .pb_5()
                    .gap_4()
                    .child(input)
                    .child(result),
            )
    }
}
