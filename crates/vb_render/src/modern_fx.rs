//! 现代 CSS 视觉工艺的数据结构与解析器（Kiln 纯 Rust 自研车道全覆盖）：
//! - `box-shadow`（外投影 / 内阴影 `inset` / 扩展半径 / 模糊）
//! - `mask-image` / `-webkit-mask-image` / `mask-composite`（线性/重复/径向渐变蒙版）
//! - `mix-blend-mode`（16 种 CSS 混合模式）
//! - CSS 3D 透视变换（`perspective` + `rotateX/Y/Z` + `translate3d` → 3×3 投影单应矩阵）
//! - `-webkit-text-stroke` + `paint-order: stroke fill`
//! - `clip-path: path(...)` / `shape(...)`
//! - `conic-gradient(...)` / `repeating-linear-gradient(...)` / `in oklch` 色标插值
//! - `backdrop-filter` / `corner-shape: squircle` / `background-clip: text` / `text-box: trim-both`

use crate::encode::{parse_color_rgba_resolved, FilterDef, GradientStop};
use vb_common::geom::{BezPath, Point};
use vb_css::split_top_level;
use vb_doc::model::Document;

#[derive(Debug, Clone)]
pub struct BoxShadow {
    pub x: f64,
    pub y: f64,
    pub blur: f64,
    pub spread: f64,
    pub color: [f32; 4],
    pub inset: bool,
}

#[derive(Debug, Clone)]
pub struct DropShadow {
    pub x: f64,
    pub y: f64,
    pub blur: f64,
    pub color: [f32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaskComposite {
    #[default]
    Add,
    Subtract,
    Intersect,
    Exclude,
}

#[derive(Debug, Clone)]
pub enum MaskLayer {
    LinearGradient {
        angle_css: f64,
        /// 色标（pos 为 0..=1，或者 repeating 时为 0..=1 相对 period_px 的占比）
        stops: Vec<GradientStop>,
        repeating: bool,
        /// repeating 周期长度（px），None 表示按梯度总长重复
        period_px: Option<f64>,
    },
    RadialGradient {
        cx: f32,
        cy: f32,
        stops: Vec<GradientStop>,
        repeating: bool,
        period_px: Option<f64>,
    },
}

#[derive(Debug, Clone)]
pub struct MaskDef {
    pub layers: Vec<MaskLayer>,
    pub composite: MaskComposite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    pub fn to_skia(self) -> tiny_skia::BlendMode {
        match self {
            BlendMode::Normal => tiny_skia::BlendMode::SourceOver,
            BlendMode::Multiply => tiny_skia::BlendMode::Multiply,
            BlendMode::Screen => tiny_skia::BlendMode::Screen,
            BlendMode::Overlay => tiny_skia::BlendMode::Overlay,
            BlendMode::Darken => tiny_skia::BlendMode::Darken,
            BlendMode::Lighten => tiny_skia::BlendMode::Lighten,
            BlendMode::ColorDodge => tiny_skia::BlendMode::ColorDodge,
            BlendMode::ColorBurn => tiny_skia::BlendMode::ColorBurn,
            BlendMode::HardLight => tiny_skia::BlendMode::HardLight,
            BlendMode::SoftLight => tiny_skia::BlendMode::SoftLight,
            BlendMode::Difference => tiny_skia::BlendMode::Difference,
            BlendMode::Exclusion => tiny_skia::BlendMode::Exclusion,
            BlendMode::Hue => tiny_skia::BlendMode::Hue,
            BlendMode::Saturation => tiny_skia::BlendMode::Saturation,
            BlendMode::Color => tiny_skia::BlendMode::Color,
            BlendMode::Luminosity => tiny_skia::BlendMode::Luminosity,
        }
    }
}

/// 2D 投影单应矩阵（行主序 3×3），将元素局部坐标 `(lx, ly, 1)` 映射到画板坐标 `(x'/w', y'/w')`。
#[derive(Debug, Clone, Copy)]
pub struct Transform3d {
    pub m: [f64; 9],
}

impl Transform3d {
    pub fn project(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let w = self.m[6] * x + self.m[7] * y + self.m[8];
        if w.abs() < 1e-6 {
            return None;
        }
        let px = (self.m[0] * x + self.m[1] * y + self.m[2]) / w;
        let py = (self.m[3] * x + self.m[4] * y + self.m[5]) / w;
        Some((px, py))
    }

    pub fn inverse(&self) -> Option<Self> {
        let m = self.m;
        let c00 = m[4] * m[8] - m[5] * m[7];
        let c01 = -(m[3] * m[8] - m[5] * m[6]);
        let c02 = m[3] * m[7] - m[4] * m[6];
        let c10 = -(m[1] * m[8] - m[2] * m[7]);
        let c11 = m[0] * m[8] - m[2] * m[6];
        let c12 = -(m[0] * m[7] - m[1] * m[6]);
        let c20 = m[1] * m[5] - m[2] * m[4];
        let c21 = -(m[0] * m[5] - m[2] * m[3]);
        let c22 = m[0] * m[4] - m[1] * m[3];
        let det = m[0] * c00 + m[1] * c01 + m[2] * c02;
        if det.abs() < 1e-9 {
            return None;
        }
        let inv = 1.0 / det;
        Some(Self {
            m: [
                c00 * inv,
                c10 * inv,
                c20 * inv,
                c01 * inv,
                c11 * inv,
                c21 * inv,
                c02 * inv,
                c12 * inv,
                c22 * inv,
            ],
        })
    }
}

#[derive(Debug, Clone)]
pub struct TextStroke {
    pub width: f64,
    pub color: [f32; 4],
    pub stroke_first: bool,
}

/// 节点级现代 CSS 效果集合（挂载在 `DrawItem::fx` 上，零效果节点为 `None`）。
#[derive(Debug, Clone, Default)]
pub struct ItemFx {
    pub backdrop_filter: Option<FilterDef>,
    pub mask: Option<MaskDef>,
    pub box_shadows: Vec<BoxShadow>,
    pub blend_mode: BlendMode,
    pub transform_3d: Option<Transform3d>,
    pub squircle: bool,
    pub background_clip_text: bool,
    pub text_stroke: Option<TextStroke>,
    pub text_box_trim: bool,
}

impl ItemFx {
    pub fn is_empty(&self) -> bool {
        self.backdrop_filter.is_none()
            && self.mask.is_none()
            && self.box_shadows.is_empty()
            && self.blend_mode == BlendMode::Normal
            && self.transform_3d.is_none()
            && !self.squircle
            && !self.background_clip_text
            && self.text_stroke.is_none()
            && !self.text_box_trim
    }
}

fn split_ws_top(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start: Option<usize> = None;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => {
                if start.is_none() {
                    start = Some(i);
                }
                depth += 1;
            }
            ')' => depth = depth.saturating_sub(1),
            c if c.is_whitespace() && depth == 0 => {
                if let Some(st) = start.take() {
                    out.push(&s[st..i]);
                }
            }
            _ => {
                if start.is_none() {
                    start = Some(i);
                }
            }
        }
    }
    if let Some(st) = start {
        out.push(&s[st..]);
    }
    out
}

pub fn parse_blend_mode(v: &str) -> BlendMode {
    match v.trim().to_ascii_lowercase().as_str() {
        "multiply" => BlendMode::Multiply,
        "screen" => BlendMode::Screen,
        "overlay" => BlendMode::Overlay,
        "darken" => BlendMode::Darken,
        "lighten" => BlendMode::Lighten,
        "color-dodge" => BlendMode::ColorDodge,
        "color-burn" => BlendMode::ColorBurn,
        "hard-light" => BlendMode::HardLight,
        "soft-light" => BlendMode::SoftLight,
        "difference" => BlendMode::Difference,
        "exclusion" => BlendMode::Exclusion,
        "hue" => BlendMode::Hue,
        "saturation" => BlendMode::Saturation,
        "color" => BlendMode::Color,
        "luminosity" => BlendMode::Luminosity,
        _ => BlendMode::Normal,
    }
}

pub fn parse_box_shadows(doc: &Document, value: &str) -> Vec<BoxShadow> {
    let t = value.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    let mut out = Vec::new();
    for layer in split_top_level(t, ',') {
        let toks = split_ws_top(layer.trim());
        if toks.is_empty() {
            continue;
        }
        let mut inset = false;
        let mut lengths = Vec::new();
        let mut color = None;
        for tok in toks {
            if tok.eq_ignore_ascii_case("inset") {
                inset = true;
            } else if let Some(v) = vb_common::units::parse_px(tok) {
                lengths.push(v);
            } else if color.is_none() {
                if let Some(c) = parse_color_rgba_resolved(doc, tok) {
                    color = Some(c);
                }
            }
        }
        if lengths.len() >= 2 {
            out.push(BoxShadow {
                x: lengths[0],
                y: lengths[1],
                blur: lengths.get(2).copied().unwrap_or(0.0).max(0.0),
                spread: lengths.get(3).copied().unwrap_or(0.0),
                color: color.unwrap_or([0.0, 0.0, 0.0, 0.25]),
                inset,
            });
        }
    }
    out
}

pub fn parse_text_stroke(
    doc: &Document,
    shorthand: Option<&str>,
    width_prop: Option<&str>,
    color_prop: Option<&str>,
    paint_order: Option<&str>,
    fallback_color: [f32; 4],
) -> Option<TextStroke> {
    let mut width = 0.0f64;
    let mut color = fallback_color;
    if let Some(s) = shorthand {
        for tok in split_ws_top(s.trim()) {
            if let Some(w) = vb_common::units::parse_px(tok) {
                width = w;
            } else if let Some(c) = parse_color_rgba_resolved(doc, tok) {
                color = c;
            }
        }
    }
    if let Some(w) = width_prop.and_then(|s| vb_common::units::parse_px(s.trim())) {
        width = w;
    }
    if let Some(c) = color_prop.and_then(|s| parse_color_rgba_resolved(doc, s.trim())) {
        color = c;
    }
    if width <= 0.0 || color[3] <= 0.0 {
        return None;
    }
    let stroke_first = paint_order
        .map(|p| {
            let toks: Vec<&str> = p.split_whitespace().collect();
            toks.first()
                .is_some_and(|t| t.eq_ignore_ascii_case("stroke"))
        })
        .unwrap_or(false);
    Some(TextStroke {
        width,
        color,
        stroke_first,
    })
}

/// 在 OKLCH 空间对色标做细粒度重采样（避免 `linear-gradient(in oklch ...)` 出现灰色死区）。
pub fn resample_stops_oklch(stops: &[GradientStop]) -> Vec<GradientStop> {
    if stops.len() < 2 {
        return stops.to_vec();
    }
    let mut out = Vec::new();
    let steps = 8usize;
    for pair in stops.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        for k in 0..steps {
            let t = k as f64 / steps as f64;
            let pos = a.pos + (b.pos - a.pos) * t as f32;
            let color = vb_common::color::interpolate_oklch(a.color, b.color, t);
            out.push(GradientStop { pos, color });
        }
    }
    if let Some(last) = stops.last() {
        out.push(last.clone());
    }
    out
}

fn parse_angle_deg(tok: &str) -> Option<f64> {
    let t = tok.trim().to_ascii_lowercase();
    if let Some(v) = t.strip_suffix("deg") {
        return v.trim().parse().ok();
    }
    if let Some(v) = t.strip_suffix("turn") {
        return v.trim().parse::<f64>().ok().map(|d| d * 360.0);
    }
    if let Some(v) = t.strip_suffix("rad") {
        return v.trim().parse::<f64>().ok().map(|d| d.to_degrees());
    }
    if let Some(v) = t.strip_suffix("grad") {
        return v.trim().parse::<f64>().ok().map(|d| d * 0.9);
    }
    None
}

fn parse_pct_or_px(tok: &str, base: f64) -> Option<f64> {
    let t = tok.trim();
    if let Some(p) = t.strip_suffix('%') {
        return p.trim().parse::<f64>().ok().map(|v| v / 100.0 * base);
    }
    vb_common::units::parse_px(t)
}

/// 解析 `conic-gradient([from <angle>] [at <x> <y>], stops...)`。
pub fn parse_conic_gradient(
    doc: &Document,
    value: &str,
) -> Option<(f64, f32, f32, Vec<GradientStop>)> {
    let trimmed = value.trim();
    let inner = trimmed.strip_prefix("conic-gradient(")?.strip_suffix(')')?;
    let parts = split_top_level(inner, ',');
    let mut from_deg = 0.0f64;
    let mut cx = 0.5f32;
    let mut cy = 0.5f32;
    let mut use_oklch = false;
    let mut start_idx = 0usize;

    if let Some(first) = parts.first() {
        let fl = first.trim().to_ascii_lowercase();
        if fl.starts_with("from ") || fl.starts_with("at ") || fl.contains("in oklch") {
            start_idx = 1;
            if fl.contains("in oklch") || fl.contains("in oklab") {
                use_oklch = true;
            }
            let toks = split_ws_top(first.trim());
            let mut i = 0;
            while i < toks.len() {
                if toks[i].eq_ignore_ascii_case("from") && i + 1 < toks.len() {
                    if let Some(d) = parse_angle_deg(toks[i + 1]) {
                        from_deg = d;
                    }
                    i += 2;
                    continue;
                }
                if toks[i].eq_ignore_ascii_case("at") {
                    if let Some(tx) = toks.get(i + 1) {
                        cx = parse_pos_frac(tx).unwrap_or(0.5);
                    }
                    if let Some(ty) = toks.get(i + 2) {
                        cy = parse_pos_frac(ty).unwrap_or(0.5);
                    }
                    break;
                }
                i += 1;
            }
        }
    }

    let raw_stops = &parts[start_idx..];
    let mut stops = Vec::new();
    let n = raw_stops.len().max(1);
    for (idx, s) in raw_stops.iter().enumerate() {
        let toks = split_ws_top(s.trim());
        let Some(color_tok) = toks.first() else {
            continue;
        };
        let Some(color) = parse_color_rgba_resolved(doc, color_tok) else {
            continue;
        };
        let default_pos = if n <= 1 {
            0.0
        } else {
            idx as f32 / (n - 1) as f32
        };
        if toks.len() >= 3 {
            if let (Some(p1), Some(p2)) =
                (parse_conic_stop_pos(toks[1]), parse_conic_stop_pos(toks[2]))
            {
                stops.push(GradientStop { pos: p1, color });
                stops.push(GradientStop { pos: p2, color });
                continue;
            }
        }
        let pos = toks
            .get(1)
            .and_then(|p| parse_conic_stop_pos(p))
            .unwrap_or(default_pos);
        stops.push(GradientStop { pos, color });
    }
    if stops.len() < 2 {
        return None;
    }
    if use_oklch {
        stops = resample_stops_oklch(&stops);
    }
    Some((from_deg, cx, cy, stops))
}

fn parse_pos_frac(tok: &str) -> Option<f32> {
    match tok.trim().to_ascii_lowercase().as_str() {
        "left" | "top" => Some(0.0),
        "center" => Some(0.5),
        "right" | "bottom" => Some(1.0),
        s => s
            .strip_suffix('%')
            .and_then(|v| v.trim().parse::<f32>().ok())
            .map(|v| (v / 100.0).clamp(0.0, 1.0)),
    }
}

fn parse_conic_stop_pos(tok: &str) -> Option<f32> {
    if let Some(d) = parse_angle_deg(tok) {
        return Some((d / 360.0) as f32);
    }
    if let Some(p) = tok.trim().strip_suffix('%') {
        return p.trim().parse::<f32>().ok().map(|v| v / 100.0);
    }
    tok.trim().parse::<f32>().ok()
}

/// 单层 mask 解析失败记录(向上游告警,不再静默跳过)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskLayerDrop {
    pub layer: String,
    pub reason: String,
}

/// 解析 `mask-image` 并回传被丢弃的层(供上游记录降级告警)。
pub fn parse_mask_detailed(
    doc: &Document,
    mask_val: &str,
    composite_val: Option<&str>,
    w: f64,
    h: f64,
) -> (Option<MaskDef>, Vec<MaskLayerDrop>) {
    let t = mask_val.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        return (None, Vec::new());
    }
    let composite = match composite_val
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("subtract" | "source-out") => MaskComposite::Subtract,
        Some("intersect" | "source-in") => MaskComposite::Intersect,
        Some("exclude" | "xor") => MaskComposite::Exclude,
        _ => MaskComposite::Add,
    };
    let mut layers = Vec::new();
    let mut dropped = Vec::new();
    for part in split_top_level(t, ',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some(layer) = parse_mask_layer(doc, p, w, h) {
            layers.push(layer);
        } else {
            let short: String = p.chars().take(96).collect();
            dropped.push(MaskLayerDrop {
                layer: short,
                reason: "仅支持 linear-gradient/radial-gradient mask 层".into(),
            });
        }
    }
    if layers.is_empty() {
        return (None, dropped);
    }
    (Some(MaskDef { layers, composite }), dropped)
}

/// 解析 `mask-image` / `-webkit-mask-image` / `mask` + `mask-composite`。
pub fn parse_mask(
    doc: &Document,
    mask_val: &str,
    composite_val: Option<&str>,
    w: f64,
    h: f64,
) -> Option<MaskDef> {
    parse_mask_detailed(doc, mask_val, composite_val, w, h).0
}

fn parse_mask_layer(doc: &Document, raw: &str, w: f64, h: f64) -> Option<MaskLayer> {
    let lower = raw.to_ascii_lowercase();
    let (repeating, is_radial, inner) = if let Some(s) = lower
        .strip_prefix("repeating-linear-gradient(")
        .and_then(|_| raw.find('(').map(|idx| &raw[idx + 1..]))
        .and_then(|s| s.strip_suffix(')'))
    {
        (true, false, s)
    } else if let Some(s) = lower
        .strip_prefix("linear-gradient(")
        .and_then(|_| raw.find('(').map(|idx| &raw[idx + 1..]))
        .and_then(|s| s.strip_suffix(')'))
    {
        (false, false, s)
    } else if let Some(s) = lower
        .strip_prefix("repeating-radial-gradient(")
        .and_then(|_| raw.find('(').map(|idx| &raw[idx + 1..]))
        .and_then(|s| s.strip_suffix(')'))
    {
        (true, true, s)
    } else {
        let s = lower
            .strip_prefix("radial-gradient(")
            .and_then(|_| raw.find('(').map(|idx| &raw[idx + 1..]))
            .and_then(|s| s.strip_suffix(')'))?;
        (false, true, s)
    };

    let parts = split_top_level(inner, ',');
    if parts.is_empty() {
        return None;
    }
    let mut angle_css = 180.0f64;
    let mut cx = 0.5f32;
    let mut cy = 0.5f32;
    let mut stop_start = 0usize;

    if !is_radial {
        let first = parts[0].trim();
        if let Some(d) = parse_angle_deg(first) {
            angle_css = d;
            stop_start = 1;
        } else if let Some(kw) = first.to_ascii_lowercase().strip_prefix("to ") {
            let slope = (h.max(1e-6) / w.max(1e-6)).atan().to_degrees();
            angle_css = match kw.trim() {
                "top" => 0.0,
                "right" => 90.0,
                "bottom" => 180.0,
                "left" => 270.0,
                "top right" | "right top" => slope,
                "bottom right" | "right bottom" => 180.0 - slope,
                "bottom left" | "left bottom" => 180.0 + slope,
                "top left" | "left top" => 360.0 - slope,
                _ => 180.0,
            };
            stop_start = 1;
        }
    } else {
        let first = parts[0].trim().to_ascii_lowercase();
        if first.contains("circle") || first.contains("ellipse") || first.contains("at ") {
            stop_start = 1;
            if let Some((_, at)) = first.split_once("at ") {
                let toks: Vec<&str> = at.split_whitespace().collect();
                if let Some(tx) = toks.first() {
                    cx = parse_pos_frac(tx).unwrap_or(0.5);
                }
                if let Some(ty) = toks.get(1) {
                    cy = parse_pos_frac(ty).unwrap_or(0.5);
                }
            }
        }
    }

    let rad = angle_css.to_radians();
    let grad_len = (w * rad.sin().abs() + h * rad.cos().abs()).max(1.0);
    let raw_stops = &parts[stop_start..];
    // 收集原始色标（支持双位置语法如 `#000 0 12px` 与 px 单位）
    let mut px_stops: Vec<(Option<f64>, [f32; 4])> = Vec::new();
    let mut any_px = false;
    for s in raw_stops {
        let toks = split_ws_top(s.trim());
        let Some(color_tok) = toks.first() else {
            continue;
        };
        let Some(color) = parse_color_rgba_resolved(doc, color_tok) else {
            continue;
        };
        if toks.len() == 1 {
            px_stops.push((None, color));
        } else {
            for pos_tok in &toks[1..] {
                if pos_tok.ends_with("px") || *pos_tok == "0" {
                    if let Some(v) = vb_common::units::parse_px(pos_tok) {
                        if pos_tok.ends_with("px") {
                            any_px = true;
                        }
                        px_stops.push((Some(v), color));
                    }
                } else if let Some(p) = pos_tok.strip_suffix('%') {
                    if let Ok(v) = p.trim().parse::<f64>() {
                        px_stops.push((Some(v / 100.0 * grad_len), color));
                    }
                }
            }
        }
    }
    if px_stops.len() < 2 {
        return None;
    }
    let last_px = px_stops
        .last()
        .and_then(|(p, _)| *p)
        .unwrap_or(grad_len)
        .max(1e-3);
    let period_px = if repeating && any_px {
        Some(last_px)
    } else {
        None
    };
    let denom = period_px.unwrap_or(grad_len).max(1e-3);
    let n = px_stops.len();
    let stops: Vec<GradientStop> = px_stops
        .into_iter()
        .enumerate()
        .map(|(i, (p, color))| {
            let pos = p
                .map(|v| (v / denom).clamp(0.0, 1.0) as f32)
                .unwrap_or(if n <= 1 {
                    0.0
                } else {
                    i as f32 / (n - 1) as f32
                });
            GradientStop { pos, color }
        })
        .collect();

    if is_radial {
        Some(MaskLayer::RadialGradient {
            cx,
            cy,
            stops,
            repeating,
            period_px,
        })
    } else {
        Some(MaskLayer::LinearGradient {
            angle_css,
            stops,
            repeating,
            period_px,
        })
    }
}

/// 解析扩展 `clip-path`: `path("M ...")` 和 CSS `shape(from x y, line to x y, curve to x y with cx cy, close)`。
pub fn parse_clip_path_extended(v: &str, w: f64, h: f64) -> Option<BezPath> {
    let t = v.trim();
    if let Some(inner) = t.strip_prefix("path(").and_then(|s| s.strip_suffix(')')) {
        let d = inner.trim().trim_matches(['"', '\'']);
        return BezPath::from_svg(d).ok();
    }
    if let Some(inner) = t.strip_prefix("shape(").and_then(|s| s.strip_suffix(')')) {
        return parse_css_shape(inner, w, h);
    }
    None
}

fn parse_css_shape(inner: &str, w: f64, h: f64) -> Option<BezPath> {
    let segs = split_top_level(inner, ',');
    let mut path = BezPath::new();
    let mut cur = Point::ZERO;
    let mut started = false;
    for seg in segs {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        if toks.is_empty() {
            continue;
        }
        let cmd = toks[0].to_ascii_lowercase();
        match cmd.as_str() {
            "from" => {
                if toks.len() >= 3 {
                    let x = parse_pct_or_px(toks[1], w)?;
                    let y = parse_pct_or_px(toks[2], h)?;
                    cur = Point::new(x, y);
                    path.move_to(cur);
                    started = true;
                }
            }
            "move" if toks.len() >= 4 => {
                let rel = toks[1].eq_ignore_ascii_case("by");
                let dx = parse_pct_or_px(toks[2], w)?;
                let dy = parse_pct_or_px(toks[3], h)?;
                cur = if rel {
                    Point::new(cur.x + dx, cur.y + dy)
                } else {
                    Point::new(dx, dy)
                };
                path.move_to(cur);
                started = true;
            }
            "line" if toks.len() >= 4 => {
                let rel = toks[1].eq_ignore_ascii_case("by");
                let dx = parse_pct_or_px(toks[2], w)?;
                let dy = parse_pct_or_px(toks[3], h)?;
                cur = if rel {
                    Point::new(cur.x + dx, cur.y + dy)
                } else {
                    Point::new(dx, dy)
                };
                path.line_to(cur);
            }
            "hline" if toks.len() >= 3 => {
                let rel = toks[1].eq_ignore_ascii_case("by");
                let dx = parse_pct_or_px(toks[2], w)?;
                cur = Point::new(if rel { cur.x + dx } else { dx }, cur.y);
                path.line_to(cur);
            }
            "vline" if toks.len() >= 3 => {
                let rel = toks[1].eq_ignore_ascii_case("by");
                let dy = parse_pct_or_px(toks[2], h)?;
                cur = Point::new(cur.x, if rel { cur.y + dy } else { dy });
                path.line_to(cur);
            }
            "curve" if toks.len() >= 7 => {
                let rel = toks[1].eq_ignore_ascii_case("by");
                let ex = parse_pct_or_px(toks[2], w)?;
                let ey = parse_pct_or_px(toks[3], h)?;
                let end = if rel {
                    Point::new(cur.x + ex, cur.y + ey)
                } else {
                    Point::new(ex, ey)
                };
                // `with cx1 cy1 [/ cx2 cy2]`
                if let Some(wi) = toks.iter().position(|t| t.eq_ignore_ascii_case("with")) {
                    let rest = &toks[wi + 1..];
                    if let Some(slash) = rest.iter().position(|&t| t == "/") {
                        if slash >= 2 && rest.len() >= slash + 3 {
                            let c1x = parse_pct_or_px(rest[0], w)?;
                            let c1y = parse_pct_or_px(rest[1], h)?;
                            let c2x = parse_pct_or_px(rest[slash + 1], w)?;
                            let c2y = parse_pct_or_px(rest[slash + 2], h)?;
                            let p1 = if rel {
                                Point::new(cur.x + c1x, cur.y + c1y)
                            } else {
                                Point::new(c1x, c1y)
                            };
                            let p2 = if rel {
                                Point::new(cur.x + c2x, cur.y + c2y)
                            } else {
                                Point::new(c2x, c2y)
                            };
                            path.curve_to(p1, p2, end);
                        }
                    } else if rest.len() >= 2 {
                        let cx = parse_pct_or_px(rest[0], w)?;
                        let cy = parse_pct_or_px(rest[1], h)?;
                        let cp = if rel {
                            Point::new(cur.x + cx, cur.y + cy)
                        } else {
                            Point::new(cx, cy)
                        };
                        path.quad_to(cp, end);
                    }
                    cur = end;
                }
            }
            "close" => path.close_path(),
            _ => {}
        }
    }
    if started {
        Some(path)
    } else {
        None
    }
}

/// 生成超椭圆（`corner-shape: squircle`）路径：用 Lamé 曲线近似（超椭圆幂次 n=4，工业设计连续曲率）。
pub fn squircle_path(x: f64, y: f64, w: f64, h: f64, radii: [f64; 4]) -> BezPath {
    let max_r = (w / 2.0).min(h / 2.0);
    let [tl, tr, br, bl] = radii.map(|r| r.clamp(0.0, max_r));
    let mut p = BezPath::new();
    // 拐角控制点系数 k=0.12（相比圆弧 0.448 更早切入直线，形成 iOS/工业设计 squircle 平滑曲率）
    let k = 0.12;
    p.move_to((x + tl, y));
    p.line_to((x + w - tr, y));
    if tr > 0.0 {
        p.curve_to((x + w - tr * k, y), (x + w, y + tr * k), (x + w, y + tr));
    }
    p.line_to((x + w, y + h - br));
    if br > 0.0 {
        p.curve_to(
            (x + w, y + h - br * k),
            (x + w - br * k, y + h),
            (x + w - br, y + h),
        );
    }
    p.line_to((x + bl, y + h));
    if bl > 0.0 {
        p.curve_to((x + bl * k, y + h), (x, y + h - bl * k), (x, y + h - bl));
    }
    p.line_to((x, y + tl));
    if tl > 0.0 {
        p.curve_to((x, y + tl * k), (x + tl * k, y), (x + tl, y));
    }
    p.close_path();
    p
}

// ───────────────────── 4×4 CSS 3D 变换矩阵 → 3×3 投影单应 ─────────────────────

type Mat4 = [f64; 16]; // 行主序 4×4

fn mat4_identity() -> Mat4 {
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn mat4_mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [0.0; 16];
    for r in 0..4 {
        for c in 0..4 {
            out[r * 4 + c] = a[r * 4] * b[c]
                + a[r * 4 + 1] * b[4 + c]
                + a[r * 4 + 2] * b[8 + c]
                + a[r * 4 + 3] * b[12 + c];
        }
    }
    out
}

fn mat4_translate(tx: f64, ty: f64, tz: f64) -> Mat4 {
    [
        1.0, 0.0, 0.0, tx, 0.0, 1.0, 0.0, ty, 0.0, 0.0, 1.0, tz, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn mat4_scale(sx: f64, sy: f64, sz: f64) -> Mat4 {
    [
        sx, 0.0, 0.0, 0.0, 0.0, sy, 0.0, 0.0, 0.0, 0.0, sz, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn mat4_perspective(d: f64) -> Mat4 {
    let inv = if d.abs() > 1e-3 { -1.0 / d } else { 0.0 };
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, inv, 1.0,
    ]
}

fn mat4_rot_x(deg: f64) -> Mat4 {
    let (s, c) = deg.to_radians().sin_cos();
    [
        1.0, 0.0, 0.0, 0.0, 0.0, c, -s, 0.0, 0.0, s, c, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn mat4_rot_y(deg: f64) -> Mat4 {
    let (s, c) = deg.to_radians().sin_cos();
    [
        c, 0.0, s, 0.0, 0.0, 1.0, 0.0, 0.0, -s, 0.0, c, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn mat4_rot_z(deg: f64) -> Mat4 {
    let (s, c) = deg.to_radians().sin_cos();
    [
        c, -s, 0.0, 0.0, s, c, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

fn mat4_skew(ax_deg: f64, ay_deg: f64) -> Mat4 {
    [
        1.0,
        ax_deg.to_radians().tan(),
        0.0,
        0.0,
        ay_deg.to_radians().tan(),
        1.0,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
    ]
}

/// 当节点存在 3D/透视/斜切/缩放变换时，计算局部坐标到画板坐标的 3×3 投影单应矩阵。
/// 纯 2D `rotate(deg)` 仍走既有轻量路径（返回 `None`）。
pub fn parse_transform_3d(
    transform: &str,
    parent_perspective: Option<f64>,
    origin: Option<&str>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> Option<Transform3d> {
    let t = transform.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        return None;
    }
    let tl = t.to_ascii_lowercase();
    let needs_3d = [
        "perspective(",
        "rotatex(",
        "rotatey(",
        "rotate3d(",
        "translatez(",
        "translate3d(",
        "scale3d(",
        "matrix3d(",
        "skew",
    ]
    .iter()
    .any(|k| tl.contains(k));
    if !needs_3d {
        return None;
    }

    let (ox, oy) = parse_origin(origin, w, h);
    let mut m = mat4_identity();
    if let Some(p) = parent_perspective.filter(|&d| d > 0.0) {
        m = mat4_mul(&m, &mat4_perspective(p));
    }

    let bytes = t.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
            let name = t[start..i].to_ascii_lowercase();
            if i < bytes.len() && bytes[i] == b'(' {
                let pstart = i + 1;
                let mut depth = 1usize;
                i += 1;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'(' {
                        depth += 1;
                    } else if bytes[i] == b')' {
                        depth -= 1;
                    }
                    i += 1;
                }
                let inner = &t[pstart..i.saturating_sub(1)];
                let args: Vec<&str> = inner.split(',').map(str::trim).collect();
                let step = match name.as_str() {
                    "perspective" => args
                        .first()
                        .and_then(|s| vb_common::units::parse_px(s))
                        .map(mat4_perspective),
                    "rotatex" => args
                        .first()
                        .and_then(|s| parse_angle_deg(s))
                        .map(mat4_rot_x),
                    "rotatey" => args
                        .first()
                        .and_then(|s| parse_angle_deg(s))
                        .map(mat4_rot_y),
                    "rotatez" | "rotate" => args
                        .first()
                        .and_then(|s| parse_angle_deg(s))
                        .map(mat4_rot_z),
                    "translatex" => args
                        .first()
                        .and_then(|s| parse_pct_or_px(s, w))
                        .map(|dx| mat4_translate(dx, 0.0, 0.0)),
                    "translatey" => args
                        .first()
                        .and_then(|s| parse_pct_or_px(s, h))
                        .map(|dy| mat4_translate(0.0, dy, 0.0)),
                    "translatez" => args
                        .first()
                        .and_then(|s| vb_common::units::parse_px(s))
                        .map(|dz| mat4_translate(0.0, 0.0, dz)),
                    "translate" => {
                        let dx = args
                            .first()
                            .and_then(|s| parse_pct_or_px(s, w))
                            .unwrap_or(0.0);
                        let dy = args
                            .get(1)
                            .and_then(|s| parse_pct_or_px(s, h))
                            .unwrap_or(0.0);
                        Some(mat4_translate(dx, dy, 0.0))
                    }
                    "translate3d" => {
                        let dx = args
                            .first()
                            .and_then(|s| parse_pct_or_px(s, w))
                            .unwrap_or(0.0);
                        let dy = args
                            .get(1)
                            .and_then(|s| parse_pct_or_px(s, h))
                            .unwrap_or(0.0);
                        let dz = args
                            .get(2)
                            .and_then(|s| vb_common::units::parse_px(s))
                            .unwrap_or(0.0);
                        Some(mat4_translate(dx, dy, dz))
                    }
                    "scale" => {
                        let sx = args.first().and_then(|s| s.parse().ok()).unwrap_or(1.0);
                        let sy = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(sx);
                        Some(mat4_scale(sx, sy, 1.0))
                    }
                    "scalex" => args
                        .first()
                        .and_then(|s| s.parse().ok())
                        .map(|sx| mat4_scale(sx, 1.0, 1.0)),
                    "scaley" => args
                        .first()
                        .and_then(|s| s.parse().ok())
                        .map(|sy| mat4_scale(1.0, sy, 1.0)),
                    "scale3d" => {
                        let sx = args.first().and_then(|s| s.parse().ok()).unwrap_or(1.0);
                        let sy = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1.0);
                        let sz = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1.0);
                        Some(mat4_scale(sx, sy, sz))
                    }
                    "skew" => {
                        let ax = args.first().and_then(|s| parse_angle_deg(s)).unwrap_or(0.0);
                        let ay = args.get(1).and_then(|s| parse_angle_deg(s)).unwrap_or(0.0);
                        Some(mat4_skew(ax, ay))
                    }
                    "skewx" => args
                        .first()
                        .and_then(|s| parse_angle_deg(s))
                        .map(|ax| mat4_skew(ax, 0.0)),
                    "skewy" => args
                        .first()
                        .and_then(|s| parse_angle_deg(s))
                        .map(|ay| mat4_skew(0.0, ay)),
                    "matrix3d" if args.len() == 16 => {
                        let vals: Option<Vec<f64>> =
                            args.iter().map(|s| s.parse::<f64>().ok()).collect();
                        vals.map(|v| {
                            // CSS matrix3d 为列主序 → 转为行主序
                            [
                                v[0], v[4], v[8], v[12], v[1], v[5], v[9], v[13], v[2], v[6],
                                v[10], v[14], v[3], v[7], v[11], v[15],
                            ]
                        })
                    }
                    _ => None,
                };
                if let Some(mat) = step {
                    m = mat4_mul(&m, &mat);
                }
                continue;
            }
        }
        i += 1;
    }

    // 绕 (x + ox, y + oy) 执行变换：T(x+ox, y+oy) * M * T(-ox, -oy)
    let full = mat4_mul(
        &mat4_mul(&mat4_translate(x + ox, y + oy, 0.0), &m),
        &mat4_translate(-ox, -oy, 0.0),
    );
    // z = 0 平面投影单应：取第 0、1、3 列与第 0、1、3 行
    Some(Transform3d {
        m: [
            full[0], full[1], full[3], full[4], full[5], full[7], full[12], full[13], full[15],
        ],
    })
}

fn parse_origin(origin: Option<&str>, w: f64, h: f64) -> (f64, f64) {
    let Some(s) = origin else {
        return (w * 0.5, h * 0.5);
    };
    let toks: Vec<&str> = s.split_whitespace().collect();
    let ox = toks
        .first()
        .map(|t| match t.to_ascii_lowercase().as_str() {
            "left" => 0.0,
            "center" => w * 0.5,
            "right" => w,
            _ => parse_pct_or_px(t, w).unwrap_or(w * 0.5),
        })
        .unwrap_or(w * 0.5);
    let oy = toks
        .get(1)
        .map(|t| match t.to_ascii_lowercase().as_str() {
            "top" => 0.0,
            "center" => h * 0.5,
            "bottom" => h,
            _ => parse_pct_or_px(t, h).unwrap_or(h * 0.5),
        })
        .unwrap_or(h * 0.5);
    (ox, oy)
}
