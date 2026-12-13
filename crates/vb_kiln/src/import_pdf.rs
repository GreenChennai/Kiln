//! 外部 PDF/AI 导入(M4,Q11=A):pdfium 提取 → 场景图 → 规范化 HTML。
//!
//! 设计:pdfium.dll 动态绑定(缺席时显式报错,Kiln 其余功能不受影响);
//! 页 → 画板(pt→px = ×4/3,96dpi);文本对象 → 文本节点(按对象边界
//! 定位,颜色/字号取自对象);winding-fill 的 MoveTo/LineTo 填充路径 → 可编辑矢量节点;
//! BezierTo/Unknown/EvenOdd 或无效路径退化为边界盒;图像对象 → PNG 落盘
//! + 图像节点。.ai 按 artboard ADR-0008(PDF 兼容流)同路。
//!
//! 已知边界(v1):文本按对象粒度(不重建行内混排);曲线控制点与 EvenOdd 不保真;
//! Form/XObject 不递归.

use std::path::{Path, PathBuf};

use vb_doc::model::NodeId;
use vb_doc::model::{Document, Geom, Node, NodeKind, TextMode};

use pdfium_render::prelude::*;

/// 定位 pdfium.dll:环境变量 PDFIUM_DLL → exe 目录 → 常见工具目录。
fn find_pdfium_dll() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("PDFIUM_DLL") {
        let p = PathBuf::from(p);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("pdfium.dll");
            if p.exists() {
                return Some(p);
            }
        }
    }
    for p in [
        "E:\\Tools\\pdfium\\pdfium.dll",
        "C:\\Tools\\pdfium\\pdfium.dll",
    ] {
        let p = PathBuf::from(p);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn bind() -> Result<Pdfium, String> {
    let dll = find_pdfium_dll().ok_or_else(|| {
        "PDF 导入需要 pdfium.dll(未找到):设置 PDFIUM_DLL 环境变量,或将 pdfium.dll 放到 exe 同目录 / E:\\Tools\\pdfium\\".to_string()
    })?;
    let bindings = Pdfium::bind_to_library(dll)
        .or_else(|_| Pdfium::bind_to_system_library())
        .map_err(|e| format!("pdfium.dll 绑定失败:{e}"))?;
    Ok(Pdfium::new(bindings))
}

const PT_TO_PX: f64 = 4.0 / 3.0; // 72dpi → 96dpi

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PdfPathVerb {
    MoveTo,
    LineTo,
    Unsupported,
}

#[derive(Debug, Clone, Copy)]
struct PdfPathSegmentInput {
    verb: PdfPathVerb,
    x: f64,
    y: f64,
    close: bool,
}

/// Convert only the segment subset whose geometry pdfium-render exposes losslessly.
/// Control points for BezierTo are unavailable in its public wrapper, so callers can
/// retain the existing bounds-box approximation when this returns None.
fn pdf_linear_path(
    segments: &[PdfPathSegmentInput],
    bounds_left: f64,
    bounds_top: f64,
    fill_mode: PdfPathFillMode,
) -> Option<vb_common::geom::BezPath> {
    if !matches!(fill_mode, PdfPathFillMode::Winding)
        || !bounds_left.is_finite()
        || !bounds_top.is_finite()
    {
        return None;
    }
    let mut path = vb_common::geom::BezPath::new();
    let mut has_move = false;
    for segment in segments {
        if !segment.x.is_finite() || !segment.y.is_finite() {
            return None;
        }
        let point = vb_common::geom::Point::new(
            (segment.x - bounds_left) * PT_TO_PX,
            (bounds_top - segment.y) * PT_TO_PX,
        );
        match segment.verb {
            PdfPathVerb::MoveTo => {
                path.move_to(point);
                has_move = true;
            }
            PdfPathVerb::LineTo if has_move => path.line_to(point),
            PdfPathVerb::LineTo | PdfPathVerb::Unsupported => return None,
        }
        if segment.close {
            path.close_path();
        }
    }
    has_move.then_some(path)
}

fn attach(doc: &mut Document, ab: NodeId, n: Node) -> NodeId {
    let id = doc.nodes.insert(n);
    doc.nodes.get_mut(ab).unwrap().children.push(id);
    doc.nodes.get_mut(id).unwrap().parent = Some(ab);
    id
}

/// 导入 PDF/AI → Document(每页一个画板,页序即画板序)。
/// `assets_dir`:图像落盘目录(None = 不落盘,图像跳过)。
pub fn import_pdf_to_doc(
    pdf_path: &Path,
    assets_dir: Option<&Path>,
) -> Result<(Document, Vec<String>), String> {
    let pdfium = bind()?;
    let doc = pdfium
        .load_pdf_from_file(pdf_path.to_str().ok_or("路径非 UTF-8")?, None)
        .map_err(|e| format!("PDF 打开失败:{e}"))?;
    let mut warnings = Vec::new();
    let mut document = Document::new_empty("", "zh-CN");

    // v1 上限 20 页:超出部分不再静默丢弃(降级必须可观测,ADR-0046)
    const MAX_PAGES: i32 = 20;
    let total_pages = doc.pages().len();
    if total_pages > MAX_PAGES {
        warnings.push(format!(
            "PDF 共 {total_pages} 页,仅导入前 {MAX_PAGES} 页(超出部分丢弃)"
        ));
    }
    let page_count = total_pages.min(MAX_PAGES);
    for page_idx in 0..page_count {
        let page = doc
            .pages()
            .get(page_idx)
            .map_err(|e| format!("页 {page_idx} 读取失败:{e}"))?;
        let pw = page.width().value as f64 * PT_TO_PX;
        let ph = page.height().value as f64 * PT_TO_PX;
        let ab = document.new_artboard(&format!("第 {} 页", page_idx + 1), pw, ph);

        for obj in page.objects().iter() {
            let Ok(bounds) = obj.bounds() else { continue };
            // PDF 坐标:左下原点 → 画布坐标(左上原点)
            let x = bounds.left().value as f64 * PT_TO_PX;
            let w = (bounds.right().value - bounds.left().value) as f64 * PT_TO_PX;
            let y = ph - bounds.top().value as f64 * PT_TO_PX;
            let h = (bounds.top().value - bounds.bottom().value) as f64 * PT_TO_PX;
            // v1:pdfium-render 0.9 未暴露对象取色 API,文本统一深墨、
            // 路径统一浅灰(记录于流程表 M4 已知边界)
            let hex = match obj.object_type() {
                // vb-token-ok:导入近似色(文档内容色,非 UI 皮肤)
                PdfPageObjectType::Path => "#e8e8e4".to_string(),
                // vb-token-ok:导入文本默认墨色(文档内容色)
                _ => "#1a1a1a".to_string(),
            };

            match obj.object_type() {
                PdfPageObjectType::Text => {
                    let Some(text_obj) = obj.as_text_object() else {
                        continue;
                    };
                    let text = text_obj.text();
                    if text.trim().is_empty() || w < 1.0 {
                        continue;
                    }
                    let fs = (h * 0.78).max(6.0);
                    let sid = document.alloc_sid();
                    let mut n = Node::new(
                        NodeKind::Text {
                            text,
                            mode: TextMode::Point,
                            segments: Vec::new(),
                        },
                        "文本",
                        sid,
                    );
                    n.tag = "p".to_string();
                    n.geom = Geom {
                        x,
                        y,
                        w: w.max(10.0),
                        h: h.max(fs),
                    };
                    n.authored = [true, true, true, true];
                    n.style_set("font-size", &format!("{}px", fs.round()));
                    n.style_set("color", &hex);
                    n.style_set("white-space", "nowrap");
                    attach(&mut document, ab, n);
                }
                PdfPageObjectType::Image => {
                    let Some(dir) = assets_dir else { continue };
                    let Some(img_obj) = obj.as_image_object() else {
                        continue;
                    };
                    let Ok(img) = img_obj.get_raw_image() else {
                        warnings.push("图像对象提取失败(已跳过)".into());
                        continue;
                    };
                    if std::fs::create_dir_all(dir).is_err() {
                        warnings.push("图像落盘失败(已跳过)".into());
                        continue;
                    }
                    // Atomically reserve a fresh name, including across imports and
                    // when multiple objects have identical rounded coordinates.
                    let stem = format!("img-p{}-{:.0}-{:.0}", page_idx + 1, x, y);
                    let mut suffix = 0u64;
                    let file_name = loop {
                        let name = if suffix == 0 {
                            format!("{stem}.png")
                        } else {
                            format!("{stem}-{suffix}.png")
                        };
                        let path = dir.join(&name);
                        match std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&path)
                        {
                            Ok(mut file) => {
                                if img.write_to(&mut file, image::ImageFormat::Png).is_err() {
                                    drop(file);
                                    let _ = std::fs::remove_file(&path);
                                    break None;
                                }
                                break Some(name);
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                                let Some(next) = suffix.checked_add(1) else {
                                    break None;
                                };
                                suffix = next;
                            }
                            Err(_) => break None,
                        }
                    };
                    let Some(file_name) = file_name else {
                        warnings.push("图像落盘失败(已跳过)".into());
                        continue;
                    };
                    let sid = document.alloc_sid();
                    let src = format!("assets/{file_name}");
                    let mut n = Node::new(NodeKind::Image { src: src.clone() }, "图像", sid);
                    n.attrs.insert("src".into(), src);
                    n.geom = Geom {
                        x,
                        y,
                        w: w.max(4.0),
                        h: h.max(4.0),
                    };
                    n.authored = [true, true, true, true];
                    attach(&mut document, ab, n);
                }
                PdfPageObjectType::Path => {
                    let Some(path_obj) = obj.as_path_object() else {
                        continue;
                    };
                    let Ok(fill_mode) = path_obj.fill_mode() else {
                        continue;
                    };
                    if matches!(fill_mode, PdfPathFillMode::None) || w < 1.0 || h < 1.0 {
                        continue;
                    }
                    let pdf_segments = path_obj.segments();
                    let mut segments = Vec::with_capacity(pdf_segments.len() as usize);
                    let mut segment_read_failed = false;
                    for index in 0..pdf_segments.len() {
                        let Ok(segment) = pdf_segments.get(index) else {
                            segment_read_failed = true;
                            break;
                        };
                        let (point_x, point_y) = segment.point();
                        let verb = match segment.segment_type() {
                            PdfPathSegmentType::MoveTo => PdfPathVerb::MoveTo,
                            PdfPathSegmentType::LineTo => PdfPathVerb::LineTo,
                            PdfPathSegmentType::BezierTo | PdfPathSegmentType::Unknown => {
                                PdfPathVerb::Unsupported
                            }
                        };
                        segments.push(PdfPathSegmentInput {
                            verb,
                            x: point_x.value as f64,
                            y: point_y.value as f64,
                            close: segment.is_close(),
                        });
                    }
                    let path = (!segment_read_failed)
                        .then(|| {
                            pdf_linear_path(
                                &segments,
                                bounds.left().value as f64,
                                bounds.top().value as f64,
                                fill_mode,
                            )
                        })
                        .flatten();
                    if let Some(path) = path {
                        let sid = document.alloc_sid();
                        let mut n = Node::new(NodeKind::Vector { path }, "路径", sid);
                        n.geom = Geom {
                            x,
                            y,
                            w: w.max(1.0),
                            h: h.max(1.0),
                        };
                        n.authored = [true, true, true, true];
                        n.style_set("fill", &hex);
                        attach(&mut document, ab, n);
                    } else {
                        warnings.push(
                            "PDF 路径含不支持的曲线、填充规则或无效段，已用边界盒近似".into(),
                        );
                        let sid = document.alloc_sid();
                        let mut n = Node::new(NodeKind::Box, "矩形", sid);
                        n.geom = Geom {
                            x,
                            y,
                            w: w.max(1.0),
                            h: h.max(1.0),
                        };
                        n.authored = [true, true, true, true];
                        n.style_set("background-color", &hex);
                        attach(&mut document, ab, n);
                    }
                }
                PdfPageObjectType::XObjectForm => {
                    warnings.push("PDF Form/XObject 未递归展开(已跳过)".into());
                }
                _ => {}
            }
        }
    }
    if document.artboards.is_empty() {
        return Err("PDF 无页面".into());
    }
    Ok((document, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_common::geom::PathEl;

    fn segment(verb: PdfPathVerb, x: f64, y: f64, close: bool) -> PdfPathSegmentInput {
        PdfPathSegmentInput { verb, x, y, close }
    }

    #[test]
    fn line_path_converts_to_local_pixels_and_closes() {
        let path = pdf_linear_path(
            &[
                segment(PdfPathVerb::MoveTo, 10.0, 50.0, false),
                segment(PdfPathVerb::LineTo, 30.0, 50.0, false),
                segment(PdfPathVerb::LineTo, 30.0, 20.0, true),
            ],
            10.0,
            50.0,
            PdfPathFillMode::Winding,
        )
        .expect("closed line-only PDF paths are supported");
        let elements = path.elements();
        assert_eq!(elements.len(), 4);
        assert!(
            matches!(elements.first(), Some(PathEl::MoveTo(point)) if point.x == 0.0 && point.y == 0.0)
        );
        assert!(
            matches!(elements.get(1), Some(PathEl::LineTo(point)) if (point.x - 80.0 / 3.0).abs() < 1.0e-9 && point.y == 0.0)
        );
        assert!(
            matches!(elements.get(2), Some(PathEl::LineTo(point)) if (point.x - 80.0 / 3.0).abs() < 1.0e-9 && (point.y - 40.0).abs() < 1.0e-9)
        );
        assert!(matches!(elements.get(3), Some(PathEl::ClosePath)));
    }

    #[test]
    fn unsupported_curve_incomplete_path_and_even_odd_keep_the_box_fallback() {
        assert!(pdf_linear_path(
            &[
                segment(PdfPathVerb::MoveTo, 10.0, 50.0, false),
                segment(PdfPathVerb::Unsupported, 20.0, 40.0, false),
            ],
            10.0,
            50.0,
            PdfPathFillMode::Winding,
        )
        .is_none());
        assert!(pdf_linear_path(
            &[segment(PdfPathVerb::LineTo, 20.0, 40.0, false)],
            10.0,
            50.0,
            PdfPathFillMode::Winding,
        )
        .is_none());
        assert!(pdf_linear_path(
            &[
                segment(PdfPathVerb::MoveTo, 10.0, 50.0, false),
                segment(PdfPathVerb::LineTo, 30.0, 50.0, false),
            ],
            10.0,
            50.0,
            PdfPathFillMode::EvenOdd,
        )
        .is_none());
    }
}
