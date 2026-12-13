//! Document → `DrawList`:引擎中立的绘制指令编码(CPU/GPU 单一来源,ADR-0016)。
//!
//! 坐标:画板本地 px(Y 向下);嵌套节点的绝对位置 = 沿祖先链累加 x/y
//! (导入/导出按"相对最近定位祖先"存储,见设计文档 04 篇 §二)。

use vb_doc::model::{Document, Node, NodeId, NodeKind};
use vb_doc::VbError;

use vb_css::split_top_level as vb_css_split_top_level;

#[derive(Debug, Clone)]
pub struct GradientStop {
    /// 0..=1
    pub pos: f32,
    pub color: [f32; 4],
}

#[derive(Debug, Clone)]
pub enum FillDef {
    Solid([f32; 4]),
    /// CSS 语义角度(0 = 向上,顺时针为正,与 ADR-0007 的 AI 语义相反 ——
    /// 此处存 CSS 语义,编码器已转换)。
    LinearGradient {
        angle_css: f64,
        stops: Vec<GradientStop>,
    },
    RadialGradient {
        /// 0..=1 相对宽高
        cx: f32,
        cy: f32,
        stops: Vec<GradientStop>,
    },
    ConicGradient {
        from_deg: f64,
        cx: f32,
        cy: f32,
        stops: Vec<GradientStop>,
    },
}

#[derive(Debug, Clone)]
pub struct BorderDef {
    pub width: f64,
    pub color: [f32; 4],
}

/// clip-path(L2 动画白名单;几何相对项矩形,px 已解析)。
#[derive(Debug, Clone)]
pub enum ClipDef {
    /// top right bottom left
    Inset(f64, f64, f64, f64),
    /// cx cy r
    Circle(f64, f64, f64),
    /// cx cy rx ry
    Ellipse(f64, f64, f64, f64),
    /// 多边形顶点(px)
    Polygon(Vec<(f64, f64)>),
    /// 自由路径（`path("M ...")` / `shape(...)`）
    Path(vb_common::geom::BezPath),
}

/// filter / backdrop-filter(L3;CPU 栅格路径区域后处理)。
#[derive(Debug, Clone)]
pub struct FilterDef {
    /// 高斯模糊半径 px。
    pub blur: f64,
    /// 亮度乘子(1 = 不变)。
    pub brightness: f64,
    /// 饱和度乘子(1 = 不变)。
    pub saturate: f64,
    /// 对比度乘子(1 = 不变)。
    pub contrast: f64,
    /// 灰度比例(0 = 不变, 1 = 全灰)。
    pub grayscale: f64,
    /// `drop-shadow(x y blur color)`。
    pub drop_shadow: Option<crate::modern_fx::DropShadow>,
}

impl Default for FilterDef {
    fn default() -> Self {
        Self {
            blur: 0.0,
            brightness: 1.0,
            saturate: 1.0,
            contrast: 1.0,
            grayscale: 0.0,
            drop_shadow: None,
        }
    }
}

impl FilterDef {
    pub fn is_identity(&self) -> bool {
        self.blur <= 0.0
            && (self.brightness - 1.0).abs() < 1e-6
            && (self.saturate - 1.0).abs() < 1e-6
            && (self.contrast - 1.0).abs() < 1e-6
            && self.grayscale <= 1e-6
            && self.drop_shadow.is_none()
    }
}

/// 解析 clip-path 声明(相对项矩形;百分比按宽/高)。
pub fn parse_clip_path(v: &str, w: f64, h: f64) -> Option<ClipDef> {
    let t = v.trim();
    let args = |name: &str| -> Option<String> {
        t.strip_prefix(name)?
            .strip_suffix(')')
            .map(|s| s.to_string())
    };
    let _nums = |s: &str| -> Vec<f64> {
        s.split_whitespace()
            .filter_map(|tok| {
                if let Some(p) = tok.strip_suffix('%') {
                    p.parse::<f64>().ok()
                } else {
                    vb_common::units::parse_px(tok)
                }
            })
            .collect()
    };
    let pct = |tok: &str, base: f64| -> f64 {
        if let Some(p) = tok.strip_suffix('%') {
            p.parse::<f64>().unwrap_or(0.0) / 100.0 * base
        } else {
            vb_common::units::parse_px(tok).unwrap_or(0.0)
        }
    };
    if let Some(a) = args("inset(") {
        // 剥离 `round <radii>` 尾部（仍支持纯四边 inset 裁剪）
        let geom = a.split("round").next().unwrap_or(&a);
        let toks: Vec<&str> = geom.split_whitespace().collect();
        if toks.is_empty() {
            return None;
        }
        let one = |tok: &str, base: f64| pct(tok, base);
        let (top, right, bottom, left) = match toks.len() {
            1 => (toks[0], toks[0], toks[0], toks[0]),
            2 => (toks[0], toks[1], toks[0], toks[1]),
            3 => (toks[0], toks[1], toks[2], toks[1]),
            _ => (toks[0], toks[1], toks[2], toks[3]),
        };
        return Some(ClipDef::Inset(
            one(top, h),
            one(right, w),
            one(bottom, h),
            one(left, w),
        ));
    }
    if let Some(a) = args("circle(") {
        let mut it = a.split("at");
        let r_tok = it.next().unwrap_or("").trim();
        let r = if let Some(p) = r_tok.strip_suffix('%') {
            p.parse::<f64>().unwrap_or(50.0) / 100.0 * w.min(h)
        } else {
            vb_common::units::parse_px(r_tok).unwrap_or(w.min(h) / 2.0)
        };
        let pos = it.next().unwrap_or("50% 50%");
        let mut it2 = pos.split_whitespace();
        let cx = pct(it2.next().unwrap_or("50%"), w);
        let cy = pct(it2.next().unwrap_or("50%"), h);
        return Some(ClipDef::Circle(cx, cy, r));
    }
    if let Some(a) = args("ellipse(") {
        let mut it = a.split("at");
        let r_toks: Vec<&str> = it.next().unwrap_or("").split_whitespace().collect();
        let rx = pct(r_toks.first().copied().unwrap_or("50%"), w);
        let ry = pct(r_toks.get(1).copied().unwrap_or("50%"), h);
        let pos = it.next().unwrap_or("50% 50%");
        let mut it2 = pos.split_whitespace();
        let cx = pct(it2.next().unwrap_or("50%"), w);
        let cy = pct(it2.next().unwrap_or("50%"), h);
        return Some(ClipDef::Ellipse(cx, cy, rx, ry));
    }
    if let Some(a) = args("polygon(") {
        let mut pts = Vec::new();
        for pair in a.split(',') {
            let mut it = pair.split_whitespace();
            let x = pct(it.next()?, w);
            let y = pct(it.next()?, h);
            pts.push((x, y));
        }
        if pts.len() >= 3 {
            return Some(ClipDef::Polygon(pts));
        }
    }
    if let Some(path) = crate::modern_fx::parse_clip_path_extended(t, w, h) {
        return Some(ClipDef::Path(path));
    }
    None
}

fn parse_filter_factor(inner: &str) -> f64 {
    let s = inner.trim();
    if let Some(p) = s.strip_suffix('%') {
        return p.trim().parse::<f64>().unwrap_or(100.0) / 100.0;
    }
    s.parse::<f64>().unwrap_or(1.0)
}

/// 解析 filter / backdrop-filter 声明(blur/brightness/saturate/contrast/grayscale/drop-shadow)。
pub fn parse_filter(v: &str) -> Option<FilterDef> {
    parse_filter_with_doc(None, v)
}

pub fn parse_filter_with_doc(doc: Option<&Document>, v: &str) -> Option<FilterDef> {
    let t = v.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        return None;
    }
    let mut f = FilterDef::default();
    let mut any = false;
    let bytes = t.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'-') {
                i += 1;
            }
            let name = t[start..i].to_ascii_lowercase();
            if i < bytes.len() && bytes[i] == b'(' {
                let pstart = i + 1;
                let mut depth = 1usize;
                let mut j = pstart;
                while j < bytes.len() && depth > 0 {
                    if bytes[j] == b'(' {
                        depth += 1;
                    } else if bytes[j] == b')' {
                        depth -= 1;
                    }
                    j += 1;
                }
                let inner = &t[pstart..j.saturating_sub(1).min(t.len())];
                match name.as_str() {
                    "blur" => {
                        f.blur = vb_common::units::parse_px(inner).unwrap_or(0.0).max(0.0);
                        any = true;
                    }
                    "brightness" => {
                        f.brightness = parse_filter_factor(inner).max(0.0);
                        any = true;
                    }
                    "saturate" => {
                        f.saturate = parse_filter_factor(inner).max(0.0);
                        any = true;
                    }
                    "contrast" => {
                        f.contrast = parse_filter_factor(inner).max(0.0);
                        any = true;
                    }
                    "grayscale" => {
                        f.grayscale = parse_filter_factor(inner).clamp(0.0, 1.0);
                        any = true;
                    }
                    "drop-shadow" => {
                        let toks: Vec<String> = vb_css_split_top_level(inner.trim(), ' ')
                            .into_iter()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        let mut lens = Vec::new();
                        let mut color = [0.0, 0.0, 0.0, 0.45];
                        for tok in &toks {
                            if let Some(v) = vb_common::units::parse_px(tok) {
                                lens.push(v);
                            } else if let Some(c) = doc
                                .and_then(|d| parse_color_rgba_resolved(d, tok))
                                .or_else(|| {
                                    vb_common::color::parse_color(tok).map(|c| c.to_rgb_f32())
                                })
                            {
                                color = c;
                            }
                        }
                        if lens.len() >= 2 {
                            f.drop_shadow = Some(crate::modern_fx::DropShadow {
                                x: lens[0],
                                y: lens[1],
                                blur: lens.get(2).copied().unwrap_or(0.0).max(0.0),
                                color,
                            });
                            any = true;
                        }
                    }
                    _ => {}
                }
                i = j;
                continue;
            }
        } else {
            i += 1;
        }
    }
    if any && !f.is_identity() {
        Some(f)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawKind {
    VectorPath,
    Box,
    Text,
    Image,
    FrozenPlaceholder,
}

/// Source marker for CSS background imagery that this encoder intentionally approximates.
pub const PREVIEW_UNSUPPORTED_BACKGROUND_IMAGE: &str = "vb-preview-unsupported-background-image";

#[derive(Debug, Clone)]
pub struct DrawItem {
    /// 源节点稳定 id(动画轨道绑定用;合成背景为空)。
    pub sid: String,
    /// 画板本地绝对坐标 [x, y, w, h]。
    pub rect: [f64; 4],
    pub ellipse: bool,
    /// 四角圆角 [tl, tr, br, bl]。
    pub radii: [f64; 4],
    pub fill: Option<FillDef>,
    pub border: Option<BorderDef>,
    pub opacity: f32,
    pub layer: u32,
    pub kind: DrawKind,
    /// 文本内容(近似渲染用,ADR-0017)。
    pub label: Option<TextHint>,
    /// 图像解码 src; Box 上的预览 marker 表示 URL/conic CSS 背景未绘制,不会交给 loader。
    pub src: Option<String>,
    /// 旋转(CSS 顺时针度数,绕 rect 中心)。
    pub rot: f64,
    /// 矢量路径(P4 钢笔;画板本地坐标)。
    pub path: Option<vb_common::geom::BezPath>,
    /// 已解码位图(B3):由 attach_images 挂载;缺失时各端回退占位。
    pub image: Option<BitmapData>,
    /// clip-path(L2;动画逐帧可变)。
    pub clip: Option<ClipDef>,
    /// overflow 子树裁剪(05-2 / 09-B 剪切蒙版):祖先 `overflow:hidden`
    /// 容器求交后的裁剪矩形(画板本地 [x,y,w,h])。嵌套容器按交集折叠,
    /// 渲染端只需单层裁剪。
    pub overflow_clip: Option<[f64; 4]>,
    /// filter(L3;动画逐帧可变)。
    pub filter: Option<FilterDef>,
    /// 现代 CSS 视觉工艺扩展（backdrop-filter/mask/box-shadow/mix-blend-mode/3D/squircle/描边字等）。
    pub fx: Option<Box<crate::modern_fx::ItemFx>>,
}

/// 已解码位图(RGBA8 直 alpha)。挂在 DrawItem 上供 GPU/SVG 消费;
/// CPU 端优先用它避免重复解码文件。
#[derive(Debug, Clone)]
pub struct BitmapData {
    pub width: u32,
    pub height: u32,
    pub rgba: std::sync::Arc<Vec<u8>>,
}

/// 解析器:src(相对路径)→ 位图。宿主可包一层缓存(GUI 逐帧编码,
/// 不缓存会每帧解码一次文件)。
pub type ImageLoader<'a> = &'a mut dyn FnMut(&str) -> Option<BitmapData>;

/// 把解析到的位图挂到 DrawList 的 Image 项上(就地修改)。
pub fn attach_images(list: &mut DrawList, loader: ImageLoader) {
    for item in &mut list.items {
        if item.kind != DrawKind::Image || item.image.is_some() {
            continue;
        }
        if let Some(src) = &item.src {
            item.image = loader(src);
        }
    }
}

/// 解析 transform 中的 rotate(θdeg) → 度(CSS 顺时针;引擎共用)。
pub fn parse_rotate_deg(v: &str) -> Option<f64> {
    let i = v.find("rotate(")? + "rotate(".len();
    let rest = &v[i..];
    let end = rest.find(')')?;
    rest[..end]
        .trim()
        .trim_end_matches("deg")
        .trim()
        .parse()
        .ok()
}

fn parse_line_clamp(value: &str) -> Option<usize> {
    value
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|lines| (1..=3).contains(lines))
}

fn inherited_line_clamp(doc: &Document, id: NodeId) -> Option<usize> {
    let mut current = Some(id);
    while let Some(node_id) = current {
        let Some(node) = doc.nodes.get(node_id) else {
            break;
        };
        if let Some(value) = node
            .style_get("line-clamp")
            .or_else(|| node.style_get("-webkit-line-clamp"))
        {
            return parse_line_clamp(value);
        }
        current = node.parent;
    }
    None
}

fn effective_line_clamp(
    line_clamp: Option<usize>,
    text_overflow_ellipsis: bool,
    nowrap: bool,
    overflow_hidden: bool,
) -> Option<usize> {
    line_clamp.or_else(|| (text_overflow_ellipsis && nowrap && overflow_hidden).then_some(1))
}

#[cfg(test)]
mod line_clamp_tests {
    use super::*;

    #[test]
    fn parses_text_shadow_layers_and_rejects_negative_blur() {
        let doc = Document::new("text shadow parser test", "en");
        let current = [0.2, 0.3, 0.4, 0.8];
        let shadows = parse_text_shadows(
            &doc,
            "1px -2px 3px rgba(0, 0, 0, 0.5), currentColor 0px 4px",
            current,
        )
        .expect("valid shadow list");
        assert_eq!(shadows.len(), 2);
        assert_eq!(shadows[0].offset_x, 1.0);
        assert_eq!(shadows[0].offset_y, -2.0);
        assert_eq!(shadows[0].blur, 3.0);
        assert!((shadows[0].color[3] - 0.5).abs() < 0.01);
        assert_eq!(shadows[1].color, current);
        assert!(parse_text_shadows(&doc, "1px 2px -1px #000", current).is_none());
        assert!(parse_text_shadows(&doc, "none", current)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn encode_artboard_applies_inherited_line_clamp_to_text_hint() {
        if crate::text::shape_text_weighted("…", "sans-serif", 16.0, 400).is_none() {
            eprintln!("skipping: sans-serif font unavailable");
            return;
        }

        let mut doc = Document::new("line clamp test", "en");
        let artboard = doc.artboards[0];
        doc.nodes.get_mut(artboard).unwrap().style = [
            "font-family: sans-serif",
            "font-size: 16px",
            "font-variant-numeric: tabular-nums",
            "font-variant-east-asian: proportional-width",
            "line-clamp: 2",
            "text-shadow: 2px 3px 4px rgba(0, 0, 0, 0.5)",
        ]
        .into_iter()
        .map(|decl| vb_css::Decl::parse(decl).expect("valid test CSS"))
        .collect();

        let original_text = "word ".repeat(60);
        let original_text_len = original_text.len();
        let mut text_node = Node::new(
            NodeKind::Text {
                text: original_text,
                mode: vb_doc::model::TextMode::Area,
                segments: vec![vb_doc::model::TextSeg {
                    start: 0,
                    end: original_text_len,
                    style: vb_doc::model::SegStyle::default(),
                }],
            },
            "body",
            doc.alloc_sid(),
        );
        text_node.geom = vb_doc::model::Geom {
            x: 0.0,
            y: 0.0,
            w: 84.0,
            h: 40.0,
        };
        let text_id = doc.nodes.insert(text_node);
        doc.nodes.get_mut(artboard).unwrap().children.push(text_id);
        doc.nodes.get_mut(text_id).unwrap().parent = Some(artboard);

        let draw_list = encode_artboard(&doc, artboard).expect("encode artboard");
        let hint = draw_list
            .items
            .iter()
            .find_map(|item| item.label.as_ref())
            .expect("encoded text hint");
        assert!(hint.text.ends_with('…'));
        assert!(hint.text_features.tabular_nums);
        assert!(hint.text_features.proportional_width);
        assert_eq!(hint.text_shadows.len(), 1);
        assert_eq!(hint.text_shadows[0].offset_x, 2.0);
        assert_eq!(hint.text_shadows[0].offset_y, 3.0);
        assert_eq!(hint.text_shadows[0].blur, 4.0);
        assert!((hint.text_shadows[0].color[3] - 0.5).abs() < 0.01);
        assert_eq!(hint.segments.len(), 1);
        assert_eq!(
            hint.segments[0].end,
            hint.text.len() - '…'.len_utf8(),
            "retained inline spans must stop before the generated ellipsis"
        );
        let (_, line_count) = crate::text::measure_text_weighted_with_keep_all_and_features(
            &hint.text,
            &hint.font_family,
            hint.font_size as f32,
            hint.weight,
            84.0,
            hint.letter_spacing as f32,
            hint.word_break_keep_all,
            hint.line_break,
            hint.text_features,
        );
        assert!(
            line_count <= 2,
            "encoded text should fit in two lines, got {line_count}"
        );
    }

    #[test]
    fn line_clamp_parser_and_text_overflow_require_supported_conditions() {
        assert_eq!(parse_line_clamp("1"), Some(1));
        assert_eq!(parse_line_clamp("2"), Some(2));
        assert_eq!(parse_line_clamp("3"), Some(3));
        assert_eq!(parse_line_clamp("4"), None);
        assert_eq!(parse_line_clamp("none"), None);
        assert_eq!(effective_line_clamp(None, true, true, true), Some(1));
        assert_eq!(effective_line_clamp(None, true, true, false), None);
        assert_eq!(effective_line_clamp(None, true, false, true), None);
        assert_eq!(effective_line_clamp(Some(2), false, false, false), Some(2));
    }

    #[test]
    fn encode_border_radius_expands_shorthand_and_percentages() {
        let mut doc = Document::new("border radius test", "en");
        let artboard = doc.artboards[0];
        let mut shape = Node::new(NodeKind::Box, "rounded", doc.alloc_sid());
        shape.geom = vb_doc::model::Geom {
            x: 0.0,
            y: 0.0,
            w: 120.0,
            h: 80.0,
        };
        shape.style_set("background-color", "#f00");
        shape.style_set("border-radius", "10px");
        let shape_id = doc.nodes.insert(shape);
        doc.nodes.get_mut(artboard).unwrap().children.push(shape_id);
        let sid = doc.nodes.get(shape_id).unwrap().sid.as_str().to_owned();
        doc.nodes.get_mut(shape_id).unwrap().parent = Some(artboard);

        for (value, expected) in [
            ("10px", [10.0, 10.0, 10.0, 10.0]),
            ("10px 20px", [10.0, 20.0, 10.0, 20.0]),
            ("10px 20px 30px", [10.0, 20.0, 30.0, 20.0]),
            ("10px 20px 30px 40px", [10.0, 20.0, 30.0, 40.0]),
        ] {
            doc.nodes
                .get_mut(shape_id)
                .unwrap()
                .style_set("border-radius", value);
            let list = encode_artboard(&doc, artboard).expect("encode radius test");
            let item = list
                .items
                .iter()
                .find(|item| item.sid == sid)
                .expect("encoded box");
            assert_eq!(item.radii, expected, "border-radius: {value}");
            assert!(!item.ellipse);
        }

        doc.nodes
            .get_mut(shape_id)
            .unwrap()
            .style_set("border-radius", "25% 50% 10% 30% / 5px 9px");
        let list = encode_artboard(&doc, artboard).expect("encode percentage radius test");
        let item = list
            .items
            .iter()
            .find(|item| item.sid == sid)
            .expect("encoded box");
        // Current implementation approximates percentage radii against min(width, height).
        assert_eq!(item.radii, [20.0, 40.0, 8.0, 24.0]);
        assert!(!item.ellipse);

        doc.nodes
            .get_mut(shape_id)
            .unwrap()
            .style_set("border-radius", "50%");
        let list = encode_artboard(&doc, artboard).expect("encode ellipse radius test");
        let item = list
            .items
            .iter()
            .find(|item| item.sid == sid)
            .expect("encoded box");
        assert!(item.ellipse);
        assert_eq!(item.radii, [0.0; 4]);
    }
}

#[cfg(test)]
mod fill_overlay_tests {
    use super::*;

    #[test]
    fn encoded_gradient_composites_over_background_color_once() {
        let mut doc = Document::new("gradient underlay test", "en");
        let artboard = doc.artboards[0];
        let mut shape = Node::new(NodeKind::Box, "gradient", doc.alloc_sid());
        shape.geom = vb_doc::model::Geom {
            x: 0.0,
            y: 0.0,
            w: 120.0,
            h: 80.0,
        };
        shape.style_set("background-color", "#00ff00");
        shape.style_set(
            "background-image",
            "linear-gradient(90deg, rgba(255, 0, 0, 0), rgba(0, 0, 255, 0))",
        );
        shape.style_set("opacity", "0.5");
        let shape_id = doc.nodes.insert(shape);
        let sid = doc.nodes.get(shape_id).unwrap().sid.as_str().to_owned();
        doc.nodes.get_mut(artboard).unwrap().children.push(shape_id);
        doc.nodes.get_mut(shape_id).unwrap().parent = Some(artboard);

        {
            let list = encode_artboard(&doc, artboard).expect("encode transparent gradient");
            let item = list
                .items
                .iter()
                .find(|item| item.sid == sid)
                .expect("encoded box");
            assert_eq!(
                item.opacity, 0.5,
                "node opacity is applied once by the renderer"
            );
            let Some(FillDef::LinearGradient { stops, .. }) = item.fill.as_ref() else {
                panic!("expected linear gradient fill");
            };
            assert_eq!(stops.len(), 2);
            assert!(stops.iter().all(|stop| stop.color == [0.0, 1.0, 0.0, 1.0]));
        }

        let node = doc.nodes.get_mut(shape_id).unwrap();
        node.style_set("background-color", "rgba(0, 0, 255, 0.5)");
        node.style_set(
            "background-image",
            "linear-gradient(90deg, rgba(255, 0, 0, 0.5), rgba(255, 0, 0, 0.5))",
        );
        let list = encode_artboard(&doc, artboard).expect("encode translucent gradient");
        let item = list
            .items
            .iter()
            .find(|item| item.sid == sid)
            .expect("encoded box");
        let Some(FillDef::LinearGradient { stops, .. }) = item.fill.as_ref() else {
            panic!("expected linear gradient fill");
        };
        let half_alpha = 128.0_f32 / 255.0;
        let expected_alpha = half_alpha + half_alpha * (1.0 - half_alpha);
        let expected_red = half_alpha / expected_alpha;
        let expected_blue = half_alpha * (1.0 - half_alpha) / expected_alpha;
        for stop in stops {
            assert!(
                (stop.color[0] - expected_red).abs() < 1e-6,
                "red: {:?}",
                stop.color
            );
            assert!(
                (stop.color[2] - expected_blue).abs() < 1e-6,
                "blue: {:?}",
                stop.color
            );
            assert!(
                (stop.color[3] - expected_alpha).abs() < 1e-6,
                "alpha: {:?}",
                stop.color
            );
        }

        let node = doc.nodes.get_mut(shape_id).unwrap();
        node.style_set("background-color", "#00ff00");
        node.style_set(
            "background-image",
            "radial-gradient(rgba(255, 0, 0, 0), rgba(0, 0, 255, 0))",
        );
        let list = encode_artboard(&doc, artboard).expect("encode transparent radial gradient");
        let item = list
            .items
            .iter()
            .find(|item| item.sid == sid)
            .expect("encoded box");
        let Some(FillDef::RadialGradient { stops, .. }) = item.fill.as_ref() else {
            panic!("expected radial gradient fill");
        };
        assert!(stops.iter().all(|stop| stop.color == [0.0, 1.0, 0.0, 1.0]));
    }
}

#[derive(Debug, Clone)]
pub struct TextHint {
    pub text: String,
    pub font_size: f64,
    pub color: [f32; 4],
    pub weight_bold: bool,
    /// CSS font-weight 数值(400/600/700…;选字与 SVG/PPTX 输出用)。
    pub weight: u16,
    /// CSS font-family 首族(C4 真文本管线)。
    pub font_family: String,
    /// 行高 px(0 = 未指定,渲染用 1.32×字号)。
    pub line_height: f64,
    /// 字距 px。
    pub letter_spacing: f64,
    /// CSS word-break: keep-all disables emergency CJK character breaks.
    pub word_break_keep_all: bool,
    /// Inherited CSS line-break policy used by layout and all text writers.
    pub line_break: crate::text::LineBreakMode,
    /// Inherited OpenType features that affect glyph selection and advances.
    pub text_features: crate::text::TextFeatures,
    /// Inherited CSS text-shadow layers, in source order.
    pub text_shadows: Vec<TextShadow>,
    /// 富文本段(字节区间样式覆盖;升序不重叠,区间外继承节点样式)。
    pub segments: Vec<TextSpanHint>,
}

/// 行内段样式(已解析为渲染就绪值)。
#[derive(Debug, Clone)]
pub struct TextSpanHint {
    pub start: usize,
    pub end: usize,
    pub color: Option<[f32; 4]>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub font_size: Option<f64>,
    pub font_family: String,
}

/// One CSS text-shadow layer in document-space pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextShadow {
    pub offset_x: f64,
    pub offset_y: f64,
    pub blur: f64,
    pub color: [f32; 4],
}

#[derive(Debug, Clone)]
pub struct DrawList {
    pub w: f64,
    pub h: f64,
    /// 画板背景色(透明导出时忽略)。
    pub background: [f32; 4],
    pub items: Vec<DrawItem>,
}

/// 解析 CSS 颜色值 → f32 rgba(支持嵌套 `var(--token)` 引用)。
pub(crate) fn parse_color_rgba_resolved(doc: &Document, v: &str) -> Option<[f32; 4]> {
    let resolved = resolve_var(doc, v);
    vb_common::color::parse_color(&resolved).map(|c| c.to_rgb_f32())
}

/// Parse the px-only text-shadow subset shared by all render backends.
fn parse_text_shadows(
    doc: &Document,
    value: &str,
    current_color: [f32; 4],
) -> Option<Vec<TextShadow>> {
    if value.trim().eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let mut shadows = Vec::new();
    for raw in vb_css_split_top_level(value, ',') {
        let tokens: Vec<String> = vb_css_split_top_level(raw.trim(), ' ')
            .into_iter()
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty())
            .collect();
        if tokens.len() < 2 {
            return None;
        }
        let color_at = |token: &str| {
            token.eq_ignore_ascii_case("currentcolor")
                || parse_color_rgba_resolved(doc, token).is_some()
        };
        let color_index = if tokens.last().is_some_and(|token| color_at(token)) {
            Some(tokens.len() - 1)
        } else if tokens.first().is_some_and(|token| color_at(token)) {
            Some(0)
        } else {
            None
        };
        let color = color_index
            .map(|index| {
                let token = &tokens[index];
                if token.eq_ignore_ascii_case("currentcolor") {
                    Some(current_color)
                } else {
                    parse_color_rgba_resolved(doc, token)
                }
            })
            .unwrap_or(Some(current_color))?;
        let lengths: Vec<f64> = tokens
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != color_index)
            .map(|(_, token)| vb_common::units::parse_px(token))
            .collect::<Option<Vec<_>>>()?;
        if !(2..=3).contains(&lengths.len()) || lengths.iter().any(|length| !length.is_finite()) {
            return None;
        }
        let blur = *lengths.get(2).unwrap_or(&0.0);
        if blur < 0.0 {
            return None;
        }
        shadows.push(TextShadow {
            offset_x: lengths[0],
            offset_y: lengths[1],
            blur,
            color,
        });
    }
    Some(shadows)
}

/// 解析任意位置的 `var(--x[, fallback])` → 令牌值（支持嵌套在 `color-mix()` / `oklch(from ...)` / 渐变中，上限 8 轮）。
pub fn resolve_var(doc: &Document, v: &str) -> String {
    let mut cur = v.trim().to_string();
    for _ in 0..8 {
        let Some(pos) = cur.find("var(--") else {
            break;
        };
        let mut depth = 0usize;
        let mut end = None;
        for (off, ch) in cur[pos..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(pos + off);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = end else {
            break;
        };
        let inner = &cur[pos + 6..close];
        let (name, fallback) = match inner.find(',') {
            Some(c) => (inner[..c].trim(), Some(inner[c + 1..].trim())),
            None => (inner.trim(), None),
        };
        let replacement = doc
            .tokens
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, val)| val.clone())
            .or_else(|| fallback.map(str::to_string));
        let Some(rep) = replacement else {
            break;
        };
        cur.replace_range(pos..=close, &rep);
    }
    cur
}

/// 解析 CSS 长度 → px。
fn px(v: &str) -> Option<f64> {
    vb_common::units::parse_px(v)
}

/// 解析 `linear-gradient(135deg, #a 0, #b 60%)` → (angle_css, stops)。
/// 方向关键字(`to right` / `to top right` 等)按 CSS css-images-3 换算:
/// 角关键字的方向垂直于目标角两邻角的连线,等价于 α = ±atan(h/w) 及其
/// 补角 —— 因此必须知道盒子尺寸,由 encode_node 传入。
pub fn parse_linear_gradient(
    doc: &Document,
    value: &str,
    w: f64,
    h: f64,
) -> Option<(f64, Vec<GradientStop>)> {
    let resolved = resolve_var(doc, value);
    let inner = resolved
        .trim()
        .strip_prefix("linear-gradient(")?
        .strip_suffix(')')?;
    let parts = vb_css_split_top_level(inner, ',');
    let mut angle = 180.0f64; // CSS 默认 to bottom
    let mut use_oklch = false;
    let mut stops_raw: Vec<&str> = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        let t = p.trim();
        if i == 0 {
            let tl = t.to_ascii_lowercase();
            let dir_part = if let Some(in_idx) = tl.find(" in ") {
                let space = &tl[in_idx + 4..];
                if space.contains("oklch") || space.contains("oklab") {
                    use_oklch = true;
                }
                t[..in_idx].trim()
            } else if tl.starts_with("in ") {
                if tl.contains("oklch") || tl.contains("oklab") {
                    use_oklch = true;
                }
                continue;
            } else {
                t
            };
            // 首段只认方向/角度;颜色(含命名色)一律当色标。
            // 此前 `to right` 因启发式误判被当色标吞掉,角度停在 180°。
            if let Some(d) = dir_part
                .strip_suffix("deg")
                .and_then(|s| s.trim().parse::<f64>().ok())
            {
                angle = d;
                continue;
            }
            if let Some(d) = dir_part
                .strip_suffix("turn")
                .and_then(|s| s.trim().parse::<f64>().ok())
            {
                angle = d * 360.0;
                continue;
            }
            if let Some(kw) = dir_part.strip_prefix("to ") {
                // 未知方向:整条声明无效
                angle = resolve_direction(kw.trim(), w, h)?;
                continue;
            }
        }
        stops_raw.push(t);
    }
    let mut stops = Vec::new();
    let n = stops_raw.len().max(1);
    for (i, s) in stops_raw.iter().enumerate() {
        // "color pos" 或纯 "color"。色标内函数(rgba(1, 2, 3, .5))经 CSS
        // 规范化后逗号带空格,必须用括号感知的顶层空格切分(此前
        // split_whitespace 在 "rgba(24," 处断开 → 整条渐变静默丢失)。
        let toks: Vec<String> = vb_css_split_top_level(s.trim(), ' ')
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        let color_tok = toks.first().map(|t| t.as_str()).unwrap_or("");
        let Some(color) = parse_color_rgba_resolved(doc, color_tok) else {
            continue;
        };
        let pos = toks
            .get(1)
            .and_then(|p| parse_stop_pos(p))
            .unwrap_or(if n <= 1 {
                0.0
            } else {
                i as f32 / (n - 1) as f32
            });
        stops.push(GradientStop { pos, color });
    }
    if stops.len() < 2 {
        return None;
    }
    if use_oklch {
        stops = crate::modern_fx::resample_stops_oklch(&stops);
    }
    Some((angle, stops))
}

/// 色标位置:`40%` → 0.4;规范化的裸 `0`(原 `0%`)→ 0.0;其余裸数字按
/// 0..1 区间接受(超界 clamp 在使用端)。
fn parse_stop_pos(p: &str) -> Option<f32> {
    if let Some(v) = p.strip_suffix('%') {
        return v.trim().parse::<f32>().ok().map(|v| v / 100.0);
    }
    p.parse::<f32>().ok().map(|v| v.clamp(0.0, 1.0))
}

/// `to <方向关键字>` → CSS 角度(0 = 向上,顺时针为正)。
/// 角关键字随盒子尺寸变化:方向垂直于目标角两邻角的连线。
fn resolve_direction(kw: &str, w: f64, h: f64) -> Option<f64> {
    let slope = (h.max(1e-6) / w.max(1e-6)).atan().to_degrees();
    match kw {
        "top" => Some(0.0),
        "right" => Some(90.0),
        "bottom" => Some(180.0),
        "left" => Some(270.0),
        "top right" | "right top" => Some(slope),
        "bottom right" | "right bottom" => Some(180.0 - slope),
        "bottom left" | "left bottom" => Some(180.0 + slope),
        "top left" | "left top" => Some(360.0 - slope),
        _ => None,
    }
}

/// 解析 `radial-gradient(circle at 35% 35%, #a 0, #b 70%)`。
pub fn parse_radial_gradient(doc: &Document, value: &str) -> Option<(f32, f32, Vec<GradientStop>)> {
    let inner = value
        .trim()
        .strip_prefix("radial-gradient(")?
        .strip_suffix(')')?;
    let parts = vb_css_split_top_level(inner, ',');
    let mut cx = 0.5f32;
    let mut cy = 0.5f32;
    let mut stops_raw: Vec<String> = Vec::new();
    let shape_keywords = [
        "circle",
        "ellipse",
        "closest-side",
        "farthest-side",
        "closest-corner",
        "farthest-corner",
    ];
    for (i, p) in parts.iter().enumerate() {
        let t = p.trim().to_string();
        let looks_like_shape = i == 0
            && (shape_keywords.iter().any(|k| t.starts_with(k))
                || shape_keywords.iter().any(|k| t.contains(&format!(" {k}"))));
        if looks_like_shape {
            // "circle at X% Y%" / "ellipse ..." / "circle farthest-side"
            if let Some(at) = t.find(" at") {
                let pos = t[at + 3..].trim();
                let mut it = pos.split_whitespace();
                if let Some(x) = it
                    .next()
                    .and_then(|v| v.strip_suffix('%'))
                    .and_then(|v| v.parse::<f32>().ok())
                {
                    cx = x / 100.0;
                }
                if let Some(y) = it
                    .next()
                    .and_then(|v| v.strip_suffix('%'))
                    .and_then(|v| v.parse::<f32>().ok())
                {
                    cy = y / 100.0;
                }
            }
            continue;
        }
        stops_raw.push(t);
    }
    let mut stops = Vec::new();
    let n = stops_raw.len().max(1);
    for (i, s) in stops_raw.iter().enumerate() {
        // 与线性同款:括号感知切分(规范化后的 rgba 内含 ", ")
        let toks: Vec<String> = vb_css_split_top_level(s.trim(), ' ')
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        let color_tok = toks.first().map(|t| t.as_str()).unwrap_or("");
        let Some(color) = parse_color_rgba_resolved(doc, color_tok) else {
            continue;
        };
        let pos = toks
            .get(1)
            .and_then(|p| parse_stop_pos(p))
            .unwrap_or(if n <= 1 {
                0.0
            } else {
                i as f32 / (n - 1) as f32
            });
        stops.push(GradientStop { pos, color });
    }
    if stops.is_empty() {
        return None;
    }
    Some((cx, cy, stops))
}

fn composite_gradient_stops_over_background(stops: &mut [GradientStop], background: [f32; 4]) {
    let background_alpha = background[3].clamp(0.0, 1.0);
    for stop in stops {
        let foreground = stop.color;
        let foreground_alpha = foreground[3].clamp(0.0, 1.0);
        let alpha = foreground_alpha + background_alpha * (1.0 - foreground_alpha);
        if alpha <= 0.0 {
            stop.color = [0.0; 4];
            continue;
        }
        let background_weight = background_alpha * (1.0 - foreground_alpha);
        stop.color = [
            (foreground[0] * foreground_alpha + background[0] * background_weight) / alpha,
            (foreground[1] * foreground_alpha + background[1] * background_weight) / alpha,
            (foreground[2] * foreground_alpha + background[2] * background_weight) / alpha,
            alpha,
        ];
    }
}

fn unsupported_background_preview_src(node: &Node) -> Option<String> {
    let value = node
        .style_get("background-image")
        .or_else(|| node.style_get("background"))?;
    let normalized = value.to_ascii_lowercase();
    normalized
        .contains("url(")
        .then(|| PREVIEW_UNSUPPORTED_BACKGROUND_IMAGE.to_string())
}

fn background_position_has_zero_offset(value: &str) -> bool {
    let tokens: Vec<_> = value.trim().split_ascii_whitespace().collect();
    if tokens.is_empty() || tokens.len() > 2 {
        return false;
    }
    let mut horizontal_keywords = 0;
    let mut vertical_keywords = 0;
    for token in tokens {
        let normalized = token.to_ascii_lowercase();
        match normalized.as_str() {
            "left" | "right" => horizontal_keywords += 1,
            "top" | "bottom" => vertical_keywords += 1,
            "center" | "0" | "0px" | "0%" => {}
            _ if normalized
                .strip_suffix('%')
                .and_then(|number| number.parse::<f64>().ok())
                .is_some_and(f64::is_finite) => {}
            _ => return false,
        }
    }
    horizontal_keywords <= 1 && vertical_keywords <= 1
}

// A 100%×100% tile at zero offset fills the positioning area exactly; repeat modes add no visible interior tile.
fn full_size_background_repeat_is_safe(node: &Node) -> bool {
    let Some(value) = node.style_get("background-repeat") else {
        return true;
    };
    let tokens: Vec<_> = value.split_ascii_whitespace().collect();
    // With one tile filling the positioning area at zero offset, repeat modes do not add visible interior tiles.
    let is_axis_repeat = |token: &str| {
        ["repeat", "no-repeat", "space", "round"]
            .iter()
            .any(|allowed| token.eq_ignore_ascii_case(allowed))
    };
    let is_single_repeat = |token: &str| {
        is_axis_repeat(token)
            || token.eq_ignore_ascii_case("repeat-x")
            || token.eq_ignore_ascii_case("repeat-y")
    };
    match tokens.as_slice() {
        [single] => is_single_repeat(single),
        [horizontal, vertical] => is_axis_repeat(horizontal) && is_axis_repeat(vertical),
        _ => false,
    }
}

fn simple_background_url(
    doc: &Document,
    node: &Node,
    bounds: [f64; 4],
    opacity: f32,
    radii: [f64; 4],
    ellipse: bool,
    overflow_clip: Option<[f64; 4]>,
) -> Option<String> {
    if !matches!(&node.kind, NodeKind::Box)
        || !bounds.iter().all(|value| value.is_finite())
        || bounds[2] <= 0.0
        || bounds[3] <= 0.0
        || !opacity.is_finite()
        || (opacity - 1.0).abs() > f32::EPSILON
        || ellipse
        || radii
            .iter()
            .any(|radius| !radius.is_finite() || radius.abs() > 1e-9)
        || parse_border(doc, node).is_some()
        || node.style_get("background").is_some()
        || node.style_get("background-origin").is_some()
        || node.style_get("background-clip").is_some()
        || node.style_get("background-blend-mode").is_some()
        || node
            .style_get("background-attachment")
            .is_some_and(|value| !value.trim().eq_ignore_ascii_case("scroll"))
        || node.style_get("border-radius").is_some_and(|value| {
            !value
                .split_ascii_whitespace()
                .all(|token| matches!(token, "0" | "0px" | "0%"))
        })
        || [
            "padding",
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ]
        .iter()
        .any(|property| {
            node.style_get(property).is_some_and(|value| {
                !value
                    .split_ascii_whitespace()
                    .all(|token| matches!(token, "0" | "0px" | "0%"))
            })
        })
        || node.style_get("transform").is_some()
        || node.style_get("clip-path").is_some()
        || node.style_get("filter").is_some()
    {
        return None;
    }

    let size_is_stretched = node.style_get("background-size").is_some_and(|value| {
        let mut tokens = value.split_ascii_whitespace();
        tokens.next() == Some("100%") && tokens.next() == Some("100%") && tokens.next().is_none()
    });
    let repeat_is_full_tile_safe = full_size_background_repeat_is_safe(node);
    let position_has_zero_offset = node
        .style_get("background-position")
        .is_none_or(background_position_has_zero_offset);
    let inside_overflow_clip = overflow_clip.is_none_or(|[cx, cy, cw, ch]| {
        let epsilon = 1e-6;
        bounds[0] >= cx - epsilon
            && bounds[1] >= cy - epsilon
            && bounds[0] + bounds[2] <= cx + cw + epsilon
            && bounds[1] + bounds[3] <= cy + ch + epsilon
    });
    if !size_is_stretched
        || !repeat_is_full_tile_safe
        || !position_has_zero_offset
        || !inside_overflow_clip
    {
        return None;
    }

    let value = node.style_get("background-image")?.trim();
    if !value.get(..4)?.eq_ignore_ascii_case("url(") || !value.ends_with(')') {
        return None;
    }
    let inner = value.get(4..value.len() - 1)?.trim();
    if inner.is_empty() || inner.contains("),") {
        return None;
    }
    let has_matching_quotes = (inner.starts_with('"') && inner.ends_with('"'))
        || (inner.starts_with('\'') && inner.ends_with('\''));
    let unquoted = if has_matching_quotes {
        inner.get(1..inner.len() - 1)?
    } else {
        inner
    }
    .trim();
    (!unquoted.is_empty()).then(|| unquoted.to_string())
}

fn parse_fill(doc: &Document, node: &Node, w: f64, h: f64) -> Option<FillDef> {
    // SVG 自由路径的颜色保存在 fill 属性,不是盒模型的 background-color。
    // 显式 fill:none 必须优先于回退背景色,否则透明路径会被错误填充。
    if matches!(&node.kind, NodeKind::Vector { .. }) {
        if let Some(fill) = node.style_get("fill") {
            let fill = fill.trim();
            if fill.eq_ignore_ascii_case("none") {
                return None;
            }
            if let Some(color) = parse_color_rgba_resolved(doc, fill) {
                return Some(FillDef::Solid(color));
            }
        }
    }
    // background 简写:`background: linear-gradient(...)` 等价写在
    // background-image(CSS 简写展开);此前只认 background-image,
    // 简写形式的渐变整块丢失(画板/卡片背景变白)。
    let shorthand = node.style_get("background");
    let bg_image = node.style_get("background-image").or_else(|| {
        shorthand.and_then(|s| {
            let t = s.trim();
            (t.starts_with("linear-gradient")
                || t.starts_with("radial-gradient")
                || t.starts_with("conic-gradient"))
            .then_some(t)
        })
    });
    let background_color = node
        .style_get("background-color")
        .and_then(|background| parse_color_rgba_resolved(doc, background));
    if let Some(bgi) = bg_image {
        if bgi.starts_with("linear-gradient") {
            if let Some((angle, mut stops)) = parse_linear_gradient(doc, bgi, w, h) {
                if let Some(background) = background_color {
                    composite_gradient_stops_over_background(&mut stops, background);
                }
                return Some(FillDef::LinearGradient {
                    angle_css: angle,
                    stops,
                });
            }
        }
        if bgi.starts_with("radial-gradient") {
            if let Some((cx, cy, mut stops)) = parse_radial_gradient(doc, bgi) {
                if let Some(background) = background_color {
                    composite_gradient_stops_over_background(&mut stops, background);
                }
                return Some(FillDef::RadialGradient { cx, cy, stops });
            }
        }
        if bgi.starts_with("conic-gradient") {
            if let Some((from_deg, cx, cy, mut stops)) =
                crate::modern_fx::parse_conic_gradient(doc, bgi)
            {
                if let Some(background) = background_color {
                    composite_gradient_stops_over_background(&mut stops, background);
                }
                return Some(FillDef::ConicGradient {
                    from_deg,
                    cx,
                    cy,
                    stops,
                });
            }
        }
        // url(...) 图像背景等回退到 background-color 兜底(CSS 中 image 盖在 color 之上)
    }
    if let Some(bg) = node
        .style_get("background-color")
        .or_else(|| node.style_get("background"))
    {
        if let Some(c) = parse_color_rgba_resolved(doc, bg) {
            return Some(FillDef::Solid(c));
        }
    }
    node.fill_color().map(|c| FillDef::Solid(c.to_rgb_f32()))
}

/// 解析 border-radius → [tl, tr, br, bl]。
/// 支持 1-4 值(CSS 简写展开)与百分比(按 min(w,h) 近似 —— CSS 语义是
/// 横向按宽、纵向按高的椭圆圆角,引擎 v0.2 只有单半径,取短边);
/// 单值 50%(或四角均 ≥ 半短边)时返回 INFINITY 哨兵 = 椭圆。
/// 椭圆斜杠语法 `a / b` 取斜杠前部分。
fn parse_radii(node: &Node, w: f64, h: f64) -> [f64; 4] {
    let Some(r) = node.style_get("border-radius") else {
        return [0.0; 4];
    };
    let r = r.split('/').next().unwrap_or(r).trim();
    let short = w.min(h);
    let mut vals: Vec<f64> = Vec::new();
    let mut all_pct_50 = true;
    for tok in r.split_whitespace() {
        if let Some(p) = tok.strip_suffix('%') {
            let f = p
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .unwrap_or(0.0);
            if f < 50.0 {
                all_pct_50 = false;
            }
            vals.push(f * short / 100.0);
        } else if let Some(v) = px(tok) {
            all_pct_50 = false;
            vals.push(v);
        } else {
            return [0.0; 4];
        }
    }
    if vals.is_empty() {
        return [0.0; 4];
    }
    let expanded = match vals.len() {
        1 => [vals[0], vals[0], vals[0], vals[0]],
        2 => [vals[0], vals[1], vals[0], vals[1]],
        3 => [vals[0], vals[1], vals[2], vals[1]],
        4 => [vals[0], vals[1], vals[2], vals[3]],
        _ => return [0.0; 4],
    };
    if matches!(expanded, [v, ..] if v.is_infinite())
        || (all_pct_50
            && expanded.iter().all(|&v| v >= short / 2.0)
            && short.is_finite()
            && short > 0.0)
    {
        return [f64::INFINITY; 4];
    }
    expanded
}

fn parse_border(doc: &Document, node: &Node) -> Option<BorderDef> {
    // An explicitly authored SVG stroke takes precedence over the legacy CSS
    // border fallback for vectors, including stroke:none and zero width.
    if matches!(&node.kind, NodeKind::Vector { .. }) {
        if let Some(stroke) = node.style_get("stroke") {
            let stroke = resolve_var(doc, stroke);
            if stroke.trim().eq_ignore_ascii_case("none") {
                return None;
            }
            let mut color = if stroke.trim().eq_ignore_ascii_case("currentcolor") {
                node.style_get("color")
                    .and_then(|value| parse_color_rgba_resolved(doc, value))
                    .unwrap_or([0.0, 0.0, 0.0, 1.0])
            } else {
                parse_color_rgba_resolved(doc, &stroke)?
            };
            let width = match node.style_get("stroke-width") {
                Some(value) => px(&resolve_var(doc, value))?,
                None => 1.0,
            };
            if !width.is_finite() || width <= 0.0 {
                return None;
            }
            if let Some(value) = node.style_get("stroke-opacity") {
                let value = resolve_var(doc, value);
                let value = value.trim();
                let opacity = if let Some(percent) = value.strip_suffix('%') {
                    percent.trim().parse::<f32>().ok().map(|v| v / 100.0)
                } else {
                    value.parse::<f32>().ok()
                };
                if let Some(opacity) = opacity.filter(|v| v.is_finite()) {
                    color[3] *= opacity.clamp(0.0, 1.0);
                }
            }
            return Some(BorderDef { width, color });
        }
    }
    // 括号感知切分:空白 split 会把 "rgba(255, 207, 77, 1)" 切碎,
    // 颜色静默回退黑(21 篇 S1 实测)
    let border_tokens = |b: String| -> Vec<String> {
        vb_css::split_top_level(&b, ' ')
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect()
    };
    let width = node.style_get("border-width").and_then(px).or_else(|| {
        node.style_get("border")
            .map(|b| border_tokens(b.to_string()))
            .unwrap_or_default()
            .iter()
            .find(|t| t.ends_with("px") || t.parse::<f64>().is_ok())
            .and_then(|t| px(t))
    })?;
    // width 为 0 时不画
    if width <= 0.0 {
        return None;
    }
    let style = node
        .style_get("border-style")
        .or_else(|| node.style_get("border").map(|_| "solid"))?;
    if style != "solid" {
        // dashed/dotted v0.1 按实线近似
    }
    let color = node
        .style_get("border-color")
        .and_then(|v| parse_color_rgba_resolved(doc, v))
        .or_else(|| {
            node.style_get("border").and_then(|b| {
                border_tokens(b.to_string())
                    .iter()
                    .find_map(|t| parse_color_rgba_resolved(doc, t))
            })
        })
        .unwrap_or([0.0, 0.0, 0.0, 1.0]);
    Some(BorderDef { width, color })
}

/// 编码单个画板为 DrawList(含画板底色矩形;GPU 画布据此画出画板矩形)。
pub fn encode_artboard(doc: &Document, artboard: NodeId) -> Result<DrawList, VbError> {
    encode_artboard_opts(doc, artboard, false)
}

/// 透明导出走 `transparent = true`:不铺底色矩形,CPU/SVG 导出与
/// 画布共用同一编码路径。
pub fn encode_artboard_opts(
    doc: &Document,
    artboard: NodeId,
    transparent: bool,
) -> Result<DrawList, VbError> {
    encode_artboard_opts_cancellable(doc, artboard, transparent, || false)
}

/// 以合作式探针编码画板;每访问一个节点前检查取消。
/// 取消时返回 `VbError::Unsupported`,调用方可结合自身取消令牌区分取消与错误。
pub fn encode_artboard_cancellable<IsCancelled>(
    doc: &Document,
    artboard: NodeId,
    is_cancelled: IsCancelled,
) -> Result<DrawList, VbError>
where
    IsCancelled: FnMut() -> bool,
{
    encode_artboard_opts_cancellable(doc, artboard, false, is_cancelled)
}

/// 可取消的透明/不透明画板编码实现。
pub fn encode_artboard_opts_cancellable<IsCancelled>(
    doc: &Document,
    artboard: NodeId,
    transparent: bool,
    mut is_cancelled: IsCancelled,
) -> Result<DrawList, VbError>
where
    IsCancelled: FnMut() -> bool,
{
    if is_cancelled() {
        return Err(VbError::Unsupported("artboard encoding cancelled".into()));
    }
    let ab = doc
        .nodes
        .get(artboard)
        .ok_or(VbError::NoSuchNode("artboard".into()))?;
    if !matches!(ab.kind, NodeKind::Artboard) {
        return Err(VbError::Unsupported("目标不是画板".into()));
    }
    let background = ab
        .style_get("background-color")
        .and_then(|v| parse_color_rgba_resolved(doc, v))
        .or_else(|| ab.fill_color().map(|c| c.to_rgb_f32()))
        .unwrap_or([1.0, 1.0, 1.0, 1.0]);
    let mut list = DrawList {
        w: ab.geom.w,
        h: ab.geom.h,
        background,
        items: Vec::new(),
    };
    if !transparent {
        // 画板自身背景走 parse_fill(渐变简写/背景图降级链路与普通节点一致);
        // 此前只认纯色,`background: linear-gradient(...)` 的画板整版白底。
        let bg_fill =
            parse_fill(doc, ab, ab.geom.w, ab.geom.h).unwrap_or(FillDef::Solid(background));
        list.items.push(crate::DrawItem {
            layer: 0,
            sid: ab.sid.as_str().to_string(),
            rect: [0.0, 0.0, ab.geom.w, ab.geom.h],
            ellipse: false,
            radii: [0.0; 4],
            fill: Some(bg_fill),
            border: None,
            opacity: 1.0,
            kind: crate::DrawKind::Box,
            label: None,
            src: None,
            rot: 0.0,
            path: None,
            image: None,
            clip: None,
            overflow_clip: None,
            filter: None,
            fx: None,
        });
    }
    let ab_perspective = ab.style_get("perspective").and_then(px);
    let children = ab.children.clone();
    // 图层上下文:画板直接子节点中的 Layer 节点按序 0..,其子孙继承该层号;
    // 非 Layer 直接子节点归 0 层(dompaint 的双图层结构由此驱动)
    let mut layer_seq = 0u32;
    for c in children {
        let layer = match doc.nodes.get(c).map(|n| &n.kind) {
            Some(NodeKind::Layer) => {
                let l = layer_seq;
                layer_seq += 1;
                l
            }
            _ => 0,
        };
        if encode_node(
            doc,
            c,
            0.0,
            0.0,
            1.0,
            layer,
            None,
            ab_perspective,
            &mut list,
            &mut is_cancelled,
        ) {
            return Err(VbError::Unsupported("artboard encoding cancelled".into()));
        }
    }
    if is_cancelled() {
        return Err(VbError::Unsupported("artboard encoding cancelled".into()));
    }
    Ok(list)
}

/// 从任意节点(编组)开始编码子树为 DrawList(无背景)。
/// 隔离模式用:内容坐标为该节点所处画板的本地坐标系(与 encode_artboard 同帧),
/// 宿主在遮罩层之上叠加本列表即可让隔离内容保持全亮。
pub fn encode_subtree(doc: &Document, root: NodeId) -> Result<DrawList, VbError> {
    let n = doc
        .nodes
        .get(root)
        .ok_or(VbError::NoSuchNode("subtree root".into()))?;
    let mut list = DrawList {
        w: n.geom.w,
        h: n.geom.h,
        background: [0.0, 0.0, 0.0, 0.0],
        items: Vec::new(),
    };
    let mut never_cancel = || false;
    let _ = encode_node(
        doc,
        root,
        0.0,
        0.0,
        1.0,
        0,
        None,
        None,
        &mut list,
        &mut never_cancel,
    );
    Ok(list)
}

#[allow(clippy::too_many_arguments)]
fn encode_node<IsCancelled>(
    doc: &Document,
    id: NodeId,
    off_x: f64,
    off_y: f64,
    opacity: f32,
    layer: u32,
    overflow_clip: Option<[f64; 4]>,
    parent_perspective: Option<f64>,
    list: &mut DrawList,
    is_cancelled: &mut IsCancelled,
) -> bool
where
    IsCancelled: FnMut() -> bool,
{
    if is_cancelled() {
        return true;
    }
    let Some(node) = doc.nodes.get(id) else {
        return false;
    };
    if node.hidden {
        return false;
    }
    // CSS opacity is finite and clamped to [0, 1]; invalid tokens (including NaN/inf)
    // are ignored rather than poisoning every renderer alpha calculation.
    let inherited_opacity = if opacity.is_finite() {
        opacity.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let node_opacity = node
        .style_get("opacity")
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0))
        .unwrap_or(1.0);
    let op = inherited_opacity * node_opacity;
    let x = off_x + node.geom.x;
    let y = off_y + node.geom.y;
    let w = node.geom.w;
    let h = node.geom.h;

    // 图层标记与绘制序解耦(ADR-0021):节点自带 vb-layer 优先于结构层号
    let layer = node
        .style_get("vb-layer")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(layer);
    let is_container = node.kind.is_container();
    if !is_container || has_own_visual(node) {
        let radii = parse_radii(node, w, h);
        let ellipse = radii[0].is_infinite();
        let radii = if ellipse { [0.0; 4] } else { radii };
        let background_url =
            simple_background_url(doc, node, [x, y, w, h], op, radii, ellipse, overflow_clip);
        let draw_item = DrawItem {
            layer,
            sid: node.sid.as_str().to_string(),
            rect: [x, y, w, h],
            ellipse,
            radii,
            fill: parse_fill(doc, node, w, h),
            border: parse_border(doc, node),
            opacity: op,
            kind: match &node.kind {
                NodeKind::Text { .. } => DrawKind::Text,
                NodeKind::Image { .. } => DrawKind::Image,
                NodeKind::Vector { .. } => DrawKind::VectorPath,
                NodeKind::Frozen { .. } => DrawKind::FrozenPlaceholder,
                _ => DrawKind::Box,
            },
            label: match &node.kind {
                NodeKind::Text { text, .. } => {
                    // 文本节点(尤其 #text 分组节点)样式常为空:字体属性沿祖先链继承
                    let inherited = |prop: &str| -> Option<String> {
                        let mut cur = Some(id);
                        while let Some(cid) = cur {
                            let Some(n) = doc.nodes.get(cid) else { break };
                            if let Some(v) = n.style_get(prop) {
                                return Some(v.to_string());
                            }
                            cur = n.parent;
                        }
                        None
                    };
                    let fs = inherited("font-size").and_then(|v| px(&v)).unwrap_or(16.0);
                    let weight_raw = inherited("font-weight").unwrap_or_default();
                    let weight = weight_raw.parse::<u16>().unwrap_or(
                        if matches!(weight_raw.as_str(), "bold" | "bolder")
                            || matches!(node.tag.as_str(), "h1" | "h2" | "h3")
                        {
                            700
                        } else {
                            400
                        },
                    );
                    let bold = matches!(weight, 600..=900);
                    let line_height = match inherited("line-height") {
                        Some(v) => match v.trim().parse::<f64>() {
                            Ok(n) => n * fs,
                            Err(_) => px(&v).unwrap_or(0.0),
                        },
                        None => 0.0,
                    };
                    let letter_spacing = inherited("letter-spacing")
                        .and_then(|v| px(&v))
                        .unwrap_or(0.0);
                    let source_segments = match &node.kind {
                        NodeKind::Text { segments, .. } => segments
                            .iter()
                            .map(|seg| TextSpanHint {
                                start: seg.start,
                                end: seg.end,
                                color: seg
                                    .style
                                    .color
                                    .as_deref()
                                    .and_then(|c| parse_color_rgba_resolved(doc, c)),
                                bold: seg.style.bold,
                                italic: seg.style.italic,
                                font_size: seg.style.font_size,
                                font_family: seg.style.font_family.clone().unwrap_or_default(),
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    let word_break_keep_all = inherited("word-break")
                        .is_some_and(|value| value.trim().eq_ignore_ascii_case("keep-all"));
                    let line_break = inherited("line-break")
                        .map(|value| crate::text::LineBreakMode::from_css(&value))
                        .unwrap_or_default();
                    let text_features = crate::text::TextFeatures {
                        tabular_nums: inherited("font-variant-numeric").is_some_and(|value| {
                            value
                                .split_ascii_whitespace()
                                .any(|token| token.eq_ignore_ascii_case("tabular-nums"))
                        }),
                        proportional_width: inherited("font-variant-east-asian").is_some_and(
                            |value| {
                                value
                                    .split_ascii_whitespace()
                                    .any(|token| token.eq_ignore_ascii_case("proportional-width"))
                            },
                        ),
                    };
                    let font_family = inherited("font-family").unwrap_or_default();
                    let line_clamp = inherited_line_clamp(doc, id);
                    let text_overflow_ellipsis = inherited("text-overflow")
                        .is_some_and(|value| value.trim().eq_ignore_ascii_case("ellipsis"));
                    let nowrap = inherited("white-space")
                        .is_some_and(|value| value.trim().eq_ignore_ascii_case("nowrap"));
                    let overflow_hidden =
                        ["overflow", "overflow-x", "overflow-y"]
                            .iter()
                            .any(|property| {
                                inherited(property).is_some_and(|value| {
                                    value.trim().eq_ignore_ascii_case("hidden")
                                })
                            });
                    let max_lines = effective_line_clamp(
                        line_clamp,
                        text_overflow_ellipsis,
                        nowrap,
                        overflow_hidden,
                    );
                    let (rendered_text, retained_source_bytes) = max_lines
                        .filter(|_| w.is_finite() && w > 0.0 && fs.is_finite() && fs > 0.0)
                        .map(|max_lines| {
                            crate::text::clamp_text_with_ellipsis_and_source_end_with_features(
                                text,
                                &font_family,
                                fs as f32,
                                weight,
                                w as f32,
                                letter_spacing as f32,
                                word_break_keep_all,
                                line_break,
                                max_lines,
                                text_features,
                            )
                        })
                        .unwrap_or_else(|| (text.clone(), text.len()));
                    // Span offsets refer to source bytes; the generated ellipsis uses node style.
                    let segments = if retained_source_bytes < text.len() {
                        source_segments
                            .into_iter()
                            .filter_map(|mut segment| {
                                if segment.start >= retained_source_bytes {
                                    return None;
                                }
                                segment.end = segment.end.min(retained_source_bytes);
                                (segment.start < segment.end).then_some(segment)
                            })
                            .collect()
                    } else {
                        source_segments
                    };
                    let color = inherited("color")
                        .and_then(|value| parse_color_rgba_resolved(doc, &value))
                        .unwrap_or([0.1, 0.1, 0.1, 1.0]);
                    let text_shadows = inherited("text-shadow")
                        .and_then(|value| parse_text_shadows(doc, &value, color))
                        .unwrap_or_default();
                    Some(TextHint {
                        text: rendered_text,
                        font_size: fs,
                        color,
                        weight_bold: bold,
                        weight,
                        font_family,
                        line_height,
                        letter_spacing,
                        word_break_keep_all,
                        line_break,
                        text_features,
                        text_shadows,
                        segments,
                    })
                }
                _ => None,
            },
            src: match &node.kind {
                NodeKind::Image { src } => Some(src.clone()),
                _ if background_url.is_some() => None,
                _ => unsupported_background_preview_src(node),
            },
            path: match &node.kind {
                NodeKind::Vector { path } => Some(path.clone()),
                _ => None,
            },
            rot: node
                .style_get("transform")
                .and_then(parse_rotate_deg)
                .unwrap_or(0.0),
            image: None,
            clip: node
                .style_get("clip-path")
                .and_then(|v| parse_clip_path(v, w, h)),
            overflow_clip,
            filter: node
                .style_get("filter")
                .and_then(|v| parse_filter_with_doc(Some(doc), v)),
            fx: build_item_fx(doc, node, x, y, w, h, parent_perspective),
        };
        list.items.push(draw_item.clone());
        if let Some(src) = background_url {
            let mut image_item = draw_item;
            image_item.kind = DrawKind::Image;
            image_item.fill = None;
            image_item.border = None;
            image_item.label = None;
            image_item.src = Some(src);
            image_item.image = None;
            image_item.path = None;
            image_item.clip = None;
            image_item.overflow_clip = None;
            image_item.filter = None;
            image_item.fx = None;
            list.items.push(image_item);
        }
    }
    // overflow 子树裁剪(05-2 / 09-B 剪切蒙版):容器声明 `overflow:hidden`
    // 时,子孙项携带「本容器矩形 ∩ 祖先裁剪」的折叠矩形 —— CSS 语义里
    // overflow 裁剪的是**子孙**,容器自身背景不受影响。
    let child_clip = if node
        .style_get("overflow")
        .map(|v| v.trim() == "hidden")
        .unwrap_or(false)
        && !node.children.is_empty()
    {
        let own = [x, y, w, h];
        Some(match overflow_clip {
            Some([ax, ay, aw, ah]) => {
                let x0 = own[0].max(ax);
                let y0 = own[1].max(ay);
                let x1 = (own[0] + own[2]).min(ax + aw);
                let y1 = (own[1] + own[3]).min(ay + ah);
                [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
            }
            None => own,
        })
    } else {
        overflow_clip
    };
    let child_perspective = node
        .style_get("perspective")
        .and_then(px)
        .or(parent_perspective);
    let children = node.children.clone();
    for c in children {
        if encode_node(
            doc,
            c,
            x,
            y,
            op,
            layer,
            child_clip,
            child_perspective,
            list,
            is_cancelled,
        ) {
            return true;
        }
    }
    false
}

fn build_item_fx(
    doc: &Document,
    node: &Node,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    parent_perspective: Option<f64>,
) -> Option<Box<crate::modern_fx::ItemFx>> {
    let backdrop_filter = node
        .style_get("backdrop-filter")
        .or_else(|| node.style_get("-webkit-backdrop-filter"))
        .and_then(|v| parse_filter_with_doc(Some(doc), v));
    let mask = node
        .style_get("mask-image")
        .or_else(|| node.style_get("-webkit-mask-image"))
        .or_else(|| node.style_get("mask"))
        .or_else(|| node.style_get("-webkit-mask"))
        .and_then(|v| {
            let comp = node
                .style_get("mask-composite")
                .or_else(|| node.style_get("-webkit-mask-composite"));
            crate::modern_fx::parse_mask(doc, v, comp, w, h)
        });
    let box_shadows = node
        .style_get("box-shadow")
        .map(|v| crate::modern_fx::parse_box_shadows(doc, v))
        .unwrap_or_default();
    let blend_mode = node
        .style_get("mix-blend-mode")
        .map(crate::modern_fx::parse_blend_mode)
        .unwrap_or_default();
    let transform_3d = node.style_get("transform").and_then(|t| {
        crate::modern_fx::parse_transform_3d(
            t,
            parent_perspective,
            node.style_get("transform-origin"),
            x,
            y,
            w,
            h,
        )
    });
    let squircle = node
        .style_get("corner-shape")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("squircle"));
    let background_clip_text = node
        .style_get("background-clip")
        .or_else(|| node.style_get("-webkit-background-clip"))
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("text"));
    let fallback_color = node
        .style_get("color")
        .and_then(|c| parse_color_rgba_resolved(doc, c))
        .unwrap_or([0.1, 0.1, 0.1, 1.0]);
    let text_stroke = crate::modern_fx::parse_text_stroke(
        doc,
        node.style_get("-webkit-text-stroke"),
        node.style_get("-webkit-text-stroke-width"),
        node.style_get("-webkit-text-stroke-color"),
        node.style_get("paint-order"),
        fallback_color,
    );
    let text_box_trim = node
        .style_get("text-box")
        .or_else(|| node.style_get("text-box-trim"))
        .is_some_and(|v| {
            let l = v.to_ascii_lowercase();
            l.contains("trim-both") || l.contains("trim-start")
        });
    let fx = crate::modern_fx::ItemFx {
        backdrop_filter,
        mask,
        box_shadows,
        blend_mode,
        transform_3d,
        squircle,
        background_clip_text,
        text_stroke,
        text_box_trim,
    };
    if fx.is_empty() {
        None
    } else {
        Some(Box::new(fx))
    }
}

/// 容器自身是否带视觉样式(填充/边框/圆角/阴影/毛玻璃)。
fn has_own_visual(node: &Node) -> bool {
    node.fill_color().is_some()
        || node.style_get("background-image").is_some()
        || node.style_get("border").is_some()
        || node.style_get("border-width").is_some()
        || node.style_get("box-shadow").is_some()
        || node.style_get("backdrop-filter").is_some()
        || node.style_get("-webkit-backdrop-filter").is_some()
        // background 简写任意形式都算自身视觉(渐变/纯色/var 引用)。
        // 此前只认渐变前缀,`background:var(--panel)` / `background:#fff`
        // 的容器被判"无自绘"整棵跳过 → 面板背景全丢(部署 GEO 实测)
        || node
            .style_get("background")
            .map(|v| !v.trim().is_empty() && v.trim() != "none")
            .unwrap_or(false)
}
