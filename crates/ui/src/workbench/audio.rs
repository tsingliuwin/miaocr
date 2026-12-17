//! 音频页面（语音识别、语音合成）共用的小部件：带标签的控件行、下拉选择、
//! 模型包和引擎的提示条、波形、电平条、文件拖放；还有对话卡片和资产库共用的播放器。

use std::path::PathBuf;
use std::sync::Arc;

use audio::{Pcm, Playback};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::Icon;
use gpui_kit::*;
use smol::Timer;

use super::pack_tag;
use crate::app::{h_flex, v_flex};
use crate::logging::tlog;

/// 音频引擎在模型管理里的包 id。
pub(crate) const ENGINE_PACK: &str = "engine-audio";

/// 一行控件的标准版式：名称在左，控件占满余下的宽度。
pub(crate) fn labeled_row(label: &str, control: impl IntoElement, cx: &App) -> AnyElement {
    h_flex()
        .w_full()
        .gap_2()
        .child(
            div()
                .flex_none()
                .w(px(72.))
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(label.to_string()),
        )
        .child(div().flex_1().min_w_0().child(control))
        .into_any_element()
}

/// 能接收「用户在下拉里选了某个参数」的页面。
pub(crate) trait ParamPick: Sized + 'static {
    fn pick_param(&mut self, key: &str, value: String, cx: &mut Context<Self>);
}

/// 下拉选择：按钮上显示当前选项的名字，点开是带勾的菜单。
/// `options` 是（取值，显示名）。
pub(crate) fn select_control<V: ParamPick>(
    prefix: &'static str,
    key: &'static str,
    label: &str,
    options: &[(String, String)],
    current: &str,
    cx: &mut Context<V>,
) -> AnyElement {
    let entity = cx.entity();
    let shown = options
        .iter()
        .find(|(value, _)| value == current)
        .map(|(_, name)| name.clone())
        .unwrap_or_else(|| "请选择".to_string());
    let current_for_menu = current.to_string();
    let options_for_menu = options.to_vec();
    let button = Button::new(SharedString::from(format!("{prefix}-param-{key}")))
        .outline()
        .compact()
        .w_full()
        .justify_between()
        .label(format!("{shown}  ▾"))
        .dropdown_menu(move |menu, _window, _cx| {
            let mut menu = menu;
            for (value, name) in options_for_menu.clone() {
                let e = entity.clone();
                menu = menu.item(
                    PopupMenuItem::new(name)
                        .checked(value == current_for_menu)
                        .on_click(move |_ev, _w, cx| {
                            e.update(cx, |this: &mut V, cx| {
                                this.pick_param(key, value.clone(), cx);
                                cx.notify();
                            });
                        }),
                );
            }
            menu
        });
    labeled_row(label, button, cx)
}

fn banner(icon: IconName, text: String, actions: AnyElement, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let color = theme.warning;
    h_flex()
        .w_full()
        .items_start()
        .gap_3()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(color)
        .child(Icon::new(icon).size_5().flex_none().text_color(color))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .child(div().text_sm().text_color(theme.foreground).child(text))
                .child(actions),
        )
        .into_any_element()
}

fn install_button(unique: &str, pack: &modelhub::ModelPack) -> impl IntoElement {
    let pack_id = pack.id;
    Button::new(SharedString::from(format!("{unique}-install-{}", pack.id)))
        .primary()
        .compact()
        .icon(IconName::Download)
        .label(format!(
            "下载 {}（{}）",
            pack.name,
            modelhub::format_bytes(pack.total_bytes)
        ))
        .on_click(move |_ev, _w, _cx| {
            if let Err(e) = modelhub::install(pack_id) {
                tlog(&format!("install {pack_id}: {e}"));
            }
        })
}

/// 依赖的模型包没下载时顶在上面的提示条，带下载按钮。都就绪时返回 `None`。
pub(crate) fn packs_banner(unique: &str, packs: &[&'static str], cx: &App) -> Option<AnyElement> {
    let missing: Vec<&modelhub::ModelPack> = packs
        .iter()
        .filter_map(|id| modelhub::pack(id))
        .filter(|pack| !modelhub::status(pack.id).is_ready())
        .collect();
    if missing.is_empty() {
        return None;
    }
    let mut buttons = h_flex().flex_wrap().gap_2();
    for pack in missing {
        let status = modelhub::status(pack.id);
        let mut cell = h_flex()
            .gap_2()
            .child(div().text_sm().child(pack.name.clone()))
            .child(pack_tag(&status));
        if !status.is_downloading() {
            cell = cell.child(install_button(unique, pack));
        }
        buttons = buttons.child(cell);
    }
    Some(banner(
        IconName::Package,
        "这个能力需要先下载模型，下载完成后会自动开始处理。".into(),
        buttons.into_any_element(),
        cx,
    ))
}

/// 模型包状态的文字（和 `pack_tag` 一致），用在页头的「包名 + 状态」标签里。
fn status_text(status: &modelhub::PackStatus) -> String {
    match status {
        modelhub::PackStatus::Ready => "已就绪".to_string(),
        modelhub::PackStatus::Downloading { done, total, .. } => {
            let pct = if *total > 0 {
                (*done as f32 / *total as f32 * 100.0) as u32
            } else {
                0
            };
            format!("下载中 {pct}%")
        }
        modelhub::PackStatus::Missing { partial } if *partial > 0 => "已暂停".to_string(),
        modelhub::PackStatus::Missing { .. } => "未下载".to_string(),
        modelhub::PackStatus::Failed(_) => "下载失败".to_string(),
        modelhub::PackStatus::Unknown => "检测中".to_string(),
    }
}

/// 页头右侧的状态标签：音频引擎 + 依赖的模型包，一个包一个标签。
pub(crate) fn status_chips(engine_ok: bool, packs: &[&'static str], _cx: &App) -> AnyElement {
    let mut row = h_flex().flex_wrap().justify_end().gap_2();
    row = row.child(if engine_ok {
        Tag::success().child("音频引擎 已就绪")
    } else {
        Tag::warning().child("音频引擎 未安装")
    });
    for pack_id in packs {
        let Some(pack) = modelhub::pack(pack_id) else {
            continue;
        };
        let status = modelhub::status(pack_id);
        let tag = match &status {
            modelhub::PackStatus::Ready => Tag::success(),
            modelhub::PackStatus::Downloading { .. } => Tag::info(),
            modelhub::PackStatus::Failed(_) => Tag::danger(),
            modelhub::PackStatus::Missing { partial } if *partial > 0 => Tag::warning(),
            modelhub::PackStatus::Missing { .. } | modelhub::PackStatus::Unknown => {
                Tag::secondary()
            }
        };
        row = row.child(tag.child(format!("{} {}", pack.name, status_text(&status))));
    }
    row.into_any_element()
}

/// 音频引擎找不到时的提示条：正式版给出下载按钮，开发版提示怎么构建。
pub(crate) fn engine_banner(unique: &str, cx: &App) -> Option<AnyElement> {
    if audio::engine_available() {
        return None;
    }
    let status = modelhub::status(ENGINE_PACK);
    let mut actions = h_flex().flex_wrap().gap_2().child(pack_tag(&status));
    if let Some(pack) = modelhub::pack(ENGINE_PACK) {
        if !status.is_downloading() {
            actions = actions.child(install_button(unique, pack));
        }
    }
    let text = if cfg!(debug_assertions) {
        "音频功能需要音频引擎（封装 sherpa-onnx 的独立程序）。开发时先运行 scripts/build-audio.ps1，或者点下面的按钮下载。"
    } else {
        "音频功能需要音频引擎（封装 sherpa-onnx 的独立程序），下载一次即可。"
    };
    Some(banner(
        IconName::AudioLines,
        text.into(),
        actions.into_any_element(),
        cx,
    ))
}

/// 波形：`peaks` 是每个竖条的峰值（0 到 1）。`played` 是已经播过的比例（0 到 1），
/// 这部分竖条用主题色，其余用灰色。
pub(crate) fn waveform(peaks: Arc<Vec<f32>>, played: Option<f32>, cx: &App) -> AnyElement {
    waveform_with_height(peaks, played, px(56.), cx)
}

/// 同 [`waveform`]，高度自己定（对话里的音频卡用矮一点的）。
pub(crate) fn waveform_with_height(
    peaks: Arc<Vec<f32>>,
    played: Option<f32>,
    height: Pixels,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    canvas(
        |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _cx: &mut App| {
            let count = peaks.len();
            if count == 0 {
                return;
            }
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            let gap = 1.0;
            // 每根竖条至少 3 像素；放不下时把相邻的峰合并成一根，取其中最大的
            let stride = ((count as f32 * 3.0 / width.max(1.0)).ceil() as usize).max(1);
            let shown = count.div_ceil(stride);
            let bar_width = ((width - gap * (shown as f32 - 1.0)) / shown as f32).max(1.0);
            let half = height / 2.0;
            let played_bars =
                played.map(|fraction| (fraction.clamp(0.0, 1.0) * shown as f32) as usize);
            for (index, group) in peaks.chunks(stride).enumerate() {
                let peak = group.iter().copied().fold(0.0f32, f32::max);
                let color = if played_bars.is_some_and(|bars| index < bars) {
                    theme.primary
                } else {
                    theme.muted_foreground.opacity(0.55)
                };
                let half_height = (peak.clamp(0.0, 1.0).max(0.05) * half).max(1.0);
                let x = bounds.origin.x + px(index as f32 * (bar_width + gap));
                let rect = Bounds::new(
                    point(x, bounds.origin.y + px(half - half_height)),
                    size(px(bar_width), px(half_height * 2.0)),
                );
                window.paint_quad(fill(rect, color));
            }
        },
    )
    .w_full()
    .h(height)
    .into_any_element()
}

/// 录音电平条：`level` 是 0 到 1 的 RMS。
pub(crate) fn level_meter(level: f32, cx: &App) -> AnyElement {
    let theme = cx.theme().clone();
    canvas(
        |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _cx: &mut App| {
            let ratio = level.clamp(0.0, 1.0);
            // 轨道用边框色：卡片底色和 muted 很接近，用 muted 时看不出条子在哪
            window.paint_quad(fill(bounds, theme.border));
            let width = f32::from(bounds.size.width) * ratio;
            let filled = Bounds::new(
                bounds.origin,
                size(
                    px(width.max(if ratio > 0.0 { 2.0 } else { 0.0 })),
                    bounds.size.height,
                ),
            );
            window.paint_quad(fill(filled, theme.danger));
        },
    )
    .w_full()
    .h(px(6.))
    .into_any_element()
}

/// 能接收文件拖放的页面。
pub(crate) trait FileDrop: Sized + 'static {
    fn files_dropped(&mut self, files: Vec<PathBuf>, cx: &mut Context<Self>);
    fn drag_over(&mut self, cx: &mut Context<Self>);
}

/// 把一个容器变成文件拖放目标。调用方先给它 `.id(..)`。
pub(crate) fn track_file_drops<V: FileDrop>(
    el: Stateful<Div>,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    el.on_drag_move(
        cx.listener(|this, _ev: &DragMoveEvent<ExternalPaths>, _w, cx| {
            this.drag_over(cx);
        }),
    )
    .on_drop(cx.listener(|this, paths: &ExternalPaths, _w, cx| {
        this.files_dropped(paths.paths().to_vec(), cx);
    }))
}

/// `m:ss` 或 `h:mm:ss`。
pub(crate) fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let (hours, minutes, seconds) = (total / 3600, total / 60 % 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// 音频卡的波形分多少段。
pub(crate) const WAVE_BUCKETS: usize = 160;
/// 放音的时候进度多久刷新一次。
pub(crate) const PLAY_TICK: std::time::Duration = std::time::Duration::from_millis(100);

/// 正在放的一段音频：是哪一条（`K` 由页面定：首页是消息和产出的序号，资产库是文件路径）和播放句柄。
pub(crate) struct Playing<K> {
    key: K,
    playback: Playback,
}

/// 一个页面的播放状态。同一时间只放一段；句柄一丢，原来那段就停了。
/// 首页的卡片和资产库共用，页面要实现 [`AudioHost`]。
pub(crate) struct AudioPlayer<K> {
    playing: Option<Playing<K>>,
    /// 每点一次加一：等播放设备的那一小会儿里用户可能改了主意，用它作废迟到的那次启动。
    generation: u64,
}

impl<K> Default for AudioPlayer<K> {
    fn default() -> Self {
        Self {
            playing: None,
            generation: 0,
        }
    }
}

/// 用得上播放器的页面。播放的进度由 [`AudioPlayer::toggle`] 自己每 100 毫秒问一次，页面不用管。
pub(crate) trait AudioHost: Sized + 'static {
    /// 正在放的是哪一条。
    type Key: PartialEq + Clone + 'static;
    fn player(&mut self) -> &mut AudioPlayer<Self::Key>;
    /// 打开播放设备失败了。
    fn playback_failed(&mut self, message: String, cx: &mut Context<Self>);
}

impl<K: PartialEq> AudioPlayer<K> {
    /// 这一条正在放的话，放它的那个句柄。
    pub(crate) fn playing(&self, key: &K) -> Option<&Playback> {
        self.playing
            .as_ref()
            .filter(|playing| playing.key == *key)
            .map(|playing| &playing.playback)
    }

    /// 停掉正在放的（句柄一丢声音就停）。等设备的那次启动也作废。
    pub(crate) fn stop(&mut self) {
        self.playing = None;
        self.generation += 1;
    }
}

impl<K: PartialEq + Clone + 'static> AudioPlayer<K> {
    /// 点了播放 / 暂停：正在放的这条就停；否则停掉别的、放这条。打开播放设备可能要等一下，
    /// 放到后台去；句柄回来之前不显示成「播放中」。
    pub(crate) fn toggle<P: AudioHost<Key = K>>(
        &mut self,
        key: K,
        pcm: Arc<Pcm>,
        cx: &mut Context<P>,
    ) {
        if self.playing(&key).is_some() {
            self.stop();
            cx.notify();
            return;
        }
        self.stop();
        let generation = self.generation;
        let task = cx.background_spawn(async move {
            audio::play(&pcm, None::<Box<dyn FnOnce() + Send>>).map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let playback = match task.await {
                Ok(playback) => playback,
                Err(message) => {
                    let _ = this.update(cx, |page, cx| page.playback_failed(message, cx));
                    return;
                }
            };
            // 等设备的时候用户可能停了、或者点了别的：这次启动作废（句柄一丢就停）
            let started = this
                .update(cx, |page, cx| {
                    let player = page.player();
                    if player.generation != generation {
                        return false;
                    }
                    player.playing = Some(Playing { key, playback });
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !started {
                return;
            }
            loop {
                Timer::after(PLAY_TICK).await;
                let alive = this
                    .update(cx, |page, cx| page.player().tick(cx))
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// 放音的时候隔一会儿调一次：放完了把句柄收掉。返回还在不在放。
    pub(crate) fn tick<P: 'static>(&mut self, cx: &mut Context<P>) -> bool {
        let alive = self
            .playing
            .as_ref()
            .is_some_and(|playing| playing.playback.is_playing());
        if !alive {
            self.playing = None;
        }
        cx.notify();
        alive
    }
}

#[cfg(test)]
mod tests {
    // 不要 `use super::*`：这个模块 glob 引入了 gpui_kit，里面有个叫 `test` 的宏，
    // 会盖掉内置的 `#[test]`，展开时自己套自己直到超出递归上限。
    use super::format_duration;

    #[test]
    fn durations_are_formatted() {
        assert_eq!(format_duration(0.0), "0:00");
        assert_eq!(format_duration(61.6), "1:02");
        assert_eq!(format_duration(3661.0), "1:01:01");
    }
}
