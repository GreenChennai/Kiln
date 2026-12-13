use vb_common::geom::PathEl;
use vb_doc::model::{Document, NodeKind};
use vb_kiln::{import_svg::import_svg_to_doc, KilnWarning};

/// 写夹具到临时目录并导入(隔离到本次测试的子目录)。
fn import_str(name: &str, svg: &str) -> (Document, Vec<String>, Vec<KilnWarning>) {
    let dir = std::env::temp_dir().join(format!("vb-svg-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("in.svg");
    std::fs::write(&p, svg).unwrap();
    let (doc, warnings, typed) = import_svg_to_doc(&p, None).expect("导入应成功");
    std::fs::remove_dir_all(&dir).unwrap();
    (doc, warnings, typed)
}

fn kinds(doc: &Document) -> Vec<&'static str> {
    doc.nodes.values().map(|n| n.kind.kind_name()).collect()
}

/// M4.7 自有 SVG 环形路径往返:导入→编码→SVG 导出→再导入。
#[test]
fn donut_path_survives_svg_export_import_roundtrip() {
    // 非零环绕规则下,内外圆反向,避免依赖未保存的 fill-rule 属性。
    let input = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200" viewBox="0 0 200 200">
        <path fill="#123456" d="M100 20 C144.1828 20 180 55.8172 180 100 C180 144.1828 144.1828 180 100 180 C55.8172 180 20 144.1828 20 100 C20 55.8172 55.8172 20 100 20 Z M100 70 C83.4315 70 70 83.4315 70 100 C70 116.5685 83.4315 130 100 130 C116.5685 130 130 116.5685 130 100 C130 83.4315 116.5685 70 100 70 Z"/>
    </svg>"##;
    let (first, _, _) = import_str("donut-in", input);
    let artboard = first
        .nodes
        .iter()
        .find_map(|(id, node)| matches!(node.kind, NodeKind::Artboard).then_some(id))
        .expect("导入结果应有画板");
    let draw_list = vb_render::encode::encode_artboard_opts(&first, artboard, true)
        .expect("编码导入结果应成功");
    let exported = vb_export::svg::render_svg(&draw_list, 1, true);
    assert!(exported.contains("<path d="), "导出应保留路径:{exported}");
    assert!(
        exported.contains("rgb(18,52,86)"),
        "导出应保留源矢量填充:{exported}"
    );

    let (second, _, _) = import_str("donut-out", &exported);
    let signature = |doc: &Document, stage: &str| {
        let vectors: Vec<_> = doc
            .nodes
            .values()
            .filter(|node| matches!(node.kind, NodeKind::Vector { .. }))
            .collect();
        assert_eq!(
            vectors.len(),
            1,
            "{stage}:圆环应保持为一个矢量节点,实际种类:{:?}",
            kinds(doc)
        );
        let node = vectors[0];
        let path = match &node.kind {
            NodeKind::Vector { path } => path,
            _ => unreachable!(),
        };
        let elements = path.elements();
        let counts = [
            elements
                .iter()
                .filter(|el| matches!(el, PathEl::MoveTo(_)))
                .count(),
            elements
                .iter()
                .filter(|el| matches!(el, PathEl::ClosePath))
                .count(),
            elements
                .iter()
                .filter(|el| matches!(el, PathEl::CurveTo(..)))
                .count(),
        ];
        ([node.geom.x, node.geom.y, node.geom.w, node.geom.h], counts)
    };
    let before = signature(&first, "首轮导入");
    let after = signature(&second, "SVG 再导入");
    assert_eq!(before.1, [2, 2, 8], "输入应有两条闭合圆形子路径");
    assert_eq!(before.1, after.1, "往返不得丢失闭合子路径或曲线段");
    for (a, b) in before.0.into_iter().zip(after.0) {
        assert!(
            (a - b).abs() < 0.01,
            "往返改变边界框:{before:?} → {after:?}"
        );
    }

    let assets = |doc: &Document| {
        let files = vb_doc::export::render_project(doc).files;
        let html = files
            .iter()
            .find(|(path, _)| path == "index.html")
            .map(|(_, content)| content.clone())
            .expect("项目 HTML 导出应包含 index.html");
        let css = files
            .iter()
            .find(|(path, _)| path == "styles/main.css")
            .map(|(_, content)| content.clone())
            .expect("项目 HTML 导出应包含 canonical CSS");
        (html, css)
    };
    let (before_html, before_css) = assets(&first);
    let (after_html, after_css) = assets(&second);
    assert!(before_html.contains(r#"viewBox="0 0 160 160""#));
    assert!(after_html.contains(r#"viewBox="0 0 160 160""#));
    assert_eq!(before_html.matches("<svg ").count(), 1);
    assert_eq!(after_html.matches("<svg ").count(), 1);
    assert_eq!(before_html.matches(r#"<path d=""#).count(), 1);
    assert_eq!(after_html.matches(r#"<path d=""#).count(), 1);

    fn path_signature(html: &str) -> (Vec<char>, Vec<f64>) {
        fn flush_number(token: &mut String, numbers: &mut Vec<f64>) {
            if !token.is_empty() {
                numbers.push(
                    token
                        .parse()
                        .expect("SVG path coordinate should be numeric"),
                );
                token.clear();
            }
        }

        let marker = r#"<path d=""#;
        let start = html.find(marker).expect("HTML should contain a path") + marker.len();
        let tail = &html[start..];
        let end = tail.find('"').expect("SVG path data should be quoted");
        let mut commands = Vec::new();
        let mut numbers = Vec::new();
        let mut token = String::new();
        for c in tail[..end].chars() {
            if matches!(c, 'M' | 'L' | 'Q' | 'C' | 'Z') {
                flush_number(&mut token, &mut numbers);
                commands.push(c);
            } else if c.is_ascii_whitespace() || c == ',' {
                flush_number(&mut token, &mut numbers);
            } else {
                token.push(c);
            }
        }
        flush_number(&mut token, &mut numbers);
        (commands, numbers)
    }

    let before_path = path_signature(&before_html);
    let after_path = path_signature(&after_html);
    assert_eq!(
        before_path.0, after_path.0,
        "HTML diff changed SVG path topology"
    );
    assert_eq!(before_path.1.len(), after_path.1.len());
    for (before, after) in before_path.1.iter().zip(&after_path.1) {
        assert!(
            (before - after).abs() < 0.001,
            "HTML path coordinate drift exceeds 0.001px: {before} → {after}"
        );
    }
    assert_eq!(
        before_css, after_css,
        "SVG roundtrip changed vector style CSS"
    );
    assert!(
        before_css.contains("#123456"),
        "HTML CSS should retain ring fill:{before_css}"
    );
}

/// 05-6 逐项结论:filter/mask/clipPath 显式不支持 → 跳过清单可见;
/// 文本/自由路径正常导入,不静默丢。
#[test]
fn skip_list_is_user_visible() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
        <filter id="f"><feGaussianBlur stdDeviation="2"/></filter>
        <mask id="m"><rect width="200" height="200" fill="#fff"/></mask>
        <clipPath id="c"><rect x="10" y="10" width="80" height="80"/></clipPath>
        <g filter="url(#f)" mask="url(#m)" clip-path="url(#c)">
            <path d="M10 20 C 40 20 40 60 70 60 Q 90 60 110 40 Z" fill="#123456"/>
        </g>
        <text x="10" y="150" font-size="16" fill="#222222">你好 SVG</text>
    </svg>"##;
    let (doc, warnings, typed) = import_str("skip", svg);
    // VB-4:跳过类别同步映射为强类型 ImportObjectSkipped
    let skipped_kinds: Vec<(&str, usize)> = typed
        .iter()
        .filter_map(|w| match w {
            KilnWarning::ImportObjectSkipped { kind, count } => Some((kind.as_str(), *count)),
            _ => None,
        })
        .collect();
    assert!(
        skipped_kinds.contains(&("filter", 1))
            && skipped_kinds.contains(&("mask", 1))
            && skipped_kinds.contains(&("clipPath", 1)),
        "强类型跳过告警缺失:{skipped_kinds:?}"
    );
    assert!(
        typed.iter().all(|w| w.is_degrading()),
        "跳过告警应置降级语义"
    );
    let joined = warnings.join("\n");
    assert!(joined.contains("filter×1"), "filter 计数缺失:{joined}");
    assert!(joined.contains("mask×1"), "mask 计数缺失:{joined}");
    assert!(joined.contains("clipPath×1"), "clipPath 计数缺失:{joined}");
    assert!(joined.contains("3 项被跳过或近似"), "汇总句缺失:{joined}");
    let ks = kinds(&doc);
    assert!(ks.contains(&"vector"), "自由路径应矢量化而非近似:{ks:?}");
    assert!(ks.contains(&"text"), "文本应导入:{ks:?}");
    // 不再出现旧的包围盒近似口径
    assert!(!joined.contains("包围盒矩形近似"), "旧口径残留:{joined}");
}

/// 05-6 保真:C/Q 段控制点逐一原样进入路径模型(无变换 → 逐点相等)。
#[test]
fn cubic_and_quadratic_preserved() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
        <path d="M10 20 C 40 20 40 60 70 60 Q 90 60 110 40" fill="#123456"/>
    </svg>"##;
    let (doc, _, _) = import_str("cq", svg);
    let node = doc
        .nodes
        .values()
        .find(|n| matches!(n.kind, NodeKind::Vector { .. }))
        .expect("应有矢量节点");
    let path = match &node.kind {
        NodeKind::Vector { path } => path,
        _ => unreachable!(),
    };
    let els: Vec<PathEl> = path.elements().to_vec();
    // 重定基到包围盒原点:包围盒 = (10,20)-(110,60) → 平移 (-10,-20)
    assert!(
        matches!(&els[0], PathEl::MoveTo(p) if (p.x - 0.0).abs() < 1e-6 && (p.y - 0.0).abs() < 1e-6)
    );
    assert!(
        matches!(&els[1], PathEl::CurveTo(c1, c2, p)
            if (c1.x - 30.0).abs() < 1e-6 && (c1.y - 0.0).abs() < 1e-6
            && (c2.x - 30.0).abs() < 1e-6 && (c2.y - 40.0).abs() < 1e-6
            && (p.x - 60.0).abs() < 1e-6 && (p.y - 40.0).abs() < 1e-6),
        "C 段控制点应保真:{els:?}"
    );
    assert!(
        matches!(&els[2], PathEl::QuadTo(c, p)
            if (c.x - 80.0).abs() < 1e-6 && (c.y - 40.0).abs() < 1e-6
            && (p.x - 100.0).abs() < 1e-6 && (p.y - 20.0).abs() < 1e-6),
        "Q 段控制点应保真:{els:?}"
    );
}

/// 05-6 保真:A 圆弧 = usvg 解析期转三次贝塞尔;采样中点与理想圆弧
/// 比对(容差 0.5px)。弧:圆心 (150,100) 半径 50,上半段(sweep=1)。
#[test]
fn arc_converted_to_beziers_within_tolerance() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
        <path d="M100 100 A 50 50 0 0 1 200 100 Z" fill="#123456"/>
    </svg>"##;
    let (doc, _, _) = import_str("arc", svg);
    let node = doc
        .nodes
        .values()
        .find(|n| matches!(n.kind, NodeKind::Vector { .. }))
        .expect("应有矢量节点");
    let path = match &node.kind {
        NodeKind::Vector { path } => path,
        _ => unreachable!(),
    };
    let els: Vec<PathEl> = path.elements().to_vec();
    // 采样全部三次段的中点,与理想圆比对:圆心世界系 (150,100) →
    // 本地系 (50,50)(包围盒 (100,50)-(200,100))
    let mut sampled = 0usize;
    let mut cur = (0.0f64, 0.0f64);
    for el in &els {
        match el {
            PathEl::MoveTo(p) => cur = (p.x, p.y),
            PathEl::LineTo(p) => cur = (p.x, p.y),
            PathEl::QuadTo(_, p) => cur = (p.x, p.y),
            PathEl::CurveTo(c1, c2, p) => {
                let m = cubic_at(cur, (c1.x, c1.y), (c2.x, c2.y), (p.x, p.y), 0.5);
                let dx = m.0 - 50.0;
                let dy = m.1 - 50.0;
                let r = dx.hypot(dy);
                assert!(
                    (r - 50.0).abs() < 0.5,
                    "弧采样点偏离理想圆 {r:.3}px(应 <0.5)"
                );
                sampled += 1;
                cur = (p.x, p.y);
            }
            PathEl::ClosePath => {}
        }
    }
    assert!(sampled >= 1, "圆弧应产出至少一段三次贝塞尔");
}

/// 三次贝塞尔 t 处取点(de Casteljau 直接式)。
fn cubic_at(p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), p3: (f64, f64), t: f64) -> (f64, f64) {
    let u = 1.0 - t;
    let a = u * u * u;
    let b = 3.0 * u * u * t;
    let c = 3.0 * u * t * t;
    let d = t * t * t;
    (
        a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
        a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
    )
}

/// 图元折算不回退:纯矩形仍折算为 Box(带 fill 色)。
#[test]
fn rect_still_becomes_box() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
        <rect x="10" y="10" width="50" height="30" fill="#3a86ff"/>
    </svg>"##;
    let (doc, _, _) = import_str("rect", svg);
    let node = doc
        .nodes
        .values()
        .find(|n| matches!(n.kind, NodeKind::Box))
        .expect("矩形应折算为盒");
    assert_eq!(node.style_get("background-color"), Some("#3a86ff"));
}
