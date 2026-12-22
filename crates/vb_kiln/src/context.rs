//! ExportContext:导出上下文 = DrawList + 光栅帧 + 动画参数 + 元数据。
//!
//! 单一构建入口 `build`:尺寸守门(防 OOM)、scale 钳制、动画参数校验、
//! 透明度语义归一;所有 writer 只读 ctx,不重复做守门。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use vb_doc::model::{Document, NodeId};
use vb_render::encode::{attach_images, encode_artboard_opts, DrawList};

use crate::error::{KilnError, KilnResult, KilnWarning};
use crate::{ExportRequest, Format, MAX_CANVAS_EDGE, MAX_CANVAS_PIXELS};

/// Upper bound shared by native animation frame builders and encoders.
pub(crate) const MAX_NATIVE_ANIMATION_FRAMES: usize = 20_000;
/// Raw RGBA frame storage budget for the in-memory native animation path.
pub const MAX_NATIVE_ANIMATION_RGBA_BYTES: u64 = 512 * 1024 * 1024;

/// 一帧:RGBA8 像素(动画格式多帧;静态格式恒 1 帧)。
#[derive(Debug, Clone)]
pub struct Frame {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// 帧延迟(毫秒)。
    pub delay_ms: u32,
}

#[derive(Debug, Clone)]
pub struct ExportContext {
    pub artboard_name: String,
    pub doc_title: String,
    /// 逻辑画布尺寸(px)。
    pub logical_w: f64,
    pub logical_h: f64,
    /// 输出像素尺寸。
    pub out_w: u32,
    pub out_h: u32,
    /// 实际生效倍率(钳制后)。
    pub scale: u32,
    /// 透明底(writer 决定是否可用;JPG 等强制 false 并告警)。
    pub transparent: bool,
    /// 用户原始透明请求(JPG 告警判定用;归一化前的值)。
    pub requested_transparent: bool,
    /// 源 DrawList(矢量 writer 用)。
    pub list: DrawList,
    /// 光栅帧序列。
    pub frames: Vec<Frame>,
    pub fps: u32,
    pub duration_s: f32,
    pub gif_loops: u16,
    pub mp4_bitrate_kbps: u32,
    /// GOP 长度(UP-4b)。`None` = 不下发,落编码器默认。
    /// 浏览器动画车道走 `AnimPipeOpts` 的同名字段,两处语义一致。
    pub mp4_gop: Option<u32>,
    /// B 帧数(UP-4b)。`Some(0)` = 关 B 帧(规避部分播放器首帧黑)。
    pub mp4_b_frames: Option<u32>,
    /// 是否写 bt709 色彩_tags(UP-4b)。默认 true。
    pub mp4_color_tags: bool,
    /// Pixel format for MP4 (UP-4b). `None` = yuv420p.
    pub mp4_pix_fmt: Option<String>,
    pub jpeg_quality: u8,
    /// 构建期收集的告警(scale 钳制、不支持的绘制原语等)。
    pub build_warnings: Vec<KilnWarning>,
    /// 动画覆盖矩阵(VB-3;无动画声明时为 None)。
    pub anim_coverage: Option<crate::anim::AnimCoverage>,
    pub project_dir: Option<PathBuf>,
    /// 协作式取消令牌(硬骨头 #6;`build` 恒为 None,由
    /// `export_artboard_with_cancel` 注入)。GIF/MP4 写出器在帧分段
    /// 边界检查,命中即返回 `KilnError::Cancelled`。
    pub cancel: Option<crate::cancel::CancelToken>,
}

/// Raw RGBA frame budget for native/browser in-memory animation paths.
/// `KILN_MAX_ANIM_RGBA_BYTES` overrides the compiled default (tests raise/lower it).
pub fn animation_rgba_budget_bytes() -> u64 {
    std::env::var("KILN_MAX_ANIM_RGBA_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(MAX_NATIVE_ANIMATION_RGBA_BYTES)
}

/// Checked total RGBA byte estimate `w * h * 4 * frames` with budget gate.
pub fn check_animation_rgba_budget(
    w: u32,
    h: u32,
    frames: usize,
    lane: &str,
) -> KilnResult<()> {
    let budget = animation_rgba_budget_bytes();
    let estimated = (w as u64)
        .checked_mul(h as u64)
        .and_then(|v| v.checked_mul(4))
        .and_then(|v| v.checked_mul(frames as u64));
    let over = match estimated {
        Some(bytes) => bytes > budget,
        None => true,
    };
    if over {
        let shown = estimated
            .map(|v| format!("{v} 字节({:.1} MiB)", v as f64 / 1_048_576.0))
            .unwrap_or_else(|| "溢出 u64".into());
        let hint = if std::env::var("KILN_MAX_ANIM_RGBA_BYTES").is_ok() {
            "调高 KILN_MAX_ANIM_RGBA_BYTES 或减小宽高/时长/fps/--scale"
        } else {
            "减小宽高/时长/fps/--scale,或改用流式 MP4 截图车道"
        };
        return Err(KilnError::BadAnimation(format!(
            "{lane} 动画总内存预算超限:估算 RGBA {shown} = {w}x{h}x4x{frames} 帧,上限 {budget} 字节({:.1} MiB);{hint}",
            budget as f64 / 1_048_576.0
        )));
    }
    Ok(())
}

impl ExportContext {
    pub fn build(
        doc: &Document,
        artboard: NodeId,
        req: &ExportRequest,
        project_dir: Option<&Path>,
    ) -> KilnResult<ExportContext> {
        Self::build_with_cancel(doc, artboard, req, project_dir, None)
    }

    pub fn build_with_cancel(
        doc: &Document,
        artboard: NodeId,
        req: &ExportRequest,
        project_dir: Option<&Path>,
        cancel: Option<&crate::cancel::CancelToken>,
    ) -> KilnResult<ExportContext> {
        let ab = doc
            .nodes
            .get(artboard)
            .ok_or_else(|| KilnError::Encode("画板节点不存在".into()))?;
        let artboard_name = ab.name.clone();
        let doc_title = doc.meta.title.clone();

        let mut build_warnings = Vec::new();
        let scale = if req.scale > 8 {
            build_warnings.push(KilnWarning::ScaleClamped(req.scale));
            8
        } else {
            req.scale.max(1)
        };
        let logical_w = ab.geom.w;
        let logical_h = ab.geom.h;

        let out_w = ((logical_w * scale as f64).round() as u32).max(1);
        let out_h = ((logical_h * scale as f64).round() as u32).max(1);

        // 尺寸守门:异常输入不 OOM
        if out_w > MAX_CANVAS_EDGE || out_h > MAX_CANVAS_EDGE {
            return Err(KilnError::CanvasTooLarge {
                w: out_w,
                h: out_h,
                max: MAX_CANVAS_EDGE,
            });
        }
        let pixels = out_w as u64 * out_h as u64;
        if pixels > MAX_CANVAS_PIXELS {
            return Err(KilnError::CanvasAreaTooLarge {
                w: out_w,
                h: out_h,
                pixels,
                max: MAX_CANVAS_PIXELS,
            });
        }

        // 取消先决检查:进入构帧前若已请求取消,不分配任何帧内存
        crate::cancel::guard_kiln(&cancel.cloned(), "ExportContext::build 入口")?;
        // 动画参数守门
        let fps = req.fps.clamp(1, 60);
        if !(0.04..=3600.0).contains(&req.duration_s) {
            return Err(KilnError::BadAnimation(format!(
                "duration_s = {}",
                req.duration_s
            )));
        }
        // native 车道全部帧 RGBA 常驻内存(fps×duration 上限 216,000 帧,
        // 每帧至多 1GB → 必然 OOM)。浏览器车道流式编码不受此限,只有
        // native 走这里;总量给 20,000 帧(≈13 分钟 @25fps)封顶。
        if matches!(req.format, Format::Gif | Format::Mp4) {
            let total = (fps as f32 * req.duration_s).ceil() as u64;
            if total > MAX_NATIVE_ANIMATION_FRAMES as u64 {
                return Err(KilnError::BadAnimation(format!(
                    "总帧数 {total}(fps×duration)超 native 车道上限 20000;长片请走浏览器车道(kiln-cli export)或压缩 fps×duration"
                )));
            }
        }

        // DrawList 编码(矢量源)
        let mut list = encode_artboard_opts(doc, artboard, req.transparent)
            .map_err(|e| KilnError::Encode(e.to_string()))?;
        if let Some(dir) = project_dir {
            // 先挂载再查缺:missing 检查若在 attach 之前,每个图片项都会
            // 恒报 ImageMissing(此前无真实图片路径的用例掩盖了这一点)
            let mut loader = |src: &str| load_bitmap(dir, src);
            attach_images(&mut list, &mut loader);
            let missing: Vec<String> = list
                .items
                .iter()
                .filter(|it| it.kind == vb_render::encode::DrawKind::Image && it.image.is_none())
                .filter_map(|it| it.src.clone())
                .collect();
            for src in missing {
                build_warnings.push(KilnWarning::ImageMissing { src });
            }
        }

        // 动画解析(M2):raw_css @keyframes + 节点 animation 声明
        let keyframes = crate::anim::parse_keyframes(&doc.raw_css);
        // 动画覆盖矩阵(VB-3):本源关键帧按车道 K 的求值能力分类
        let anim_coverage = crate::anim::AnimCoverage::from_keyframes(&keyframes, "native");
        let mut anims: HashMap<String, crate::anim::NodeAnim> = HashMap::new();
        if !keyframes.is_empty() {
            let mut stack = vec![artboard];
            while let Some(nid) = stack.pop() {
                if let Some(node) = doc.node(nid) {
                    if let Some(na) = crate::anim::resolve_node_anim(doc, nid, &keyframes) {
                        anims.insert(node.sid.as_str().to_string(), na);
                    }
                    stack.extend(node.children.iter().copied());
                }
            }
        }

        // 光栅帧:动画格式且存在动画实例 → 逐帧求值;否则单帧
        // (05-9:逐帧应用复用 anim::apply_frame_state —— 与画布预览
        // 同一求值入口,一致性由构造保证,见 ADR-VB-L11)
        let animated = matches!(req.format, Format::Gif | Format::Mp4) && !anims.is_empty();
        let frame_total = (fps as f32 * req.duration_s).ceil().max(1.0) as usize;
        // P0-2:全量帧 RGBA 常驻内存 → 分配前做总字节预算门(checked_mul)。
        if animated {
            check_animation_rgba_budget(out_w, out_h, frame_total, "native")?;
        }
        let mut frames = Vec::new();
        let token = cancel.cloned();
        let check_cancel = |checkpoint: &str| -> KilnResult<()> {
            crate::cancel::guard_kiln(&token, checkpoint)
        };
        if animated {
            let n = frame_total;
            frames.reserve(n.min(4096));
            for i in 0..n {
                check_cancel(&format!("native 动画构帧 {i}"))?;
                let t = i as f64 / fps as f64;
                let mut f_list = list.clone();
                crate::anim::try_apply_frame_state(&anims, &mut f_list, t)
                    .map_err(|error| KilnError::BadAnimation(error.to_string()))?;
                let rgba = match &token {
                    Some(tok) => {
                        let tok = tok.clone();
                        crate::raster::rasterize_rgba_cancellable(&f_list, scale as f64, move || {
                            tok.is_cancelled()
                        })?
                    }
                    None => crate::raster::rasterize_rgba(&f_list, scale as f64)?,
                };
                frames.push(Frame {
                    rgba,
                    width: out_w,
                    height: out_h,
                    delay_ms: (1000.0 / fps as f32).round() as u32,
                });
            }
        } else {
            check_cancel("native 静态帧光栅化")?;
            let rgba = match &token {
                Some(tok) => {
                    let tok = tok.clone();
                    crate::raster::rasterize_rgba_cancellable(&list, scale as f64, move || {
                        tok.is_cancelled()
                    })?
                }
                None => crate::raster::rasterize_rgba(&list, scale as f64)?,
            };
            frames.push(Frame {
                rgba,
                width: out_w,
                height: out_h,
                delay_ms: 100,
            });
        }
        check_cancel("ExportContext::build 完成前")?;

        // 透明度语义:JPG/EPS/Ai/PPTX 不支持透明
        let transparent = req.transparent
            && matches!(
                req.format,
                Format::Png | Format::Gif | Format::Svg | Format::Pdf
            );

        // VB-2:构建期扫描画板子树,收集本车道不支持的绘制原语
        // (3D/透视 transform、mask、box-shadow、mix-blend-mode、不可解析
        // 的 clip-path 形状)。同属性聚合计数,命中置 degraded(report_with)。
        let lane = lane_of(req.format);
        build_warnings.extend(collect_unsupported_css(doc, artboard, lane));

        Ok(ExportContext {
            artboard_name,
            doc_title,
            logical_w,
            logical_h,
            out_w,
            out_h,
            scale,
            transparent,
            requested_transparent: req.transparent,
            list,
            frames,
            fps,
            duration_s: req.duration_s,
            gif_loops: req.gif_loops,
            mp4_bitrate_kbps: req.mp4_bitrate_kbps,
            mp4_gop: req.mp4_gop,
            mp4_b_frames: req.mp4_b_frames,
            mp4_color_tags: req.mp4_color_tags,
            mp4_pix_fmt: req.mp4_pix_fmt.clone(),
            jpeg_quality: req.jpeg_quality.clamp(1, 100),
            build_warnings,
            anim_coverage,
            project_dir: project_dir.map(|p| p.to_path_buf()),
            cancel: token,
        })
    }

    /// 静态画布判定(动画格式告警用)。
    pub fn is_static(&self) -> bool {
        self.frames.len() <= 1
    }
}

/// 车道标识(VB-2 `lane` 字段):光栅格式走自研引擎 = native;
/// 矢量写出器(SVG/PDF/EPS/Ai/PPTX)= vector。浏览器车道不经本入口。
fn lane_of(fmt: Format) -> &'static str {
    match fmt {
        Format::Svg | Format::Pdf | Format::Eps | Format::Ai | Format::Pptx => "vector",
        _ => "native",
    }
}

/// `mask` / `box-shadow` 类「存在即降级」属性是否有效声明(非空且非 none)。
fn prop_set(v: Option<&str>) -> bool {
    v.map(|s| {
        let t = s.trim();
        !t.is_empty() && !t.eq_ignore_ascii_case("none")
    })
    .unwrap_or(false)
}

/// 3D/透视 transform 函数(编码期只支持 2D rotate,其余静默失效 → VB-2 告警)。
const TRANSFORM_3D_FUNCS: &[&str] = &[
    "matrix3d(",
    "perspective(",
    "rotatex(",
    "rotatey(",
    "rotatez(",
    "rotate3d(",
    "translate3d(",
    "translatez(",
    "scale3d(",
    "scalez(",
];

/// 画板子树扫描(VB-2):收集当前车道不支持的 CSS 绘制原语。
/// 同属性聚合为一条 `UnsupportedPropertyDropped{count}`(验收 G);
/// 不可解析的 clip-path 形状单发 `ClipShapeApproximated`(按形状聚合)。
fn collect_unsupported_css(
    doc: &Document,
    artboard: NodeId,
    lane: &'static str,
) -> Vec<KilnWarning> {
    let mut props: HashMap<&'static str, usize> = HashMap::new();
    let mut clips: HashMap<String, usize> = HashMap::new();
    let mut extra: Vec<KilnWarning> = Vec::new();
    let mut stack = vec![artboard];
    let is_vector = lane == "vector";
    while let Some(nid) = stack.pop() {
        let Some(node) = doc.node(nid) else { continue };
        if is_vector {
            if let Some(t) = node.style_get("transform") {
                let tl = t.to_ascii_lowercase();
                if TRANSFORM_3D_FUNCS.iter().any(|f| tl.contains(f)) {
                    *props.entry("transform").or_insert(0) += 1;
                }
            }
            if prop_set(node.style_get("mask"))
                || prop_set(node.style_get("-webkit-mask"))
                || prop_set(node.style_get("mask-image"))
                || prop_set(node.style_get("-webkit-mask-image"))
            {
                *props.entry("mask").or_insert(0) += 1;
            }
            if prop_set(node.style_get("box-shadow")) {
                *props.entry("box-shadow").or_insert(0) += 1;
            }
            if let Some(b) = node.style_get("mix-blend-mode") {
                let t = b.trim();
                if !t.is_empty() && !t.eq_ignore_ascii_case("normal") {
                    *props.entry("mix-blend-mode").or_insert(0) += 1;
                }
            }
        } else {
            // native 光栅车道已原生支持渐变 mask / box-shadow / mix-blend-mode / 3D transform / backdrop-filter；
            // 无法解析的 mask 或单层丢弃(如 conic-gradient)必须显式告警。
            let mask_val = ["mask-image", "-webkit-mask-image", "mask", "-webkit-mask"]
                .iter()
                .filter_map(|prop| node.style_get(prop))
                .find(|mv| prop_set(Some(mv)));
            if let Some(mv) = mask_val {
                let (parsed, drops) = vb_render::modern_fx::parse_mask_detailed(
                    doc,
                    mv,
                    node.style_get("mask-composite")
                        .or_else(|| node.style_get("-webkit-mask-composite")),
                    node.geom.w.max(1.0),
                    node.geom.h.max(1.0),
                );
                if parsed.is_none() {
                    *props.entry("mask").or_insert(0) += 1;
                }
                for d in drops {
                    extra.push(KilnWarning::MaskLayerDropped {
                        layer: d.layer,
                        reason: d.reason,
                    });
                }
            }
        }
        if let Some(cp) = node.style_get("clip-path") {
            let t = cp.trim();
            if !t.is_empty() && !t.eq_ignore_ascii_case("none") {
                let w = node.geom.w.max(1.0);
                let h = node.geom.h.max(1.0);
                if vb_render::encode::parse_clip_path(cp, w, h).is_none() {
                    // 形状原文截断(防超长 path() 刷屏),按形状聚合
                    let shape: String = t.chars().take(48).collect();
                    *clips.entry(shape).or_insert(0) += 1;
                }
            }
        }
        stack.extend(node.children.iter().copied());
    }
    let mut out: Vec<KilnWarning> = props
        .into_iter()
        .map(|(prop, count)| KilnWarning::UnsupportedPropertyDropped {
            prop: prop.into(),
            count,
            lane,
        })
        .collect();
    let mut shapes: Vec<(String, usize)> = clips.into_iter().collect();
    shapes.sort();
    out.extend(
        shapes
            .into_iter()
            .map(|(shape, count)| KilnWarning::ClipShapeApproximated { shape, count }),
    );
    out.extend(extra);
    out.sort_by(|a, b| a.kind().cmp(b.kind()));
    out
}

/// 项目目录下解析位图 → RGBA8(缺失返回 None,writer 画占位兜底)。
///
/// 采集侧拿到的是 URL 路径:带 `%E8%B5%84...` 百分号转义与 `?query`/`#hash`
/// 后缀。此前直接 join 落到文件系统,中文名资产一律「缺失」丢图(实测
/// A4 海报 img/资源 1.png)。
pub fn load_bitmap(dir: &Path, src: &str) -> Option<vb_render::encode::BitmapData> {
    vb_render::assets::load_project_bitmap(dir, src)
}

/// URL 百分号转义 → 原始字节 → UTF-8 路径(仅处理合法序列,其余原样保留)。
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let hex = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}
