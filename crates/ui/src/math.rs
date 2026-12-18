//! 对话里的公式：模型写的 LaTeX（`$…$` 行内、`$$…$$` 独占一行）排成图显示。
//!
//! 排版交给 RaTeX（KaTeX 排版规则的纯 Rust 实现）：解析、排版，再输出自带字形轮廓的 SVG，
//! GPUI 把它当图片画，不依赖系统里有没有数学字体。同一个公式（同样的字号和颜色）只排一次，
//! 之后都用缓存里的那张图。模型写错的公式（括号不配对、不认识的命令等）排不出来，
//! 这时不去认领这个节点，组件会把它当普通文字原样显示，其余的文字照常排版。
//!
//! 接进对话的办法是组件的 Markdown 插件机制（`MarkdownPlugin`）：解析 Markdown 的时候认领
//! 公式节点（`$…$` 是 `InlineMath`，`$$…$$` 独占一行是 `Math`），画的时候返回一个 GPUI 元素。
//! `reply_text` 负责在这之前把模型的各种写法整理成这两种节点。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use gpui_kit::base::text::markdown_ast as mdast;
use gpui_kit::base::text::{
    InlineElement, InlineRenderContext, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
};
use gpui_kit::*;
use ratex_layout::{LayoutOptions, layout, to_display_list};
use ratex_svg::{SvgOptions, render_to_svg};
use ratex_types::{Color, MathStyle};

/// 一条公式：美元符里面的 LaTeX 源码，以及它是不是独占一行的（独占一行的排得大一些，
/// 求和号、积分号的上下限排在正上方 / 正下方）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Formula {
    latex: String,
    display: bool,
}

impl Formula {
    /// 认领一段行内公式。`source` 是连美元符一起的原文，`value` 是美元符中间的内容。
    /// 和 Pandoc 的规定一样，美元符要紧挨着公式内容：「花了 $5 又花了 $10」这种普通文字
    /// 中间的两个美元符也会被 Markdown 解析成一个公式节点，靠这一条把它排除掉。
    /// 写得不对、排不出来的也返回 `None`。
    pub(crate) fn inline(source: &str, value: &str) -> Option<Self> {
        let body = source.trim_start_matches('$');
        let opening = source.len() - body.len();
        let body = body.trim_end_matches('$');
        if opening == 0 || body.starts_with(char::is_whitespace) || body.ends_with(char::is_whitespace) {
            return None;
        }
        // `$$…$$` 写在一行文字里也按独占一行的排法排（模型的本意是突出的公式）
        let display = opening >= 2;
        Self::valid(value, display)
    }

    /// 认领一段独占一行的公式（`$$` 和内容之间可以换行，所以不看空白）。
    pub(crate) fn block(value: &str) -> Option<Self> {
        Self::valid(value, true)
    }

    fn valid(value: &str, display: bool) -> Option<Self> {
        let latex = value.trim();
        if latex.is_empty() {
            return None;
        }
        ratex_parser::parse(latex).ok()?;
        Some(Self {
            latex: latex.to_string(),
            display,
        })
    }
}

/// 画一条公式用的图。大小和基线（图片顶边到公式基线的距离）都是逻辑像素。
#[derive(Clone)]
struct MathImage {
    image: Arc<Image>,
    width: f32,
    height: f32,
    baseline: f32,
}

/// 缓存的键：公式、排法、字号（精确到 1/4 像素）、颜色
type CacheKey = (String, bool, u32, [u32; 4]);

static CACHE: OnceLock<Mutex<HashMap<CacheKey, MathImage>>> = OnceLock::new();

/// 缓存最多放这么多张图，超过就整个清空（对话很长时也不至于一直涨）
const CACHE_LIMIT: usize = 1024;

/// 数学字形比正文的字矮：x 的高度约 0.43 em，界面字体约 0.52 em。公式按这个倍数放大，
/// 行内的公式才和旁边的字看着一样大
pub(crate) const SCALE: f32 = 1.2;

/// 把公式排成图。`em` 是一个 em 等于多少逻辑像素，`color` 是文字的颜色。
/// 排不出来时返回 `None`（调用方原样显示源码）。
fn image_for(formula: &Formula, em: f32, color: Hsla) -> Option<MathImage> {
    let rgba = color.to_rgb();
    let packed = [rgba.r, rgba.g, rgba.b, rgba.a].map(|v| (v.clamp(0., 1.) * 255.).round() as u32);
    let key: CacheKey = (formula.latex.clone(), formula.display, (em * 4.).round() as u32, packed);
    let mut cache = CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(image) = cache.get(&key) {
        return Some(image.clone());
    }

    let nodes = ratex_parser::parse(&formula.latex).ok()?;
    let options = LayoutOptions {
        style: if formula.display {
            MathStyle::Display
        } else {
            MathStyle::Text
        },
        color: Color::new(rgba.r, rgba.g, rgba.b, rgba.a),
        ..Default::default()
    };
    // RaTeX 的宽、高、基线都以 em 计
    let root = layout(&nodes, &options);
    // 它的字号单位是 pt（1 pt = 4/3 像素），所以按「一个 em 多少像素」乘上 3/4 传进去，
    // 这样出来的图正好是想要的大小，不用再缩放
    let font_size = f64::from(em * 0.75);
    // 四周留一点空白，免得最高的那个字形贴着图片边被裁掉
    let padding = font_size * 0.06;
    let padding_px = padding as f32 * 4. / 3.;
    let svg = render_to_svg(
        &to_display_list(&root),
        &SvgOptions {
            font_size,
            padding,
            embed_glyphs: true,
            // 线宽（分式的横线、根号）默认是 40 pt 字号下的 1.5，按比例缩小
            stroke_width: font_size / 40. * 1.5,
            ..Default::default()
        },
    );
    let image = MathImage {
        image: Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes())),
        width: root.width as f32 * em + 2. * padding_px,
        height: (root.height + root.depth) as f32 * em + 2. * padding_px,
        // 基线在图片里的位置：顶边的留白，加上公式在基线以上的那一段
        baseline: root.height as f32 * em + padding_px,
    };
    if cache.len() >= CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(key, image.clone());
    Some(image)
}

fn picture(image: &MathImage) -> gpui::Img {
    img(image.image.clone()).w(px(image.width)).h(px(image.height))
}

/// 行内公式（`$…$`）：当作一个不折行的整体排在文字中间，基线和周围的文字对齐。
pub(crate) struct InlineMath;

impl MarkdownPlugin for InlineMath {
    fn name(&self) -> &str {
        "miaocr-math-inline"
    }

    fn parse(&self, node: &mdast::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::InlineMath(math) = node else {
            return None;
        };
        // 原文里带着美元符；拿不到原文时按 `$…$` 补上
        let source = cx
            .node_source(node)
            .map(str::to_string)
            .unwrap_or_else(|| format!("${}$", math.value));
        let formula = Formula::inline(&source, &math.value)?;
        Some(
            MarkdownNode::new(Self::NAME, formula)
                // 复制成文字时给 LaTeX 源码
                .text(math.value.clone())
                .markdown(source),
        )
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<InlineElement> {
        let formula = node.data::<Formula>()?;
        let em = f32::from(context.font_size()) * SCALE;
        let image = image_for(formula, em, context.text_style().color)?;
        Some(InlineElement::new(picture(&image)).with_baseline(px(image.baseline)))
    }
}

impl InlineMath {
    const NAME: &'static str = "miaocr-math-inline";
}

/// 独占一行的公式（`$$…$$`）：居中显示，上下留一点空。
/// 字号和颜色由页面传进来：块级插件的画法里拿不到周围文字的样式。
pub(crate) struct DisplayMath {
    /// 一个 em 等于多少逻辑像素
    pub(crate) em: f32,
    pub(crate) color: Hsla,
}

impl MarkdownPlugin for DisplayMath {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        Self::NAME
    }

    fn parse(&self, node: &mdast::Node, _cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Math(math) = node else {
            return None;
        };
        let formula = Formula::block(&math.value)?;
        Some(MarkdownNode::new(Self::NAME, formula).text(math.value.clone()))
    }

    fn render(&self, node: &MarkdownNode, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let image = node.data::<Formula>().and_then(|formula| image_for(formula, self.em, self.color));
        match image {
            Some(image) => div()
                .w_full()
                .flex()
                .justify_center()
                .py_2()
                // 图片按公式的实际大小摆放，只在比内容区还宽时（很长的推导、窗口很窄）限制宽度、
                // 由 `ScaleDown` 缩小到放得下。不能把图片的宽度直接设成「撑满」：图片加载后布局引擎
                // 会按它的宽高比把高度也撑到相应的倍数（内容区越宽撑得越高），撑高的那一块里
                // gpui 又会把 SVG 按栅格化的 2 倍尺寸画出来
                .child(picture(&image).max_w_full().object_fit(ObjectFit::ScaleDown))
                .into_any_element(),
            None => div().child(node.as_text().to_string()).into_any_element(),
        }
    }
}

impl DisplayMath {
    const NAME: &'static str = "miaocr-math-display";
}

#[cfg(test)]
mod tests {
    // 这个模块 glob 引入了 gpui_kit：测试模块只导入要用的，不能 `use super::*`（gpui 的 `test` 宏会盖掉 `#[test]`）
    use super::Formula;

    /// 写得对的行内公式被认领；`$$…$$` 写在一行文字里按独占一行的排法排
    #[test]
    fn inline_formulas_are_claimed() {
        let x = Formula::inline("$x^2 + y^2 = z^2$", "x^2 + y^2 = z^2").expect("valid formula");
        assert_eq!(x.latex, "x^2 + y^2 = z^2");
        assert!(!x.display);
        let big = Formula::inline("$$\\lim_{x\\to 0}\\frac{\\sin x - x}{x^3}$$", "\\lim_{x\\to 0}\\frac{\\sin x - x}{x^3}")
            .expect("valid display formula");
        assert!(big.display);
    }

    /// 普通文字里的美元符不是公式；写错、空着的公式也不认领（留给组件原样显示）
    #[test]
    fn prose_and_broken_formulas_are_left_alone() {
        assert!(Formula::inline("$5 and $", "5 and ").is_none(), "美元符没有紧挨着内容");
        assert!(Formula::inline("$ x $", " x ").is_none(), "美元符没有紧挨着内容");
        assert!(Formula::inline("$\\frac{1}{$", "\\frac{1}{").is_none(), "括号不配对");
        assert!(Formula::inline("$\\foo{x}$", "\\foo{x}").is_none(), "不认识的命令");
        assert!(Formula::inline("$ $", " ").is_none(), "空的");
        assert!(Formula::block("\\left( x + y").is_none());
        assert!(Formula::block("").is_none());
        assert!(Formula::block(" \\int_0^1 x\\,dx \n").is_some());
    }

    /// 认领下来的公式都排得出图；基线是「图片顶边到公式基线」的距离：上标把顶边抬高、基线离顶边更远，
    /// 下标只让图往下长、基线离顶边不变（2026-12-18 这里曾经按基线以下的高度算，行内公式整体偏下）
    #[test]
    fn claimed_formulas_render_to_an_image() {
        let black = gpui_kit::black();
        let (Some(plain), Some(scripts), Some(raised)) = (
            Formula::inline("$x$", "x"),
            Formula::inline("$a_2$", "a_2"),
            Formula::inline("$x^2$", "x^2"),
        ) else {
            panic!("valid formulas");
        };
        let plain = super::image_for(&plain, 16., black).expect("image");
        assert!(plain.width > 4. && plain.height > 4.);
        let scripts = super::image_for(&scripts, 16., black).expect("image");
        assert!(scripts.height > plain.height, "下标伸到基线下面，图更高");
        assert!(
            (scripts.baseline - plain.baseline).abs() < 1.,
            "下标不改变基线离顶边的距离：{} vs {}",
            scripts.baseline,
            plain.baseline
        );
        let raised = super::image_for(&raised, 16., black).expect("image");
        assert!(
            raised.baseline > plain.baseline + 3.,
            "上标抬高顶边，基线离顶边更远：{} vs {}",
            raised.baseline,
            plain.baseline
        );
        assert!(raised.baseline < raised.height, "基线在图片里面");
    }
}
