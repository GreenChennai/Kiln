use image::AnimationDecoder;
use std::{fs, io::BufReader, path::Path, process::Command};

fn run(root: &Path, html: &str, out: &str, args: &[&str]) -> std::process::Output {
    let src = root.join("index.html");
    fs::write(&src, html).unwrap();
    Command::new(env!("CARGO_BIN_EXE_kiln-cli"))
        .args(["export", "--source"])
        .arg(src)
        .arg("--output")
        .arg(root.join(out))
        .args(["--engine", "browser"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn jpg_browser() {
    let t = tempfile::tempdir().unwrap();
    let o = run(t.path(), "<style>p{position:absolute;top:450px;font:40px sans-serif;margin:0}</style><p>完整正文 Body</p>", "demo.jpg", &["--width", "1080", "--height", "1440"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let bytes = fs::read(t.path().join("demo.jpg")).unwrap();
    assert!(bytes.starts_with(&[255, 216, 255]));
    let img = image::load_from_memory(&bytes).unwrap().to_rgb8();
    assert_eq!(img.dimensions(), (1080, 1440));
    assert!(
        img.rows()
            .skip(450)
            .take(60)
            .flatten()
            .filter(|p| p[0] < 90)
            .count()
            > 300
    );
}

#[test]
fn vector_display_case_and_tracking() {
    let t = tempfile::tempdir().unwrap();
    let html = "<style>p{font:24px Arial;letter-spacing:2px;text-transform:uppercase}</style><p>Field Notes</p>";
    for (file, token) in [
        ("a.svg", ">FIELD NOTES<"),
        ("a.eps", "2 0 (FIELD NOTES) ashow"),
    ] {
        let result = run(
            t.path(),
            html,
            file,
            &["--width", "480", "--height", "240", "--vector", "dom"],
        );
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let output = fs::read_to_string(t.path().join(file)).unwrap();
        assert!(output.contains(token), "{file}: {output}");
    }
}

#[test]
fn clock_frames() {
    let t = tempfile::tempdir().unwrap();
    for (mode, fps, expected) in [
        ("loop", "4", vec![0, 50, 100, 150]),
        ("hold", "4", vec![0, 50, 100, 200]),
        ("hold", "1", vec![0]),
    ] {
        let o = run(t.path(), "<body><script>window.__ab={seek:t=>{document.body.style.background=`rgb(${t*200},0,0)`}}</script>", "a.gif", &["--width","128","--height","80","--fps",fps,"--duration","1","--sampling",mode]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let dec = image::codecs::gif::GifDecoder::new(BufReader::new(
            fs::File::open(t.path().join("a.gif")).unwrap(),
        ))
        .unwrap();
        let values: Vec<i32> = dec
            .into_frames()
            .map(|f| f.unwrap().buffer().get_pixel(10, 10)[0] as i32)
            .collect();
        assert_eq!(values.len(), expected.len(), "{values:?}");
        assert!(
            values.iter().zip(expected).all(|(v, x)| (v - x).abs() < 10),
            "{values:?}"
        );
    }
}

#[test]
fn missing_ffmpeg_preserves_mp4() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("input.html");
    fs::write(&source, "<style>body{margin:0}.poster{width:128px;height:80px;background:red}</style><div class='poster'>Test</div><script>window.SEEK=t=>{}</script>").unwrap();
    let mut bad = Vec::new();
    for engine in ["browser", "native"] {
        let dest = tmp.path().join(format!("{engine}.mp4"));
        fs::write(&dest, b"keep").unwrap();
        let o = Command::new(env!("CARGO_BIN_EXE_kiln-cli"))
            .env("PATH", tmp.path())
            .current_dir(tmp.path())
            .args(["export", "--source"])
            .arg(&source)
            .arg("--output")
            .arg(&dest)
            .args([
                "--engine",
                engine,
                "--render",
                "screenshot",
                "--width",
                "128",
                "--height",
                "80",
                "--duration",
                "0.25",
                "--fps",
                "4",
            ])
            .output()
            .unwrap();
        let bytes = fs::read(dest).unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        if o.status.success() || bytes != b"keep" || !err.to_lowercase().contains("ffmpeg") {
            bad.push(format!(
                "{engine}: {:?} {err}",
                &bytes[..bytes.len().min(6)]
            ));
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn decimal_sampling() {
    let tmp = tempfile::tempdir().unwrap();
    for (duration, fps, count) in [
        ("0.7", "10", 7),
        ("0.58", "25", 15),
        ("0.579999999", "25", 14),
    ] {
        let html = format!("<body><script>window.SEEK=t=>document.body.style.background=t>={duration}?'red':'blue'</script>");
        let o = run(
            tmp.path(),
            &html,
            "test.gif",
            &[
                "--width",
                "128",
                "--height",
                "80",
                "--duration",
                duration,
                "--fps",
                fps,
                "--sampling",
                "hold",
            ],
        );
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let file = fs::File::open(tmp.path().join("test.gif")).unwrap();
        let frames = image::codecs::gif::GifDecoder::new(BufReader::new(file))
            .unwrap()
            .into_frames()
            .collect_frames()
            .unwrap();
        assert_eq!(frames.len(), count, "{duration}");
        assert!(frames[0].buffer()[(8, 8)][2] > 200);
        assert!(
            frames[count - 1].buffer()[(8, 8)][0] > 200,
            "hold {duration}"
        );
    }
}

#[test]
fn transient_subtitle_rejects_canvas_only() {
    let tmp = tempfile::tempdir().unwrap();
    let html = r#"<!doctype html><style>body{margin:0}canvas{display:block}div{position:fixed;inset:0;background:red;color:white}</style><canvas width="320" height="180"></canvas><div hidden>Subtitle</div><script>
    const c=document.querySelector('canvas').getContext('2d'); window.SEEK=t=>{c.fillRect(0,0,320,180); document.querySelector('div').hidden=!(t>.09&&t<.11)};</script>"#;
    let dest = tmp.path().join("subtitle.mp4");
    fs::write(&dest, b"keep").unwrap();
    let o = run(
        tmp.path(),
        html,
        "subtitle.mp4",
        &[
            "--width",
            "320",
            "--height",
            "180",
            "--fps",
            "10",
            "--duration",
            "1",
            "--sampling",
            "loop",
            "--render",
            "webcodecs",
        ],
    );
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "字幕被忽略: {err}");
    assert!(
        err.contains("mixed-dom")
            || err.contains("no-webcodecs")
            || err.contains("encoder-unsupported"),
        "{err}"
    );
    assert_eq!(fs::read(dest).unwrap(), b"keep");
}

#[test]
fn refuses_broken_driver() {
    for (script, expected) in [
        ("window.READY=false", "READY"),
        ("window.__ab={seek(){throw Error('bad')}}", "seek"),
    ] {
        let t = tempfile::tempdir().unwrap();
        let o = run(
            t.path(),
            &format!("<script>{script}</script>"),
            "a.gif",
            &[
                "--width",
                "96",
                "--height",
                "96",
                "--duration",
                "0.25",
                "--fps",
                "4",
                "--max-wait",
                "1",
            ],
        );
        assert!(!o.status.success());
        assert!(
            String::from_utf8_lossy(&o.stderr).contains(expected),
            "{}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(!t.path().join("a.gif").exists());
    }
}
