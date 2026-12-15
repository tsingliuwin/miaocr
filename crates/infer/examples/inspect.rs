//! 查看模型的张量规格：`cargo run -p infer --example inspect -- <模型文件>...`
//!
//! 登记一个新模型前先用它确认输入输出的名字、类型和形状。

use std::path::Path;

use infer::SessionCache;
use ort::value::ValueType;

fn describe_dtype(dtype: &ValueType) -> String {
    match dtype {
        ValueType::Tensor { ty, shape, .. } => format!("{ty:?} {:?}", shape),
        other => format!("{other:?}"),
    }
    .replace("TensorElementType::", "")
}

fn describe(path: &Path) -> anyhow::Result<()> {
    let model = SessionCache::global().load(path)?;
    println!("== {}", path.display());
    for (i, input) in model.inputs().iter().enumerate() {
        println!(
            "  in  [{i}] {:<44} {}",
            input.name(),
            describe_dtype(&input.dtype())
        );
    }
    for (i, output) in model.outputs().iter().enumerate() {
        println!(
            "  out [{i}] {:<44} {}",
            output.name(),
            describe_dtype(&output.dtype())
        );
    }
    Ok(())
}

fn main() {
    let threads = std::env::args()
        .nth(1)
        .and_then(|a| a.parse::<usize>().ok());
    infer::init(threads.unwrap_or_else(infer::default_threads));
    let paths: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a.parse::<usize>().is_err())
        .collect();
    for path in &paths {
        if let Err(e) = describe(Path::new(path)) {
            eprintln!("!! {path}: {e:#}");
        }
    }
}
