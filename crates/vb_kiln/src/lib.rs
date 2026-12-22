//! `vb_kiln` — Kiln 窑:VellumBench 下一代导出核心。
//!
//! 命名:Vellum(羔皮纸)入窑,烧出九种成品 —— PNG/JPG/GIF/MP4(媒体)
//! 与 SVG/PDF/EPS/Ai/PPTX(可编辑矢量)。全面取代 WPI 浏览器导出路径;
//! WPI 保留为回退(vb_export::wpi),默认不启用。
//!
//! 架构(.cluster 设计文档):
//! - `context`:ExportContext = DrawList + 光栅帧 + 动画参数 + 画板元数据
//! - `FormatWriter` trait:九个格式写入器统一接口(`writer::writer_for`)
//! - `raster`/`frames`:光栅与动画层(PNG/JPG/GIF/MP4 用)
//! - `pdf`/`postscript`/`ooxml`:自研矢量容器(PDF/EPS/Ai 与 PPTX)
//! - `error`/`report`:全分类错误 + 可观测报告,异常输入不 panic

pub mod abprobe;
#[path = "anim_adapter.rs"]
pub mod anim;
mod anim_cache;
pub mod anim_pool;
pub mod animlane;
pub mod cancel;
pub mod context;
pub mod domexport;
pub mod dompaint;
pub mod error;
pub mod formats;
pub mod frames;
pub mod img;
pub mod os_throttle;
pub mod webcodecs_lane;
// K2 Web(05-11-2,台账 09-K):pdfium 的 `bind_to_library` /
// `load_pdf_from_file` 只有原生动态绑定,wasm32 目标下这些 API 编译不存在。
// PDF/AI 导入是桌面原生能力,Web 端不承诺(能力边界见 docs/k2-web-capability.md);
// 其余 Kiln 功能(渲染 / 格式写出)在 wasm32 照常可用。
mod font_embed;
#[cfg(not(target_arch = "wasm32"))]
pub mod import_pdf;
pub mod import_svg;
pub mod ooxml;
pub mod pdf;
mod pdf_v2;
pub mod postscript;
pub mod raster;
pub mod report;
pub mod scene;
pub mod writer;

pub use context::{ExportContext, MAX_NATIVE_ANIMATION_RGBA_BYTES};
pub use error::{KilnError, KilnResult, KilnWarning};
pub use report::KilnReport;
pub use writer::{Format, FormatWriter};

use std::path::Path;

use vb_doc::model::{Document, NodeId};

use crate::cancel::CancelToken;

/// Shared canvas allocation limits used by preview and export.
pub use vb_common::{MAX_CANVAS_EDGE, MAX_CANVAS_PIXELS};

/// Kiln 统一导出入口:按格式分发写入器,返回(字节, 报告)。
pub fn export_artboard(
    doc: &Document,
    artboard: NodeId,
    req: &ExportRequest,
    project_dir: Option<&Path>,
) -> KilnResult<(Vec<u8>, KilnReport)> {
    export_artboard_with_cancel(doc, artboard, req, project_dir, None)
}

/// 可取消版统一导出入口(硬骨头 #6):`cancel = Some` 时 native 车道在
/// 分段边界检查点(帧落盘循环、每次 ffmpeg 调用前后)协作中止,返回
/// [`KilnError::Cancelled`];临时帧目录照常清扫,产物不落半截。
pub fn export_artboard_with_cancel(
    doc: &Document,
    artboard: NodeId,
    req: &ExportRequest,
    project_dir: Option<&Path>,
    cancel: Option<CancelToken>,
) -> KilnResult<(Vec<u8>, KilnReport)> {
    cancel::guard_kiln(&cancel, "export_artboard 入口")?;
    let mut ctx =
        ExportContext::build_with_cancel(doc, artboard, req, project_dir, cancel.as_ref())?;
    ctx.cancel = cancel;
    let writer = writer::writer_for(req.format);
    let mut out = Vec::with_capacity(256 * 1024);
    let mut report = writer.write(&ctx, &mut out)?;
    // 动画覆盖矩阵(VB-3):随报告输出(写入器不感知动画能力,统一在此挂载)
    report.anim_coverage = ctx.anim_coverage.clone();
    Ok((out, report))
}

/// Shared atomic write: a unique same-directory sibling is created and flushed,
/// then renamed over the destination. Failed writes remove the temporary sibling.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    vb_common::atomic::write_atomic(path, bytes)
}

/// 便捷:导出并直接落盘。
pub fn export_artboard_to_file(
    doc: &Document,
    artboard: NodeId,
    req: &ExportRequest,
    project_dir: Option<&Path>,
    out_path: &Path,
) -> KilnResult<KilnReport> {
    let (bytes, report) = export_artboard(doc, artboard, req, project_dir)?;
    write_atomic(out_path, &bytes).map_err(KilnError::Io)?;
    Ok(report)
}

/// 导出请求:格式 + 渲染参数(默认:PNG @2x 不透明)。
#[derive(Debug, Clone)]
pub struct ExportRequest {
    pub format: Format,
    /// 倍率 1..=8(超出钳制 + 告警)。
    pub scale: u32,
    /// 透明背景(PNG/GIF/SVG/PDF 支持;JPG 垫白底并告警)。
    pub transparent: bool,
    /// JPG 质量 1..=100(默认 92)。
    pub jpeg_quality: u8,
    /// GIF/MP4 帧率 1..=60(默认 30)。
    pub fps: u32,
    /// GIF/MP4 时长秒 0.04..=3600(默认 2.0)。
    pub duration_s: f32,
    /// GIF 循环次数(0 = 无限,默认)。
    pub gif_loops: u16,
    /// MP4 码率 kbps(默认 8000;ffmpeg 桥)。等价于 CLI `--bitrate`。
    pub mp4_bitrate_kbps: u32,
    /// GOP 长度(UP-4b)。`None` = 不下发,落编码器默认(libx264 ≈250 帧)。
    /// 给值会同时下发 `-g` + `-forced-idr`,保证各编码器语义一致。
    pub mp4_gop: Option<u32>,
    /// B 帧数(UP-4b)。`Some(0)` = 关 B 帧(规避部分播放器首帧黑)。
    pub mp4_b_frames: Option<u32>,
    /// 是否写 bt709 色彩标签(UP-4b)。默认 true;关掉只保留色程压缩。
    pub mp4_color_tags: bool,
    /// Pixel format for MP4 (UP-4b). `None` = yuv420p (the only verified tier).
    pub mp4_pix_fmt: Option<String>,
}

impl Default for ExportRequest {
    fn default() -> Self {
        ExportRequest {
            format: Format::Png,
            scale: 2,
            transparent: false,
            jpeg_quality: 92,
            fps: 30,
            duration_s: 2.0,
            gif_loops: 0,
            mp4_bitrate_kbps: 8000,
            mp4_gop: None,
            mp4_b_frames: None,
            mp4_color_tags: true,
            mp4_pix_fmt: None,
        }
    }
}
