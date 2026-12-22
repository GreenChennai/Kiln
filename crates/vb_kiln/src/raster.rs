//! 光栅层:DrawList → RGBA8 / PNG 字节。
//!
//! Kiln 不重写光栅算法 —— vb_render::cpu(tiny-skia + swash 真字形)是
//! VellumBench 的单一渲染真相;Kiln 调用它并解回原始像素供各编码器消费。

use vb_render::encode::DrawList;

use crate::error::{KilnError, KilnResult};

/// DrawList → RGBA8.
pub fn rasterize_rgba(list: &DrawList, scale: f64) -> KilnResult<Vec<u8>> {
    rasterize_rgba_cancellable(list, scale, || false)
}

/// DrawList → RGBA8, polling cancellation between draw items and conversion stages.
/// A single draw item, PNG encode/decode, or RGBA conversion is not preemptible.
pub fn rasterize_rgba_cancellable<IsCancelled>(
    list: &DrawList,
    scale: f64,
    mut is_cancelled: IsCancelled,
) -> KilnResult<Vec<u8>>
where
    IsCancelled: FnMut() -> bool,
{
    let res =
        vb_render::cpu::render_png_cancellable(list, scale as f32, true, None, &mut is_cancelled)
            .map_err(|error| match error {
            vb_render::cpu::CpuRenderError::Cancelled => KilnError::Cancelled,
            vb_render::cpu::CpuRenderError::Render(message) => KilnError::Encode(message),
        })?;
    if is_cancelled() {
        return Err(KilnError::Cancelled);
    }
    let img = image::load_from_memory(&res.png)
        .map_err(|e| KilnError::Encode(format!("光栅结果解码失败:{e}")))?;
    if is_cancelled() {
        return Err(KilnError::Cancelled);
    }
    let rgba = img.to_rgba8().into_raw();
    if is_cancelled() {
        return Err(KilnError::Cancelled);
    }
    Ok(rgba)
}

/// DrawList → PNG 字节(按指定透明度)。
pub fn rasterize_png_bytes(list: &DrawList, scale: f32, transparent: bool) -> KilnResult<Vec<u8>> {
    let res =
        vb_render::cpu::render_png(list, scale, transparent, None).map_err(KilnError::Encode)?;
    Ok(res.png)
}

/// DrawList → PNG 字节,在分配/每个绘制项/PNG 编码阶段轮询取消。
pub fn rasterize_png_bytes_cancellable<IsCancelled>(
    list: &DrawList,
    scale: f32,
    transparent: bool,
    mut is_cancelled: IsCancelled,
) -> KilnResult<Vec<u8>>
where
    IsCancelled: FnMut() -> bool,
{
    let res = vb_render::cpu::render_png_cancellable(
        list,
        scale,
        transparent,
        None,
        &mut is_cancelled,
    )
    .map_err(|error| match error {
        vb_render::cpu::CpuRenderError::Cancelled => KilnError::Cancelled,
        vb_render::cpu::CpuRenderError::Render(message) => KilnError::Encode(message),
    })?;
    if is_cancelled() {
        return Err(KilnError::Cancelled);
    }
    Ok(res.png)
}

#[cfg(test)]
mod tests {
    use super::rasterize_rgba_cancellable;
    use crate::error::KilnError;
    use vb_render::encode::DrawList;

    #[test]
    fn cancellable_rasterizer_propagates_cancellation() {
        let list = DrawList {
            w: 2.0,
            h: 2.0,
            background: [0.0; 4],
            items: Vec::new(),
        };
        let result = rasterize_rgba_cancellable(&list, 1.0, || true);
        assert!(matches!(result, Err(KilnError::Cancelled)));
    }
}
