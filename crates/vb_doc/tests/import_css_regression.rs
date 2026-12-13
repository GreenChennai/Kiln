//! 回归测试:2026-09 审查修复的导入/CSS/序列化缺陷。

mod common;

use vb_doc::export::render_project;
use vb_doc::import::import_html;
use vb_doc::model::NodeKind;

fn import_str(html: &str) -> vb_doc::import::ImportResult {
    import_html(html, std::path::Path::new(".")).expect("导入失败")
}

/// `<pre><code>` 的元素子节点不得被 rawtext 序列化吞掉(此前整块内容丢失)。
#[test]
fn pre_element_children_survive() {
    let html = r#"<!DOCTYPE html>
<html lang="zh-CN">
  <head>
    <meta charset="UTF-8">
    <title>t</title>
  </head>
  <body>
    <section class="vb-artboard" data-vb-id="ab00000001" data-vb-name="画板">
      <div class="vb-el-pre1" data-vb-id="pre00000001" data-vb-name="代码块" style="left: 10px; top: 10px; width: 400px; height: 200px;">
        <pre><code>x = 1;</code></pre>
      </div>
    </section>
  </body>
</html>
"#;
    let r = import_str(html);
    let out = render_project(&r.doc).files;
    let html_out = out
        .iter()
        .find(|(p, _)| p.ends_with("index.html"))
        .map(|(_, c)| c.as_str())
        .unwrap_or("");
    assert!(
        html_out.contains("<code") && html_out.contains("x = 1;"),
        "pre 内的 code 元素必须保留:\n{html_out}"
    );
}

/// 手编 HTML 的重复 data-vb-id 必须重分配(此前双节点共享 sid,patch 寻址错乱)。
#[test]
fn duplicate_vb_ids_get_fresh_sids() {
    let html = r#"<!DOCTYPE html>
<html lang="zh-CN">
  <head>
    <meta charset="UTF-8">
    <title>t</title>
  </head>
  <body>
    <section class="vb-artboard" data-vb-id="dup00000001" data-vb-name="画板">
      <div class="vb-el-a1" data-vb-id="same0000001" data-vb-name="A" style="left: 0px; top: 0px; width: 10px; height: 10px;"></div>
      <div class="vb-el-b1" data-vb-id="same0000001" data-vb-name="B" style="left: 20px; top: 20px; width: 10px; height: 10px;"></div>
    </section>
  </body>
</html>
"#;
    let r = import_str(html);
    assert!(r.doc.find_by_sid("same0000001").is_some());
    let mut count = 0;
    for (_, n) in r.doc.nodes.iter() {
        if n.sid.as_str() == "same0000001" {
            count += 1;
        }
    }
    assert_eq!(count, 1, "sid 必须全文档唯一");
    let ab = r.doc.artboards[0];
    assert_eq!(
        r.doc.nodes.get(ab).unwrap().children.len(),
        2,
        "两个节点都必须在"
    );
}

/// CSS 扫描必须感知字符串:`content: "}"` 不得截断 at-rule 块。
#[test]
fn css_string_brace_does_not_cut_rule() {
    let html = r#"<!DOCTYPE html>
<html lang="zh-CN">
  <head>
    <meta charset="UTF-8">
    <title>t</title>
    <style>
      @media print {
        .vb-el-q1x0000001::before { content: "}" }
      }
      .vb-el-q1x0000001 { color: red; left: 10px; top: 10px; width: 10px; height: 10px; }
    </style>
  </head>
  <body>
    <section class="vb-artboard" data-vb-id="css00000001" data-vb-name="画板">
      <div class="vb-el-q1x0000001" data-vb-id="q1x00000001" data-vb-name="Q"></div>
    </section>
  </body>
</html>
"#;
    let r = import_str(html);
    let out = render_project(&r.doc).files;
    let css = out
        .iter()
        .find(|(p, _)| p.ends_with("main.css"))
        .map(|(_, c)| c.as_str())
        .unwrap_or("");
    assert!(
        css.contains("@media print"),
        "@media 块必须完整保留:\n{css}"
    );
    assert!(
        css.contains("color: red"),
        "后续规则不得被截断的 at-rule 吞掉:\n{css}"
    );
}

/// 自定义属性区分大小写:--brandColor 不得被小写成 --brandcolor。
#[test]
fn custom_property_case_preserved() {
    let html = r#"<!DOCTYPE html>
<html lang="zh-CN">
  <head>
    <meta charset="UTF-8">
    <title>t</title>
    <style>
      :root { --brandColor: #ff0000; }
    </style>
  </head>
  <body>
    <section class="vb-artboard" data-vb-id="var00000001" data-vb-name="画板"></section>
  </body>
</html>
"#;
    let r = import_str(html);
    assert!(
        r.doc.tokens.iter().any(|(n, _)| n == "brandColor"),
        "令牌名必须保留大小写:{:?}",
        r.doc.tokens
    );
}

/// url(#fragment) 里的 #id 不是颜色,不得被缩短为 3 位 hex。
#[test]
fn url_fragment_hex_not_shortened() {
    let d = vb_css::Decl::parse("clip-path: url(#aabbcc)").expect("解析失败");
    assert_eq!(d.value, "url(#aabbcc)", "SVG 引用不得按颜色缩短");
}

/// 同特异度类规则按样式表顺序消解,与 class 属性顺序无关。
#[test]
fn class_cascade_follows_stylesheet_order() {
    let html = r#"<!DOCTYPE html>
<html lang="zh-CN">
  <head>
    <meta charset="UTF-8">
    <title>t</title>
    <style>
      .vb-el-w1 { color: red; }
      .vb-el-w2 { color: blue; }
    </style>
  </head>
  <body>
    <section class="vb-artboard" data-vb-id="casc0000001" data-vb-name="画板">
      <div class="vb-el-w2 vb-el-w1" data-vb-id="casx0000001" data-vb-name="W" style="left: 0px; top: 0px; width: 10px; height: 10px;"></div>
    </section>
  </body>
</html>
"#;
    let r = import_str(html);
    let ab = r.doc.artboards[0];
    let w = r
        .doc
        .nodes
        .get(ab)
        .unwrap()
        .children
        .iter()
        .map(|&c| r.doc.nodes.get(c).unwrap())
        .find(|n| matches!(n.kind, NodeKind::Box))
        .expect("应有盒节点");
    let color = w.style_get("color").expect("应有 color");
    assert_eq!(
        color, "blue",
        "样式表里 .vb-el-w2 在后,blue 必须胜出(与 class 属性顺序无关)"
    );
}

#[test]
fn stylesheet_parser_routes_tag_qualified_rules_through_selector_chain() {
    let sheet = vb_doc::import::parse_stylesheet(
        ".before { color: green; } .parent div { color: red; } div.foo { color: blue; }",
    );
    assert_eq!(
        sheet
            .rules
            .iter()
            .map(|rule| rule.order)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(
        sheet
            .class_rules
            .iter()
            .map(|rule| rule.3)
            .collect::<Vec<_>>(),
        vec![0]
    );
}

#[test]
fn cascade_order_is_preserved_across_head_and_body_style_blocks() {
    let doc = import_str(
        r#"<!DOCTYPE html><html><head><style>.parent div { color: red; }</style></head><body><section class="vb-artboard parent" data-vb-id="casc0000001" data-vb-name="Board"><div class="foo" data-vb-id="casx0000001" data-vb-name="Item" style="left:0px;top:0px;width:10px;height:10px"></div></section><style>div.foo { color: blue; }</style></body></html>"#,
    )
    .doc;
    let id = doc.find_by_sid("casx0000001").expect("missing target node");
    let color = doc.nodes.get(id).unwrap().style_get("color").unwrap();
    assert_eq!(
        color, "blue",
        "later body stylesheet must win equal specificity"
    );
}

/// Same-specificity simple and descendant rules must retain global source order.
#[test]
fn equal_specificity_simple_and_chain_rules_follow_source_order() {
    let doc = import_str(
        r#"<!DOCTYPE html>
<html lang="en">
<head><style>.parent div { color: red; } div.foo { color: blue; }</style></head>
<body><section class="vb-artboard parent" data-vb-id="casc0000001" data-vb-name="Board"><div class="foo" data-vb-id="casx0000001" data-vb-name="Item" style="left:0px;top:0px;width:10px;height:10px"></div></section></body>
</html>"#,
    )
    .doc;
    let id = doc.find_by_sid("casx0000001").expect("missing target node");
    let color = doc.nodes.get(id).unwrap().style_get("color").unwrap();
    assert_eq!(
        color, "blue",
        "later div.foo rule must win equal specificity"
    );
}

/// body 里的 <style>/<link> 不得把 HTML 标签字面写进 main.css。
#[test]
fn body_style_link_not_dumped_into_css() {
    let html = r#"<!DOCTYPE html>
<html lang="zh-CN">
  <head>
    <meta charset="UTF-8">
    <title>t</title>
  </head>
  <body>
    <section class="vb-artboard" data-vb-id="bst00000001" data-vb-name="画板"></section>
    <style>.x { color: red; }</style>
  </body>
</html>
"#;
    let r = import_str(html);
    let out = render_project(&r.doc).files;
    let css = out
        .iter()
        .find(|(p, _)| p.ends_with("main.css"))
        .map(|(_, c)| c.as_str())
        .unwrap_or("");
    assert!(
        !css.contains("<style>"),
        "main.css 里不得出现 HTML 标签:\n{css}"
    );
    let html_out = out
        .iter()
        .find(|(p, _)| p.ends_with("index.html"))
        .map(|(_, c)| c.as_str())
        .unwrap_or("");
    // 93ecf8d 起 body 内嵌样式改为收集进 main.css(head link 引用,
    // 视觉等价且解析端单一来源);此处断言内容被完整收集而非丢失
    // (收集时值会被规范化,故用空白无关的语义包含)。
    let compact = css.replace(' ', "");
    assert!(
        compact.contains(".x{color:red"),
        "body 样式内容必须完整保留(收集进 main.css):{css}"
    );
    let _ = html_out;
}

// ---------------------------------------------------------------------------
// 15 号计划 A3:注释感知词法(R3)+ &nbsp; 保真(R4)
// ---------------------------------------------------------------------------

use vb_doc::import::parse_stylesheet;

/// R3:注释内的 `{`/`}` 不得破坏规则切分(此前规则体被 `/* } */` 截断,
/// 未闭合注释还随 raw 块落盘、毒化导出 CSS)。
#[test]
fn stylesheet_body_braces_in_comments() {
    let sheet = parse_stylesheet(".p { color: red /* } */ ; background: blue }");
    let rules = &sheet.class_rules;
    assert_eq!(rules.len(), 1, "应切出一条 p 规则:{rules:?}");
    let props: Vec<&str> = rules[0].2.iter().map(|d| d.prop.as_str()).collect();
    assert_eq!(props, vec!["color", "background"], "注释内花括号破坏切分");

    // 注释内的 '{' 不得把 '}' 吸进声明值
    let sheet = parse_stylesheet(".a { width: 1px /* { */ ; height: 2px }");
    assert_eq!(sheet.class_rules.len(), 1, "{:?}", sheet.class_rules);
    let props: Vec<&str> = sheet.class_rules[0]
        .2
        .iter()
        .map(|d| d.prop.as_str())
        .collect();
    assert_eq!(
        props,
        vec!["width", "height"],
        "{:?}",
        sheet.class_rules[0].1
    );
}

/// R3:声明值内的注释保留(合法 CSS,不损坏)。
#[test]
fn value_comment_preserved() {
    let sheet = parse_stylesheet(".p { color: red /* note */ }");
    let decls = &sheet.class_rules[0].2;
    assert_eq!(decls.len(), 1);
    assert!(decls[0].value.contains("note"), "{:?}", decls[0].value);
}

/// R4:&nbsp;(U+00A0)是内容不是空白 —— 折叠/剥除都丢「禁止换行」语义。
#[test]
fn nbsp_survives_roundtrip() {
    use common::check_l0_l1;
    let src = r#"<!DOCTYPE html>
<html lang="zh-CN">
<head><meta charset="UTF-8"><title>t</title></head>
<body>
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB">
    <p data-vb-id="p00001" style="position:absolute;left:0;top:0;width:200px;">A&nbsp;B</p>
  </section>
</body>
</html>
"#;
    let nbsp_text = "A\u{00A0}B".to_string();
    check_l0_l1("nbsp", src, &[nbsp_text]).expect("nbsp 应原样往返");
}

// ---------------------------------------------------------------------------
// 15 号计划 B5:文档模型 P2(注释保真/html+body 属性/br+hr/特异性)
// ---------------------------------------------------------------------------

/// B5:连续注释、head 注释、尾注释全部保真(此前只留最后一条)。
#[test]
fn comments_fidelity() {
    let doc = import_str(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head><meta charset="UTF-8"><!-- head note --><title>t</title></head>
<body>
  <!-- one -->
  <!-- two -->
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB">
    <p data-vb-id="p00001">hi</p>
  </section>
  <!-- tail note -->
</body>
</html>
"#,
    )
    .doc;
    let files = vb_doc::export::render_project(&doc).files;
    let html = common::find(&files, "index.html");
    assert!(html.contains("<!-- head note -->"), "head 注释丢失:{html}");
    assert!(html.contains("<!-- one -->"), "连续注释第一条丢失");
    assert!(html.contains("<!-- two -->"), "连续注释第二条丢失");
    assert!(html.contains("<!-- tail note -->"), "尾注释丢失");
}

/// B5:html/body 属性往返保真(此前 lang 之外全部丢失)。
#[test]
fn html_body_attrs_roundtrip() {
    let doc = import_str(
        r#"<!DOCTYPE html>
<html lang="zh-CN" dir="ltr">
<head><meta charset="UTF-8"><title>t</title></head>
<body class="theme-dark" data-page="1">
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB"><p data-vb-id="p00001">hi</p></section>
</body>
</html>
"#,
    )
    .doc;
    let files = vb_doc::export::render_project(&doc).files;
    let html = common::find(&files, "index.html");
    assert!(html.contains(r#"<html lang="zh-CN" dir="ltr">"#), "{html}");
    assert!(
        html.contains(r#"<body class="theme-dark" data-page="1">"#),
        "body 属性丢失:{html}"
    );
}

/// B5:br/hr 冻结保真,不再产生 100×100 幽灵 Box。
#[test]
fn void_layout_elements_frozen() {
    let doc = import_str(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head><meta charset="UTF-8"><title>t</title></head>
<body>
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB">
    <div data-vb-id="d00001" style="position:absolute;left:0;top:0;width:100px;height:50px;background:#123456"></div>
    <hr>
  </section>
</body>
</html>
"#,
    );
    let mut ghost = false;
    for (_, n) in doc.doc.nodes.iter() {
        if matches!(n.kind, vb_doc::model::NodeKind::Box) && n.geom.w == 100.0 && n.geom.h == 100.0
        {
            ghost = true;
        }
    }
    assert!(!ghost, "br/hr 不应生成 100×100 幽灵 Box");
    let files = vb_doc::export::render_project(&doc.doc).files;
    let html = common::find(&files, "index.html");
    assert!(html.contains("<hr"), "hr 内容丢失(L0 损坏):{html}");
}

/// Tag-qualified class, media, and hover selectors must not degrade to class-only matching.
#[test]
fn tag_qualified_class_media_and_hover_rules_do_not_overmatch() {
    let result = import_str(
        r#"<!DOCTYPE html>
<html><head><meta charset="UTF-8"><style>
p.k { color: #123456; }
@media (max-width: 600px) { p.k { background-color: #234567; } }
p.k:hover { color: #654321; }
section.vb-artboard { z-index: 9; }
</style></head>
<body>
<section class="vb-artboard" data-vb-id="ab00000001" data-vb-name="画板">
<div class="k" data-vb-id="div000001" style="position:absolute;left:0;top:0;width:100px;height:50px"></div>
</section>
</body></html>"#,
    );
    let id = result.doc.find_by_sid("div000001").unwrap();
    let node = result.doc.nodes.get(id).unwrap();
    assert!(node
        .style
        .iter()
        .all(|decl| decl.prop != "color" && decl.prop != "background-color"));
    let artboard_id = result.doc.find_by_sid("ab00000001").unwrap();
    let artboard = result.doc.nodes.get(artboard_id).unwrap();
    assert!(!artboard.style.iter().any(|decl| decl.prop == "z-index"));
    assert!(!result
        .doc
        .raw_css
        .iter()
        .any(|css| css.contains("z-index: 9")));
    assert!(
        result.doc.media_rules.is_empty(),
        "tag-qualified media rule must stay raw"
    );
    assert!(
        result.doc.pseudo_rules.is_empty(),
        "tag-qualified hover rule must stay raw"
    );
    assert!(result
        .doc
        .raw_css
        .iter()
        .any(|css| css.contains("p.k") && css.contains("#123456")));
    assert!(result
        .doc
        .raw_css
        .iter()
        .any(|css| css.contains("@media") && css.contains("p.k")));
    assert!(result
        .doc
        .raw_css
        .iter()
        .any(|css| css.contains("p.k:hover")));
}

/// B5:tag 限定选择器(div.foo)特异性高于裸类(.foo)。
#[test]
fn tag_qualified_selector_specificity() {
    let doc = import_str(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head><meta charset="UTF-8"><style>p.k { color: #ff0000; position:absolute; left:0; top:0; width:100px; height:50px } .k { color: #00ff00 }</style></head>
<body>
  <section class="vb-artboard ab" data-vb-id="ab1234" data-vb-name="AB">
    <p class="k" data-vb-id="p00001">hi</p>
  </section>
</body>
</html>
"#,
    )
    .doc;
    let pid = doc.find_by_sid("p00001").unwrap();
    let color = doc
        .nodes
        .get(pid)
        .unwrap()
        .style
        .iter()
        .find(|d| d.prop == "color")
        .map(|d| d.value.clone())
        .unwrap_or_default();
    assert_eq!(color, "#f00", "div/p 限定规则应胜出(CSS 特异性)");
}
