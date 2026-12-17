//! 应用注册表：每个本地模型能力在这里登记成「一个应用」。
//!
//! 应用 = 元数据（[`AppMeta`]）+ 一个 [`App::run`]。界面和 Agent 都只认注册表，
//! 所以新增一个模型的全部工作是：在 modelhub 里登记模型包，在这里加一项。

use std::sync::OnceLock;

use anyhow::Result;

pub mod io;
pub mod meta;

pub mod asr;
pub mod caption;
mod clip;
mod formula;
mod idphoto;
mod matting;
mod ocr;
mod superres;
mod table;
mod tagging;
pub mod translate;
pub mod tts;

pub use caption::CaptionLine;

pub use io::{
    cancelled, is_cancelled, AppError, AudioPayload, CancelToken, Cancelled, ImagePayload, Input,
    FnProgress, NoProgress, Output, Progress,
};
pub use meta::{
    clean_select, param_bool, param_f32, param_str, AppId, AppMeta, Category, Executor, InputKind,
    OutputKind, ParamDef, ParamSchema, Params,
};
pub use translate::{llm_config, set_llm_config, LlmConfig};

/// 一个可被界面调用、也可被 Agent 当作工具调用的能力。
pub trait App: Send + Sync {
    fn meta(&self) -> &AppMeta;

    /// 跑一次。`params` 已由 [`ParamSchema::normalize`] 补全。
    fn run(
        &self,
        input: Input,
        params: &Params,
        progress: &dyn Progress,
        cancel: &CancelToken,
    ) -> Result<Output>;

    /// 这组参数下实际要用到的模型包。默认就是 [`AppMeta::packs`] 里的全部；
    /// 带「模型选择」参数的应用可以按当前取值只要求其中一部分。
    fn required_packs(&self, _params: &Params) -> Vec<&'static str> {
        self.meta().packs.to_vec()
    }
}

static REGISTRY: OnceLock<Vec<Box<dyn App>>> = OnceLock::new();

fn build_registry() -> Vec<Box<dyn App>> {
    vec![
        Box::new(ocr::OcrApp),
        Box::new(matting::MattingApp),
        Box::new(superres::SuperresApp),
        Box::new(tagging::TaggingApp),
        Box::new(clip::ClassifyApp),
        Box::new(formula::FormulaApp),
        Box::new(table::TableApp),
        Box::new(asr::AsrApp),
        Box::new(tts::TtsApp),
        Box::new(translate::TranslateApp),
        Box::new(idphoto::IdPhotoApp),
        Box::new(caption::CaptionApp),
    ]
}

/// 全部应用，按侧栏里的显示顺序排列。
pub fn all() -> &'static [Box<dyn App>] {
    REGISTRY.get_or_init(build_registry).as_slice()
}

pub fn get(id: &str) -> Option<&'static dyn App> {
    all().iter().find(|a| a.meta().id == id).map(|a| a.as_ref())
}

/// 某个类别下的应用，保持注册顺序。
pub fn by_category(category: Category) -> Vec<&'static dyn App> {
    all()
        .iter()
        .filter(|a| a.meta().category == category)
        .map(|a| a.as_ref())
        .collect()
}

/// 能处理某种输入的应用。
pub fn for_input(kind: InputKind) -> Vec<&'static dyn App> {
    all()
        .iter()
        .filter(|a| a.meta().accepts(kind))
        .map(|a| a.as_ref())
        .collect()
}

/// 按默认参数运行时，应用还缺哪些模型包。
pub fn missing_packs(app: &dyn App) -> Vec<&'static str> {
    missing_packs_for(app, &app.meta().params.defaults())
}

/// 按给定的参数运行时，应用还缺哪些模型包。
pub fn missing_packs_for(app: &dyn App, params: &Params) -> Vec<&'static str> {
    app.required_packs(params)
        .into_iter()
        .filter(|id| !modelhub::is_ready(id))
        .collect()
}

/// 把模型层的错误转成应用的错误：取消信号已置位时归为「已取消」。
pub(crate) fn fail(err: anyhow::Error, cancel: &CancelToken) -> anyhow::Error {
    if cancel.is_cancelled() {
        cancelled()
    } else {
        err
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_refer_to_known_packs() {
        let mut ids = std::collections::HashSet::new();
        for app in all() {
            let meta = app.meta();
            assert!(ids.insert(meta.id), "应用 id 重复: {}", meta.id);
            assert!(!meta.name.is_empty());
            assert!(!meta.input_kinds.is_empty(), "{} 没有声明输入类型", meta.id);
            assert!(
                !meta.output_kinds.is_empty(),
                "{} 没有声明输出类型",
                meta.id
            );
            for pack in meta.packs {
                assert!(
                    modelhub::pack(pack).is_some(),
                    "{} 引用了未登记的模型包 {pack}",
                    meta.id
                );
            }
            let mut keys = std::collections::HashSet::new();
            for def in &meta.params.defs {
                assert!(
                    keys.insert(def.key()),
                    "{} 的参数 key 重复: {}",
                    meta.id,
                    def.key()
                );
            }
        }
    }

    #[test]
    fn lookups_work() {
        assert!(get("ocr").is_some());
        assert!(get("nope").is_none());
        assert!(by_category(Category::Vision)
            .iter()
            .any(|a| a.meta().id == "ocr"));
        assert!(for_input(InputKind::Image)
            .iter()
            .any(|a| a.meta().id == "ocr"));
        // 组合应用登记在侧栏的「组合应用」一组里
        let composite: Vec<_> = by_category(Category::Composite)
            .iter()
            .map(|a| a.meta().id)
            .collect();
        assert_eq!(composite, vec!["snap-translate", "idphoto", "live-caption"]);
    }

    /// 有「模型选择」参数的应用，缺哪个模型包只取决于当前选的是哪个模型。
    #[test]
    fn required_packs_follow_the_selected_model() {
        let app = get("matting").expect("应登记去背景应用");
        let meta = app.meta();
        assert_eq!(meta.packs.len(), 2, "去背景有两个可选模型");
        let params = meta.params.normalize(
            &serde_json::from_value(serde_json::json!({
                "model": "u2netp"
            }))
            .unwrap(),
        );
        let required = app.required_packs(&params);
        assert_eq!(required, vec!["matting-u2netp"]);
        assert!(required.iter().all(|id| modelhub::pack(id).is_some()));
    }
}
