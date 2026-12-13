//! CPU 渲染快照测试(设计文档 10 篇 §四门禁 4 的 v0.1 版):
//! 导入示例落地页 → DrawList → CPU 光栅 → PNG 结构断言。
//! 像素级基线比对随 vello_cpu 统一接入(ADR-0016)。

use std::path::{Path, PathBuf};

use image::GenericImageView;

use vb_doc::import::import_project;
use vb_render::cpu;

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR = crates/vb_render
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn cpu_render_landing_hero_png() {
    let dir = repo_root().join("examples").join("landing");
    let r = import_project(&dir).expect("示例项目应可导入");
    assert!(!r.doc.artboards.is_empty());

    let hero = r.doc.artboards[0];
    let list = vb_render::encode::encode_artboard(&r.doc, hero).expect("编码");
    assert!(list.w > 0.0 && list.h > 0.0);
    assert!(list.items.len() >= 5, "Hero 画板应至少 5 个绘制项");

    let out = cpu::render_png(&list, 1.0, false, Some(&dir)).expect("CPU 渲染");
    // PNG 头
    assert_eq!(&out.png[..8], b"\x89PNG\r\n\x1a\n");
    assert!(out.png.len() > 10_000, "PNG 应有实质内容");

    // @2x:尺寸翻倍
    let out2 = cpu::render_png(&list, 2.0, false, Some(&dir)).expect("CPU 渲染 @2x");
    assert!(out2.png.len() > out.png.len() * 3 / 2, "@2x 内容应显著更多");

    // 解码验证尺寸
    let img = image::load_from_memory(&out2.png).expect("PNG 解码");
    assert_eq!(img.width(), (list.w * 2.0).round() as u32);
    assert_eq!(img.height(), (list.h * 2.0).round() as u32);
}

#[test]
fn cancellable_artboard_projection_stops_at_requested_node_probe() {
    let project_dir =
        std::env::temp_dir().join(format!("vb-cancellable-encode-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&project_dir);
    std::fs::create_dir_all(&project_dir).expect("create fixture project");

    let mut children = String::new();
    for index in 0..64 {
        children.push_str(&format!(
            r#"<div data-vb-id="n{index:05}" style="left:1px;top:1px;width:2px;height:2px;background:#123456"></div>"#
        ));
    }
    let html = format!(
        r#"<!DOCTYPE html><html><body><section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB" style="width:100px;height:100px">{children}</section></body></html>"#
    );
    std::fs::write(project_dir.join("index.html"), html).expect("write fixture");
    let imported = import_project(&project_dir).expect("import fixture project");
    let artboard = imported.doc.artboards[0];

    let mut probes = 0;
    let result = vb_render::encode::encode_artboard_cancellable(&imported.doc, artboard, || {
        probes += 1;
        probes == 32
    });

    assert!(matches!(
        result,
        Err(vb_doc::VbError::Unsupported(message)) if message.contains("cancelled")
    ));
    assert_eq!(probes, 32, "projection must stop at the cancellation probe");
    std::fs::remove_dir_all(&project_dir).expect("remove fixture project");
}

#[test]
fn cpu_render_text_and_frozen_warn() {
    // 文本 → 占位条 warning;脚本/冻结 → 占位 warning(ADR-0016/0017)
    let dir = std::env::temp_dir().join(format!("vb-render-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("index.html"),
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head><meta charset="UTF-8"><title>t</title></head>
<body>
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB">
    <h1 class="t" data-vb-id="t00001" data-vb-name="标题" style="left: 10px; top: 10px; width: 300px; height: 60px; color: #fff; font-size: 48px;">你好</h1>
    <svg data-vb-id="s00001" viewBox="0 0 1 1"><path d="M0 0"></path></svg>
  </section>
</body>
</html>
"#,
    )
    .unwrap();

    let r = import_project(&dir).unwrap();
    let ab = r.doc.artboards[0];
    let list = vb_render::encode::encode_artboard(&r.doc, ab).unwrap();
    let out = cpu::render_png(&list, 1.0, true, Some(&dir)).unwrap();
    // C4 后文本走真字形管线,不再有占位条警告;冻结块仍为占位
    assert!(
        !out.warnings.iter().any(|w| w.contains("占位条")),
        "文本应有真字形:{:?}",
        out.warnings
    );
    assert!(out.warnings.iter().any(|w| w.contains("冻结块")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_project_writes_files() {
    let dir = std::env::temp_dir().join(format!("vb-export-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("index.html"),
        "<!DOCTYPE html>\n<html><body></body></html>",
    )
    .unwrap();

    let r = import_project(&dir).unwrap();
    let written = vb_doc::export::write_project(&r.doc, &dir).unwrap();
    assert!(written.iter().any(|p| p.ends_with("index.html")));
    assert!(written.iter().any(|p| p.ends_with("main.css")));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 15 号计划 A2:所见即所得修复(渐变偏移/透明导出/方向关键字/节点透明度)
// ---------------------------------------------------------------------------

/// 带一个节点的最小文档构造器:left/top/width/height/extra_style。
fn one_node_doc(
    dir: &Path,
    left: f64,
    top: f64,
    w: f64,
    h: f64,
    extra_style: &str,
) -> vb_doc::Document {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("index.html"),
        format!(
            r#"<!DOCTYPE html>
<html lang="zh-CN">
<head><meta charset="UTF-8"><title>t</title></head>
<body>
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB">
    <div data-vb-id="n00001" style="position:absolute; left:{left}px; top:{top}px; width:{w}px; height:{h}px; {extra_style}"></div>
  </section>
</body>
</html>
"#
        ),
    )
    .unwrap();
    import_project(dir).expect("导入").doc
}

fn sample(img: &image::DynamicImage, x: u32, y: u32) -> [u8; 4] {
    img.get_pixel(x, y).0
}

/// W1:非原点节点的线性渐变必须有方向(此前整块被 Pad 成末档色)。
#[test]
fn linear_gradient_reaches_non_origin_node() {
    let dir = std::env::temp_dir().join(format!("vb-grad-{}", std::process::id()));
    let doc = one_node_doc(
        &dir,
        200.0,
        100.0,
        100.0,
        100.0,
        "background-image: linear-gradient(180deg, #ff0000, #0000ff);",
    );
    let ab = doc.artboards[0];
    let list = vb_render::encode::encode_artboard_opts(&doc, ab, true).expect("编码");
    let out = cpu::render_png(&list, 1.0, true, Some(&dir)).expect("渲染");
    let img = image::load_from_memory(&out.png).unwrap();
    let top = sample(&img, 250, 115);
    let bottom = sample(&img, 250, 185);
    assert!(
        top[0] > 180 && top[2] < 120,
        "节点上缘应为红,实际 rgba={top:?}"
    );
    assert!(
        bottom[2] > 180 && bottom[0] < 120,
        "节点下缘应为蓝,实际 rgba={bottom:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// W3:节点 opacity 必须作用于渐变填充(CPU 端此前完全忽略)。
#[test]
fn node_opacity_applies_to_gradient() {
    let dir = std::env::temp_dir().join(format!("vb-grad-op-{}", std::process::id()));
    let doc = one_node_doc(
        &dir,
        0.0,
        0.0,
        100.0,
        100.0,
        "opacity: 0.5; background-image: linear-gradient(180deg, #ff0000, #ff0000);",
    );
    let ab = doc.artboards[0];
    let list = vb_render::encode::encode_artboard_opts(&doc, ab, true).expect("编码");
    let out = cpu::render_png(&list, 1.0, true, Some(&dir)).expect("渲染");
    let img = image::load_from_memory(&out.png).unwrap();
    let px = sample(&img, 50, 50);
    assert!(
        (px[3] as i32 - 127).abs() <= 6,
        "半透明节点渐变的 alpha 应≈127,实际 {px:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 回归:rgba() 色标渐变必须存活(CSS 规范化把 rgba 内逗号重写为带空格,
/// 色标按空白切分曾在 "rgba(24," 处断开 → 半透明渐变(veil)整块静默丢失)。
#[test]
fn rgba_stop_gradient_survives_normalize_and_encode() {
    let dir = std::env::temp_dir().join(format!("vb-veil-reg-{}", std::process::id()));
    let doc = one_node_doc(
        &dir,
        0.0,
        0.0,
        400.0,
        300.0,
        "background: linear-gradient(180deg, rgba(24,17,9,.55) 0%, rgba(24,17,9,.18) 40%, rgba(24,17,9,.72) 100%);",
    );
    let ab = doc.artboards[0];
    let list = vb_render::encode::encode_artboard_opts(&doc, ab, true).expect("编码");
    let grad = list
        .items
        .iter()
        .find_map(|it| match &it.fill {
            Some(vb_render::encode::FillDef::LinearGradient { angle_css, stops }) => {
                Some((*angle_css, stops.clone()))
            }
            _ => None,
        })
        .expect("rgba 色标渐变应在编码后存活");
    assert!((grad.0 - 180.0).abs() < 1e-6);
    assert_eq!(grad.1.len(), 3, "3 个色标全保留,实际 {:?}", grad.1);
    assert!(
        (grad.1[0].color[3] - 0.55).abs() < 0.01,
        "stop0 alpha={:?}",
        grad.1[0]
    );
    assert!((grad.1[1].pos - 0.4).abs() < 1e-6, "stop1 pos 应为 0.4");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 回归:radial-gradient 命名色首个色标不再被形状启发式吞掉。
#[test]
fn radial_named_color_first_stop_survives() {
    let doc_doc = vb_doc::Document::new_empty("", "zh-CN");
    let (cx, cy, stops) =
        vb_render::encode::parse_radial_gradient(&doc_doc, "radial-gradient(red, blue 70%)")
            .expect("命名色径向渐变应解析成功");
    assert_eq!(stops.len(), 2);
    assert!((cx - 0.5).abs() < 1e-6 && (cy - 0.5).abs() < 1e-6);
    assert!((stops[1].pos - 0.7).abs() < 1e-6);
}

/// W2:--transparent 导出必须真的透明(此前底色矩形无条件铺满)。
#[test]
fn transparent_export_is_actually_transparent() {
    let dir = std::env::temp_dir().join(format!("vb-tsp-{}", std::process::id()));
    let doc = one_node_doc(&dir, 10.0, 10.0, 50.0, 50.0, "background-color: #123456;");
    let ab = doc.artboards[0];
    let list = vb_render::encode::encode_artboard_opts(&doc, ab, true).expect("编码");
    let out = cpu::render_png(&list, 1.0, true, Some(&dir)).expect("渲染");
    let img = image::load_from_memory(&out.png).unwrap();
    let corner = sample(&img, 0, 0);
    assert_eq!(corner[3], 0, "透明导出四角 alpha 应为 0,实际 {corner:?}");

    let list2 = vb_render::encode::encode_artboard_opts(&doc, ab, false).expect("编码");
    let out2 = cpu::render_png(&list2, 1.0, false, Some(&dir)).expect("渲染");
    let img2 = image::load_from_memory(&out2.png).unwrap();
    assert_eq!(sample(&img2, 0, 0)[3], 255, "默认导出应有不透明底");
    let _ = std::fs::remove_dir_all(&dir);
}

/// W6:方向关键字与 turn 单位解析(此前 `to right` 被当色标吞掉)。
#[test]
fn gradient_direction_keywords_parse() {
    let doc = vb_doc::Document::new_default();
    let p = |v: &str| vb_render::encode::parse_linear_gradient(&doc, v, 100.0, 50.0);

    let (angle, stops) = p("linear-gradient(to right, #ff0000, #0000ff)").expect("to right");
    assert!(
        (angle - 90.0).abs() < 1e-9,
        "to right 应为 90°,实际 {angle}"
    );
    assert_eq!(stops.len(), 2);
    assert!((stops[0].pos - 0.0).abs() < 1e-6 && (stops[1].pos - 1.0).abs() < 1e-6);

    // to top right:α = atan(h/w) = atan(0.5) ≈ 26.565°
    let (angle, _) = p("linear-gradient(to top right, #ff0000, #0000ff)").expect("corner");
    assert!((angle - 26.565_051).abs() < 1e-3, "实际 {angle}");

    let (angle, _) = p("linear-gradient(0.5turn, #ff0000, #0000ff)").expect("turn");
    assert!((angle - 180.0).abs() < 1e-9);

    // 命名色开头不得被误判为方向
    let (angle, stops) = p("linear-gradient(red, blue)").expect("named colors");
    assert!((angle - 180.0).abs() < 1e-9);
    assert_eq!(stops.len(), 2);

    // 未知方向:整条无效
    assert!(p("linear-gradient(to somewhere, red, blue)").is_none());
}

// ---------------------------------------------------------------------------
// 15 号计划 B2:渲染 P2 清账(圆角多值/百分比、bg-color 兜底、位图)
// ---------------------------------------------------------------------------

fn one_node_doc_raw(html_body_inner: &str, dir: &Path) -> vb_doc::Document {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("index.html"),
        format!(
            r#"<!DOCTYPE html>
<html lang="zh-CN">
<head><meta charset="UTF-8"><title>t</title></head>
<body>
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB">
{html_body_inner}  </section>
</body>
</html>
"#
        ),
    )
    .unwrap();
    import_project(dir).expect("导入").doc
}

/// B2:border-radius 四值简写展开为 [tl,tr,br,bl]。
#[test]
fn border_radius_four_values() {
    let dir = std::env::temp_dir().join(format!("vb-br4-{}", std::process::id()));
    let doc = one_node_doc_raw(
        r#"    <div data-vb-id="n00001" style="position:absolute;left:0;top:0;width:100px;height:80px;background-color:#123456;border-radius:20px 4px 30px 8px"></div>
"#,
        &dir,
    );
    let ab = doc.artboards[0];
    let list = vb_render::encode::encode_artboard(&doc, ab).expect("编码");
    let item = list
        .items
        .iter()
        .find(|i| i.kind == vb_render::encode::DrawKind::Box && i.rect[2] == 100.0)
        .expect("应有目标项");
    assert_eq!(item.radii, [20.0, 4.0, 30.0, 8.0], "{:?}", item.radii);
    let _ = std::fs::remove_dir_all(&dir);
}

/// B2:border-radius 百分比按短边近似。
#[test]
fn border_radius_percentage() {
    let dir = std::env::temp_dir().join(format!("vb-brp-{}", std::process::id()));
    let doc = one_node_doc_raw(
        r#"    <div data-vb-id="n00001" style="position:absolute;left:0;top:0;width:100px;height:80px;background-color:#123456;border-radius:25%"></div>
"#,
        &dir,
    );
    let ab = doc.artboards[0];
    let list = vb_render::encode::encode_artboard(&doc, ab).expect("编码");
    let item = list
        .items
        .iter()
        .find(|i| i.kind == vb_render::encode::DrawKind::Box && i.rect[2] == 100.0)
        .expect("应有目标项");
    // 25% × min(100,80) = 20
    assert_eq!(item.radii[0], 20.0, "{:?}", item.radii);
    let _ = std::fs::remove_dir_all(&dir);
}

/// B2:background-image 为 url 等不支持的形态时,回退 background-color。
#[test]
fn background_color_fallback_when_image_unsupported() {
    let dir = std::env::temp_dir().join(format!("vb-bgf-{}", std::process::id()));
    let doc = one_node_doc_raw(
        r#"    <div data-vb-id="n00001" style="position:absolute;left:0;top:0;width:100px;height:80px;background-image:url(assets/x.png);background-color:#123456"></div>
"#,
        &dir,
    );
    let ab = doc.artboards[0];
    let list = vb_render::encode::encode_artboard(&doc, ab).expect("编码");
    let item = list
        .items
        .iter()
        .find(|i| i.kind == vb_render::encode::DrawKind::Box && i.rect[2] == 100.0)
        .expect("应有目标项");
    match &item.fill {
        Some(vb_render::encode::FillDef::Solid(c)) => {
            assert!((c[0] - 0x12 as f32 / 255.0).abs() < 0.01, "应回退到背景色");
        }
        other => panic!("应有 Solid 填充兜底,实际 {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// B2:位图 @2x 落点必须乘 scale(此前位置减半)且不透明度生效。
#[test]
fn bitmap_scales_position_and_opacity() {
    let dir = std::env::temp_dir().join(format!("vb-bmp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    let img = image::RgbaImage::from_pixel(10, 10, image::Rgba([255, 0, 0, 255]));
    img.save(dir.join("assets").join("dot.png")).unwrap();
    std::fs::write(
        dir.join("index.html"),
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head><meta charset="UTF-8"><title>t</title></head>
<body>
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB">
    <img data-vb-id="n00001" src="assets/dot.png" style="position:absolute;left:40px;top:40px;width:20px;height:20px;opacity:0.5">
  </section>
</body>
</html>
"#
        ,
    )
    .unwrap();
    let doc = import_project(&dir).expect("导入").doc;
    let ab = doc.artboards[0];
    let list = vb_render::encode::encode_artboard_opts(&doc, ab, true).expect("编码");
    let out = vb_render::cpu::render_png(&list, 2.0, true, Some(&dir)).expect("渲染 @2x");
    let img = image::load_from_memory(&out.png).unwrap();
    let px = img.get_pixel(2 * 40 + 10, 2 * 40 + 10).0;
    assert!(
        px[0] > 200 && (px[3] as i32 - 127).abs() <= 8,
        "@2x 位图应落在 (100,100) 且半透明,实际 {px:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// B3:attach_images 挂载位图后,无 project_dir 也能渲染(挂载即自包含)。
#[test]
fn attached_bitmap_renders_without_project_dir() {
    let dir = std::env::temp_dir().join(format!("vb-bmp3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    let img = image::RgbaImage::from_pixel(10, 10, image::Rgba([0, 255, 0, 255]));
    img.save(dir.join("assets").join("dot.png")).unwrap();
    std::fs::write(
        dir.join("index.html"),
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head><meta charset="UTF-8"><title>t</title></head>
<body>
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB">
    <img data-vb-id="n00001" src="assets/dot.png" style="position:absolute;left:30px;top:30px;width:30px;height:30px">
  </section>
</body>
</html>
"#,
    )
    .unwrap();
    let doc = import_project(&dir).expect("导入").doc;
    let ab = doc.artboards[0];
    let mut list = vb_render::encode::encode_artboard(&doc, ab).expect("编码");
    vb_render::encode::attach_images(&mut list, &mut |src| {
        let img = image::open(dir.join(src)).ok()?;
        let rgba = img.to_rgba8();
        Some(vb_render::encode::BitmapData {
            width: rgba.width(),
            height: rgba.height(),
            rgba: std::sync::Arc::new(rgba.into_raw()),
        })
    });
    // project_dir = None:占位红框路径被禁用,只可能来自挂载位图
    let out = vb_render::cpu::render_png(&list, 1.0, true, None).expect("渲染");
    assert!(
        !out.warnings.iter().any(|w| w.contains("缺失")),
        "挂载后不应再有缺失警告:{:?}",
        out.warnings
    );
    let img = image::load_from_memory(&out.png).unwrap();
    let px = img.get_pixel(45, 45).0;
    assert!(px[1] > 200, "挂载位图应渲染为绿色,实际 {px:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 15 号计划 C4:真文本管线(fontique + swash)—— CPU 导出真字形
// ---------------------------------------------------------------------------

/// C4:文本导出为真字形(有墨迹、无占位条警告);中文字体解析成功。
#[test]
fn text_renders_real_glyphs() {
    let dir = std::env::temp_dir().join(format!("vb-text4-{}", std::process::id()));
    let doc = one_node_doc_raw(
        r#"    <h1 data-vb-id="t00001" style="position:absolute;left:10px;top:10px;width:400px;height:60px;color:#111111;font-size:36px;font-family:'Microsoft YaHei'">绘台 Vellum</h1>
"#,
        &dir,
    );
    let ab = doc.artboards[0];
    let list = vb_render::encode::encode_artboard(&doc, ab).expect("编码");
    let out = vb_render::cpu::render_png(&list, 1.0, false, None).expect("渲染");
    assert!(
        !out.warnings.iter().any(|w| w.contains("占位条")),
        "真字形路径不应有占位条警告:{:?}",
        out.warnings
    );
    let img = image::load_from_memory(&out.png).unwrap();
    // 字形墨迹采样:基线上下的多行都应有暗像素(占位条只在一条横带)
    let mut rows_with_ink = 0usize;
    for row in [20u32, 30, 38, 46, 55] {
        let mut dark = 0usize;
        for x in 10..300 {
            let px = img.get_pixel(x, row).0;
            if px[0] < 100 && px[1] < 100 && px[2] < 100 {
                dark += 1;
            }
        }
        if dark >= 3 {
            rows_with_ink += 1;
        }
    }
    assert!(
        rows_with_ink >= 3,
        "字形墨迹应覆盖多行(占位条只占一条),实际 {rows_with_ink}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
