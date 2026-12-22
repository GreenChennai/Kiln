use std::{fs, process::Command};

fn export(html: &str, mode: &str, no_bdc: bool, pages: usize) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("test.ai");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kiln-cli"));
    cmd.args([
        "export", "--engine", "browser", "--width", "520", "--height", "640", "--vector", mode,
    ]);
    for i in 0..pages {
        let src = dir.path().join(format!("page{i}.html"));
        fs::write(&src, html).unwrap();
        cmd.arg("--source").arg(src);
    }
    if no_bdc {
        cmd.env("KILN_NO_BDC", "1");
    } else {
        cmd.env_remove("KILN_NO_BDC");
    }
    let out = cmd.arg("--output").arg(&output).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::read(output).unwrap()
}

const HTML: &str = r#"<body style='margin:0;background:white'><section data-layer='Hero' data-group='Badge' style='opacity:.6;background:red;transform:rotate(5deg)'><div style='background:oklch(75% .2 140);height:40px'></div><svg width='80' height='60'><path d='M0 0L40 0L0 40Z'/></svg></section>"#;

#[test]
fn page_resources() {
    let data = export(HTML, "dom", false, 1);
    let pdf = String::from_utf8_lossy(&data);
    let resources = pdf
        .split_once("/ExtGState <<")
        .expect("未登记透明度资源")
        .1
        .split_once(">>")
        .unwrap()
        .0;
    for name in pdf
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|p| p[1] == "gs")
    {
        assert!(
            resources.split_whitespace().any(|n| n == name[0]),
            "{}",
            name[0]
        );
    }
    assert!(pdf.contains("/CropBox [0 0 520 640]"));
    let trailer = pdf.rsplit_once("trailer").unwrap().1;
    assert!(trailer.contains("/Info ") && !trailer.contains("/Producer"));
}

#[test]
fn legacy_pages_have_info() {
    let data = export(HTML, "dom", false, 2);
    let pdf = String::from_utf8_lossy(&data);
    assert!(pdf.rsplit_once("trailer").unwrap().1.contains("/Info "));
}

#[test]
fn disabled_ocg_balanced() {
    let data = export("<body style='background:red'><p>hello</p>", "dom", true, 1);
    let pdf = String::from_utf8_lossy(&data);
    assert!(!pdf.contains("\nEMC\n") && !pdf.contains(" BDC\n"));
}

#[test]
fn invalid_webfont_reports_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("font.html");
    fs::write(&src, "<style>@font-face{font-family:BrokenVF;src:url(data:font/ttf;base64,AAAA)}body{font-family:BrokenVF,Arial}</style><body>Demo</body>").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_kiln-cli"))
        .args([
            "export", "--engine", "browser", "--vector", "dom-v2", "--source",
        ])
        .arg(src)
        .arg("--output")
        .arg(dir.path().join("font.pdf"))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        info["degraded"] == true && err.contains("BrokenVF"),
        "{info} {err}"
    );
}

#[test]
fn long_cjk() {
    let text: String = (0x4e00..0x4f04)
        .map(|n| char::from_u32(n).unwrap())
        .collect();
    let data = export(
        &format!("<p style='font:16px Microsoft YaHei'>{text}</p>"),
        "dom",
        false,
        1,
    );
    let pdf = String::from_utf8_lossy(&data);
    let blocks: Vec<usize> = pdf
        .lines()
        .filter_map(|s| s.strip_suffix(" beginbfchar")?.trim().parse().ok())
        .collect();
    assert!(
        blocks.iter().sum::<usize>() >= 250 && blocks.iter().all(|&n| n <= 100),
        "{blocks:?}"
    );
    assert!(pdf
        .split("/BaseFont /")
        .skip(1)
        .any(|s| s.as_bytes().get(6) == Some(&b'+')
            && s.as_bytes()[..6].iter().all(u8::is_ascii_uppercase)));
}

#[test]
fn grouped_svg_pages() {
    let data = export(HTML, "dom-v2", false, 2);
    let pdf = String::from_utf8_lossy(&data);
    assert!(pdf.contains("/Count 2") && pdf.contains("/OCProperties") && pdf.contains("/Info "));
    assert!(pdf.matches("/Subtype /Form").count() >= 4 && !pdf.contains("/Subtype /Image"));
    assert_eq!(pdf.matches("/Name (Hero)").count(), 1);
    assert!(pdf.contains("/I true") && pdf.contains("/ExtGState"));
}

#[test]
fn empty_page_and_nested_layer() {
    let blank = export("<!doctype html><body></body>", "dom-v2", false, 1);
    let pdf = String::from_utf8_lossy(&blank);
    assert!(!pdf.contains("/OCProperties") && !pdf.contains("EMC\n") && pdf.contains("/Info "));
    let nested=export("<body><article data-group='Card' style='background:red'><p data-layer='Caption'>Title</p></article>","dom-v2",false,1);
    let pdf = String::from_utf8_lossy(&nested);
    assert_eq!(pdf.matches("/Name (Caption)").count(), 1);
}

#[test]
fn wall_file_replaces_only_on_success() {
    let ffmpeg_ok = Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ffmpeg_ok {
        eprintln!("SKIP: ffmpeg 不可用(未安装或 -version 非零),跳过 wall_file_replaces_only_on_success");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("wall.html");
    fs::write(&source, "<body style='background:orange'>motion</body>").unwrap();
    let dest = dir.path().join("wall.mp4");
    fs::write(&dest, b"previous").unwrap();
    let mut opts = vb_kiln::animlane::AnimPipeOpts {
        width: 320,
        height: 180,
        duration_s: 1.0,
        fps: 8,
        gpu: false,
        wall_clock: true,
        workers: 2,
        encoder: vb_kiln::animlane::EncChoice::X264,
        ..Default::default()
    };
    let token = vb_kiln::cancel::CancelToken::new();
    token.cancel();
    opts.cancel = Some(token);
    assert!(vb_kiln::animlane::export_anim_file(&source, &opts, &dest).is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"previous");
    opts.cancel = None;
    opts.pix_fmt = Some("invalid-pixel-format".into());
    assert!(vb_kiln::animlane::export_anim_file(&source, &opts, &dest).is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"previous");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    opts.pix_fmt = None;
    let result = vb_kiln::animlane::export_anim_file(&source, &opts, &dest).unwrap();
    assert!(result.bytes.is_empty());
    assert_eq!(result.instances.len(), 1);
    assert_eq!(&fs::read(&dest).unwrap()[4..8], b"ftyp");
    assert!(
        result.instances[0].frame_interval_ms.p50 >= 80.0,
        "8 fps 实时录制必须按时钟采集，不能在探针结束后连续突发截图"
    );
}

#[test]
fn video_options() {
    let cmd = Command::new(env!("CARGO_BIN_EXE_kiln-cli"))
        .args([
            "export",
            "--profile",
            "draft",
            "--cpu-budget",
            "70",
            "--priority",
            "normal",
            "--help",
        ])
        .output()
        .unwrap();
    assert!(
        cmd.status.success(),
        "{}",
        String::from_utf8_lossy(&cmd.stderr)
    );
}
