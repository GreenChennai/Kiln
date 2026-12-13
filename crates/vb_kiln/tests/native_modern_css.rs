//! Kiln 纯 Rust 自研车道（--engine native）现代 CSS 工艺像素实测回归 + UP-6/UP-7/dom-v2 默认路线验收。
use std::{fs, process::Command};

fn render_native_rgba(html: &str) -> (image::RgbaImage, serde_json::Value) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("index.html");
    let out = dir.path().join("out.png");
    fs::write(&src, html).unwrap();
    let res = Command::new(env!("CARGO_BIN_EXE_kiln-cli"))
        .args([
            "export",
            "--engine",
            "native",
            "--source",
            src.to_str().unwrap(),
            "--output",
            out.to_str().unwrap(),
            "--scale",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "native export failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let info: serde_json::Value = serde_json::from_slice(&res.stdout).unwrap();
    let img = image::open(&out).unwrap().to_rgba8();
    (img, info)
}

#[test]
fn native_oklch_color_mix_and_in_oklch_gradient_avoid_gray_dead_zone() {
    let html = r#"<!doctype html><html><head><style>
        :root { --brand: #1a4fd6; }
        .vb-artboard { width: 200px; height: 200px; background: #ffffff; position: relative; }
        .grad { position: absolute; left: 0; top: 0; width: 200px; height: 100px;
                background: linear-gradient(90deg in oklch, #f5c400, #1a4fd6); }
        .mix  { position: absolute; left: 0; top: 100px; width: 100px; height: 100px;
                background: color-mix(in oklch, var(--brand) 60%, #ffffff); }
        .rel  { position: absolute; left: 100px; top: 100px; width: 100px; height: 100px;
                background: oklch(from var(--brand) calc(l + 0.15) c h); }
    </style></head><body>
        <section class="vb-artboard" data-vb-id="ab01">
            <div class="grad"></div>
            <div class="mix"></div>
            <div class="rel"></div>
        </section>
    </body></html>"#;
    let (img, info) = render_native_rgba(html);
    assert_eq!(info["degraded"], false, "{info}");
    // linear-gradient(in oklch, yellow -> blue) 中点必须是鲜明绿色系（G 显著高于 R/B），非 sRGB 灰区
    let mid = img.get_pixel(100, 50);
    assert!(
        mid[1] > mid[0].saturating_add(25) && mid[1] > mid[2],
        "in oklch 中点应为鲜明绿/青色，实测 {mid:?}"
    );
    // color-mix 块与相对颜色块均应呈现蓝系而非白底
    let mix_px = img.get_pixel(50, 150);
    assert!(mix_px[2] > mix_px[0] + 40, "color-mix 未生效: {mix_px:?}");
    let rel_px = img.get_pixel(150, 150);
    assert!(
        rel_px[2] > rel_px[0] + 40,
        "oklch(from ...) 未生效: {rel_px:?}"
    );
}

#[test]
fn native_clip_path_offset_mask_and_backdrop_filter_render_pixels() {
    let html = r#"<!doctype html><html><head><style>
        .vb-artboard { width: 240px; height: 240px; background: #ffffff; position: relative; }
        .bg-left  { position: absolute; left: 0; top: 0; width: 120px; height: 120px; background: #ff0000; }
        .bg-right { position: absolute; left: 120px; top: 0; width: 120px; height: 120px; background: #0000ff; }
        .glass { position: absolute; left: 80px; top: 20px; width: 80px; height: 80px;
                 background: rgba(255,255,255,0.2); backdrop-filter: blur(10px); border-radius: 12px; }
        .poly { position: absolute; left: 20px; top: 130px; width: 80px; height: 80px;
                background: #00aa00; clip-path: polygon(50% 0%, 100% 100%, 0% 100%); }
        .sliced { position: absolute; left: 130px; top: 130px; width: 80px; height: 80px;
                  background: #111111;
                  -webkit-mask-image: repeating-linear-gradient(0deg, #000 0 10px, transparent 10px 20px); }
    </style></head><body>
        <section class="vb-artboard" data-vb-id="ab02">
            <div class="bg-left"></div>
            <div class="bg-right"></div>
            <div class="glass"></div>
            <div class="poly"></div>
            <div class="sliced"></div>
        </section>
    </body></html>"#;
    let (img, info) = render_native_rgba(html);
    assert_eq!(info["degraded"], false, "{info}");
    // 毛玻璃横跨红/蓝分界线：x=120 处应被模糊成红蓝混合（R 与 B 均 > 60）
    let glass_mid = img.get_pixel(120, 60);
    assert!(
        glass_mid[0] > 60 && glass_mid[2] > 60,
        "backdrop-filter 未模糊底层红蓝交界: {glass_mid:?}"
    );
    // 非原点三角形 polygon clip-path：顶角 (60,135) 或底中 (60,200) 为绿，左上角 (24,134) 应被裁掉留白
    let poly_in = img.get_pixel(60, 195);
    let poly_out = img.get_pixel(24, 134);
    assert!(
        poly_in[1] > 140 && poly_in[0] < 30,
        "polygon 内部未绘制: {poly_in:?}"
    );
    assert!(
        poly_out[0] > 240 && poly_out[1] > 240,
        "polygon 外部未裁掉: {poly_out:?}"
    );
    // 重复条带 mask-image：在 80px 高度内同时存在深色条带和透明露白条带
    let col_luma: Vec<u8> = (132..208).map(|y| img.get_pixel(170, y)[0]).collect();
    let dark = col_luma.iter().filter(|&&v| v < 40).count();
    let light = col_luma.iter().filter(|&&v| v > 220).count();
    assert!(
        dark > 15 && light > 15,
        "repeating mask 未产生明暗条带: dark={dark} light={light}"
    );
}

#[test]
fn native_3d_perspective_box_shadow_blend_conic_and_squircle() {
    let html = r#"<!doctype html><html><head><style>
        .vb-artboard { width: 260px; height: 260px; background: #ffffff; position: relative; }
        .card3d { position: absolute; left: 20px; top: 20px; width: 100px; height: 80px;
                  background: #2244cc; transform: perspective(300px) rotateY(35deg); }
        .conic { position: absolute; left: 140px; top: 20px; width: 100px; height: 100px;
                 background: conic-gradient(from 0deg, #ff0000, #00ff00, #0000ff); corner-shape: squircle; border-radius: 24px; }
        .shadowed { position: absolute; left: 20px; top: 140px; width: 80px; height: 60px;
                    background: #ffffff; box-shadow: 12px 12px 6px rgba(200, 0, 0, 0.9); }
        .base { position: absolute; left: 140px; top: 140px; width: 90px; height: 90px; background: #00ffff; }
        .mul  { position: absolute; left: 160px; top: 160px; width: 50px; height: 50px;
                background: #ffff00; mix-blend-mode: multiply; }
    </style></head><body>
        <section class="vb-artboard" data-vb-id="ab03">
            <div class="card3d"></div>
            <div class="conic"></div>
            <div class="shadowed"></div>
            <div class="base"></div>
            <div class="mul"></div>
        </section>
    </body></html>"#;
    let (img, info) = render_native_rgba(html);
    assert_eq!(info["degraded"], false, "{info}");
    // 3D rotateY 透视投影：左右两侧纵向跨度应不对称（近端更高、远端更窄；排除白色底 R<100）
    let is_blue = |p: &image::Rgba<u8>| p[2] > 150 && p[0] < 100;
    let left_h = (0..120).filter(|&y| is_blue(img.get_pixel(40, y))).count();
    let right_h = (0..120).filter(|&y| is_blue(img.get_pixel(100, y))).count();
    assert!(
        left_h > 20 && right_h > 20 && left_h != right_h,
        "3D perspective 未产生近大远小梯形: left_h={left_h} right_h={right_h}"
    );
    // conic-gradient：右上象限偏红、底部偏绿/蓝，色相明显不同
    let c_top = img.get_pixel(205, 45);
    let c_bot = img.get_pixel(190, 95);
    assert_ne!(c_top, c_bot, "conic-gradient 未产生角度变色");
    // box-shadow：元素右下方 (104, 180) 应有偏红投影
    let sh = img.get_pixel(104, 180);
    assert!(
        sh[0] > sh[1].saturating_add(20),
        "box-shadow 未绘制: {sh:?}"
    );
    // mix-blend-mode: multiply：青色(#00ffff) × 黄色(#ffff00) = 纯绿(#00ff00)
    let mul = img.get_pixel(185, 185);
    assert!(
        mul[1] > 230 && mul[0] < 20 && mul[2] < 20,
        "multiply 混合结果应为绿色: {mul:?}"
    );
}

#[test]
fn cli_default_vector_is_dom_v2_and_up6_up7_are_fixed() {
    let dir = tempfile::tempdir().unwrap();
    // 1) 默认 --vector auto 导出 PDF 走 dom-v2
    let src = dir.path().join("card.html");
    let pdf = dir.path().join("card.pdf");
    fs::write(&src, "<body style='margin:0;width:300px;height:200px;background:#112233;color:#fff'><h1>Kiln</h1></body>").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_kiln-cli"))
        .args([
            "export",
            "--engine",
            "browser",
            "--width",
            "300",
            "--height",
            "200",
            "--source",
            src.to_str().unwrap(),
            "--output",
            pdf.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        info["vector"], "dom-v2",
        "PDF 默认矢量路线应升级为 dom-v2: {info}"
    );

    // 2) UP-7: 静态浏览器导出若页面引用缺失 404 资源，degraded 必须为 true
    let broken = dir.path().join("broken.html");
    let png = dir.path().join("broken.png");
    fs::write(
        &broken,
        "<body style='width:200px;height:200px'><img src='missing-404.png'></body>",
    )
    .unwrap();
    let out2 = Command::new(env!("CARGO_BIN_EXE_kiln-cli"))
        .args([
            "export",
            "--engine",
            "browser",
            "--width",
            "200",
            "--height",
            "200",
            "--source",
            broken.to_str().unwrap(),
            "--output",
            png.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let info2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(
        info2["degraded"], true,
        "UP-7 404 缺失资源必须置 degraded=true: {info2}"
    );

    // 3) UP-6: 动画导出不显式传 --width/--height 时，JSON 报告实际解析宽高而非 0
    let anim_src = dir.path().join("anim.html");
    fs::write(
        &anim_src,
        "<!doctype html><style>@keyframes f{from{opacity:.2}to{opacity:1}}body{margin:0;width:300px;height:200px;background:#112233;animation:f 1s linear forwards}</style><body><h1>Kiln</h1></body>",
    )
    .unwrap();
    let gif = dir.path().join("anim.gif");
    let out3 = Command::new(env!("CARGO_BIN_EXE_kiln-cli"))
        .args([
            "export",
            "--engine",
            "browser",
            "--format",
            "gif",
            "--fps",
            "2",
            "--duration",
            "0.5",
            "--source",
            anim_src.to_str().unwrap(),
            "--output",
            gif.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out3.status.success(),
        "{}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let info3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert!(
        info3["width"].as_u64().unwrap_or(0) > 0 && info3["height"].as_u64().unwrap_or(0) > 0,
        "UP-6 省略宽高时动画 JSON 不应报 0: {info3}"
    );
}
