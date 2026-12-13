//! 先按样式汇总字符再实例化，确保同一页的多行共用字子集。
use crate::scene::{Node, PaintScene, Text};
use pdf_writer::{Name as N, Pdf, Ref, Str};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use ttf_parser::Face;

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone)]
struct Style {
    family: String,
    weight: u16,
    italic: bool,
    axes: Vec<([u8; 4], u32)>,
}
impl From<&Text> for Style {
    fn from(run: &Text) -> Self {
        let mut axes = BTreeMap::from([(*b"wght", (run.weight as f32).to_bits())]);
        for (tag, value) in &run.axes {
            if let Ok(key) = tag.as_bytes().try_into() {
                axes.insert(key, value.to_bits());
            }
        }
        Self {
            family: run.family.clone(),
            weight: run.weight,
            italic: run.italic,
            axes: axes.into_iter().collect(),
        }
    }
}
#[derive(Clone, Copy)]
pub struct Glyph {
    pub font: Ref,
    pub cid: u16,
    pub width: f32,
    pub slant: bool,
}
#[derive(Default)]
pub struct Fonts(BTreeMap<Style, BTreeMap<char, Glyph>>);
impl Fonts {
    pub fn get(&self, run: &Text) -> &BTreeMap<char, Glyph> {
        &self.0[&Style::from(run)]
    }
    pub fn load(
        scene: &PaintScene,
        pdf: &mut Pdf,
        next: &mut Ref,
        warnings: &mut Vec<String>,
    ) -> Result<Self, String> {
        fn collect(nodes: &[Node], out: &mut BTreeMap<Style, BTreeSet<char>>) {
            for node in nodes {
                match node {
                    Node::Text { run, .. } => {
                        out.entry(run.into()).or_default().extend(run.text.chars())
                    }
                    Node::Group { children, .. } => collect(children, out),
                    _ => {}
                }
            }
        }
        let mut needed = BTreeMap::new();
        collect(&scene.root, &mut needed);
        let mut result = Self::default();
        for (style, mut chars) in needed {
            let map = result.0.entry(style.clone()).or_default();
            for family in style
                .family
                .split(',')
                .map(|s| s.trim().trim_matches(['"', '\'']))
                .chain(["Microsoft YaHei", "SimSun", "Arial"])
            {
                if chars.is_empty() {
                    break;
                }
                let family = match family {
                    "sans-serif" => "Arial",
                    "serif" => "Times New Roman",
                    "monospace" => "Consolas",
                    s => s,
                };
                let mut locals: Vec<_> = scene
                    .faces
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| f.family.eq_ignore_ascii_case(family))
                    .collect();
                // CSS Fonts 4: 同家族多 @font-face 按字形样式、字重距离，同档后声明优先。
                locals.sort_by_key(|(idx, f)| {
                    (
                        f.italic != style.italic,
                        style
                            .weight
                            .abs_diff(style.weight.clamp(f.min.min(f.max), f.min.max(f.max))),
                        std::cmp::Reverse(*idx),
                    )
                });
                let mut candidates = Vec::new();
                for (_, local) in locals {
                    let bytes = scene.asset(local.asset)?;
                    if Face::parse(bytes, 0).is_ok() {
                        candidates.push((Arc::clone(bytes), 0, Some(local)));
                    } else {
                        warnings.push(format!("无法嵌入字体 {family}，改用本机字体"));
                    }
                }
                if candidates.is_empty() {
                    if let Some((data, index)) =
                        vb_render::text::font_data_for_style(family, style.weight, style.italic)
                    {
                        candidates.push((data, index, None));
                    }
                }
                for (data, index, local_face) in candidates {
                    if chars.is_empty() {
                        break;
                    }
                    let Ok(mut face) = Face::parse(&data, index as u32) else {
                        continue;
                    };
                    let mut coords = Vec::new();
                    for &(tag, bits) in &style.axes {
                        let value = f32::from_bits(bits);
                        face.set_variation(ttf_parser::Tag::from_bytes(&tag), value);
                        coords.push((subsetter::Tag::new(&tag), value));
                    }
                    let gids: BTreeMap<_, _> = chars
                        .iter()
                        .filter(|&&c| local_face.is_none_or(|f| f.covers(c)))
                        .filter_map(|&c| face.glyph_index(c).map(|id| (c, id.0)))
                        .collect();
                    if gids.is_empty() {
                        continue;
                    }
                    let ids: Vec<_> = gids
                        .values()
                        .copied()
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    let remap = subsetter::GlyphRemapper::new_from_glyphs_sorted(&ids);
                    let sub =
                        subsetter::subset_with_variations(&data, index as u32, &coords, &remap)
                            .map_err(|e| format!("字体 {family} 子集化失败：{e:?}"))?;
                    let font = next.bump();
                    let child = next.bump();
                    let descriptor = next.bump();
                    let file = next.bump();
                    let unicode = next.bump();
                    let post = face
                        .names()
                        .into_iter()
                        .filter(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
                        .find_map(|n| {
                            n.to_string().or_else(|| {
                                n.name
                                    .is_ascii()
                                    .then(|| String::from_utf8_lossy(n.name).into_owned())
                            })
                        })
                        .unwrap_or_else(|| "KilnFont".into());
                    let base = format!("{}+{}", crate::pdf::subset_tag(&sub), post);
                    let base = N(base.as_bytes());
                    let k = 1000. / face.units_per_em() as f32;
                    let mut pairs = BTreeMap::new();
                    for (c, gid) in gids {
                        let cid = remap.get(gid).ok_or("字体子集缺少 CID")?;
                        let width =
                            face.glyph_hor_advance(ttf_parser::GlyphId(gid))
                                .unwrap_or(face.units_per_em()) as f32
                                * k;
                        pairs.insert(cid, (c, width));
                        chars.remove(&c);
                        map.insert(
                            c,
                            Glyph {
                                font,
                                cid,
                                width,
                                slant: style.italic && !face.is_italic(),
                            },
                        );
                    }
                    let cff = sub.starts_with(b"OTTO");
                    {
                        let mut d = pdf.indirect(font).dict();
                        d.pair(N(b"Type"), N(b"Font"))
                            .pair(N(b"Subtype"), N(b"Type0"))
                            .pair(N(b"BaseFont"), base)
                            .pair(N(b"Encoding"), N(b"Identity-H"))
                            .pair(N(b"ToUnicode"), unicode);
                        d.insert(N(b"DescendantFonts")).array().item(child);
                    }
                    {
                        let mut d = pdf.indirect(child).dict();
                        d.pair(N(b"Type"), N(b"Font"))
                            .pair(
                                N(b"Subtype"),
                                if cff {
                                    N(b"CIDFontType0")
                                } else {
                                    N(b"CIDFontType2")
                                },
                            )
                            .pair(N(b"BaseFont"), base)
                            .pair(N(b"FontDescriptor"), descriptor);
                        if !cff {
                            d.pair(N(b"CIDToGIDMap"), N(b"Identity"));
                        }
                        d.insert(N(b"CIDSystemInfo"))
                            .dict()
                            .pair(N(b"Registry"), Str(b"Adobe"))
                            .pair(N(b"Ordering"), Str(b"Identity"))
                            .pair(N(b"Supplement"), 0);
                        let mut widths = d.insert(N(b"W")).array();
                        for (&cid, &(_, width)) in &pairs {
                            widths.item(cid as i32);
                            widths.push().array().item(width);
                        }
                    }
                    {
                        let mut d = pdf.indirect(descriptor).dict();
                        let bb = face.global_bounding_box();
                        d.pair(N(b"Type"), N(b"FontDescriptor"))
                            .pair(N(b"FontName"), base)
                            .pair(N(b"Flags"), if face.is_italic() { 68 } else { 4 })
                            .pair(N(b"ItalicAngle"), face.italic_angle())
                            .pair(N(b"Ascent"), face.ascender() as f32 * k)
                            .pair(N(b"Descent"), face.descender() as f32 * k)
                            .pair(
                                N(b"CapHeight"),
                                face.capital_height().unwrap_or(face.ascender()) as f32 * k,
                            )
                            .pair(N(b"StemV"), 40 + style.weight as i32 / 8)
                            .pair(
                                if cff {
                                    N(b"FontFile3")
                                } else {
                                    N(b"FontFile2")
                                },
                                file,
                            );
                        d.insert(N(b"FontBBox"))
                            .array()
                            .items([bb.x_min, bb.y_min, bb.x_max, bb.y_max].map(|n| n as f32 * k));
                    }
                    if cff {
                        pdf.stream(file, &sub).pair(N(b"Subtype"), N(b"OpenType"));
                    } else {
                        pdf.stream(file, &sub).pair(N(b"Length1"), sub.len() as i32);
                    }
                    let mut cmap=String::from("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n");
                    for block in pairs.into_iter().collect::<Vec<_>>().chunks(100) {
                        cmap.push_str(&format!("{} beginbfchar\n", block.len()));
                        for &(cid, (c, _)) in block {
                            let mut buf = [0; 2];
                            let hex: String = c
                                .encode_utf16(&mut buf)
                                .iter()
                                .map(|u| format!("{u:04X}"))
                                .collect();
                            cmap.push_str(&format!("<{cid:04X}> <{hex}>\n"));
                        }
                        cmap.push_str("endbfchar\n");
                    }
                    cmap.push_str(
                        "endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n",
                    );
                    pdf.stream(unicode, cmap.as_bytes());
                }
            }
            if !chars.is_empty() {
                return Err(format!(
                    "无法为 {} 匹配 {} 个字形，首个 U+{:04X}",
                    style.family,
                    chars.len(),
                    *chars.first().unwrap() as u32
                ));
            }
        }
        Ok(result)
    }
}
