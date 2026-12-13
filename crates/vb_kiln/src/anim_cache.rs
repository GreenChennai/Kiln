//! 镜头缓存。只将完整校验的媒体放进本次私有工作目录，避免并发淘汰影响拼接。
use crate::animlane::AnimPipeOpts;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};
use vb_browser::page::PageSession;

#[derive(Deserialize)]
struct Part {
    start: f64,
    until: Option<f64>,
    html: String,
    spec: String,
}
#[derive(Deserialize)]
struct Manifest {
    parts: Vec<Part>,
    global: serde_json::Value,
}
pub(crate) struct Segment {
    pub start: usize,
    pub end: usize,
    pub key: String,
    pub hit: bool,
}
pub(crate) struct Cache {
    dir: PathBuf,
    pub resources: std::collections::BTreeSet<String>,
    pub segments: Vec<Segment>,
}

fn checksum(path: &Path) -> io::Result<String> {
    let mut h = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}
fn atomic(dir: &Path, dest: &Path, mut reader: impl io::Read) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    io::copy(&mut reader, &mut tmp)?;
    tmp.flush()?;
    tmp.persist(dest)?;
    Ok(())
}
// 摘要只校验字节，不证明这是本段需要的媒体。只探测私有副本；缺少 ffprobe 时保守重编。
fn matches_segment(file: &Path, o: &AnimPipeOpts, dsf: f64, frames: usize) -> Option<bool> {
    let mut cmd = std::process::Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-f",
        "mov",
        "-show_entries",
        "stream=codec_name,width,height,pix_fmt,start_time,duration,avg_frame_rate,nb_frames",
        "-of",
        "json",
    ])
    .arg(file);
    let (status, bytes) = crate::animlane::run_probe(&mut cmd, &o.cancel, true).ok()??;
    if !status.success() {
        return None;
    }
    let meta: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let [stream] = meta["streams"].as_array()?.as_slice() else {
        return None;
    };
    let duration: f64 = stream["duration"].as_str()?.parse().ok()?;
    let start: f64 = stream["start_time"].as_str()?.parse().ok()?;
    Some(
        stream["codec_name"] == "h264"
            && stream["width"] == (o.width as f64 * dsf).round() as u64
            && stream["height"] == (o.height as f64 * dsf).round() as u64
            && stream["pix_fmt"] == o.pix_fmt.as_deref().unwrap_or("yuv420p")
            && stream["avg_frame_rate"] == format!("{}/1", o.fps)
            && stream["nb_frames"].as_str()?.parse::<usize>().ok()? == frames
            && start.abs() < 0.00001
            && (duration * f64::from(o.fps) - frames as f64).abs() < 0.001,
    )
}

impl Cache {
    pub fn load(
        page: &mut PageSession,
        o: &AnimPipeOpts,
        n: usize,
        dsf: f64,
        params: &str,
        tmp: &Path,
    ) -> Option<Self> {
        let dir = std::env::var_os("KILN_CACHE_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
                    .map(|p| PathBuf::from(p).join("artboard/kiln-cache"))
            })?;
        let resources = page.resource_urls()?.clone();
        let requests = serde_json::to_string(&resources).ok()?;
        let js = format!(
            "{}({requests}).catch(()=>null)",
            include_str!("anim_manifest.js")
        );
        let m: Manifest = serde_json::from_value(page.evaluate(&js, true).ok()?).ok()?;
        // 摘要期间若又出现了新的请求，当前清单已经不是完整快照。
        if page.resource_urls()? != &resources {
            return None;
        }
        if m.parts.is_empty()
            || m.parts.len() > 512
            || m.parts[0].start != 0.
            || m.parts.windows(2).any(|p| p[1].start <= p[0].start)
        {
            return None;
        }
        fs::create_dir_all(&dir).ok()?;
        let mut common = Sha256::new();
        common.update(b"shots-v4:");
        common.update(env!("CARGO_PKG_VERSION"));
        common.update(params);
        common.update(m.global.to_string());
        let time = |i| o.sample(i, o.fps, n);
        let mut segments = Vec::new();
        let mut start = 0;
        for (index, part) in m.parts.iter().enumerate() {
            if start == n {
                break;
            }
            let mut end = start;
            while end < n
                && m.parts
                    .get(index + 1)
                    .is_none_or(|next| time(end) < next.start)
            {
                end += 1;
            }
            if end == start || time(start) < part.start {
                return None;
            }
            let mut hash = common.clone();
            hash.update(format!("{start}:{end}:"));
            for other in &m.parts {
                if other.start <= time(end - 1) && other.until.is_none_or(|t| t > time(start)) {
                    hash.update(Sha256::digest(other.html.as_bytes()));
                    hash.update(Sha256::digest(other.spec.as_bytes()));
                }
            }
            let key = format!("{:x}", hash.finalize());
            let file = dir.join(format!("{key}.mp4"));
            let sum = dir.join(format!("{key}.sha256"));
            let local = tmp.join(format!("shot{index}.mp4"));
            let hit = fs::symlink_metadata(&file)
                .is_ok_and(|v| v.is_file() && v.len() > 32 && v.len() <= 4_294_967_296)
                && fs::symlink_metadata(&sum).is_ok_and(|v| v.is_file() && v.len() == 64)
                && fs::copy(&file, &local).is_ok()
                && checksum(&local)
                    .is_ok_and(|actual| fs::read_to_string(sum).is_ok_and(|s| s == actual))
                && matches_segment(&local, o, dsf, end - start) == Some(true);
            if o.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
                return None;
            }
            if hit {
                if let Ok(f) = fs::OpenOptions::new().write(true).open(&file) {
                    let _ = f.set_modified(SystemTime::now());
                }
            }
            segments.push(Segment {
                start,
                end,
                key,
                hit,
            });
            start = end;
        }
        (start == n).then_some(Self {
            dir,
            resources,
            segments,
        })
    }
    pub fn save(&self, tmp: &Path) -> io::Result<()> {
        for (i, s) in self.segments.iter().enumerate().filter(|(_, s)| !s.hit) {
            let src = tmp.join(format!("shot{i}.mp4"));
            let digest = checksum(&src)?;
            atomic(
                &self.dir,
                &self.dir.join(format!("{}.mp4", s.key)),
                fs::File::open(src)?,
            )?;
            atomic(
                &self.dir,
                &self.dir.join(format!("{}.sha256", s.key)),
                digest.as_bytes(),
            )?;
        }
        let mut files = Vec::new();
        let mut total = 0u64;
        for f in fs::read_dir(&self.dir)?.flatten() {
            let path = f.path();
            if path.extension().is_none_or(|e| e != "mp4")
                || !path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                continue;
            }
            if let Ok(meta) = f.metadata() {
                total += meta.len();
                files.push((meta.modified().ok(), path, meta.len()));
            }
        }
        files.sort_unstable();
        for (_, p, len) in files {
            if total <= 4 * 1024 * 1024 * 1024 {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total -= len;
                let _ = fs::remove_file(p.with_extension("sha256"));
            }
        }
        Ok(())
    }
}
