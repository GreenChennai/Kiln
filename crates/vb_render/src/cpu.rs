//! CPU 光栅化引擎(tiny-skia,ADR-0016):CLI 导出 / CI 渲染快照用,无 GPU 依赖。
//!
//! 视觉范围 v0.1:纯色/线性/径向渐变填充、圆角矩形、椭圆、描边、透明度、位图;
//! 文本按 ADR-0017 画占位条;冻结块画灰色占位框 —— 两者均产生 warnings。

use tiny_skia::{
    Color, FillRule, Paint, Path as SkPath, PathBuilder, Pixmap, Shader, SpreadMode, Stroke,
    Transform,
};

use crate::encode::{DrawItem, DrawKind, DrawList, FillDef};

const KAPPA: f32 = 0.552_284_8;

pub struct CpuRenderResult {
    pub png: Vec<u8>,
    pub warnings: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CpuRenderError {
    /// Cancellation was observed at a draw-item boundary.
    Cancelled,
    /// Rasterization or PNG encoding failed.
    Render(String),
}

impl std::fmt::Display for CpuRenderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("CPU render cancelled"),
            Self::Render(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for CpuRenderError {}

/// Render DrawList to PNG, returning a string for compatibility with existing callers.
/// `project_dir` resolves relative-path images; missing images become placeholders and warnings.
pub fn render_png(
    list: &DrawList,
    scale: f32,
    transparent: bool,
    project_dir: Option<&std::path::Path>,
) -> Result<CpuRenderResult, String> {
    render_png_cancellable(list, scale, transparent, project_dir, || false)
        .map_err(|error| error.to_string())
}

/// Render DrawList to PNG and poll cancellation before allocation, each draw item, and PNG encode.
/// Cancellation is cooperative: a single draw item or image decode is not preempted.
pub fn render_png_cancellable<IsCancelled>(
    list: &DrawList,
    scale: f32,
    transparent: bool,
    project_dir: Option<&std::path::Path>,
    mut is_cancelled: IsCancelled,
) -> Result<CpuRenderResult, CpuRenderError>
where
    IsCancelled: FnMut() -> bool,
{
    if is_cancelled() {
        return Err(CpuRenderError::Cancelled);
    }
    let scale = scale.max(0.01);
    let w = (list.w * scale as f64).round().max(1.0) as u32;
    let h = (list.h * scale as f64).round().max(1.0) as u32;
    let mut pixmap =
        Pixmap::new(w, h).ok_or_else(|| CpuRenderError::Render("画布尺寸非法".into()))?;
    let mut warnings = Vec::new();

    if !transparent {
        let [r, g, b, a] = list.background;
        pixmap.fill(Color::from_rgba(r, g, b, a).unwrap_or(Color::WHITE));
    }

    let base = Transform::from_scale(scale, scale);
    for item in &list.items {
        if is_cancelled() {
            return Err(CpuRenderError::Cancelled);
        }
        let tf = if item.rot.abs() > 1e-9 {
            let [x, y, w, h] = item.rect;
            let (cx, cy) = ((x + w / 2.0) * scale as f64, (y + h / 2.0) * scale as f64);
            Transform::from_rotate_at(item.rot as f32, cx as f32, cy as f32).pre_concat(base)
        } else {
            base
        };
        draw_item(&mut pixmap, item, scale, tf, project_dir, &mut warnings);
        if let Some(f) = &item.filter {
            if !f.is_identity() {
                apply_filter_region(&mut pixmap, item, scale, f);
            }
        }
    }

    if is_cancelled() {
        return Err(CpuRenderError::Cancelled);
    }
    let png = pixmap
        .encode_png()
        .map_err(|e| CpuRenderError::Render(format!("PNG 编码失败: {e}")))?;
    Ok(CpuRenderResult { png, warnings })
}

fn draw_item(
    pixmap: &mut Pixmap,
    item: &DrawItem,
    scale: f32,
    tf: Transform,
    project_dir: Option<&std::path::Path>,
    warnings: &mut Vec<String>,
) {
    let [x, y, iw, ih] = item.rect;
    if iw <= 0.0 || ih <= 0.0 {
        return;
    }
    // CSS 3D 透视变换：离屏渲染元素局部坐标 → 按 3×3 投影单应双线性逆映射回画布。
    if let Some(tf3d) = item.fx.as_ref().and_then(|fx| fx.transform_3d) {
        let blend = item.fx.as_ref().map(|fx| fx.blend_mode).unwrap_or_default();
        let sw = (iw * scale as f64).ceil().max(1.0) as u32;
        let sh = (ih * scale as f64).ceil().max(1.0) as u32;
        if let Some(mut sub) = Pixmap::new(sw, sh) {
            let mut local = item.clone();
            local.rect = [0.0, 0.0, iw, ih];
            local.rot = 0.0;
            if let Some(fx) = local.fx.as_deref_mut() {
                fx.transform_3d = None;
                fx.blend_mode = crate::modern_fx::BlendMode::Normal;
            }
            let local_tf = Transform::from_scale(scale, scale);
            draw_item(&mut sub, &local, scale, local_tf, project_dir, warnings);
            crate::cpu_fx::blit_transform_3d(pixmap, &sub, iw, ih, scale, &tf3d, blend);
        }
        return;
    }
    // mask-image / mix-blend-mode / filter: drop-shadow：先离屏绘制再做蒙版/投影/混合合成。
    let needs_mask = item.fx.as_ref().is_some_and(|fx| fx.mask.is_some());
    let blend_mode = item.fx.as_ref().map(|fx| fx.blend_mode).unwrap_or_default();
    let has_drop_shadow = item
        .filter
        .as_ref()
        .is_some_and(|f| f.drop_shadow.is_some());
    if needs_mask || blend_mode != crate::modern_fx::BlendMode::Normal || has_drop_shadow {
        let pad = item
            .filter
            .as_ref()
            .and_then(|f| f.drop_shadow.as_ref())
            .map(|ds| (ds.blur * scale as f64 * 2.5).ceil() as i32 + 4)
            .unwrap_or(4);
        let bx = ((x * scale as f64).floor() as i32 - pad).max(0);
        let by = ((y * scale as f64).floor() as i32 - pad).max(0);
        let bw = ((iw * scale as f64).ceil() as u32 + (pad * 2) as u32)
            .min(pixmap.width().saturating_sub(bx as u32));
        let bh = ((ih * scale as f64).ceil() as u32 + (pad * 2) as u32)
            .min(pixmap.height().saturating_sub(by as u32));
        if bw > 0 && bh > 0 {
            if let Some(mut sub) = Pixmap::new(bw, bh) {
                let shift = Transform::from_translate(-(bx as f32), -(by as f32));
                let mut trimmed = item.clone();
                if let Some(fx) = trimmed.fx.as_deref_mut() {
                    fx.mask = None;
                    fx.blend_mode = crate::modern_fx::BlendMode::Normal;
                }
                if let Some(f) = trimmed.filter.as_mut() {
                    f.drop_shadow = None;
                }
                draw_item(
                    &mut sub,
                    &trimmed,
                    scale,
                    tf.post_concat(shift),
                    project_dir,
                    warnings,
                );
                if let Some(mask) = item.fx.as_ref().and_then(|fx| fx.mask.as_ref()) {
                    crate::cpu_fx::apply_mask_to_pixmap(&mut sub, bx, by, item.rect, scale, mask);
                }
                if has_drop_shadow {
                    if let Some(f) = &item.filter {
                        crate::cpu_fx::composite_with_drop_shadow(pixmap, &sub, bx, by, scale, f);
                        return;
                    }
                }
                let paint = tiny_skia::PixmapPaint {
                    blend_mode: blend_mode.to_skia(),
                    ..tiny_skia::PixmapPaint::default()
                };
                pixmap.draw_pixmap(bx, by, sub.as_ref(), &paint, Transform::identity(), None);
            }
        }
        return;
    }
    // clip-path(L2):矢量 inset 保留几何原点并使用蒙版;其他 inset 保持原快路径。
    if let Some(clip) = &item.clip {
        match clip {
            crate::encode::ClipDef::Inset(t, r, b, l) => {
                if matches!(item.kind, DrawKind::VectorPath) {
                    if iw - l - r > 0.0 && ih - t - b > 0.0 {
                        apply_clip_mask(pixmap, item, scale, tf, project_dir, warnings);
                    }
                    return;
                }
                let mut trimmed = item.clone();
                trimmed.clip = None;
                trimmed.rect = [x + l, y + t, (iw - l - r).max(0.0), (ih - t - b).max(0.0)];
                draw_item(pixmap, &trimmed, scale, tf, project_dir, warnings);
                return;
            }
            _ => {
                apply_clip_mask(pixmap, item, scale, tf, project_dir, warnings);
                return;
            }
        }
    }
    // overflow 子树裁剪(05-2 / 09-B 剪切蒙版):与 clip-path 离屏蒙版同款
    // —— 项原样离屏渲染,再乘裁剪矩形的 alpha 蒙版合成。不能走「缩矩形」
    // 快路径:文字字形/矢量笔迹会越出几何盒,截断矩形改变不了它们的绘制。
    if let Some([cx, cy, cw, ch]) = item.overflow_clip {
        let mut trimmed = item.clone();
        trimmed.overflow_clip = None;
        apply_rect_clip_mask(
            pixmap,
            &trimmed,
            [cx, cy, cw, ch],
            scale,
            tf,
            project_dir,
            warnings,
        );
        return;
    }

    let text_hint: Option<&crate::encode::TextHint> = match item.kind {
        DrawKind::Text => item.label.as_ref(),
        _ => None,
    };
    match item.kind {
        DrawKind::FrozenPlaceholder => {
            warnings.push("冻结块以灰色占位渲染(浏览器引擎导出可获真值)".to_string());
            if let Some(path) =
                rect_path(x, y, iw, ih, item.radii.map(|r| r.min(32.0)), item.ellipse)
            {
                fill_color(pixmap, &path, [0.85, 0.83, 0.8, 1.0], item.opacity, tf);
            }
        }
        DrawKind::Image => {
            let src = item.src.clone().unwrap_or_default();
            let mut drew = false;
            if let Some(bmp) = &item.image {
                // 已挂载位图:直接走 RGBA,不再读文件(B3)
                draw_bitmap_rgba(pixmap, bmp, x, y, iw, ih, scale, item.rot, item.opacity);
                drew = true;
            }
            if !drew && !src.is_empty() {
                if let Some(dir) = project_dir {
                    if let Some(bitmap) = crate::assets::load_project_bitmap(dir, &src) {
                        draw_bitmap_rgba(
                            pixmap,
                            &bitmap,
                            x,
                            y,
                            iw,
                            ih,
                            scale,
                            item.rot,
                            item.opacity,
                        );
                        drew = true;
                    }
                }
            }
            if !drew {
                warnings.push(format!("图片缺失或未解码:{src}(画红框占位)"));
                if let Some(path) = rect_path(x + 1.0, y + 1.0, iw - 2.0, ih - 2.0, [0.0; 4], false)
                {
                    stroke_color(pixmap, &path, [0.9, 0.3, 0.3, 1.0], 2.0, item.opacity, tf);
                }
            }
        }
        DrawKind::Box | DrawKind::Text | DrawKind::VectorPath => {
            if let Some(shadows) = item
                .fx
                .as_ref()
                .map(|fx| fx.box_shadows.as_slice())
                .filter(|s| !s.is_empty())
            {
                crate::cpu_fx::draw_outer_box_shadows(pixmap, item, scale, tf, shadows, shape_for);
            }
            if let Some(bf) = item.fx.as_ref().and_then(|fx| fx.backdrop_filter.as_ref()) {
                if let Some(shape) = shape_for(item, x, y, iw, ih) {
                    crate::cpu_fx::apply_backdrop_filter(pixmap, &shape, item.rect, scale, tf, bf);
                }
            }
            let bg_clip_text =
                item.fx.as_ref().is_some_and(|fx| fx.background_clip_text) && text_hint.is_some();
            if !bg_clip_text {
                if let Some(fill) = &item.fill {
                    if let Some(shape) = shape_for(item, x, y, iw, ih) {
                        match fill {
                            FillDef::Solid(c) => fill_color(pixmap, &shape, *c, item.opacity, tf),
                            FillDef::LinearGradient { angle_css, stops } => {
                                let (sp, ep) = gradient_line(*angle_css, iw, ih);
                                let start =
                                    tiny_skia::Point::from_xy(sp.x + x as f32, sp.y + y as f32);
                                let end =
                                    tiny_skia::Point::from_xy(ep.x + x as f32, ep.y + y as f32);
                                match tiny_skia::LinearGradient::new(
                                    start,
                                    end,
                                    to_skia_stops(stops, item.opacity),
                                    SpreadMode::Pad,
                                    Transform::identity(),
                                ) {
                                    Some(shader) => fill_shader(pixmap, &shape, shader, tf),
                                    None => warnings.push("线性渐变非法(已跳过)".into()),
                                }
                            }
                            FillDef::RadialGradient { cx, cy, stops } => {
                                let center = tiny_skia::Point::from_xy(
                                    (x + iw * *cx as f64) as f32,
                                    (y + ih * *cy as f64) as f32,
                                );
                                let radius = (iw * iw + ih * ih).sqrt() as f32 / 2.0;
                                match tiny_skia::RadialGradient::new(
                                    center,
                                    0.0,
                                    center,
                                    radius,
                                    to_skia_stops(stops, item.opacity),
                                    SpreadMode::Pad,
                                    Transform::identity(),
                                ) {
                                    Some(shader) => fill_shader(pixmap, &shape, shader, tf),
                                    None => warnings.push("径向渐变非法(已跳过)".into()),
                                }
                            }
                            FillDef::ConicGradient {
                                from_deg,
                                cx,
                                cy,
                                stops,
                            } => {
                                crate::cpu_fx::fill_conic_gradient(
                                    pixmap,
                                    &shape,
                                    item.rect,
                                    *from_deg,
                                    *cx,
                                    *cy,
                                    stops,
                                    item.opacity,
                                    scale,
                                    tf,
                                );
                            }
                        }
                    }
                }
            }
            if let Some(shadows) = item
                .fx
                .as_ref()
                .map(|fx| fx.box_shadows.as_slice())
                .filter(|s| s.iter().any(|sh| sh.inset))
            {
                if let Some(shape) = shape_for(item, x, y, iw, ih) {
                    crate::cpu_fx::draw_inset_box_shadows(
                        pixmap, item, &shape, scale, tf, shadows, shape_for,
                    );
                }
            }
            if let Some(border) = &item.border {
                let bw = border.width.max(1.0);
                if let Some(shape) = shape_for(
                    item,
                    x + bw / 2.0,
                    y + bw / 2.0,
                    (iw - bw).max(1.0),
                    (ih - bw).max(1.0),
                ) {
                    stroke_color(pixmap, &shape, border.color, bw as f32, item.opacity, tf);
                }
            }
            // C4 真文本:fontique/注册表选字 + swash 整形/轮廓;
            // 硬行分行整形(避免控制字符打乱字形映射),贪心断行、
            // 字重选字、字距、富文本段逐字取色
            if let Some(t) = text_hint {
                let max_w = iw.max(1.0) as f32;
                let line_h = if t.line_height > 0.0 {
                    t.line_height
                } else {
                    t.font_size * 1.32
                };
                let ls = t.letter_spacing as f32;
                let hard_lines = crate::text::layout_text_lines_with_keep_all_and_features(
                    &t.text,
                    &t.font_family,
                    t.font_size as f32,
                    t.weight,
                    max_w,
                    ls,
                    t.word_break_keep_all,
                    t.line_break,
                    t.text_features,
                );
                let trim_dy = if item.fx.as_ref().is_some_and(|fx| fx.text_box_trim) {
                    -t.font_size * 0.14
                } else {
                    0.0
                };
                let text_y = y + trim_dy;
                draw_text_shadows(
                    pixmap,
                    item,
                    t,
                    &hard_lines,
                    line_h,
                    ls,
                    x,
                    text_y,
                    scale,
                    tf,
                );
                let text_stroke = item.fx.as_ref().and_then(|fx| fx.text_stroke.as_ref());
                let mut clip_mask = if bg_clip_text && item.fill.is_some() {
                    let bx = ((x * scale as f64).floor() as i32 - 2).max(0);
                    let by = ((text_y * scale as f64).floor() as i32 - 2).max(0);
                    let bw = ((iw * scale as f64).ceil() as u32 + 4)
                        .min(pixmap.width().saturating_sub(bx as u32));
                    let bh = ((ih * scale as f64).ceil() as u32 + 4)
                        .min(pixmap.height().saturating_sub(by as u32));
                    Pixmap::new(bw.max(1), bh.max(1)).map(|pm| (bx, by, pm))
                } else {
                    None
                };
                let mut visual = 0usize;
                let mut byte_base = 0usize;
                for (hard, run, lines) in &hard_lines {
                    // PERF-01:字符序 → 字节偏移前缀表一次建表;此前行内每
                    // 字形 `chars().take(gi).map(len_utf8).sum()` 为 O(n²)
                    let char_offs = crate::text::char_offsets(hard);
                    for line in lines {
                        if line.is_empty() {
                            continue;
                        }
                        let line_x0 = run.glyphs[line[0]].x as f64;
                        let baseline = text_y + run.ascent as f64 + visual as f64 * line_h;
                        for &gi in line {
                            let g = &run.glyphs[gi];
                            // 行内字符序 → 全文字节偏移(富文本段按字节区间)
                            let b = byte_base + char_offs.get(gi).copied().unwrap_or(hard.len());
                            let color = t
                                .segments
                                .iter()
                                .find(|sg| b >= sg.start && b < sg.end)
                                .and_then(|sg| sg.color)
                                .unwrap_or(t.color);
                            if let Some(gpath) = crate::text::glyph_outline_weighted(
                                &run.font_data,
                                run.font_index,
                                t.font_size as f32,
                                g.id,
                                t.weight,
                            ) {
                                let gx = x + (g.x as f64 + gi as f64 * ls as f64) - line_x0;
                                if let Some(sk) = kurbo_to_skia_path(
                                    &gpath,
                                    gx,
                                    baseline - g.y as f64,
                                    item.opacity,
                                    item,
                                ) {
                                    if let Some(st) = text_stroke.filter(|s| s.stroke_first) {
                                        stroke_color(
                                            pixmap,
                                            &sk,
                                            st.color,
                                            (st.width * 2.0) as f32,
                                            item.opacity,
                                            tf,
                                        );
                                    }
                                    if let Some((bx, by, ref mut mask_pm)) = clip_mask {
                                        let mtf = tf.post_concat(Transform::from_translate(
                                            -(bx as f32),
                                            -(by as f32),
                                        ));
                                        fill_color(mask_pm, &sk, [1.0, 1.0, 1.0, 1.0], 1.0, mtf);
                                    } else {
                                        fill_color(pixmap, &sk, color, item.opacity, tf);
                                    }
                                    if let Some(st) = text_stroke.filter(|s| !s.stroke_first) {
                                        stroke_color(
                                            pixmap,
                                            &sk,
                                            st.color,
                                            st.width as f32,
                                            item.opacity,
                                            tf,
                                        );
                                    }
                                }
                            }
                        }
                        visual += 1;
                    }
                    byte_base += hard.len() + 1; // +1 = 换行符
                }
                if let (Some((bx, by, mask_pm)), Some(fill)) = (clip_mask, &item.fill) {
                    crate::cpu_fx::composite_text_clipped_fill(
                        pixmap,
                        &mask_pm,
                        bx,
                        by,
                        item.rect,
                        fill,
                        item.opacity,
                        scale,
                        tf,
                    );
                }
                if visual == 0 {
                    warnings.push(format!("文本「{}」字体解析失败,以占位条渲染", t.text));
                    let bar_h = (t.font_size * 0.62).min(ih).max(4.0);
                    if let Some(path) = rect_path(
                        x,
                        y + (ih - bar_h).min(ih) * 0.25,
                        (t.font_size * 0.55 * t.text.chars().count() as f64).min(iw),
                        bar_h,
                        [2.0; 4],
                        false,
                    ) {
                        fill_color(pixmap, &path, t.color, item.opacity * 0.9, tf);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_shadows(
    pixmap: &mut Pixmap,
    item: &DrawItem,
    t: &crate::encode::TextHint,
    hard_lines: &[(String, crate::text::ShapedRun, Vec<Vec<usize>>)],
    line_h: f64,
    ls: f32,
    x: f64,
    y: f64,
    scale: f32,
    tf: Transform,
) {
    if t.text_shadows.is_empty() || item.opacity <= 0.0 {
        return;
    }
    let visual_lines = hard_lines
        .iter()
        .map(|(_, _, lines)| lines.iter().filter(|line| !line.is_empty()).count())
        .sum::<usize>();
    if visual_lines == 0 {
        return;
    }
    let [_, _, iw, ih] = item.rect;
    let content_h = ih.max((visual_lines.saturating_sub(1) as f64 * line_h) + t.font_size);
    let center_doc = (x + iw / 2.0, y + ih / 2.0);
    let corners = [
        (x, y),
        (x + iw, y),
        (x, y + content_h),
        (x + iw, y + content_h),
    ];
    let radius_doc = corners
        .iter()
        .map(|(cx, cy)| (cx - center_doc.0).hypot(cy - center_doc.1))
        .fold(0.0_f64, f64::max);
    let scale64 = scale as f64;
    let center_px = (center_doc.0 * scale64, center_doc.1 * scale64);
    let radius_px = radius_doc * scale64;
    let max_w = pixmap.width() as f64;
    let max_h = pixmap.height() as f64;
    if !center_px.0.is_finite() || !center_px.1.is_finite() || !radius_px.is_finite() {
        return;
    }

    // The first CSS shadow is on top of later shadow layers.
    for shadow in t.text_shadows.iter().rev() {
        if !shadow.offset_x.is_finite()
            || !shadow.offset_y.is_finite()
            || !shadow.blur.is_finite()
            || shadow.blur < 0.0
            || shadow.color[3] <= 0.0
        {
            continue;
        }
        let expansion_doc =
            shadow.offset_x.abs().max(shadow.offset_y.abs()) + shadow.blur * 3.0 + 2.0;
        let expansion_px = if expansion_doc.is_finite() {
            (expansion_doc * scale64).min(max_w.max(max_h))
        } else {
            max_w.max(max_h)
        };
        let extent = radius_px + expansion_px;
        let left = (center_px.0 - extent).floor().clamp(0.0, max_w);
        let top = (center_px.1 - extent).floor().clamp(0.0, max_h);
        let right = (center_px.0 + extent).ceil().clamp(0.0, max_w);
        let bottom = (center_px.1 + extent).ceil().clamp(0.0, max_h);
        if right <= left || bottom <= top {
            continue;
        }
        let bx = left as u32;
        let by = top as u32;
        let rw = (right - left) as u32;
        let rh = (bottom - top) as u32;
        let Some(mut mask) = tiny_skia::Mask::new(rw, rh) else {
            continue;
        };
        let shift = Transform::from_translate(-(bx as f32), -(by as f32));
        let local_tf = tf.post_concat(shift);
        let mut visual = 0usize;
        for (_, run, lines) in hard_lines {
            for line in lines {
                if line.is_empty() {
                    continue;
                }
                let line_x0 = run.glyphs[line[0]].x as f64;
                let baseline = y + run.ascent as f64 + visual as f64 * line_h + shadow.offset_y;
                for &gi in line {
                    let g = &run.glyphs[gi];
                    let gx = x + (g.x as f64 + gi as f64 * ls as f64) - line_x0 + shadow.offset_x;
                    if let Some(gpath) = crate::text::glyph_outline_weighted(
                        &run.font_data,
                        run.font_index,
                        t.font_size as f32,
                        g.id,
                        t.weight,
                    ) {
                        if let Some(sk) =
                            kurbo_to_skia_path(&gpath, gx, baseline - g.y as f64, 1.0, item)
                        {
                            mask.fill_path(&sk, FillRule::Winding, true, local_tf);
                        }
                    }
                }
                visual += 1;
            }
        }
        let sigma = (shadow.blur * scale64).min(max_w.max(max_h)) as f32;
        if !blur_text_shadow_alpha(&mut mask, sigma) {
            continue;
        }
        let alpha = (shadow.color[3] * item.opacity).clamp(0.0, 1.0);
        let Some(color) = Color::from_rgba(
            shadow.color[0].clamp(0.0, 1.0),
            shadow.color[1].clamp(0.0, 1.0),
            shadow.color[2].clamp(0.0, 1.0),
            alpha,
        ) else {
            continue;
        };
        let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, rw as f32, rh as f32) else {
            continue;
        };
        let Some(mut layer) = Pixmap::new(rw, rh) else {
            continue;
        };
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = false;
        layer.fill_rect(rect, &paint, Transform::identity(), Some(&mask));
        pixmap.draw_pixmap(
            bx as i32,
            by as i32,
            layer.as_ref(),
            &tiny_skia::PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }
}

fn blur_text_shadow_alpha(mask: &mut tiny_skia::Mask, sigma: f32) -> bool {
    if !sigma.is_finite() || sigma <= 0.0 {
        return true;
    }
    let Some(alpha) = image::GrayImage::from_raw(mask.width(), mask.height(), mask.data().to_vec())
    else {
        return false;
    };
    let blurred = image::imageops::blur(&alpha, sigma);
    mask.data_mut().copy_from_slice(blurred.as_raw());
    true
}

fn shape_for(item: &DrawItem, x: f64, y: f64, w: f64, h: f64) -> Option<SkPath> {
    if matches!(item.kind, DrawKind::VectorPath) {
        return item.path.as_ref().and_then(|path| {
            kurbo_to_skia_path(path, item.rect[0], item.rect[1], item.opacity, item)
        });
    }
    if item.fx.as_ref().is_some_and(|fx| fx.squircle) && !item.ellipse {
        let bez = crate::modern_fx::squircle_path(x, y, w, h, item.radii);
        return kurbo_to_skia_path(&bez, 0.0, 0.0, item.opacity, item);
    }
    rect_path(
        x,
        y,
        w,
        h,
        item.radii.map(|r| r.min(w.min(h) / 2.0)),
        item.ellipse,
    )
}

/// 圆角矩形 / 椭圆路径。
fn rect_path(x: f64, y: f64, w: f64, h: f64, radii: [f64; 4], ellipse: bool) -> Option<SkPath> {
    let (x, y, w, h) = (x as f32, y as f32, w as f32, h as f32);
    let mut pb = PathBuilder::new();
    if ellipse {
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let (ox, oy) = (w / 2.0, h / 2.0);
        let (mx, my) = (ox * KAPPA, oy * KAPPA);
        pb.move_to(cx + ox, cy);
        pb.cubic_to(cx + ox, cy + my, cx + mx, cy + oy, cx, cy + oy);
        pb.cubic_to(cx - mx, cy + oy, cx - ox, cy + my, cx - ox, cy);
        pb.cubic_to(cx - ox, cy - my, cx - mx, cy - oy, cx, cy - oy);
        pb.cubic_to(cx + mx, cy - oy, cx + ox, cy - my, cx + ox, cy);
        pb.close();
    } else {
        let [tl, tr, br, bl] = radii.map(|r| (r as f32).clamp(0.0, w.min(h) / 2.0));
        pb.move_to(x + tl, y);
        pb.line_to(x + w - tr, y);
        if tr > 0.0 {
            // 右上角:cubic (x+w-tr, y) → (x+w, y+tr)
            let k = KAPPA * tr;
            pb.cubic_to(x + w - tr + k, y, x + w, y + tr - k, x + w, y + tr);
        }
        pb.line_to(x + w, y + h - br);
        if br > 0.0 {
            let k = KAPPA * br;
            pb.cubic_to(
                x + w,
                y + h - br + k,
                x + w - br + k,
                y + h,
                x + w - br,
                y + h,
            );
        }
        pb.line_to(x + bl, y + h);
        if bl > 0.0 {
            let k = KAPPA * bl;
            pb.cubic_to(x + bl - k, y + h, x, y + h - bl + k, x, y + h - bl);
        }
        pb.line_to(x, y + tl);
        if tl > 0.0 {
            let k = KAPPA * tl;
            pb.cubic_to(x, y + tl - k, x + tl - k, y, x + tl, y);
        }
        pb.close();
    }
    pb.finish()
}

fn fill_color(pixmap: &mut Pixmap, path: &SkPath, color: [f32; 4], opacity: f32, tf: Transform) {
    let mut paint = Paint::default();
    paint.set_color(with_alpha(color, opacity));
    paint.anti_alias = true;
    pixmap.fill_path(path, &paint, FillRule::Winding, tf, None);
}

/// 颜色 × 不透明度(tiny-skia 0.12 无 Paint::opacity,乘进 alpha)。
fn with_alpha(color: [f32; 4], opacity: f32) -> Color {
    Color::from_rgba(
        color[0],
        color[1],
        color[2],
        color[3] * opacity.clamp(0.0, 1.0),
    )
    .unwrap_or(Color::BLACK)
}

fn fill_shader(pixmap: &mut Pixmap, path: &SkPath, shader: Shader, tf: Transform) {
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_path(path, &paint, FillRule::Winding, tf, None);
}

fn stroke_color(
    pixmap: &mut Pixmap,
    path: &SkPath,
    color: [f32; 4],
    width: f32,
    opacity: f32,
    tf: Transform,
) {
    let mut paint = Paint::default();
    paint.set_color(with_alpha(color, opacity));
    paint.anti_alias = true;
    pixmap.stroke_path(
        path,
        &paint,
        &Stroke {
            width,
            ..Stroke::default()
        },
        tf,
        None,
    );
}

/// 把 RGBA 位图绘制到设备坐标(B3 核心;文件路径与 GPU 挂载共用)。
#[allow(clippy::too_many_arguments)]
fn draw_bitmap_rgba(
    pixmap: &mut Pixmap,
    bmp: &crate::encode::BitmapData,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    scale: f32,
    rot_deg: f64,
    opacity: f32,
) {
    let dw = ((w * scale as f64).round() as u32).max(1);
    let dh = ((h * scale as f64).round() as u32).max(1);
    let mut src = image::RgbaImage::from_raw(bmp.width, bmp.height, (*bmp.rgba).clone())
        .unwrap_or_else(|| image::RgbaImage::new(dw, dh));
    // tiny-skia 的 Pixmap 是**预乘 alpha**;此前把直 alpha 的 RGBA 直接拷进去,
    // 抠像 PNG 的透明区(RGB 仍是 255)被当作白色实心参与叠加 —— 人物抠像
    // 外框出现整块白底。先预乘再缩放(缩放也在预乘域做,避免透明边缘渗色)。
    for p in src.pixels_mut() {
        let a = p.0[3] as u32;
        if a == 255 {
            continue;
        }
        for c in p.0.iter_mut().take(3) {
            *c = ((*c as u32 * a + 127) / 255) as u8;
        }
    }
    let resized = image::imageops::resize(&src, dw, dh, image::imageops::FilterType::Triangle);
    let Some(mut pm) = Pixmap::new(dw, dh) else {
        return;
    };
    pm.data_mut().copy_from_slice(resized.as_raw());
    // 位置必须乘 scale(设备坐标);旋转绕缩放后矩形中心,与其他绘制
    // 项同帧(此前旋转与不透明度均被忽略,且 @2x 落点减半)
    let tf = if rot_deg.abs() > 1e-9 {
        let cx = ((x + w / 2.0) * scale as f64) as f32;
        let cy = ((y + h / 2.0) * scale as f64) as f32;
        Transform::from_rotate_at(rot_deg as f32, cx, cy).pre_concat(Transform::from_translate(
            (x * scale as f64) as f32,
            (y * scale as f64) as f32,
        ))
    } else {
        Transform::from_translate((x * scale as f64) as f32, (y * scale as f64) as f32)
    };
    let paint = tiny_skia::PixmapPaint {
        opacity: opacity.clamp(0.0, 1.0),
        ..tiny_skia::PixmapPaint::default()
    };
    pixmap.draw_pixmap(0, 0, pm.as_ref(), &paint, tf, None);
}

/// 色标 → tiny-skia 色标。节点 opacity 乘进每档 alpha(与 GPU 端一致,
/// 此前 CPU 渐变完全忽略节点不透明度,三端各一种结果)。
fn to_skia_stops(
    stops: &[crate::encode::GradientStop],
    opacity: f32,
) -> Vec<tiny_skia::GradientStop> {
    let opacity = opacity.clamp(0.0, 1.0);
    stops
        .iter()
        .filter_map(|s| {
            Color::from_rgba(s.color[0], s.color[1], s.color[2], s.color[3] * opacity)
                .map(|c| tiny_skia::GradientStop::new(s.pos.clamp(0.0, 1.0), c))
        })
        .collect()
}

/// CSS 渐变角 → (start, end) 点(CSS:0deg 向上,顺时针为正;长度覆盖盒子)。
pub fn gradient_line(angle_css_deg: f64, w: f64, h: f64) -> (tiny_skia::Point, tiny_skia::Point) {
    let rad = angle_css_deg.to_radians();
    let dx = rad.sin() as f32;
    let dy = -(rad.cos()) as f32;
    let l = (w as f32 * dx.abs()) + (h as f32 * dy.abs());
    let cx = (w / 2.0) as f32;
    let cy = (h / 2.0) as f32;
    (
        tiny_skia::Point::from_xy(cx - dx * l / 2.0, cy - dy * l / 2.0),
        tiny_skia::Point::from_xy(cx + dx * l / 2.0, cy + dy * l / 2.0),
    )
}

/// kurbo BezPath → tiny_skia Path(平移到 item 的锚点位置)。
pub fn kurbo_to_skia_path(
    src: &vb_common::geom::BezPath,
    ox: f64,
    oy: f64,
    opacity: f32,
    _item: &DrawItem,
) -> Option<SkPath> {
    let _ = opacity;
    let mut pb = PathBuilder::new();
    for el in src.elements() {
        use vb_common::geom::PathEl;
        match el {
            PathEl::MoveTo(p) => pb.move_to((p.x + ox) as f32, (p.y + oy) as f32),
            PathEl::LineTo(p) => pb.line_to((p.x + ox) as f32, (p.y + oy) as f32),
            PathEl::QuadTo(c, p) => pb.quad_to(
                (c.x + ox) as f32,
                (c.y + oy) as f32,
                (p.x + ox) as f32,
                (p.y + oy) as f32,
            ),
            PathEl::CurveTo(c1, c2, p) => pb.cubic_to(
                (c1.x + ox) as f32,
                (c1.y + oy) as f32,
                (c2.x + ox) as f32,
                (c2.y + oy) as f32,
                (p.x + ox) as f32,
                (p.y + oy) as f32,
            ),
            PathEl::ClosePath => pb.close(),
        }
    }
    pb.finish()
}

/// 圆/椭圆/多边形 clip:离屏渲染该项 → 以裁剪形状 alpha 为蒙版相乘 → 合成。
fn apply_clip_mask(
    pixmap: &mut Pixmap,
    item: &DrawItem,
    scale: f32,
    tf: Transform,
    project_dir: Option<&std::path::Path>,
    warnings: &mut Vec<String>,
) {
    let [x, y, w, h] = item.rect;
    let bx = ((x * scale as f64).floor() as i32 - 2).max(0);
    let by = ((y * scale as f64).floor() as i32 - 2).max(0);
    let bw = ((w * scale as f64).ceil() as u32 + 4).min(pixmap.width().saturating_sub(bx as u32));
    let bh = ((h * scale as f64).ceil() as u32 + 4).min(pixmap.height().saturating_sub(by as u32));
    if bw == 0 || bh == 0 {
        return;
    }
    let Some(mut sub) = Pixmap::new(bw, bh) else {
        return;
    };
    let shift = Transform::from_translate(-(bx as f32), -(by as f32));
    let mut trimmed = item.clone();
    trimmed.clip = None;
    draw_item(
        &mut sub,
        &trimmed,
        scale,
        tf.post_concat(shift),
        project_dir,
        warnings,
    );
    let Some(mut mask) = Pixmap::new(bw, bh) else {
        return;
    };
    let white = Paint {
        anti_alias: true,
        shader: tiny_skia::Shader::SolidColor(Color::WHITE),
        ..Paint::default()
    };
    if let Some(shape) = clip_shape_path(item, scale) {
        let local = Transform::from_translate(bx as f32, by as f32)
            .invert()
            .unwrap_or_default();
        mask.fill_path(&shape, &white, FillRule::Winding, local, None);
    }
    let mask_px = mask.pixels();
    let sub_px = sub.pixels_mut();
    for (i, px) in sub_px.iter_mut().enumerate() {
        let m = mask_px[i].alpha();
        if m == 255 {
            continue;
        }
        let c = px.demultiply();
        let a = (c.alpha() as u32 * m as u32 / 255).min(255) as u8;
        *px = tiny_skia::ColorU8::from_rgba(c.red(), c.green(), c.blue(), a).premultiply();
    }
    pixmap.draw_pixmap(
        bx,
        by,
        sub.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

/// overflow 矩形裁剪(05-2 / 09-B 剪切蒙版):项离屏渲染 → 裁剪矩形
/// alpha 蒙版相乘 → 合成回主画布。与 `apply_clip_mask` 同一机制,
/// 只是蒙版形状是折叠后的裁剪矩形(画板本地 [x,y,w,h])。
#[allow(clippy::too_many_arguments)]
fn apply_rect_clip_mask(
    pixmap: &mut Pixmap,
    item: &DrawItem,
    clip: [f64; 4],
    scale: f32,
    tf: Transform,
    project_dir: Option<&std::path::Path>,
    warnings: &mut Vec<String>,
) {
    let sc = scale as f64;
    let (cx, cy, cw, ch) = (clip[0], clip[1], clip[2], clip[3]);
    let bx = ((cx * sc).floor() as i32 - 2).max(0);
    let by = ((cy * sc).floor() as i32 - 2).max(0);
    let bw = ((cw * sc).ceil() as u32 + 4).min(pixmap.width().saturating_sub(bx as u32));
    let bh = ((ch * sc).ceil() as u32 + 4).min(pixmap.height().saturating_sub(by as u32));
    if bw == 0 || bh == 0 {
        return;
    }
    let Some(mut sub) = Pixmap::new(bw, bh) else {
        return;
    };
    let shift = Transform::from_translate(-(bx as f32), -(by as f32));
    draw_item(
        &mut sub,
        item,
        scale,
        tf.post_concat(shift),
        project_dir,
        warnings,
    );
    // 裁剪矩形蒙版(局部坐标)
    let Some(mut mask) = Pixmap::new(bw, bh) else {
        return;
    };
    let white = Paint {
        anti_alias: true,
        shader: tiny_skia::Shader::SolidColor(Color::WHITE),
        ..Paint::default()
    };
    let rect = tiny_skia::Rect::from_ltrb(
        (cx * sc) as f32 - bx as f32,
        (cy * sc) as f32 - by as f32,
        ((cx + cw) * sc) as f32 - bx as f32,
        ((cy + ch) * sc) as f32 - by as f32,
    );
    if let Some(rect) = rect {
        mask.fill_path(
            &PathBuilder::from_rect(rect),
            &white,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    let mask_px = mask.pixels();
    let sub_px = sub.pixels_mut();
    for (i, px) in sub_px.iter_mut().enumerate() {
        let m = mask_px[i].alpha();
        if m == 255 {
            continue;
        }
        let c = px.demultiply();
        let a = (c.alpha() as u32 * m as u32 / 255).min(255) as u8;
        *px = tiny_skia::ColorU8::from_rgba(c.red(), c.green(), c.blue(), a).premultiply();
    }
    pixmap.draw_pixmap(
        bx,
        by,
        sub.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

/// 裁剪形状(画布坐标 skia path)。
fn clip_shape_path(item: &DrawItem, scale: f32) -> Option<SkPath> {
    let [x, y, w, h] = item.rect;
    let sc = scale as f64;
    let mut pb = PathBuilder::new();
    match &item.clip {
        Some(crate::encode::ClipDef::Circle(cx, cy, r)) => {
            pb.push_circle(
                ((x + cx) * sc) as f32,
                ((y + cy) * sc) as f32,
                (*r * sc) as f32,
            );
        }
        Some(crate::encode::ClipDef::Ellipse(cx, cy, rx, ry)) => {
            let rect = tiny_skia::Rect::from_ltrb(
                ((x + cx - rx) * sc) as f32,
                ((y + cy - ry) * sc) as f32,
                ((x + cx + rx) * sc) as f32,
                ((y + cy + ry) * sc) as f32,
            )?;
            pb.push_oval(rect);
        }
        Some(crate::encode::ClipDef::Polygon(pts)) => {
            for (i, (px, py)) in pts.iter().enumerate() {
                let px = ((x + px) * sc) as f32;
                let py = ((y + py) * sc) as f32;
                if i == 0 {
                    pb.move_to(px, py);
                } else {
                    pb.line_to(px, py);
                }
            }
            pb.close();
        }
        Some(crate::encode::ClipDef::Inset(t, r, b, l)) => {
            let rect = tiny_skia::Rect::from_ltrb(
                ((x + l) * sc) as f32,
                ((y + t) * sc) as f32,
                ((x + w - r) * sc) as f32,
                ((y + h - b) * sc) as f32,
            )?;
            pb.push_rect(rect);
        }
        Some(crate::encode::ClipDef::Path(bez)) => {
            use vb_common::geom::PathEl;
            for el in bez.elements() {
                match *el {
                    PathEl::MoveTo(p) => {
                        pb.move_to(((x + p.x) * sc) as f32, ((y + p.y) * sc) as f32)
                    }
                    PathEl::LineTo(p) => {
                        pb.line_to(((x + p.x) * sc) as f32, ((y + p.y) * sc) as f32)
                    }
                    PathEl::QuadTo(c, p) => pb.quad_to(
                        ((x + c.x) * sc) as f32,
                        ((y + c.y) * sc) as f32,
                        ((x + p.x) * sc) as f32,
                        ((y + p.y) * sc) as f32,
                    ),
                    PathEl::CurveTo(c1, c2, p) => pb.cubic_to(
                        ((x + c1.x) * sc) as f32,
                        ((y + c1.y) * sc) as f32,
                        ((x + c2.x) * sc) as f32,
                        ((y + c2.y) * sc) as f32,
                        ((x + p.x) * sc) as f32,
                        ((y + p.y) * sc) as f32,
                    ),
                    PathEl::ClosePath => pb.close(),
                }
            }
        }
        None => return None,
    }
    pb.finish()
}

/// filter(L3)区域后处理:模糊 + 亮度 + 饱和度(项 bbox 外扩模糊半径)。
fn apply_filter_region(
    pixmap: &mut Pixmap,
    item: &DrawItem,
    scale: f32,
    f: &crate::encode::FilterDef,
) {
    let [x, y, w, h] = item.rect;
    let margin = (f.blur * scale as f64 * 2.0).ceil() as i32;
    let bw = pixmap.width() as i32;
    let bh = pixmap.height() as i32;
    if bw < 2 || bh < 2 {
        return;
    }
    let x0 = ((x * scale as f64).floor() as i32 - margin).clamp(0, bw - 1);
    let y0 = ((y * scale as f64).floor() as i32 - margin).clamp(0, bh - 1);
    let x1 = (((x + w) * scale as f64).ceil() as i32 + margin).clamp(x0 + 1, bw);
    let y1 = (((y + h) * scale as f64).ceil() as i32 + margin).clamp(y0 + 1, bh);
    let rw = (x1 - x0) as u32;
    let rh = (y1 - y0) as u32;
    if rw == 0 || rh == 0 {
        return;
    }
    // 区域像素 → 直 alpha RGBA
    let mut crop = image::RgbaImage::new(rw, rh);
    for dy in 0..rh {
        for dx in 0..rw {
            if let Some(px) = pixmap.pixel((x0 + dx as i32) as u32, (y0 + dy as i32) as u32) {
                let c = px.demultiply();
                crop.put_pixel(
                    dx,
                    dy,
                    image::Rgba([c.red(), c.green(), c.blue(), c.alpha()]),
                );
            }
        }
    }
    let out = crate::cpu_fx::filter_rgba_image(crop, scale, f);
    let pw = pixmap.width();
    for dy in 0..rh {
        for dx in 0..rw {
            let p = out.get_pixel(dx, dy);
            let c = tiny_skia::ColorU8::from_rgba(p[0], p[1], p[2], p[3]).premultiply();
            let gx = (x0 + dx as i32) as u32;
            let gy = (y0 + dy as i32) as u32;
            let idx = (gy * pw + gx) as usize;
            let total = (pw * pixmap.height()) as usize;
            if idx < total {
                pixmap.pixels_mut()[idx] = c;
            }
        }
    }
}

#[cfg(test)]
mod cancellable_tests {
    use super::{render_png, render_png_cancellable, CpuRenderError};
    use crate::encode::{DrawItem, DrawKind, DrawList, FillDef, TextHint, TextShadow};

    fn box_item(sid: &str, x: f64) -> DrawItem {
        DrawItem {
            sid: sid.into(),
            rect: [x, 0.0, 4.0, 4.0],
            ellipse: false,
            radii: [0.0; 4],
            fill: Some(FillDef::Solid([1.0, 0.0, 0.0, 1.0])),
            border: None,
            opacity: 1.0,
            layer: 0,
            kind: DrawKind::Box,
            label: None,
            src: None,
            rot: 0.0,
            path: None,
            image: None,
            clip: None,
            overflow_clip: None,
            filter: None,
            fx: None,
        }
    }

    #[test]
    fn text_shadow_blur_spreads_alpha_within_local_mask() {
        let mut mask = tiny_skia::Mask::new(17, 17).unwrap();
        mask.data_mut()[8 * 17 + 8] = 255;

        assert!(super::blur_text_shadow_alpha(&mut mask, 1.0));
        let alpha = mask.data();
        assert!(alpha[8 * 17 + 8] > 0);
        assert!(alpha[8 * 17 + 10] > 0);
        assert_eq!(alpha[0], 0);
    }

    #[test]
    fn cpu_text_shadow_draws_colored_pixels() {
        if crate::text::shape_text_weighted("Shadow", "sans-serif", 22.0, 400).is_none() {
            eprintln!("skipping: sans-serif font unavailable");
            return;
        }
        let list = DrawList {
            w: 160.0,
            h: 80.0,
            background: [0.0; 4],
            items: vec![DrawItem {
                sid: "shadow-test".into(),
                rect: [8.0, 8.0, 120.0, 50.0],
                ellipse: false,
                radii: [0.0; 4],
                fill: None,
                border: None,
                opacity: 1.0,
                layer: 0,
                kind: DrawKind::Text,
                label: Some(TextHint {
                    text: "Shadow".into(),
                    font_size: 22.0,
                    color: [0.0, 0.0, 0.0, 1.0],
                    weight_bold: false,
                    weight: 400,
                    font_family: "sans-serif".into(),
                    line_height: 28.0,
                    letter_spacing: 0.0,
                    word_break_keep_all: false,
                    line_break: crate::text::LineBreakMode::Normal,
                    text_features: crate::text::TextFeatures::default(),
                    text_shadows: vec![TextShadow {
                        offset_x: 8.0,
                        offset_y: 3.0,
                        blur: 2.0,
                        color: [1.0, 0.0, 0.0, 1.0],
                    }],
                    segments: Vec::new(),
                }),
                src: None,
                rot: 0.0,
                path: None,
                image: None,
                clip: None,
                overflow_clip: None,
                filter: None,
                fx: None,
            }],
        };
        let rendered = render_png(&list, 1.0, true, None).unwrap();
        let image = image::load_from_memory(&rendered.png).unwrap().to_rgba8();
        assert!(image
            .pixels()
            .any(|p| p[0] > p[1].saturating_add(20) && p[0] > p[2].saturating_add(20)));
    }

    #[test]
    fn cancellable_render_stops_before_next_draw_item() {
        let list = DrawList {
            w: 12.0,
            h: 8.0,
            background: [0.0, 0.0, 0.0, 0.0],
            items: vec![box_item("first", 0.0), box_item("second", 6.0)],
        };
        let mut polls = 0;
        let result = render_png_cancellable(&list, 1.0, true, None, || {
            polls += 1;
            polls == 3
        });

        assert!(matches!(result, Err(CpuRenderError::Cancelled)));
        assert_eq!(polls, 3, "cancellation is observed before the second item");
    }

    #[test]
    fn cpu_bitmap_rotation_preserves_alpha_and_node_opacity() {
        let list = DrawList {
            w: 4.0,
            h: 4.0,
            background: [0.0; 4],
            items: vec![DrawItem {
                sid: "bitmap-alpha-rotation".into(),
                rect: [1.0, 1.0, 2.0, 2.0],
                ellipse: false,
                radii: [0.0; 4],
                fill: None,
                border: None,
                opacity: 0.5,
                layer: 0,
                kind: DrawKind::Image,
                label: None,
                src: Some("memory.png".into()),
                rot: 90.0,
                path: None,
                image: Some(crate::encode::BitmapData {
                    width: 2,
                    height: 2,
                    rgba: std::sync::Arc::new(vec![
                        255, 0, 0, 128, // translucent red
                        255, 255, 255, 0, // transparent white must not halo
                        0, 255, 0, 0, // transparent green
                        0, 0, 255, 255, // opaque blue
                    ]),
                }),
                clip: None,
                overflow_clip: None,
                filter: None,
                fx: None,
            }],
        };

        let mut list = list;
        list.items[0].rot = 0.0;
        let unrotated = render_png(&list, 1.0, true, None).unwrap();
        let unrotated_image = image::load_from_memory(&unrotated.png).unwrap().to_rgba8();
        assert!(
            unrotated_image.pixels().any(|p| p[3] > 0),
            "unrotated image path did not draw: {:?}",
            unrotated.warnings
        );

        list.items[0].rot = 90.0;
        let rendered = render_png(&list, 1.0, true, None).unwrap();
        let image = image::load_from_memory(&rendered.png).unwrap().to_rgba8();
        let red_pixels: Vec<_> = image
            .enumerate_pixels()
            .filter_map(|(x, y, p)| {
                (p[0] > 240 && p[1] < 10 && p[2] < 10 && p[3] > 0).then_some((x, y, p[3]))
            })
            .collect();
        let output_pixels = image.pixels().map(|p| p.0).collect::<Vec<_>>();
        assert!(
            !red_pixels.is_empty(),
            "rotated translucent red pixel must remain visible; output={output_pixels:?}"
        );
        assert!(red_pixels.iter().any(|(x, y, alpha)| {
            (*x, *y) != (1, 1) && (63..=65).contains(alpha)
        }), "rotation must move the source pixel and multiply alpha by node opacity: {red_pixels:?}");
        assert!(
            image
                .pixels()
                .all(|p| p[3] == 0 || !(p[0] > 240 && p[1] > 240 && p[2] > 240)),
            "transparent white input must not create an opaque white fringe"
        );
    }

    #[test]
    fn cpu_shape_rotation_uses_scaled_device_center() {
        let list = DrawList {
            w: 6.0,
            h: 6.0,
            background: [0.0; 4],
            items: vec![DrawItem {
                sid: "shape-rotation-center".into(),
                rect: [1.0, 2.0, 4.0, 2.0],
                ellipse: false,
                radii: [0.0; 4],
                fill: Some(FillDef::Solid([1.0, 0.0, 0.0, 1.0])),
                border: None,
                opacity: 1.0,
                layer: 0,
                kind: DrawKind::Box,
                label: None,
                src: None,
                rot: 90.0,
                path: None,
                image: None,
                clip: None,
                overflow_clip: None,
                filter: None,
                fx: None,
            }],
        };
        let rendered = render_png(&list, 2.0, true, None).unwrap();
        let image = image::load_from_memory(&rendered.png).unwrap().to_rgba8();
        let red_coords: Vec<_> = image
            .enumerate_pixels()
            .filter_map(|(x, y, p)| {
                (p[0] > 240 && p[1] < 10 && p[2] < 10 && p[3] > 0).then_some((x, y))
            })
            .collect();
        assert!(!red_coords.is_empty(), "rotated shape must remain visible");
        let min_x = red_coords.iter().map(|(x, _)| *x).min().unwrap();
        let max_x = red_coords.iter().map(|(x, _)| *x).max().unwrap();
        let min_y = red_coords.iter().map(|(_, y)| *y).min().unwrap();
        let max_y = red_coords.iter().map(|(_, y)| *y).max().unwrap();
        assert_eq!((min_x, max_x, min_y, max_y), (4, 7, 2, 9));
    }
}
