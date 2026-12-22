//! SVG 原生导出:DrawList → SVG(真实文本;渐变/圆角/旋转/透明度)。
//!
//! 文本以真实 `<text>` 输出(HTML 是源格式,SVG 同理,ADR-0010)。
//! 坐标精度与 PDF 车道同源 `vb_common::numfmt::fnum`(EXP-07):f64
//! 最短往返的浮点噪声(`123.45000000000002`)不再进入产物。

use std::fmt::Write as _;

use vb_common::numfmt::fnum;
use vb_render::encode::{DrawItem, DrawKind, DrawList, FillDef, TextShadow};

pub fn render_svg(list: &DrawList, scale: u32, transparent: bool) -> String {
    let w = list.w * scale as f64;
    let h = list.h * scale as f64;
    let mut out = String::with_capacity(64 * 1024);
    let _ = writeln!(out, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let _ = writeln!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="{}" viewBox="0 0 {} {}">"#,
        fnum(w),
        fnum(h),
        fnum(w),
        fnum(h)
    );
    let _ = writeln!(out, "<defs>");

    // 渐变收集到 defs。SVG 渐变默认 objectBoundingBox(坐标按包围盒比例
    // 解释),这里写的是像素,必须显式 userSpaceOnUse;坐标乘 scale 并加
    // 节点偏移,与 CPU/GPU 端的 shader 坐标同帧。
    let mut defs = String::new();
    let s = scale as f64;
    for (i, item) in list.items.iter().enumerate() {
        if let Some(FillDef::LinearGradient { angle_css, stops }) = &item.fill {
            let [x, y, iw, ih] = item.rect;
            let (sp, ep) = vb_render::cpu::gradient_line(*angle_css, iw, ih);
            let (sx, sy) = ((x + sp.x as f64) * s, (y + sp.y as f64) * s);
            let (ex, ey) = ((x + ep.x as f64) * s, (y + ep.y as f64) * s);
            let _ = write!(
                defs,
                r#"  <linearGradient id="g{i}" gradientUnits="userSpaceOnUse" x1="{}" y1="{}" x2="{}" y2="{}">"#,
                fnum(sx),
                fnum(sy),
                fnum(ex),
                fnum(ey)
            );
            defs.push('\n');
            for st in stops {
                let (r, g, b) = to_255(st.color);
                let _ = write!(
                    defs,
                    r#"    <stop offset="{}" stop-color="rgb({r},{g},{b})" stop-opacity="{}"/>"#,
                    fnum(st.pos),
                    fnum(st.color[3])
                );
                defs.push('\n');
            }
            let _ = writeln!(defs, "  </linearGradient>");
        }
        if let Some(FillDef::RadialGradient { cx, cy, stops }) = &item.fill {
            let [x, y, iw, ih] = item.rect;
            let ccx = (x + iw * *cx as f64) * s;
            let ccy = (y + ih * *cy as f64) * s;
            // 引擎两端(CPU/GPU)的半径公式:sqrt(w²+h²)/2
            let r = (iw * iw + ih * ih).sqrt() / 2.0 * s;
            let _ = write!(
                defs,
                r#"  <radialGradient id="g{i}" gradientUnits="userSpaceOnUse" cx="{}" cy="{}" r="{}">"#,
                fnum(ccx),
                fnum(ccy),
                fnum(r)
            );
            defs.push('\n');
            for st in stops {
                let (r2, g2, b2) = to_255(st.color);
                let _ = write!(
                    defs,
                    r#"    <stop offset="{}" stop-color="rgb({r2},{g2},{b2})" stop-opacity="{}"/>"#,
                    fnum(st.pos),
                    fnum(st.color[3])
                );
                defs.push('\n');
            }
            let _ = writeln!(defs, "  </radialGradient>");
        }
    }
    out.push_str(&defs);
    out.push_str("</defs>\n");

    if !transparent && (!list.background.iter().all(|c| *c >= 0.999) || list.background[3] < 1.0) {
        // 画板有自定义背景色时画底色矩形(透明导出跳过)
        let (r, g, b) = to_255(list.background);
        let _ = writeln!(
            out,
            r#"<rect x="0" y="0" width="{}" height="{}" fill="rgb({r},{g},{b})"/>"#,
            fnum(w),
            fnum(h)
        );
    }

    // 05-2(09-B 剪切蒙版):overflow 裁剪组 → `<g clip-path>` 分组;
    // 裁剪矩形(编码期已按嵌套交集折叠)收集进尾部的 `<clipPath>` defs。
    let mut clip_defs = String::new();
    let mut clip_ids: Vec<[f64; 4]> = Vec::new();
    let mut open_clip: Option<usize> = None;
    for (i, item) in list.items.iter().enumerate() {
        let cid = item
            .overflow_clip
            .filter(|[_, _, cw, ch]| *cw > 0.0 && *ch > 0.0)
            .map(|rect| {
                if let Some(pos) = clip_ids.iter().position(|r| *r == rect) {
                    return pos;
                }
                let id = clip_ids.len();
                let s = scale as f64;
                clip_defs.push_str(&format!(
                    r#"  <clipPath id="oc{id}"><rect x="{}" y="{}" width="{}" height="{}"/></clipPath>"#,
                    fnum(rect[0] * s),
                    fnum(rect[1] * s),
                    fnum(rect[2] * s),
                    fnum(rect[3] * s),
                ));
                clip_defs.push('\n');
                clip_ids.push(rect);
                id
            });
        if cid != open_clip {
            if open_clip.is_some() {
                out.push_str("</g>\n");
            }
            if let Some(id) = cid {
                let _ = writeln!(out, r#"<g clip-path="url(#oc{id})">"#);
                open_clip = cid;
            } else {
                open_clip = None;
            }
        }
        write_item(&mut out, i, item, scale as f64);
    }
    if open_clip.is_some() {
        out.push_str("</g>\n");
    }
    if !clip_defs.is_empty() {
        // 渐变 defs 已闭合:clipPath 以独立 defs 追加(SVG 合法且等价)
        let _ = writeln!(out, "<defs>\n{clip_defs}</defs>");
    }

    out.push_str("</svg>\n");
    out
}

fn to_255(c: [f32; 4]) -> (u32, u32, u32) {
    (
        (c[0] * 255.0).round() as u32,
        (c[1] * 255.0).round() as u32,
        (c[2] * 255.0).round() as u32,
    )
}

fn text_shadow_style(shadows: &[TextShadow], scale: f64, opacity: f32) -> String {
    if !scale.is_finite() || !opacity.is_finite() {
        return String::new();
    }
    let css = shadows
        .iter()
        .filter(|shadow| {
            shadow.offset_x.is_finite()
                && shadow.offset_y.is_finite()
                && shadow.blur.is_finite()
                && shadow.color.iter().all(|channel| channel.is_finite())
        })
        .map(|shadow| {
            let (r, g, b) = to_255([
                shadow.color[0].clamp(0.0, 1.0),
                shadow.color[1].clamp(0.0, 1.0),
                shadow.color[2].clamp(0.0, 1.0),
                shadow.color[3],
            ]);
            format!(
                "{}px {}px {}px rgba({r}, {g}, {b}, {})",
                fnum(shadow.offset_x * scale),
                fnum(shadow.offset_y * scale),
                fnum(shadow.blur * scale),
                fnum((shadow.color[3] * opacity).clamp(0.0, 1.0) as f64),
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    if css.is_empty() {
        String::new()
    } else {
        format!(r#" style="text-shadow:{}""#, escape_xml(&css))
    }
}

fn fill_attr(item: &DrawItem, i: usize) -> String {
    match &item.fill {
        Some(FillDef::Solid(c)) => {
            let (r, g, b) = to_255(*c);
            format!(
                r#"fill="rgb({r},{g},{b})" fill-opacity="{}""#,
                fnum(c[3] * item.opacity)
            )
        }
        Some(FillDef::LinearGradient { .. }) | Some(FillDef::RadialGradient { .. }) => {
            // 节点 opacity:渐变端此前完全不输出,CPU/GPU 端都乘进色标
            format!(r#"fill="url(#g{i})" fill-opacity="{}""#, fnum(item.opacity))
        }
        Some(FillDef::ConicGradient { stops, .. }) => {
            let c = stops
                .first()
                .map(|s| s.color)
                .unwrap_or([0.0, 0.0, 0.0, 1.0]);
            let (r, g, b) = to_255(c);
            format!(
                r#"fill="rgb({r},{g},{b})" fill-opacity="{}""#,
                fnum(c[3] * item.opacity)
            )
        }
        None => r#"fill="none""#.into(),
    }
}

fn write_item(out: &mut String, i: usize, item: &DrawItem, scale: f64) {
    let [x, y, w, h] = item.rect;
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let s = scale;
    // 几何一次性乘 scale;不得再加 scale() transform(此前两者叠加,
    // scale≠1 时内容被放大 s²,只看得到左上角一块)
    let (x, y, w, h) = (x * s, y * s, w * s, h * s);

    // 旋转(绕缩放后的中心,与几何同帧)
    let mut tf = String::new();
    if item.rot.abs() > 1e-9 {
        let cx = x + w / 2.0;
        let cy = y + h / 2.0;
        tf = format!(
            r#" transform="rotate({} {} {})""#,
            fnum(item.rot),
            fnum(cx),
            fnum(cy)
        );
    }

    // P4 矢量路径 → <path d>(坐标统一 fnum,EXP-07)
    if let Some(kpath) = &item.path {
        let mut d = String::new();
        for el in kpath.elements() {
            use vb_common::geom::PathEl;
            match el {
                PathEl::MoveTo(p) => {
                    let _ = write!(
                        d,
                        "M{} {} ",
                        fnum((p.x + item.rect[0]) * scale),
                        fnum((p.y + item.rect[1]) * scale)
                    );
                }
                PathEl::LineTo(p) => {
                    let _ = write!(
                        d,
                        "L{} {} ",
                        fnum((p.x + item.rect[0]) * scale),
                        fnum((p.y + item.rect[1]) * scale)
                    );
                }
                PathEl::QuadTo(c, p) => {
                    let _ = write!(
                        d,
                        "Q{} {} {} {} ",
                        fnum((c.x + item.rect[0]) * scale),
                        fnum((c.y + item.rect[1]) * scale),
                        fnum((p.x + item.rect[0]) * scale),
                        fnum((p.y + item.rect[1]) * scale)
                    );
                }
                PathEl::CurveTo(c1, c2, p) => {
                    let _ = write!(
                        d,
                        "C{} {} {} {} {} {} ",
                        fnum((c1.x + item.rect[0]) * scale),
                        fnum((c1.y + item.rect[1]) * scale),
                        fnum((c2.x + item.rect[0]) * scale),
                        fnum((c2.y + item.rect[1]) * scale),
                        fnum((p.x + item.rect[0]) * scale),
                        fnum((p.y + item.rect[1]) * scale)
                    );
                }
                PathEl::ClosePath => d.push('Z'),
            }
        }
        let fa = fill_attr(item, i);
        // 描边色/宽与 CPU/GPU 端一致取 border(此前硬编码深灰)
        let stroke = match &item.border {
            Some(b) => {
                let (r, g, b2) = to_255(b.color);
                format!(
                    r#"stroke="rgb({r},{g},{b2})" stroke-width="{}" stroke-opacity="{}""#,
                    fnum(b.width.max(1.0)),
                    fnum(b.color[3] * item.opacity)
                )
            }
            None => r#"stroke="none""#.to_string(),
        };
        let _ = writeln!(out, r#"<path d="{d}" {fa} {stroke}{tf}/>"#);
        return;
    }
    #[allow(unreachable_patterns)]
    match item.kind {
        DrawKind::VectorPath | DrawKind::Text => {
            if let Some(t) = &item.label {
                let line_h = (if t.line_height > 0.0 {
                    t.line_height
                } else {
                    t.font_size * 1.32
                }) * s;
                let ls = t.letter_spacing * s;
                let max_w = (item.rect[2] * s).max(1.0) as f32;
                let style_spans: Vec<vb_render::text::StyleSpan> = t
                    .segments
                    .iter()
                    .map(|sg| vb_render::text::StyleSpan {
                        start: sg.start,
                        end: sg.end,
                        color: sg.color,
                        bold: sg.bold,
                        italic: sg.italic,
                        font_size: sg.font_size.map(|size| size * s),
                        font_family: sg.font_family.clone(),
                    })
                    .collect();
                let (br, bg2, bb) = to_255(t.color);
                let shadow_style = text_shadow_style(&t.text_shadows, s, item.opacity);
                let mut font_feature_attrs = String::new();
                if t.text_features.tabular_nums {
                    font_feature_attrs.push_str(r#" font-variant-numeric="tabular-nums""#);
                }
                if t.text_features.proportional_width {
                    font_feature_attrs.push_str(r#" font-variant-east-asian="proportional-width""#);
                }
                vb_render::text::for_each_styled_line_with_keep_all_and_features(
                    &t.text,
                    &t.font_family,
                    (t.font_size * s) as f32,
                    t.weight,
                    max_w,
                    ls as f32,
                    &style_spans,
                    t.word_break_keep_all,
                    t.line_break,
                    t.text_features,
                    |vi, parts| {
                        let ascent = parts
                            .iter()
                            .map(|part| part.ascent as f64)
                            .fold(0.0, f64::max);
                        let baseline = y + ascent + vi as f64 * line_h;
                        // Use shaped per-span advances for absolute positions; all
                        // values are already in scaled SVG coordinates.
                        let _ = write!(
                            out,
                            r#"<text x="{}" y="{}" font-size="{}" font-weight="{}" letter-spacing="{}" font-family="{}"{font_feature_attrs} fill="rgb({br},{bg2},{bb})" fill-opacity="{}"{shadow_style}{tf}>"#,
                            fnum(x),
                            fnum(baseline),
                            fnum(t.font_size * s),
                            t.weight,
                            fnum(ls),
                            escape_xml(&t.font_family),
                            fnum(t.color[3] * item.opacity),
                        );
                        // A single unstyled run inherits all attributes and its position
                        // from <text>; keep it as direct, selectable text. Multiple runs
                        // still need explicit x positions from their shaped advances.
                        if let [part] = parts {
                            if part.seg.is_none() && part.x == 0.0 {
                                out.push_str(&escape_xml(&part.text));
                                out.push_str("</text>\n");
                                return;
                            }
                        }
                        for part in parts {
                            let span = part.seg.and_then(|i| t.segments.get(i));
                            let color = span.and_then(|sg| sg.color).unwrap_or(t.color);
                            let (r, g, b) = to_255(color);
                            let font_style_attr = match span.and_then(|sg| sg.italic) {
                                Some(true) => r#" font-style="italic""#,
                                Some(false) => r#" font-style="normal""#,
                                None => "",
                            };
                            let _ = write!(
                                out,
                                r#"<tspan x="{}" fill="rgb({r},{g},{b})" fill-opacity="{}" font-weight="{}" font-size="{}" font-family="{}"{font_style_attr}>{}</tspan>"#,
                                fnum(x + part.x),
                                fnum(color[3] * item.opacity),
                                part.weight,
                                fnum(part.font_size as f64),
                                escape_xml(part.font_family.trim()),
                                escape_xml(&part.text),
                            );
                        }
                        out.push_str("</text>");
                        out.push('\n');
                    },
                );
            }
        }
        DrawKind::FrozenPlaceholder => {
            let _ = write!(
                out,
                r#"<rect x="{}" y="{}" width="{}" height="{}" rx="8" fill="rgb(217,212,204)" fill-opacity="{}"{tf}/><!-- 冻结块:原 HTML 保留于 index.html -->"#,
                fnum(x),
                fnum(y),
                fnum(w),
                fnum(h),
                fnum(item.opacity)
            );
            out.push('\n');
        }
        DrawKind::Image => {
            if let Some(bmp) = &item.image {
                // 位图以 data URL 嵌入(B3):导出的独立 SVG 不再丢图;
                // PNG 载荷由原始 RGBA 现场编码(导出一次,不逐帧)
                if let Some(href) = bitmap_data_url(bmp) {
                    let _ = write!(
                        out,
                        r#"<image x="{}" y="{}" width="{}" height="{}" opacity="{}" preserveAspectRatio="none" href="{href}"{tf}/><!-- image: {:?} -->"#,
                        fnum(x),
                        fnum(y),
                        fnum(w),
                        fnum(h),
                        fnum(item.opacity),
                        item.src
                    );
                    out.push('\n');
                    return;
                }
            }
            let _ = write!(
                out,
                r#"<rect x="{}" y="{}" width="{}" height="{}" fill="none" stroke="rgb(230,77,77)" stroke-width="2"{tf}/><!-- image missing: {:?} -->"#,
                fnum(x),
                fnum(y),
                fnum(w),
                fnum(h),
                item.src
            );
            out.push('\n');
        }
        DrawKind::Box => {
            let fa = fill_attr(item, i);
            let radius = if item.ellipse {
                String::new()
            } else {
                // 先对未缩放尺寸取 clamp 再乘 scale(此前对已缩放尺寸二次
                // 乘 s,圆角被放大 s²)
                let r = item.radii[0].min(item.rect[2].min(item.rect[3]) / 2.0) * s;
                format!(r#" rx="{}""#, fnum(r))
            };
            if item.ellipse {
                let _ = write!(
                    out,
                    r#"<ellipse cx="{}" cy="{}" rx="{}" ry="{}" {fa}{tf}/>"#,
                    fnum(x + w / 2.0),
                    fnum(y + h / 2.0),
                    fnum(w / 2.0),
                    fnum(h / 2.0)
                );
            } else if item.radii.iter().any(|r| *r > 0.0)
                && (item.radii[0] != item.radii[1]
                    || item.radii[1] != item.radii[2]
                    || item.radii[2] != item.radii[3])
            {
                // 四角异径:rect 的 rx 单值表达不了,与 CPU 端同构发 path
                let d = rounded_rect_path(x, y, w, h, item.radii, s);
                let _ = write!(out, r#"<path d="{d}" {fa}{tf}/>"#);
            } else {
                let _ = write!(
                    out,
                    r#"<rect x="{}" y="{}" width="{}" height="{}"{radius} {fa}{tf}/>"#,
                    fnum(x),
                    fnum(y),
                    fnum(w),
                    fnum(h)
                );
            }
            out.push('\n');
            if let Some(b) = &item.border {
                let (r, g, b2) = to_255(b.color);
                let bw = b.width * s;
                if item.ellipse {
                    let _ = write!(
                        out,
                        r#"<ellipse cx="{}" cy="{}" rx="{}" ry="{}" fill="none" stroke="rgb({r},{g},{b2})" stroke-width="{}" stroke-opacity="{}"{tf}/>"#,
                        fnum(x + w / 2.0),
                        fnum(y + h / 2.0),
                        fnum((w - bw) / 2.0),
                        fnum((h - bw) / 2.0),
                        fnum(bw),
                        fnum(b.color[3] * item.opacity)
                    );
                } else {
                    let rr = item.radii[0].min(item.rect[2].min(item.rect[3]) / 2.0) * s;
                    let _ = write!(
                        out,
                        r#"<rect x="{}" y="{}" width="{}" height="{}" rx="{}" fill="none" stroke="rgb({r},{g},{b2})" stroke-width="{}" stroke-opacity="{}"{tf}/>"#,
                        fnum(x + bw / 2.0),
                        fnum(y + bw / 2.0),
                        fnum(w - bw),
                        fnum(h - bw),
                        fnum(rr),
                        fnum(bw),
                        fnum(b.color[3] * item.opacity)
                    );
                }
                out.push('\n');
            }
        }
    }
}

/// RGBA 位图 → `data:image/png;base64,…`(导出一次性成本)。
fn bitmap_data_url(bmp: &vb_render::encode::BitmapData) -> Option<String> {
    use base64::Engine as _;
    let img = image::RgbaImage::from_raw(bmp.width, bmp.height, (*bmp.rgba).clone())?;
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png).ok()?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(png.get_ref());
    Some(format!("data:image/png;base64,{b64}"))
}

/// 四角异径圆角矩形 → SVG path d 串(与 cpu.rs rect_path 同一几何:
/// kappa 0.5522848 控制点;坐标已缩放)。
fn rounded_rect_path(x: f64, y: f64, w: f64, h: f64, radii: [f64; 4], s: f64) -> String {
    const KAPPA: f64 = 0.552_284_8;
    // 宽高已在输出坐标系中，先缩放半径再钳制，避免上下弧交叉。
    let [tl, tr, br, bl] = radii.map(|r| (r * s).clamp(0.0, w.min(h) / 2.0));
    let mut d = String::new();
    let _ = write!(d, "M{} {} ", fnum(x + tl), fnum(y));
    let _ = write!(d, "L{} {} ", fnum(x + w - tr), fnum(y));
    if tr > 0.0 {
        let k = KAPPA * tr;
        let _ = write!(
            d,
            "C{} {} {} {} {} {} ",
            fnum(x + w - tr + k),
            fnum(y),
            fnum(x + w),
            fnum(y + tr - k),
            fnum(x + w),
            fnum(y + tr)
        );
    }
    let _ = write!(d, "L{} {} ", fnum(x + w), fnum(y + h - br));
    if br > 0.0 {
        let k = KAPPA * br;
        let _ = write!(
            d,
            "C{} {} {} {} {} {} ",
            fnum(x + w),
            fnum(y + h - br + k),
            fnum(x + w - br + k),
            fnum(y + h),
            fnum(x + w - br),
            fnum(y + h)
        );
    }
    let _ = write!(d, "L{} {} ", fnum(x + bl), fnum(y + h));
    if bl > 0.0 {
        let k = KAPPA * bl;
        let _ = write!(
            d,
            "C{} {} {} {} {} {} ",
            fnum(x + bl - k),
            fnum(y + h),
            fnum(x),
            fnum(y + h - bl + k),
            fnum(x),
            fnum(y + h - bl)
        );
    }
    let _ = write!(d, "L{} {} ", fnum(x), fnum(y + tl));
    if tl > 0.0 {
        let k = KAPPA * tl;
        let _ = write!(
            d,
            "C{} {} {} {} {} {} ",
            fnum(x),
            fnum(y + tl - k),
            fnum(x + tl - k),
            fnum(y),
            fnum(x + tl),
            fnum(y)
        );
    }
    d.push('Z');
    d
}

/// XML 转义(EXP-08):补双引号/单引号 —— `font-family="{}"` 等属性以
/// 双引号包裹,含 `"` 的字体名此前直接破坏 XML 结构;文本内容同理需要
/// 完整五元转义,不能只顾 `<` `>`。
fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unequal_corners_keep_straight_sides_at_export_scale() {
        for scale in [2, 1, 3] {
            let (w, h) = (180 * scale, 60 * scale);
            let path = rounded_rect_path(0., 0., w as f64, h as f64, [100., 90., 80., 70.], scale as f64);
            let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}"><path d="{path}"/></svg>"#);
            let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).unwrap();
            let mut pix = resvg::tiny_skia::Pixmap::new(w, h).unwrap();
            resvg::render(&tree, Default::default(), &mut pix.as_mut());
            for y in 0..h {
                let delta = (y as f64 + 0.5 - h as f64 / 2.).abs();
                let r = h as f64 / 2.;
                let inset = r - (r * r - delta * delta).sqrt();
                for x in 0..w / 2 {
                    if (x as f64 + 0.5 - inset).abs() < 1.0 { continue; }
                    for col in [x, w - x - 1] {
                        assert_eq!(pix.pixel(col, y).unwrap().alpha() >= 128, x as f64 + 0.5 > inset,
                                   "scale={scale}, x={col}, y={y}, path={path}");
                    }
                }
            }
        }
    }

    /// EXP-08:含双引号的属性值(font-family 等)不得破坏 XML 结构。
    #[test]
    fn escape_xml_handles_quotes() {
        assert_eq!(
            escape_xml(r#"Heiti "SC", 'Ming'"#),
            "Heiti &quot;SC&quot;, &apos;Ming&apos;"
        );
        assert_eq!(escape_xml(r#"<a & b>"#), "&lt;a &amp; b&gt;");
    }

    #[test]
    fn svg_text_shadow_css_scales_geometry_and_opacity() {
        let Some(font_family) = ["Arial", "sans-serif", "Microsoft YaHei", "Noto Sans CJK SC"]
            .into_iter()
            .find(|family| {
                vb_render::text::shape_text_weighted("Shadow", family, 18.0, 400).is_some()
            })
        else {
            eprintln!("skip: 无可用系统字体");
            return;
        };
        let shadows = [TextShadow {
            offset_x: 2.0,
            offset_y: 3.0,
            blur: 4.0,
            color: [1.0, 0.0, 0.0, 0.8],
        }];
        let style = text_shadow_style(&shadows, 2.0, 0.5);
        assert!(style.contains("4px 6px 8px rgba(255, 0, 0, 0.4)"));

        let list = DrawList {
            w: 160.0,
            h: 48.0,
            background: [1.0; 4],
            items: vec![DrawItem {
                sid: "text-shadow-test".into(),
                rect: [8.0, 4.0, 144.0, 40.0],
                ellipse: false,
                radii: [0.0; 4],
                fill: None,
                border: None,
                opacity: 0.5,
                layer: 0,
                kind: DrawKind::Text,
                label: Some(vb_render::encode::TextHint {
                    text: "Shadow".into(),
                    font_size: 18.0,
                    color: [0.0, 0.0, 0.0, 1.0],
                    weight_bold: false,
                    weight: 400,
                    font_family: font_family.to_string(),
                    line_height: 0.0,
                    letter_spacing: 0.0,
                    word_break_keep_all: false,
                    line_break: vb_render::text::LineBreakMode::Normal,
                    text_features: vb_render::text::TextFeatures {
                        tabular_nums: true,
                        proportional_width: true,
                    },
                    text_shadows: shadows.to_vec(),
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
        let svg = render_svg(&list, 2, true);
        assert!(svg.contains("text-shadow:4px 6px 8px rgba(255, 0, 0, 0.4)"));
        assert!(svg.contains(r#"font-variant-numeric="tabular-nums""#));
        assert!(svg.contains(r#"font-variant-east-asian="proportional-width""#));
        assert!(
            svg.contains(">Shadow</text>"),
            "real selectable text remains in SVG"
        );
    }

    #[test]
    fn svg_tspan_preserves_italic_and_escaped_font_family() {
        let Some(font_family) = ["Arial", "sans-serif", "Microsoft YaHei", "Noto Sans CJK SC"]
            .into_iter()
            .find(|family| vb_render::text::shape_text_weighted("AB", family, 18.0, 400).is_some())
        else {
            eprintln!("skip: 无可用系统字体");
            return;
        };
        let list = DrawList {
            w: 100.0,
            h: 32.0,
            background: [1.0; 4],
            items: vec![DrawItem {
                sid: "svg-span-style".into(),
                rect: [0.0, 0.0, 100.0, 32.0],
                ellipse: false,
                radii: [0.0; 4],
                fill: None,
                border: None,
                opacity: 1.0,
                layer: 0,
                kind: DrawKind::Text,
                label: Some(vb_render::encode::TextHint {
                    text: "AB".into(),
                    font_size: 18.0,
                    color: [0.0, 0.0, 0.0, 1.0],
                    weight_bold: false,
                    weight: 400,
                    font_family: font_family.to_string(),
                    line_height: 0.0,
                    letter_spacing: 0.0,
                    word_break_keep_all: false,
                    line_break: vb_render::text::LineBreakMode::Normal,
                    text_features: vb_render::text::TextFeatures::default(),
                    text_shadows: Vec::new(),
                    segments: vec![
                        vb_render::encode::TextSpanHint {
                            start: 0,
                            end: 1,
                            color: None,
                            bold: None,
                            italic: Some(true),
                            font_size: None,
                            font_family: r#"Display "Quoted""#.into(),
                        },
                        vb_render::encode::TextSpanHint {
                            start: 1,
                            end: 2,
                            color: None,
                            bold: None,
                            italic: Some(false),
                            font_size: None,
                            font_family: String::new(),
                        },
                    ],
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
        let svg = render_svg(&list, 1, true);
        assert!(svg.contains(r#"font-style="italic""#));
        assert!(svg.contains(r#"font-style="normal""#));
        assert!(svg.contains(r#"font-family="Display &quot;Quoted&quot;""#));
        assert!(svg.contains(">A</tspan>"));
        assert!(svg.contains(">B</tspan>"));
    }

    #[test]
    fn svg_tspan_positions_follow_per_span_shaping_metrics() {
        let Some(font_family) = ["Arial", "sans-serif", "Microsoft YaHei", "Noto Sans CJK SC"]
            .into_iter()
            .find(|family| vb_render::text::shape_text_weighted("AB", family, 18.0, 400).is_some())
        else {
            eprintln!("skip: 无可用系统字体");
            return;
        };

        let measured_span = [vb_render::text::StyleSpan {
            start: 0,
            end: 1,
            color: None,
            bold: None,
            italic: None,
            font_size: Some(72.0),
            font_family: font_family.to_string(),
        }];
        let mut positions = Vec::new();
        vb_render::text::for_each_styled_line_with_keep_all_and_features(
            "AB",
            font_family,
            36.0,
            400,
            200.0,
            0.0,
            &measured_span,
            false,
            vb_render::text::LineBreakMode::Normal,
            vb_render::text::TextFeatures::default(),
            |_line, parts| positions.extend(parts.iter().map(|part| part.x)),
        );
        assert_eq!(positions.len(), 2);
        let base_advance: f32 = vb_render::text::shape_text_weighted("A", font_family, 36.0, 400)
            .unwrap()
            .glyphs
            .iter()
            .map(|glyph| glyph.advance)
            .sum();
        assert!(positions[1] > base_advance as f64 * 1.5);

        let list = DrawList {
            w: 200.0,
            h: 64.0,
            background: [1.0; 4],
            items: vec![DrawItem {
                sid: "svg-span-metrics".into(),
                rect: [5.0, 0.0, 100.0, 32.0],
                ellipse: false,
                radii: [0.0; 4],
                fill: None,
                border: None,
                opacity: 1.0,
                layer: 0,
                kind: DrawKind::Text,
                label: Some(vb_render::encode::TextHint {
                    text: "AB".into(),
                    font_size: 18.0,
                    color: [0.0, 0.0, 0.0, 1.0],
                    weight_bold: false,
                    weight: 400,
                    font_family: font_family.to_string(),
                    line_height: 0.0,
                    letter_spacing: 0.0,
                    word_break_keep_all: false,
                    line_break: vb_render::text::LineBreakMode::Normal,
                    text_features: vb_render::text::TextFeatures::default(),
                    text_shadows: Vec::new(),
                    segments: vec![vb_render::encode::TextSpanHint {
                        start: 0,
                        end: 1,
                        color: None,
                        bold: None,
                        italic: None,
                        font_size: Some(36.0),
                        font_family: font_family.to_string(),
                    }],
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
        let svg = render_svg(&list, 2, true);
        let expected_x = fnum(10.0 + positions[1]);
        assert!(svg.contains(&format!(r#"<tspan x="{expected_x}""#)));
        assert!(svg.contains(r#"font-size="72""#));
    }

    #[test]
    fn svg_vector_stroke_uses_border_color_and_combines_opacity() {
        let mut path = vb_common::geom::BezPath::new();
        path.move_to((0.0, 0.0));
        path.line_to((10.0, 0.0));
        path.line_to((10.0, 10.0));
        path.close_path();
        let list = DrawList {
            w: 20.0,
            h: 20.0,
            background: [1.0; 4],
            items: vec![DrawItem {
                sid: "svg-stroke-test".into(),
                rect: [0.0, 0.0, 10.0, 10.0],
                ellipse: false,
                radii: [0.0; 4],
                fill: None,
                border: Some(vb_render::encode::BorderDef {
                    width: 2.0,
                    color: [1.0, 0.0, 1.0, 0.5],
                }),
                opacity: 0.5,
                layer: 0,
                kind: DrawKind::VectorPath,
                label: None,
                src: None,
                rot: 0.0,
                path: Some(path),
                image: None,
                clip: None,
                overflow_clip: None,
                filter: None,
                fx: None,
            }],
        };
        let svg = render_svg(&list, 1, true);
        assert!(svg.contains(r#"stroke="rgb(255,0,255)" stroke-width="2" stroke-opacity="0.25""#));
    }

    #[test]
    fn svg_rotation_uses_center_of_scaled_bounds() {
        let list = DrawList {
            w: 100.0,
            h: 100.0,
            background: [1.0; 4],
            items: vec![DrawItem {
                sid: "svg-rotation-center".into(),
                rect: [10.0, 20.0, 30.0, 40.0],
                ellipse: false,
                radii: [0.0; 4],
                fill: Some(FillDef::Solid([0.0, 0.0, 0.0, 1.0])),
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
        let svg = render_svg(&list, 2, true);
        assert!(
            svg.contains(r#"transform="rotate(90 50 80)""#),
            "rotation should use the scaled center: {svg}"
        );
    }

    /// EXP-07:SVG 坐标与 PDF fnum 同精度(无浮点噪声尾巴)。
    #[test]
    fn fnum_matches_pdf_precision() {
        assert_eq!(fnum(123.45000000000002), "123.45");
        assert_eq!(fnum(0.1 + 0.2), "0.3");
        assert_eq!(fnum(100.0), "100");
    }
}
