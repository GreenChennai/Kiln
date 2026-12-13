//! PostScript 家族:EPS 3.0 + Ai(PDF 兼容流 + Illustrator 头)。
//!
//! EPS:DOCN 头 + BoundingBox/HiResBoundingBox + Level 2 操作符,
//! 文本 show(印刷可编辑)。
//! Ai:.ai 公开格式即 PDF(artboard ADR-0008 实测结论)—— 写 PDF 兼容流
//! + Adobe 私有注释头;不伪造 PGF 私有数据流(仅 Illustrator 能写)。

use vb_render::encode::{DrawItem, DrawKind, FillDef};

use crate::context::ExportContext;
use crate::error::KilnResult;
use crate::pdf::{escape_pdf_string, fnum, winansi_escaped};

/// EPS 3.0 字节流。
pub fn write_eps(ctx: &ExportContext) -> KilnResult<Vec<u8>> {
    let w = ctx.logical_w;
    let h = ctx.logical_h;
    let (w_r, h_r) = (fnum(w), fnum(h));
    let mut s = String::with_capacity(32 * 1024);
    s.push_str("%!PS-Adobe-3.0 EPSF-3.0\n");
    s.push_str("%%Creator: Kiln/VellumBench\n");
    s.push_str(&format!(
        "%%Title: ({})\n",
        escape_pdf_string(&ctx.artboard_name)
    ));
    s.push_str(&format!(
        "%%BoundingBox: 0 0 {} {}\n",
        w.ceil() as i64,
        h.ceil() as i64
    ));
    s.push_str(&format!("%%HiResBoundingBox: 0 0 {w_r} {h_r}\n"));
    s.push_str("%%DocumentData: Clean7Bit\n");
    s.push_str("%%LanguageLevel: 2\n");
    s.push_str("%%Pages: 1\n");
    s.push_str("%%EndComments\n");
    s.push_str("%%Page: 1 1\n");
    s.push_str("gsave\n");
    if !ctx.transparent {
        let bg = ctx.list.background;
        s.push_str(&format!(
            "{} {} {} setrgbcolor newpath 0 0 moveto {w_r} 0 lineto {w_r} {h_r} lineto 0 {h_r} lineto closepath fill\n",
            fnum(bg[0] as f64), fnum(bg[1] as f64), fnum(bg[2] as f64)
        ));
    }
    for item in &ctx.list.items {
        draw_item_ps(&mut s, item, h);
    }
    s.push_str("grestore\nshowpage\n%%EOF\n");
    Ok(s.into_bytes())
}

/// Ai:PDF 兼容流 + Illustrator 私有头。
pub fn write_ai(ctx: &ExportContext) -> KilnResult<Vec<u8>> {
    // 只写 PDF 规范允许的 AI 识别注释。不要伪造 AI9_PrivateDataBegin：
    // Illustrator 会把后续 PDF 对象误当成私有阴影/图像结构而报“未知类型”。
    // 头在写入器内部落笔(xref 偏移随之计算),不可事后插入。
    crate::pdf::write_pdf_head(
        ctx,
        "Adobe Illustrator(R) 24.0 (Kiln compatible PDF stream)",
        crate::pdf::AI_HEAD,
    )
}

/// 文本 -> PS 字形轮廓(PS 用户空间 Y 向上;字形路径 Y 向下取负写出)。
#[allow(unused_variables)]
#[allow(clippy::too_many_arguments)]
fn outline_text_ps(
    s: &mut String,
    text: &str,
    font_family: &str,
    font_size: f64,
    weight: u16,
    italic: bool,
    features: vb_render::text::TextFeatures,
    x: f64,
    y: f64,
    box_h: f64,
    page_h: f64,
    letter_spacing: f64,
) {
    let Some(run) = vb_render::text::shape_text_weighted_with_style_and_features(
        text,
        font_family,
        font_size as f32,
        weight,
        italic,
        features,
    ) else {
        return;
    };
    // 基线:盒顶 + 半行距 + ascent(浏览器 normal line-height 1.14 语义)
    let half_lead = 0.0 * font_size;
    let baseline_ps = page_h - (y + half_lead + run.ascent as f64);
    for (i, g) in run.glyphs.iter().enumerate() {
        if let Some(path) = vb_render::text::glyph_outline_weighted(
            &run.font_data,
            run.font_index,
            font_size as f32,
            g.id,
            weight,
        ) {
            s.push_str("gsave\n");
            s.push_str(&format!(
                "{} {} translate\n",
                fnum(x + g.x as f64 + i as f64 * letter_spacing),
                fnum(baseline_ps)
            ));
            s.push_str(&kurbo_path_ops_ps(&path));
            s.push_str("fill\ngrestore\n");
        }
    }
}

/// kurbo BezPath -> PS path 操作符(Y 取负)。
fn kurbo_path_ops_ps(path: &vb_common::geom::BezPath) -> String {
    use vb_common::geom::PathEl;
    let mut out = String::with_capacity(256);
    for el in path.elements() {
        match el {
            PathEl::MoveTo(p) => {
                out.push_str(&format!("{} {} moveto\n", fnum(p.x), fnum(-p.y)));
            }
            PathEl::LineTo(p) => {
                out.push_str(&format!("{} {} lineto\n", fnum(p.x), fnum(-p.y)));
            }
            PathEl::QuadTo(c, p) => {
                let c1x = c.x * 2.0 / 3.0 + p.x / 3.0;
                let c1y = c.y * 2.0 / 3.0 + p.y / 3.0;
                let c2x = p.x * 2.0 / 3.0 + c.x / 3.0;
                let c2y = p.y * 2.0 / 3.0 + c.y / 3.0;
                out.push_str(&format!(
                    "{} {} {} {} {} {} curveto\n",
                    fnum(c1x),
                    fnum(-c1y),
                    fnum(c2x),
                    fnum(-c2y),
                    fnum(p.x),
                    fnum(-p.y)
                ));
            }
            PathEl::CurveTo(c1, c2, p) => {
                out.push_str(&format!(
                    "{} {} {} {} {} {} curveto\n",
                    fnum(c1.x),
                    fnum(-c1.y),
                    fnum(c2.x),
                    fnum(-c2.y),
                    fnum(p.x),
                    fnum(-p.y)
                ));
            }
            PathEl::ClosePath => out.push_str("closepath\n"),
        }
    }
    out
}
fn draw_item_ps(s: &mut String, item: &DrawItem, page_h: f64) {
    let [x, y, w, h] = item.rect;
    let py = page_h - y - h;
    s.push_str("gsave\n");
    if item.rot.abs() > 1e-9 {
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let pcy = page_h - cy;
        s.push_str(&format!(
            "{} {} translate {} rotate {} {} translate\n",
            fnum(cx),
            fnum(pcy),
            fnum(-item.rot),
            fnum(-cx),
            fnum(cy)
        ));
    }
    if let Some(fill) = &item.fill {
        match fill {
            FillDef::Solid(c) => {
                s.push_str(&format!(
                    "{} {} {} setrgbcolor\n",
                    fnum(c[0] as f64),
                    fnum(c[1] as f64),
                    fnum(c[2] as f64)
                ));
                ps_path(s, item, x, py, w, h);
                s.push_str("fill\n");
            }
            FillDef::LinearGradient { stops, .. }
            | FillDef::RadialGradient { stops, .. }
            | FillDef::ConicGradient { stops, .. } => {
                let mid = stops.get(stops.len() / 2).or_else(|| stops.first());
                if let Some(st) = mid {
                    s.push_str(&format!(
                        "{} {} {} setrgbcolor\n",
                        fnum(st.color[0] as f64),
                        fnum(st.color[1] as f64),
                        fnum(st.color[2] as f64)
                    ));
                    ps_path(s, item, x, py, w, h);
                    s.push_str("fill\n");
                }
            }
        }
    }
    if let Some(border) = &item.border {
        s.push_str(&format!(
            "{} {} {} setrgbcolor {} setlinewidth\n",
            fnum(border.color[0] as f64),
            fnum(border.color[1] as f64),
            fnum(border.color[2] as f64),
            fnum(border.width)
        ));
        ps_path(s, item, x, py, w, h);
        s.push_str("stroke\n");
    }
    if let Some(label) = &item.label {
        let has_cjk = label.text.chars().any(|ch| {
            let cp = ch as u32;
            !(0x20..0x7f).contains(&cp) && !(0xa0..0xff).contains(&cp)
        });
        let line_h = if label.line_height > 0.0 {
            label.line_height
        } else {
            label.font_size * 1.32
        };
        let max_w = w.max(1.0) as f32;
        let ls = label.letter_spacing as f32;
        let has_segment_styles = label.segments.iter().any(|segment| {
            segment.color.is_some()
                || segment.bold.is_some()
                || segment.italic.is_some()
                || segment.font_size.is_some()
                || !segment.font_family.is_empty()
        });
        if has_cjk
            || has_segment_styles
            || label.text_features != vb_render::text::TextFeatures::default()
        {
            // Type 1 fallback fonts cannot preserve OpenType features or rich-text spans.
            // Outline styled runs with their selected font so advances and glyphs stay in sync.
            let spans: Vec<vb_render::text::StyleSpan> = label
                .segments
                .iter()
                .map(|segment| vb_render::text::StyleSpan {
                    start: segment.start,
                    end: segment.end,
                    color: segment.color,
                    bold: segment.bold,
                    italic: segment.italic,
                    font_size: segment.font_size,
                    font_family: segment.font_family.clone(),
                })
                .collect();
            vb_render::text::for_each_styled_line_with_keep_all_and_features(
                &label.text,
                &label.font_family,
                label.font_size as f32,
                label.weight,
                max_w,
                ls,
                &spans,
                label.word_break_keep_all,
                label.line_break,
                label.text_features,
                |vi, parts| {
                    let y = y + vi as f64 * line_h;
                    for part in parts {
                        let segment = part.seg.and_then(|index| label.segments.get(index));
                        let color = segment
                            .and_then(|segment| segment.color)
                            .unwrap_or(label.color);
                        let italic = segment.and_then(|segment| segment.italic).unwrap_or(false);
                        s.push_str(&format!(
                            "{} {} {} setrgbcolor\n",
                            fnum(color[0] as f64),
                            fnum(color[1] as f64),
                            fnum(color[2] as f64)
                        ));
                        outline_text_ps(
                            s,
                            &part.text,
                            &part.font_family,
                            part.font_size as f64,
                            part.weight,
                            italic,
                            label.text_features,
                            x + part.x,
                            y,
                            h,
                            page_h,
                            ls as f64,
                        );
                    }
                },
            );
        } else {
            let font = if label.weight >= 600 {
                "Helvetica-Bold"
            } else {
                "Helvetica"
            };
            vb_render::text::for_each_visual_line_with_keep_all_and_features(
                &label.text,
                &label.font_family,
                label.font_size as f32,
                label.weight,
                max_w,
                ls,
                label.word_break_keep_all,
                label.line_break,
                label.text_features,
                |vi, hard, run, line, byte_base| {
                    s.push_str(&format!(
                        "/{font} findfont {} scalefont setfont\n",
                        fnum(label.font_size)
                    ));
                    let baseline = page_h - (y + run.ascent as f64 + vi as f64 * line_h);
                    let seg_ranges: Vec<(usize, usize)> =
                        label.segments.iter().map(|sg| (sg.start, sg.end)).collect();
                    let parts = vb_render::text::split_line_segments(
                        hard,
                        line,
                        run,
                        byte_base,
                        &seg_ranges,
                        ls,
                    );
                    for part in parts {
                        let color = part
                            .seg
                            .and_then(|i| label.segments.get(i))
                            .and_then(|sg| sg.color)
                            .unwrap_or(label.color);
                        s.push_str(&format!(
                            "{} {} {} setrgbcolor\n",
                            fnum(color[0] as f64),
                            fnum(color[1] as f64),
                            fnum(color[2] as f64)
                        ));
                        s.push_str(&format!("{} {} moveto\n", fnum(x + part.x), fnum(baseline)));
                        let text = escape_pdf_string(&winansi_escaped(part.text));
                        if ls == 0.0 {
                            s.push_str(&format!("({text}) show\n"));
                        } else {
                            s.push_str(&format!("{} 0 ({text}) ashow\n", fnum(ls as f64)));
                        }
                    }
                },
            );
        }
    }
    if item.kind == DrawKind::Image {
        s.push_str("0.8 0.8 0.8 setrgbcolor 0.6 setlinewidth newpath\n");
        s.push_str(&format!(
            "{} {} moveto {} 0 rlineto 0 {} rlineto {} 0 rlineto closepath stroke\n",
            fnum(x),
            fnum(py),
            fnum(w),
            fnum(h),
            fnum(-w)
        ));
    }
    s.push_str("grestore\n");
}

fn ps_path(s: &mut String, item: &DrawItem, x: f64, py: f64, w: f64, h: f64) {
    s.push_str("newpath\n");
    if item.ellipse {
        ellipse_path(s, x, py, w, h);
    } else if item.radii.iter().any(|r| *r > 0.0) {
        let r = item.radii[0].clamp(0.0, w.min(h) / 2.0);
        let k = 0.5523;
        // 圆角矩形:moveto/lineto/curveto(每 curveto 恰 6 坐标)
        s.push_str(&format!(
            "{} {} moveto {} {} lineto {} {} {} {} {} {} curveto {} {} lineto {} {} {} {} {} {} curveto {} {} lineto {} {} {} {} {} {} curveto {} {} lineto {} {} {} {} {} {} curveto closepath\n",
            fnum(x + r), fnum(py),
            fnum(x + w - r), fnum(py),
            fnum(x + w - r + k * r), fnum(py), fnum(x + w), fnum(py + r - k * r), fnum(x + w), fnum(py + r),
            fnum(x + w), fnum(py + h - r),
            fnum(x + w), fnum(py + h - r + k * r), fnum(x + w - r + k * r), fnum(py + h), fnum(x + w - r), fnum(py + h),
            fnum(x + r), fnum(py + h),
            fnum(x + r - k * r), fnum(py + h), fnum(x), fnum(py + h - r + k * r), fnum(x), fnum(py + h - r),
            fnum(x), fnum(py + r),
            fnum(x), fnum(py + r - k * r), fnum(x + r - k * r), fnum(py), fnum(x + r), fnum(py)
        ));
    } else {
        s.push_str(&format!(
            "{} {} moveto {} 0 rlineto 0 {} rlineto {} 0 rlineto closepath\n",
            fnum(x),
            fnum(py),
            fnum(w),
            fnum(h),
            fnum(-w)
        ));
    }
}

fn ellipse_path(s: &mut String, x: f64, py: f64, w: f64, h: f64) {
    let k = 0.5523;
    let (cx, cy) = (x + w / 2.0, py + h / 2.0);
    let (rx, ry) = (w / 2.0, h / 2.0);
    s.push_str(&format!(
        "{} {} moveto {} {} {} {} {} {} curveto {} {} {} {} {} {} curveto {} {} {} {} {} {} curveto {} {} {} {} {} {} curveto closepath\n",
        fnum(cx + rx), fnum(cy),
        fnum(cx + rx), fnum(cy + k * ry), fnum(cx + k * rx), fnum(cy + ry), fnum(cx), fnum(cy + ry),
        fnum(cx - k * rx), fnum(cy + ry), fnum(cx - rx), fnum(cy + k * ry), fnum(cx - rx), fnum(cy),
        fnum(cx - rx), fnum(cy - k * ry), fnum(cx - k * rx), fnum(cy - ry), fnum(cx), fnum(cy - ry),
        fnum(cx + k * rx), fnum(cy - ry), fnum(cx + rx), fnum(cy - k * ry), fnum(cx + rx), fnum(cy)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabular_latin_text_uses_feature_shaped_outlines() {
        vb_render::text::register_font_bytes(
            "Vellum Feature Test Inter",
            400,
            include_bytes!("../../../assets/fonts/Inter-Regular.otf").to_vec(),
        );
        let item = DrawItem {
            sid: "feature-test".into(),
            rect: [0.0, 0.0, 100.0, 40.0],
            ellipse: false,
            radii: [0.0; 4],
            fill: None,
            border: None,
            opacity: 1.0,
            layer: 0,
            kind: DrawKind::Text,
            label: Some(vb_render::encode::TextHint {
                text: "10".into(),
                font_size: 32.0,
                color: [0.0, 0.0, 0.0, 1.0],
                weight_bold: false,
                weight: 400,
                font_family: "Vellum Feature Test Inter".into(),
                line_height: 0.0,
                letter_spacing: 0.0,
                word_break_keep_all: false,
                line_break: vb_render::text::LineBreakMode::Normal,
                text_features: vb_render::text::TextFeatures {
                    tabular_nums: true,
                    proportional_width: false,
                },
                text_shadows: Vec::new(),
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
        };
        let mut ps = String::new();
        draw_item_ps(&mut ps, &item, 200.0);
        assert!(ps.contains("fill\ngrestore\n"));
        assert!(!ps.contains("findfont"));
        assert!(!ps.contains("(10) show"));
    }

    fn render_ascii_text(family: &str, segments: Vec<vb_render::encode::TextSpanHint>) -> String {
        let item = DrawItem {
            sid: "rich-text-test".into(),
            rect: [0.0, 0.0, 120.0, 40.0],
            ellipse: false,
            radii: [0.0; 4],
            fill: None,
            border: None,
            opacity: 1.0,
            layer: 0,
            kind: DrawKind::Text,
            label: Some(vb_render::encode::TextHint {
                text: "A".into(),
                font_size: 20.0,
                color: [0.1, 0.2, 0.3, 1.0],
                weight_bold: false,
                weight: 400,
                font_family: family.into(),
                line_height: 0.0,
                letter_spacing: 0.0,
                word_break_keep_all: false,
                line_break: vb_render::text::LineBreakMode::Normal,
                text_features: vb_render::text::TextFeatures::default(),
                text_shadows: Vec::new(),
                segments,
            }),
            src: None,
            rot: 0.0,
            path: None,
            image: None,
            clip: None,
            overflow_clip: None,
            filter: None,
            fx: None,
        };
        let mut ps = String::new();
        draw_item_ps(&mut ps, &item, 200.0);
        ps
    }

    #[test]
    fn styled_ascii_text_preserves_color_weight_size_family_and_italic() {
        const FAMILY: &str = "Vellum PS Rich Fixture";
        const ALTERNATE: &str = "Vellum PS Alternate Fixture";
        vb_render::text::register_font_bytes(
            FAMILY,
            400,
            include_bytes!("../../../assets/fonts/Inter-Regular.otf").to_vec(),
        );
        vb_render::text::register_font_bytes(
            FAMILY,
            700,
            include_bytes!("../../../assets/fonts/Inter-SemiBold.otf").to_vec(),
        );
        vb_render::text::register_font_bytes_with_style(
            FAMILY,
            400,
            true,
            include_bytes!("../../../assets/fonts/Inter-Medium.otf").to_vec(),
        );
        vb_render::text::register_font_bytes(
            ALTERNATE,
            400,
            include_bytes!("../../../assets/fonts/MiSans-Regular.ttf").to_vec(),
        );

        let base = vb_render::encode::TextSpanHint {
            start: 0,
            end: 1,
            color: Some([0.1, 0.2, 0.3, 1.0]),
            bold: Some(false),
            italic: Some(false),
            font_size: Some(20.0),
            font_family: FAMILY.into(),
        };
        let baseline = render_ascii_text(FAMILY, vec![base.clone()]);
        assert!(!baseline.contains("findfont"));
        assert!(!baseline.contains("(A) show"));

        let plain = render_ascii_text(FAMILY, Vec::new());
        assert!(
            plain.contains("(A) show"),
            "unstyled ASCII keeps the text path"
        );

        let mut color = base.clone();
        color.color = Some([0.9, 0.1, 0.2, 1.0]);
        let color_ps = render_ascii_text(FAMILY, vec![color]);
        assert!(color_ps.contains("0.9 0.1 0.2 setrgbcolor"));
        assert_ne!(
            color_ps, baseline,
            "segment color must reach PostScript output"
        );

        let mut bold = base.clone();
        bold.bold = Some(true);
        assert_ne!(
            render_ascii_text(FAMILY, vec![bold]),
            baseline,
            "bold must select its face"
        );

        let mut size = base.clone();
        size.font_size = Some(29.0);
        assert_ne!(
            render_ascii_text(FAMILY, vec![size]),
            baseline,
            "font size must scale outlines"
        );

        let mut font = base.clone();
        font.font_family = ALTERNATE.into();
        assert_ne!(
            render_ascii_text(FAMILY, vec![font]),
            baseline,
            "font family must select its face"
        );

        let mut italic = base;
        italic.italic = Some(true);
        assert_ne!(
            render_ascii_text(FAMILY, vec![italic]),
            baseline,
            "italic must select its face"
        );
    }
}
