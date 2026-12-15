//! 张量读写的小工具：把 ort 的类型收窄成「形状 + 连续数据」这种好处理的形式。

use anyhow::{anyhow, Result};
use ort::session::Session;
use ort::value::DynValue;

/// 张量形状，每个维度一个元素；动态维度在模型的输入输出声明里是 -1。
pub type Shape = Vec<i64>;

pub fn input_name(sess: &Session, index: usize) -> &str {
    sess.inputs()[index].name()
}

pub fn input_shape(sess: &Session, index: usize) -> Shape {
    match sess.inputs()[index].dtype() {
        ort::value::ValueType::Tensor { shape, .. } => shape.iter().copied().collect(),
        _ => Vec::new(),
    }
}

pub fn output_name(sess: &Session, index: usize) -> &str {
    sess.outputs()[index].name()
}

pub fn output_count(sess: &Session) -> usize {
    sess.outputs().len()
}

/// 用一个 f32 输入张量跑模型，取出第 `output` 个输出（f32）的形状与数据副本。
/// 模型代码只经由这里调用 ONNX Runtime，workspace 里就不需要多处直接依赖 `ort`。
pub fn run_f32(
    session: &mut Session,
    input_name: &str,
    input: ort::value::Tensor<f32>,
    output: usize,
) -> Result<(Shape, Vec<f32>)> {
    let mut outputs = run_f32_multi(session, input_name, input, &[output])?;
    Ok(outputs.swap_remove(0))
}

/// 同 [`run_f32`]，但一次取出多个输出（f32），按 `outputs` 里下标的顺序返回。
pub fn run_f32_multi(
    session: &mut Session,
    input_name: &str,
    input: ort::value::Tensor<f32>,
    outputs: &[usize],
) -> Result<Vec<(Shape, Vec<f32>)>> {
    let results = session
        .run(ort::inputs![input_name => input])
        .map_err(|e| anyhow!("模型推理失败: {e}"))?;
    outputs
        .iter()
        .map(|&index| {
            if index >= results.len() {
                return Err(anyhow!(
                    "模型只有 {} 个输出，取不到第 {index} 个",
                    results.len()
                ));
            }
            extract_f32(&results[index])
        })
        .collect()
}

/// 创建一个 f32 输入张量并跑模型，见 [`run_f32`]。
pub fn run(
    session: &mut Session,
    input_name: &str,
    shape: Shape,
    data: Vec<f32>,
    output: usize,
) -> Result<(Shape, Vec<f32>)> {
    run_f32(session, input_name, tensor_f32(shape, data)?, output)
}

/// 创建一个 f32 输入张量并跑模型，见 [`run_f32_multi`]。
pub fn run_multi(
    session: &mut Session,
    input_name: &str,
    shape: Shape,
    data: Vec<f32>,
    outputs: &[usize],
) -> Result<Vec<(Shape, Vec<f32>)>> {
    run_f32_multi(session, input_name, tensor_f32(shape, data)?, outputs)
}

/// 模型的一个输入张量。
pub enum Input {
    F32(ort::value::Tensor<f32>),
    I64(ort::value::Tensor<i64>),
}

impl Input {
    fn into_value(self) -> ort::value::DynTensor {
        match self {
            Input::F32(tensor) => tensor.upcast(),
            Input::I64(tensor) => tensor.upcast(),
        }
    }
}

/// 用多个输入张量跑模型，取出第 `output` 个输出（f32）的形状与数据副本。
pub fn run_named(
    session: &mut Session,
    inputs: Vec<(&str, Input)>,
    output: usize,
) -> Result<(Shape, Vec<f32>)> {
    let map: std::collections::HashMap<String, ort::value::DynTensor> = inputs
        .into_iter()
        .map(|(name, input)| (name.to_string(), input.into_value()))
        .collect();
    let outputs = session.run(map).map_err(|e| anyhow!("模型推理失败: {e}"))?;
    if output >= outputs.len() {
        return Err(anyhow!(
            "模型只有 {} 个输出，取不到第 {output} 个",
            outputs.len()
        ));
    }
    extract_f32(&outputs[output])
}

macro_rules! tensor_ctor {
    ($name:ident, $ty:ty) => {
        pub fn $name(shape: Shape, data: Vec<$ty>) -> Result<ort::value::Tensor<$ty>> {
            ort::value::Tensor::from_array((shape, data)).map_err(|e| anyhow!("创建张量失败: {e}"))
        }
    };
}

tensor_ctor!(tensor_f32, f32);
tensor_ctor!(tensor_u8, u8);
tensor_ctor!(tensor_i64, i64);

macro_rules! tensor_extract {
    ($name:ident, $ty:ty, $label:expr) => {
        /// 取出输出的形状和数据副本。类型不符时报错并指出期望类型。
        pub fn $name(value: &DynValue) -> Result<(Shape, Vec<$ty>)> {
            let (shape, data) = value
                .try_extract_tensor::<$ty>()
                .map_err(|e| anyhow!("输出不是 {} 张量: {e}", $label))?;
            Ok((shape.iter().copied().collect(), data.to_vec()))
        }
    };
}

tensor_extract!(extract_f32, f32, "f32");
tensor_extract!(extract_u8, u8, "u8");
tensor_extract!(extract_i64, i64, "i64");

/// 两个张量相乘再累加，用来算余弦相似度之类。长度不一致时报错。
pub fn dot(a: &[f32], b: &[f32]) -> Result<f32> {
    if a.len() != b.len() {
        return Err(anyhow!("向量长度不一致: {} != {}", a.len(), b.len()));
    }
    Ok(a.iter().zip(b).map(|(x, y)| x * y).sum())
}

/// L2 归一化，原地修改。
pub fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// 就地做 softmax（按整段数据计算）。
pub fn softmax_in_place(logits: &mut [f32]) {
    let Some(&max) = logits.iter().fold(None::<&f32>, |acc, x| match acc {
        Some(m) if m >= x => Some(m),
        _ => Some(x),
    }) else {
        return;
    };
    let mut sum = 0f32;
    for x in logits.iter_mut() {
        *x = (*x - max).exp();
        sum += *x;
    }
    if sum > 0.0 {
        for x in logits.iter_mut() {
            *x /= sum;
        }
    }
}

pub fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

/// 返回最大元素的下标；空切片返回 None。
pub fn argmax(data: &[f32]) -> Option<usize> {
    data.iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn softmax_normalizes_to_one() {
        let mut v = vec![1.0, 2.0, 3.0];
        softmax_in_place(&mut v);
        let sum: f32 = v.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5);
        assert!(v[2] > v[1] && v[1] > v[0]);
    }

    #[test]
    fn softmax_handles_large_values_without_overflow() {
        let mut v = vec![1000.0, 1000.0];
        softmax_in_place(&mut v);
        assert!((v[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn l2_normalize_makes_unit_vector() {
        let mut v = vec![3.0, 4.0];
        l2_normalize(&mut v);
        assert!((v[0] - 0.6).abs() < 1e-6);
        assert!((v[1] - 0.8).abs() < 1e-6);
    }

    #[test]
    fn argmax_and_dot_behave() {
        assert_eq!(argmax(&[0.1, 0.9, 0.5]), Some(1));
        assert_eq!(argmax(&[]), None);
        assert_eq!(dot(&[1.0, 2.0], &[3.0, 4.0]).unwrap(), 11.0);
        assert!(dot(&[1.0], &[1.0, 2.0]).is_err());
    }
}
