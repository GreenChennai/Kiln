//! 页面与表单各有独立资源表，所有引用都由同一分配器生成。
use crate::{
    dompaint::DomPaintMeta,
    font_embed::Fonts,
    scene::{Clip, Color, Node, PaintScene, Radii, Rect, Text},
};
use pdf_writer::{Dict, Filter, Name as N, Pdf, Rect as Bounds, Ref, TextStr};
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    io::Write as _,
};

#[derive(Default)]
struct Scope {
    ops: String,
    resources: BTreeMap<&'static str, BTreeMap<String, Ref>>,
}
impl Scope {
    fn bind(&mut self, kind: &'static str, prefix: &str, id: Ref) -> String {
        let key = format!("{prefix}{}", id.get());
        self.resources
            .entry(kind)
            .or_default()
            .insert(key.clone(), id);
        key
    }
    fn write(&self, d: &mut Dict<'_>) {
        let mut res = d.insert(N(b"Resources")).dict();
        for (key, entries) in &self.resources {
            let mut sub = res.insert(N(key.as_bytes())).dict();
            for (name, id) in entries {
                sub.pair(N(name.as_bytes()), *id);
            }
        }
    }
    fn rgb(&mut self, c: Color, stroke: bool) {
        let [r, g, b, _] = c.map(|n| n as f32 / 255.);
        let _ = writeln!(self.ops, "{r} {g} {b} {}", if stroke { "RG" } else { "rg" });
    }
    fn transform(&mut self, [a, b, c, d, x, y]: [f32; 6]) {
        let _ = writeln!(self.ops, "{a} {b} {c} {d} {x} {y} cm");
    }
    fn invoke(&mut self, id: Ref) {
        let key = self.bind("XObject", "Fm", id);
        let _ = writeln!(self.ops, "/{key} Do");
    }
    fn clip(&mut self, clip: &Clip, rect: Rect, stats: &mut DomPaintMeta) {
        if overflows(clip, rect) {
            path(&mut self.ops, clip.rect, clip.radii);
            self.ops.push_str("W n\n");
            stats.clip_demand += 1;
        }
    }
}
fn path(s: &mut String, [x, y, w, h]: Rect, r: Radii) {
    if r == [[0.; 2]; 4] {
        let _ = writeln!(s, "{x} {y} {w} {h} re");
        return;
    }
    let _ = writeln!(s, "{} {y} m", x + r[0][0]);
    for (i, cx, cy, dx, dy) in [
        (1, x + w, y, 1., -1.),
        (2, x + w, y + h, 1., 1.),
        (3, x, y + h, -1., 1.),
        (0, x, y, -1., -1.),
    ] {
        let a = r[i][0] * dx;
        let b = r[i][1] * dy;
        let k = 0.44771525;
        if i % 2 == 1 {
            let _ = writeln!(
                s,
                "{} {cy} l {} {cy} {cx} {} {cx} {} c",
                cx - a,
                cx - a * k,
                cy - b * k,
                cy - b
            );
        } else {
            let _ = writeln!(
                s,
                "{cx} {} l {cx} {} {} {cy} {} {cy} c",
                cy - b,
                cy - b * k,
                cx - a * k,
                cx - a
            );
        }
    }
    s.push_str("h\n");
}
fn overflows(clip: &Clip, [x, y, w, h]: Rect) -> bool {
    let [a, b, c, d] = clip.rect;
    for (i, (u, v)) in [
        (x - a, y - b),
        (a + c - x - w, y - b),
        (a + c - x - w, b + d - y - h),
        (x - a, b + d - y - h),
    ]
    .into_iter()
    .enumerate()
    {
        if u < -0.5 || v < -0.5 {
            return true;
        }
        let [rx, ry] = clip.radii[i];
        if u < rx
            && v < ry
            && rx > 0.
            && ry > 0.
            && ((rx - u - 0.5).max(0.) / rx).powi(2) + ((ry - v - 0.5).max(0.) / ry).powi(2) > 1.
        {
            return true;
        }
    }
    false
}
fn union(nodes: &[Node]) -> Rect {
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for n in nodes {
        let rect = match n {
            Node::Group { children, .. } => union(children),
            Node::Box {
                rect: [x, y, w, h],
                blur,
                ..
            } => [x - 2. * blur, y - 2. * blur, w + 4. * blur, h + 4. * blur],
            Node::Text { rect, run } => {
                let [x, y, w, h] = *rect;
                let pad = run
                    .shadows
                    .iter()
                    .map(|s| s.dx.abs().max(s.dy.abs()) + s.blur * 2.)
                    .fold(0., f32::max);
                [x - pad, y - pad, w + 2. * pad, h + 2. * pad]
            }
            Node::Gradient { rect, .. }
            | Node::Border { rect, .. }
            | Node::Svg { rect, .. }
            | Node::Raster { rect, .. }
            | Node::Image { rect, .. } => *rect,
        };
        let [x, y, w, h] = rect;
        for (mut u, mut v) in [(x, y), (x + w, y), (x + w, y + h), (x, y + h)] {
            if let Node::Group {
                transform: Some([a, b, c, d, e, f]),
                ..
            } = n
            {
                (u, v) = (a * u + c * v + e, b * u + d * v + f);
            }
            min[0] = min[0].min(u);
            min[1] = min[1].min(v);
            max[0] = max[0].max(u);
            max[1] = max[1].max(v);
        }
    }
    if nodes.is_empty() {
        return [0.; 4];
    }
    [min[0], min[1], max[0] - min[0], max[1] - min[1]]
}
fn group(d: &mut Dict<'_>, gray: bool) {
    d.insert(N(b"Group"))
        .dict()
        .pair(N(b"Type"), N(b"Group"))
        .pair(N(b"S"), N(b"Transparency"))
        .pair(
            N(b"CS"),
            if gray {
                N(b"DeviceGray")
            } else {
                N(b"DeviceRGB")
            },
        )
        .pair(N(b"I"), true);
}
fn compress(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(data).map_err(|e| e.to_string())?;
    enc.finish().map_err(|e| e.to_string())
}

pub struct Writer {
    ai: bool,
    pdf: Pdf,
    next: Ref,
    pages: Vec<Ref>,
    layers: Vec<(String, Ref)>,
    states: HashMap<(u16, String), Ref>,
    title: String,
}
struct Page<'a> {
    scene: &'a PaintScene,
    stats: &'a mut DomPaintMeta,
    fonts: Fonts,
    assets: HashMap<usize, Ref>,
}
impl Writer {
    pub fn new(ai: bool) -> Self {
        let mut pdf = Pdf::new();
        pdf.set_version(1, 7);
        if ai {
            pdf.document_info(Ref::new(3))
                .creator(TextStr("Kiln"))
                .producer(TextStr(concat!("Kiln ", env!("CARGO_PKG_VERSION"))))
                .pair(N(b"AI8_CreatorVersion"), TextStr("28.0.0"));
        }
        Self {
            ai,
            pdf,
            next: Ref::new(4),
            pages: vec![],
            layers: vec![],
            states: HashMap::new(),
            title: String::new(),
        }
    }
    fn layer(&mut self, name: &str) -> Ref {
        if let Some((_, r)) = self.layers.iter().find(|(n, _)| n == name) {
            return *r;
        }
        let id = self.next.bump();
        self.pdf
            .indirect(id)
            .dict()
            .pair(N(b"Type"), N(b"OCG"))
            .pair(N(b"Name"), TextStr(name));
        self.layers.push((name.to_owned(), id));
        id
    }
    pub fn page(
        &mut self,
        scene: &PaintScene,
        transparent: bool,
        stats: &mut DomPaintMeta,
    ) -> Result<(), String> {
        if self.pages.is_empty() {
            self.title = scene.title.clone();
        }
        let fonts = Fonts::load(scene, &mut self.pdf, &mut self.next, &mut stats.warnings)?;
        let mut page = Page {
            scene,
            stats,
            fonts,
            assets: HashMap::new(),
        };
        let mut scope = Scope::default();
        let (w, h) = (scene.width, scene.height);
        scope.transform([1., 0., 0., -1., 0., h]);
        if !transparent {
            let _ = writeln!(scope.ops, "1 1 1 rg 0 0 {w} {h} re f");
        }
        let mut active = None;
        for (i, node) in scene.root.iter().enumerate() {
            let label = match node {
                Node::Group {
                    layer: Some(name), ..
                } => name.as_str(),
                Node::Box { rect, .. } | Node::Gradient { rect, .. }
                    if i < 2 && rect[2] * rect[3] >= 0.85 * w * h =>
                {
                    "背景"
                }
                Node::Text { .. } => "文字与前景",
                Node::Image { .. } | Node::Svg { .. } => "主视觉",
                Node::Group { children, .. }
                    if matches!(children.first(), Some(Node::Svg { .. })) =>
                {
                    "图形与图标"
                }
                _ => "内容与卡片",
            };
            if std::env::var_os("KILN_NO_BDC").is_none() {
                let layer = self.layer(label);
                if active != Some(layer) {
                    if active.is_some() {
                        scope.ops.push_str("EMC\n");
                    }
                    let key = scope.bind("Properties", "MC", layer);
                    let _ = writeln!(scope.ops, "/OC /{key} BDC");
                    active = Some(layer);
                }
            }
            self.paint(node, &mut scope, &mut page)?;
        }
        if active.is_some() {
            scope.ops.push_str("EMC\n");
        }
        let id = self.next.bump();
        let content = self.next.bump();
        self.pages.push(id);
        self.pdf.stream(content, scope.ops.as_bytes());
        let bounds = Bounds::new(0., 0., w, h);
        let mut p = self.pdf.page(id);
        p.parent(Ref::new(2))
            .media_box(bounds)
            .crop_box(bounds)
            .contents(content);
        scope.write(&mut p);
        group(&mut p, false);
        Ok(())
    }
    pub fn finish(mut self) -> Vec<u8> {
        if !self.ai {
            self.pdf
                .document_info(Ref::new(3))
                .creator(TextStr("Kiln"))
                .producer(TextStr(concat!("Kiln ", env!("CARGO_PKG_VERSION"))))
                .title(TextStr(&self.title));
        }
        self.pdf
            .pages(Ref::new(2))
            .kids(self.pages.iter().copied())
            .count(self.pages.len() as i32);
        {
            let mut catalog = self.pdf.catalog(Ref::new(1));
            catalog.pages(Ref::new(2));
            if !self.layers.is_empty() {
                let refs = self.layers.iter().map(|(_, r)| *r);
                let mut oc = catalog.insert(N(b"OCProperties")).dict();
                oc.insert(N(b"OCGs")).array().items(refs.clone());
                let mut d = oc.insert(N(b"D")).dict();
                d.insert(N(b"Order")).array().items(refs.clone());
                d.insert(N(b"ON")).array().items(refs);
            }
        }
        self.pdf.finish()
    }
    fn state(&mut self, s: &mut Scope, alpha: f32, blend: &str) {
        if alpha >= 1. && blend == "normal" {
            return;
        }
        let a = (alpha.clamp(0., 1.) * 10000.).round() as u16;
        let id = *self.states.entry((a, blend.to_owned())).or_insert_with(|| {
            let id = self.next.bump();
            let mut d = self.pdf.indirect(id).dict();
            let v = a as f32 / 10000.;
            d.pair(N(b"Type"), N(b"ExtGState"))
                .pair(N(b"ca"), v)
                .pair(N(b"CA"), v);
            if blend != "normal" {
                let mode: String = blend
                    .split('-')
                    .filter(|s| s.is_ascii() && !s.is_empty())
                    .map(|s| s[..1].to_uppercase() + &s[1..])
                    .collect();
                d.pair(N(b"BM"), N(mode.as_bytes()));
            }
            id
        });
        let key = s.bind("ExtGState", "GS", id);
        let _ = writeln!(s.ops, "/{key} gs");
    }
    fn child(&mut self, node: &Node, scope: &mut Scope, page: &mut Page<'_>) -> Result<(), String> {
        if let Node::Group {
            layer: Some(label), ..
        } = node
        {
            if std::env::var_os("KILN_NO_BDC").is_none() {
                let key = scope.bind("Properties", "MC", self.layer(label));
                let _ = writeln!(scope.ops, "/OC /{key} BDC");
                self.paint(node, scope, page)?;
                scope.ops.push_str("EMC\n");
                return Ok(());
            }
        }
        self.paint(node, scope, page)
    }
    fn paint(&mut self, n: &Node, s: &mut Scope, p: &mut Page<'_>) -> Result<(), String> {
        s.ops.push_str("q\n");
        match n {
            Node::Group {
                children,
                transform,
                opacity,
                blend,
                name,
                clip,
                polygon,
                ..
            } => {
                if let Some(m) = transform {
                    s.transform(*m);
                }
                let bbox = union(children);
                let [x, y, w, h] = bbox;
                let emit_polygon = |ops: &mut String, pts: &[[f32; 2]], stats: &mut DomPaintMeta| {
                    if pts.len() >= 3 {
                        let _ = writeln!(ops, "{} {} m", pts[0][0], pts[0][1]);
                        for pt in &pts[1..] {
                            let _ = writeln!(ops, "{} {} l", pt[0], pt[1]);
                        }
                        ops.push_str("h W n\n");
                        stats.clip_demand += 1;
                    }
                };
                if name.is_empty() && *opacity == 1. && blend == "normal" {
                    if let Some(c) = clip {
                        s.clip(c, bbox, p.stats);
                    }
                    if let Some(pts) = polygon {
                        emit_polygon(&mut s.ops, pts, p.stats);
                    }
                    for child in children {
                        self.child(child, s, p)?;
                    }
                } else {
                    let mut sub = Scope::default();
                    if let Some(c) = clip {
                        sub.clip(c, bbox, p.stats);
                    }
                    if let Some(pts) = polygon {
                        emit_polygon(&mut sub.ops, pts, p.stats);
                    }
                    for child in children {
                        self.child(child, &mut sub, p)?;
                    }
                    let id = self.next.bump();
                    let bytes = compress(sub.ops.as_bytes())?;
                    {
                        let mut form = self.pdf.form_xobject(id, &bytes);
                        form.filter(Filter::FlateDecode);
                        form.bbox(Bounds::new(x - 2., y - 2., x + w + 2., y + h + 2.));
                        form.pair(N(b"Name"), N(name.as_bytes()));
                        sub.write(&mut form);
                        if *opacity < 1. || blend != "normal" {
                            group(&mut form, false);
                        }
                    }
                    self.state(s, *opacity, blend);
                    s.invoke(id);
                }
            }
            Node::Box {
                rect,
                radii,
                color,
                blur,
                exclude,
            } => {
                if let Some(c) = exclude {
                    let [x, y, w, h] = *rect;
                    let [a, b, u, v] = c.rect;
                    let pad = (2. * blur).ceil() + 1.;
                    let left = x.min(a) - pad;
                    let top = y.min(b) - pad;
                    let _ = writeln!(
                        s.ops,
                        "{left} {top} {} {} re",
                        (x + w).max(a + u) + pad - left,
                        (y + h).max(b + v) + pad - top
                    );
                    path(&mut s.ops, c.rect, c.radii);
                    s.ops.push_str("W* n\n");
                }
                if *blur > 0. {
                    let [x, y, w, h] = *rect;
                    let pad = (blur * 1.6).ceil();
                    let (iw, ih) = ((w + 2. * pad).ceil() as u32, (h + 2. * pad).ceil() as u32);
                    if iw as u64 * ih as u64 > 32_000_000 {
                        return Err("阴影尺寸越界".into());
                    }
                    let mut alpha = image::GrayImage::new(iw, ih);
                    for (i, j, px) in alpha.enumerate_pixels_mut() {
                        let u = i as f32 - pad;
                        let v = j as f32 - pad;
                        if u >= 0.
                            && v >= 0.
                            && u < w
                            && v < h
                            && !overflows(
                                &Clip {
                                    rect: [0., 0., w, h],
                                    radii: *radii,
                                },
                                [u, v, 0., 0.],
                            )
                        {
                            px[0] = color[3];
                        }
                    }
                    let mask = image::imageops::blur(&alpha, *blur / 2.);
                    let rgb = color[..3].repeat((iw * ih) as usize);
                    let id = self.bitmap(iw, ih, &rgb, mask.as_raw())?;
                    s.transform([
                        iw as f32,
                        0.,
                        0.,
                        -(ih as f32),
                        x - pad,
                        y - pad + ih as f32,
                    ]);
                    s.invoke(id);
                } else {
                    self.state(s, color[3] as f32 / 255., "normal");
                    s.rgb(*color, false);
                    path(&mut s.ops, *rect, *radii);
                    s.ops.push_str("f\n");
                }
            }
            Node::Border { rect, radii, sides } => {
                let [x, y, w, h] = *rect;
                let uniform = sides.iter().all(|a| a == &sides[0]);
                for (i, (width, style, c)) in sides.iter().enumerate() {
                    if *width <= 0. || c[3] == 0 || style == "none" || style == "hidden" {
                        continue;
                    }
                    s.ops.push_str("q\n");
                    self.state(s, c[3] as f32 / 255., "normal");
                    s.rgb(*c, true);
                    let _ = writeln!(s.ops, "{width} w");
                    match style.as_str() {
                        "dashed" => {
                            let _ = writeln!(s.ops, "[{} {}] 0 d", 3. * width, 3. * width);
                        }
                        "dotted" => {
                            let _ = writeln!(s.ops, "1 J [0 {}] 0 d", 2. * width);
                        }
                        _ => {}
                    }
                    let d = width / 2.;
                    if uniform {
                        path(
                            &mut s.ops,
                            [x + d, y + d, w - width, h - width],
                            radii.map(|a| a.map(|r| (r - d).max(0.))),
                        );
                    } else {
                        let [x1, y1, x2, y2] = [
                            [x, y + d, x + w, y + d],
                            [x + w - d, y, x + w - d, y + h],
                            [x, y + h - d, x + w, y + h - d],
                            [x + d, y, x + d, y + h],
                        ][i];
                        let _ = writeln!(s.ops, "{x1} {y1} m {x2} {y2} l");
                    }
                    s.ops.push_str("S Q\n");
                    if uniform {
                        break;
                    }
                }
            }
            Node::Svg { rect, markup } => {
                let id = self.svg(markup.as_bytes())?;
                place(s, id, *rect);
            }
            Node::Image {
                rect,
                asset,
                svg,
                clip,
            } => {
                s.clip(clip, *rect, p.stats);
                let id = if let Some(id) = p.assets.get(asset) {
                    *id
                } else {
                    let bytes = p.scene.asset(*asset)?;
                    let id = if *svg {
                        self.svg(bytes)?
                    } else {
                        self.picture(bytes)?
                    };
                    p.assets.insert(*asset, id);
                    id
                };
                place(s, id, *rect);
            }
            Node::Raster { rect, index } => {
                let id = self.picture(p.scene.images.get(*index).ok_or("隔离图片缺失")?)?;
                place(s, id, *rect);
                p.stats.raster_count += 1;
            }
            Node::Gradient {
                rect,
                radii,
                coords,
                stops,
            } => {
                path(&mut s.ops, *rect, *radii);
                s.ops.push_str("W n\n");
                self.gradient(s, *rect, coords, stops)?;
            }
            Node::Text { rect, run } => {
                for sh in &run.shadows {
                    self.text(s, &p.fonts, run, *rect, sh.dx, sh.dy, sh.color, true);
                    if sh.blur > 0. {
                        p.stats.warnings.push("文字模糊阴影按硬投影输出".into());
                    }
                }
                self.text(s, &p.fonts, run, *rect, 0., 0., run.color, false);
                p.stats.line_count += 1;
            }
        }
        s.ops.push_str("Q\n");
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn text(
        &mut self,
        s: &mut Scope,
        fonts: &Fonts,
        run: &Text,
        [x, _, w, _]: Rect,
        dx: f32,
        dy: f32,
        c: Color,
        shadow: bool,
    ) {
        let glyphs = fonts.get(run);
        let mut pos = x + dx;
        let base = run.baseline + dy;
        s.ops.push_str("q\n");
        self.state(s, c[3] as f32 / 255., "normal");
        s.rgb(c, false);
        let mut active = None;
        let mut adjust = 0.;
        for (ch, adv) in run.text.chars().zip(&run.advances) {
            let g = glyphs[&ch];
            if active != Some(g.font) {
                if active.is_some() {
                    s.ops.push_str(">] TJ ET\n");
                }
                let key = s.bind("Font", "F", g.font);
                let shear = if g.slant { 0.21256 } else { 0. };
                let start = if run.writing.starts_with("vertical") {
                    pos + (w - g.width * run.size / 1000.) / 2.
                } else {
                    pos
                };
                let _ = write!(
                    s.ops,
                    "BT /{key} {} Tf 1 0 {shear} -1 {start} {base} Tm [<",
                    run.size
                );
                active = Some(g.font);
            } else if f32::abs(adjust) > 0.1 {
                let _ = write!(s.ops, "> {adjust} <");
            }
            let _ = write!(s.ops, "{:04X}", g.cid);
            adjust = g.width - adv * 1000. / run.size;
            pos += adv;
        }
        if active.is_some() {
            s.ops.push_str(">] TJ ET\n");
        }
        if !shadow {
            for (key, off) in [
                ("underline", 0.1),
                ("line-through", -0.32),
                ("overline", -0.85),
            ] {
                if run.decoration.contains(key) {
                    let _ = writeln!(
                        s.ops,
                        "{x} {} {w} {} re f",
                        base + off * run.size,
                        run.size / 16.
                    );
                }
            }
        }
        s.ops.push_str("Q\n");
    }
    fn svg(&mut self, data: &[u8]) -> Result<Ref, String> {
        let mut opts = usvg::Options::default();
        opts.image_href_resolver.resolve_string = Box::new(|_, _| None);
        if data.windows(5).any(|w| w == b"<text") {
            opts.fontdb_mut().load_system_fonts();
        }
        let tree = usvg::Tree::from_data(data, &opts).map_err(|e| format!("SVG 解析：{e}"))?;
        let (chunk, id) =
            svg2pdf::to_chunk(&tree, Default::default()).map_err(|e| e.to_string())?;
        let mut ids = HashMap::new();
        let mapped = chunk.renumber(|r| *ids.entry(r).or_insert_with(|| self.next.bump()));
        self.pdf.extend(&mapped);
        Ok(ids[&id])
    }
    fn picture(&mut self, data: &[u8]) -> Result<Ref, String> {
        let img = image::load_from_memory(data).map_err(|e| e.to_string())?;
        let mask = img.to_rgba8().pixels().map(|px| px[3]).collect::<Vec<_>>();
        self.bitmap(img.width(), img.height(), img.to_rgb8().as_raw(), &mask)
    }
    fn bitmap(&mut self, w: u32, h: u32, rgb: &[u8], alpha: &[u8]) -> Result<Ref, String> {
        let mut mask = None;
        let id = self.next.bump();
        for (data, gray) in [(alpha, true), (rgb, false)] {
            if gray && alpha.iter().all(|a| *a == 255) {
                continue;
            }
            let r = if gray { self.next.bump() } else { id };
            let compressed = compress(data)?;
            let mut im = self.pdf.image_xobject(r, &compressed);
            im.filter(Filter::FlateDecode);
            im.width(w as i32).height(h as i32).bits_per_component(8);
            if gray {
                im.color_space().device_gray();
                mask = Some(r);
            } else {
                im.color_space().device_rgb();
                if let Some(m) = mask {
                    im.s_mask(m);
                }
            }
        }
        Ok(id)
    }
    fn gradient(
        &mut self,
        s: &mut Scope,
        [x, y, w, h]: Rect,
        coords: &[f32],
        stops: &[(f32, Color)],
    ) -> Result<(), String> {
        if stops.len() < 2 || !matches!(coords.len(), 3 | 4) {
            return Err("渐变几何不完整".into());
        }
        let mut normalized = Vec::new();
        let mut last = 0.;
        for (i, &(pos, c)) in stops.iter().enumerate() {
            let t = pos.clamp(0., 1.);
            if i == 0 && t > 0. {
                normalized.push((0., c));
            }
            let t = if i > 0 { t.max(last + 0.00001) } else { t };
            normalized.push((t, c));
            last = t;
        }
        if last < 1. {
            normalized.push((1., stops.last().unwrap().1));
        }
        let mut upper = 1.;
        for (t, _) in normalized.iter_mut().rev() {
            *t = t.min(upper);
            upper = *t - 0.00001;
        }
        for gray in [true, false] {
            if gray && normalized.iter().all(|(_, c)| c[3] == 255) {
                continue;
            }
            let id = self.next.bump();
            let radial = coords.len() == 3;
            {
                let mut d = self.pdf.indirect(id).dict();
                d.pair(N(b"ShadingType"), if radial { 3 } else { 2 }).pair(
                    N(b"ColorSpace"),
                    if gray {
                        N(b"DeviceGray")
                    } else {
                        N(b"DeviceRGB")
                    },
                );
                let axis = if radial {
                    vec![coords[0], coords[1], 0., coords[0], coords[1], coords[2]]
                } else {
                    coords.to_vec()
                };
                d.insert(N(b"Coords")).array().items(axis);
                d.insert(N(b"Extend")).array().items([true, true]);
                let mut f = d.insert(N(b"Function")).dict();
                f.pair(N(b"FunctionType"), 3);
                f.insert(N(b"Domain")).array().items([0, 1]);
                f.insert(N(b"Bounds"))
                    .array()
                    .items(normalized[1..normalized.len() - 1].iter().map(|p| p.0));
                f.insert(N(b"Encode"))
                    .array()
                    .items((1..normalized.len()).flat_map(|_| [0, 1]));
                let mut functions = f.insert(N(b"Functions")).array();
                for pair in normalized.windows(2) {
                    let mut sub = functions.push().dict();
                    sub.pair(N(b"FunctionType"), 2).pair(N(b"N"), 1);
                    sub.insert(N(b"Domain")).array().items([0, 1]);
                    for (key, c) in [(N(b"C0"), pair[0].1), (N(b"C1"), pair[1].1)] {
                        let col = if gray { &c[3..] } else { &c[..3] };
                        sub.insert(key)
                            .array()
                            .items(col.iter().map(|v| *v as f32 / 255.));
                    }
                }
            }
            if gray {
                let form = self.next.bump();
                let gs = self.next.bump();
                let mut sub = Scope::default();
                let key = sub.bind("Shading", "Sh", id);
                let stream = format!("/{key} sh\n");
                {
                    let mut f = self.pdf.form_xobject(form, stream.as_bytes());
                    f.bbox(Bounds::new(x, y, x + w, y + h));
                    group(&mut f, true);
                    sub.write(&mut f);
                }
                self.pdf
                    .indirect(gs)
                    .dict()
                    .pair(N(b"Type"), N(b"ExtGState"))
                    .insert(N(b"SMask"))
                    .dict()
                    .pair(N(b"S"), N(b"Luminosity"))
                    .pair(N(b"G"), form);
                let key = s.bind("ExtGState", "GS", gs);
                let _ = writeln!(s.ops, "/{key} gs");
            } else {
                let key = s.bind("Shading", "Sh", id);
                let _ = writeln!(s.ops, "/{key} sh");
            }
        }
        Ok(())
    }
}
fn place(s: &mut Scope, id: Ref, [x, y, w, h]: Rect) {
    s.transform([w, 0., 0., -h, x, y + h]);
    s.invoke(id);
}
