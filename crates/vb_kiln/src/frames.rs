//! 帧序列与 ffmpeg 进程桥(GIF/MP4)。
//!
//! GIF:Kiln 自研编码(image crate 感知量化 + LZW),零外部依赖。
//! MP4:探测 ffmpeg → libx264/yuv420p;无 ffmpeg 降级 GIF 流并告警。
//!
//! ## 协作式取消(硬骨头 #6,native 车道)
//!
//! `ctx.cancel = Some` 时,本模块在**分段边界**检查取消:每帧 PNG 落盘
//! 前、GIF 逐帧编码前、每次 ffmpeg 子进程运行期间(100ms 轮询,命中即
//! kill + wait 收尸)。命中返回 `KilnError::Cancelled`;临时帧目录由既
//! 有失败清扫路径(`remove_dir_all`)照常清理,产物不落半截。

use std::process::Command;

use image::codecs::gif::{GifEncoder, Repeat};
use image::{Frame as ImgFrame, RgbaImage};

use crate::cancel::{guard_kiln, CancelToken};
use crate::context::{
    ExportContext, Frame, MAX_NATIVE_ANIMATION_FRAMES, MAX_NATIVE_ANIMATION_RGBA_BYTES,
};
use crate::error::{KilnError, KilnResult, KilnWarning};
use crate::{MAX_CANVAS_EDGE, MAX_CANVAS_PIXELS};
use vb_render::encode::DrawList;

/// ffmpeg 是否在 PATH。
pub fn ffmpeg_available() -> bool {
    ffmpeg_available_with_cancel(None).unwrap_or(false)
}

pub(crate) fn ffmpeg_available_with_cancel(cancel: Option<&CancelToken>) -> KilnResult<bool> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(KilnError::Cancelled);
    }
    let child = match Command::new("ffmpeg")
        .arg("-version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return Ok(false),
    };
    match wait_ffmpeg_with_cancel(child, cancel, "ffmpeg availability") {
        Ok(output) => Ok(output.status.success()),
        Err(KilnError::Cancelled) => Err(KilnError::Cancelled),
        Err(_) => Ok(false),
    }
}

/// Poll the child while concurrently draining stderr; keep a bounded diagnostic prefix.
fn wait_ffmpeg_cancellable(
    child: std::process::Child,
    ctx: &ExportContext,
    what: &str,
) -> KilnResult<std::process::Output> {
    wait_ffmpeg_with_cancel(child, ctx.cancel.as_ref(), what)
}

fn wait_ffmpeg_with_cancel(
    mut child: std::process::Child,
    cancel: Option<&CancelToken>,
    _what: &str,
) -> KilnResult<std::process::Output> {
    use std::io::Read;
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(mut stderr) = child.stderr.take() {
        let spawned = std::thread::Builder::new().spawn(move || {
            let mut prefix = Vec::new();
            let mut buf = [0u8; 8192];
            let result = loop {
                match stderr.read(&mut buf) {
                    Ok(0) => break Ok(prefix),
                    Ok(n) => {
                        let keep = n.min(4096usize.saturating_sub(prefix.len()));
                        prefix.extend_from_slice(&buf[..keep]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => break Err(e),
                }
            };
            let _ = tx.send(result);
        });
        if let Err(e) = spawned {
            let _ = child.kill();
            let _ = child.wait();
            return Err(KilnError::FfmpegFailed {
                code: None,
                stderr: e.to_string(),
            });
        }
    } else {
        let _ = tx.send(Ok(Vec::new()));
    }
    let mut status = None;
    let mut stderr = None;
    loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(KilnError::Cancelled);
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(value) => status = value,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(KilnError::FfmpegFailed {
                        code: None,
                        stderr: e.to_string(),
                    });
                }
            }
        }
        if stderr.is_none() {
            match rx.try_recv() {
                Ok(Ok(bytes)) => stderr = Some(bytes),
                Ok(Err(e)) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(KilnError::FfmpegFailed {
                        code: None,
                        stderr: e.to_string(),
                    });
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(KilnError::FfmpegFailed {
                        code: None,
                        stderr: "ffmpeg stderr reader stopped unexpectedly".into(),
                    });
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let (Some(status), Some(bytes)) = (status, stderr.as_ref()) {
            return Ok(std::process::Output {
                status,
                stdout: Vec::new(),
                stderr: bytes.clone(),
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// GIF 调色板实际走的编码路径(UP-4:让「走了哪条」可观测,而非隐式 `ffmpeg_available()`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GifPalettePath {
    /// ffmpeg `palettegen=stats_mode=diff` + `paletteuse=dither=sierra2_4a` 两 pass。
    FfmpegTwoPass,
    /// 纯 Rust 感知量化 + LZW 单 pass(未装 ffmpeg,或 ffmpeg 桥失败回退)。
    RustSinglePass,
}

impl GifPalettePath {
    pub fn as_str(self) -> &'static str {
        match self {
            GifPalettePath::FfmpegTwoPass => "ffmpeg-palettegen+paletteuse(两 pass)",
            GifPalettePath::RustSinglePass => "image-感知量化+LZW(单 pass)",
        }
    }
}

/// GIF 编码结果 + 实际路径声明(UP-4)。
///
/// `ExportContext` 在写出器签名里是 `&`(不可变),所以**不能**在 encode_* 内部
/// 往 `ctx.build_warnings` 塞告警(要为此把整个字段改成 RefCell,不值当)。
/// 改为把声明**回传给调用方**,由它们 push 进自己那份 report ——
/// `FormatWriter::write(&self, ctx: &ExportContext, out)` 本来就只能新增
/// 本地告警,这条路不 invasive。
pub struct GifEncodeOutcome {
    pub bytes: Vec<u8>,
    pub path: GifPalettePath,
    /// ffmpeg 两 pass 失败而回退时的原始原因(未装 ffmpeg 时为 None)。
    pub ffmpeg_error: Option<String>,
}

impl GifEncodeOutcome {
    /// 该次编码的声明告警。**非降级**:两条路径都产出合法 GIF89a、内容一致,
    /// 只是色阶与体积的档位不同 —— 所以不进 `is_degrading()`。
    pub fn warning(&self) -> KilnWarning {
        KilnWarning::GifPalettePath {
            via_ffmpeg: self.path == GifPalettePath::FfmpegTwoPass,
            ffmpeg_error: self.ffmpeg_error.clone(),
        }
    }
}

/// RGBA 帧序列 → GIF 字节(不取路径声明;要声明用 `encode_gif_reporting`)。
pub fn encode_gif(ctx: &ExportContext) -> KilnResult<Vec<u8>> {
    encode_gif_reporting(ctx).map(|o| o.bytes)
}

/// 同 `encode_gif`,额外回传**实际调色板路径**。
///
/// UP-4:此前 ffmpeg 桥失败被 `let _ = e;` **静默吞掉**,报告里也不声明走了
/// 哪条路 —— 下游无法区分「没装 ffmpeg」「桥失败已回退」,而两者的色阶与体积
/// 都劣于两 pass。现在失败原因与路径一并回传。
pub fn encode_gif_reporting(ctx: &ExportContext) -> KilnResult<GifEncodeOutcome> {
    guard_kiln(&ctx.cancel, "encode_gif 入口")?;
    if ffmpeg_available_with_cancel(ctx.cancel.as_ref())? {
        match encode_gif_ffmpeg(ctx) {
            Ok(bytes) => {
                return Ok(GifEncodeOutcome {
                    bytes,
                    path: GifPalettePath::FfmpegTwoPass,
                    ffmpeg_error: None,
                })
            }
            Err(KilnError::Cancelled) => return Err(KilnError::Cancelled),
            Err(e) => {
                // 桥失败(参数/编码异常)降级纯 Rust 路径,不中断导出 —— 但**必须留痕**,
                // 否则「本机 ffmpeg 坏了」会被当成「没装 ffmpeg」,排错方向完全不同。
                let why = e.to_string();
                let bytes = encode_gif_image(ctx)?;
                return Ok(GifEncodeOutcome {
                    bytes,
                    path: GifPalettePath::RustSinglePass,
                    ffmpeg_error: Some(why),
                });
            }
        }
    }
    Ok(GifEncodeOutcome {
        bytes: encode_gif_image(ctx)?,
        path: GifPalettePath::RustSinglePass,
        ffmpeg_error: None,
    })
}

/// Encode already-rendered RGBA frames without exposing Kiln's private document model.
/// This shares the normal GIF palette selection and cancellation checkpoints.
pub fn encode_gif_frames_reporting(
    frames: Vec<Frame>,
    fps: u32,
    gif_loops: u16,
    cancel: Option<CancelToken>,
) -> KilnResult<GifEncodeOutcome> {
    let first = frames
        .first()
        .ok_or_else(|| KilnError::BadAnimation("空帧序列".into()))?;
    if frames.len() > MAX_NATIVE_ANIMATION_FRAMES {
        return Err(KilnError::BadAnimation(format!(
            "总帧数 {} 超出 native 车道上限 {}",
            frames.len(),
            MAX_NATIVE_ANIMATION_FRAMES
        )));
    }
    let width = first.width;
    let height = first.height;
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| KilnError::BadAnimation("帧像素数溢出".into()))?;
    if width == 0
        || height == 0
        || width > MAX_CANVAS_EDGE
        || height > MAX_CANVAS_EDGE
        || pixels > MAX_CANVAS_PIXELS
    {
        return Err(KilnError::BadAnimation("帧尺寸超出 native 画布限制".into()));
    }
    let expected_bytes = usize::try_from(pixels)
        .ok()
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| KilnError::BadAnimation("帧字节数溢出".into()))?;
    let animation_bytes = pixels
        .checked_mul(4)
        .and_then(|bytes| bytes.checked_mul(frames.len() as u64))
        .ok_or_else(|| KilnError::BadAnimation("动画帧字节数溢出".into()))?;
    if animation_bytes > MAX_NATIVE_ANIMATION_RGBA_BYTES {
        return Err(KilnError::BadAnimation(format!(
            "原始 RGBA 帧需要 {animation_bytes} 字节，超过 native 动画内存预算 {MAX_NATIVE_ANIMATION_RGBA_BYTES} 字节"
        )));
    }
    if frames.iter().any(|frame| {
        frame.width != width || frame.height != height || frame.rgba.len() != expected_bytes
    }) {
        return Err(KilnError::BadAnimation("帧尺寸或 RGBA 字节数不一致".into()));
    }

    let fps = fps.clamp(1, 60);
    let frame_count = frames.len();
    let list = DrawList {
        w: f64::from(width),
        h: f64::from(height),
        background: [0.0; 4],
        items: Vec::new(),
    };
    let ctx = ExportContext {
        artboard_name: String::new(),
        doc_title: String::new(),
        logical_w: f64::from(width),
        logical_h: f64::from(height),
        out_w: width,
        out_h: height,
        scale: 1,
        transparent: true,
        requested_transparent: true,
        list,
        frames,
        fps,
        duration_s: (frame_count as f32 / fps as f32).max(0.04),
        gif_loops,
        mp4_bitrate_kbps: 8_000,
        mp4_gop: None,
        mp4_b_frames: None,
        mp4_color_tags: true,
        mp4_pix_fmt: None,
        jpeg_quality: 92,
        build_warnings: Vec::new(),
        anim_coverage: None,
        project_dir: None,
        cancel,
    };
    encode_gif_reporting(&ctx)
}

/// Encode a known-size RGBA frame stream without retaining the source frames.
///
/// Frames are validated and staged one at a time as PNG files so both the
/// FFmpeg palette path and the pure-Rust fallback retain their existing
/// quality behavior. Raw RGBA working memory is therefore bounded to one
/// frame; the final GIF bytes remain buffered for the caller's atomic commit.
#[expect(
    clippy::too_many_arguments,
    reason = "Preserve the public streaming API while exposing independent progress and cancellation hooks."
)]
pub fn encode_gif_frames_streaming_reporting<I, F, G>(
    frames: I,
    frame_count: usize,
    width: u32,
    height: u32,
    fps: u32,
    gif_loops: u16,
    cancel: Option<CancelToken>,
    mut on_frame_staged: F,
    on_encoding: G,
) -> KilnResult<GifEncodeOutcome>
where
    I: IntoIterator<Item = KilnResult<Frame>>,
    F: FnMut(usize) -> bool,
    G: FnOnce() -> bool,
{
    guard_kiln(&cancel, "streaming GIF entry")?;
    if frame_count == 0 || frame_count > MAX_NATIVE_ANIMATION_FRAMES {
        return Err(KilnError::BadAnimation(format!(
            "总帧数 {frame_count} 超出 native 车道限制"
        )));
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| KilnError::BadAnimation("帧像素数溢出".into()))?;
    if width == 0
        || height == 0
        || width > MAX_CANVAS_EDGE
        || height > MAX_CANVAS_EDGE
        || pixels > MAX_CANVAS_PIXELS
    {
        return Err(KilnError::BadAnimation("帧尺寸超出 native 画布限制".into()));
    }
    let expected_bytes = usize::try_from(pixels)
        .ok()
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| KilnError::BadAnimation("帧字节数溢出".into()))?;
    let animation_bytes = pixels
        .checked_mul(4)
        .and_then(|bytes| {
            u64::try_from(frame_count)
                .ok()
                .and_then(|count| bytes.checked_mul(count))
        })
        .ok_or_else(|| KilnError::BadAnimation("动画帧字节数溢出".into()))?;
    if animation_bytes > MAX_NATIVE_ANIMATION_RGBA_BYTES {
        return Err(KilnError::BadAnimation(format!(
            "原始 RGBA 帧需要 {animation_bytes} 字节，超过 native 动画内存预算 {MAX_NATIVE_ANIMATION_RGBA_BYTES} 字节"
        )));
    }

    let tmp = std::env::temp_dir().join(vb_browser::limits::temp_name("gif", ""));
    std::fs::create_dir_all(&tmp).map_err(KilnError::Io)?;
    let result = (|| -> KilnResult<GifEncodeOutcome> {
        use std::io::Write as _;

        let delay_path = tmp.join("delays.bin");
        let mut delay_file = std::fs::File::create(&delay_path).map_err(KilnError::Io)?;
        let mut staged = 0usize;
        let fps = fps.clamp(1, 60);
        // FFmpeg reads a fixed-rate PNG sequence. Use it only when that
        // cadence exactly matches the per-frame GIF delay (centisecond units).
        let fixed_delay = (1000 % fps == 0 && 1000 / fps >= 20 && (1000 / fps).is_multiple_of(10))
            .then_some(1000 / fps);
        let mut fixed_rate_matches = fixed_delay.is_some();
        let mut frames = frames.into_iter();
        loop {
            // `next` may render a frame, so check before calling it as well as
            // afterwards: cancellation during rendering should skip PNG staging.
            guard_kiln(&cancel, "streaming GIF before next frame")?;
            let frame = frames.next();
            guard_kiln(&cancel, "streaming GIF after next frame")?;
            let Some(frame) = frame else { break };
            let index = staged;
            if index >= frame_count {
                return Err(KilnError::BadAnimation("帧数量超过声明值".into()));
            }
            let frame = frame?;
            if frame.width != width || frame.height != height || frame.rgba.len() != expected_bytes
            {
                return Err(KilnError::BadAnimation("帧尺寸或 RGBA 字节数不一致".into()));
            }
            let delay_ms = frame.delay_ms;
            fixed_rate_matches &= fixed_delay == Some(delay_ms.max(20));
            let image = RgbaImage::from_raw(width, height, frame.rgba)
                .ok_or_else(|| KilnError::BadAnimation("帧尺寸或 RGBA 字节数不一致".into()))?;
            image
                .save_with_format(
                    tmp.join(format!("f{index:05}.png")),
                    image::ImageFormat::Png,
                )
                .map_err(|error| KilnError::Encode(format!("帧落盘失败:{error}")))?;
            delay_file
                .write_all(&delay_ms.to_le_bytes())
                .map_err(KilnError::Io)?;
            staged += 1;
            if !on_frame_staged(staged) {
                return Err(KilnError::Cancelled);
            }
        }
        if staged != frame_count {
            return Err(KilnError::BadAnimation(format!(
                "帧数量 {staged} 与声明值 {frame_count} 不一致"
            )));
        }
        delay_file.flush().map_err(KilnError::Io)?;
        drop(delay_file);
        guard_kiln(&cancel, "streaming GIF before encoding")?;
        if !on_encoding() {
            return Err(KilnError::Cancelled);
        }

        let mut ffmpeg_error = None;
        if fixed_rate_matches && ffmpeg_available_with_cancel(cancel.as_ref())? {
            match encode_gif_staged_frames_ffmpeg(&tmp, frame_count, fps, gif_loops, &cancel) {
                Ok(bytes) => {
                    return Ok(GifEncodeOutcome {
                        bytes,
                        path: GifPalettePath::FfmpegTwoPass,
                        ffmpeg_error: None,
                    });
                }
                Err(KilnError::Cancelled) => return Err(KilnError::Cancelled),
                Err(error) => ffmpeg_error = Some(error.to_string()),
            }
        }
        let bytes = encode_gif_staged_frames_rust(
            &tmp,
            &delay_path,
            frame_count,
            width,
            height,
            gif_loops,
            &cancel,
        )?;
        Ok(GifEncodeOutcome {
            bytes,
            path: GifPalettePath::RustSinglePass,
            ffmpeg_error,
        })
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

fn encode_gif_staged_frames_ffmpeg(
    tmp: &std::path::Path,
    frame_count: usize,
    fps: u32,
    gif_loops: u16,
    cancel: &Option<CancelToken>,
) -> KilnResult<Vec<u8>> {
    guard_kiln(cancel, "streaming GIF FFmpeg entry")?;
    let out_path = tmp.join("out.gif");
    let output = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-framerate",
            &fps.to_string(),
            "-i",
            tmp.join("f%05d.png").to_str().unwrap_or("f%05d.png"),
            "-filter_complex",
            "[0:v]split[x][y];[x]palettegen=stats_mode=full[p];[y][p]paletteuse=dither=sierra2_4a",
            "-loop",
            &gif_loops.to_string(),
            "-frames:v",
            &frame_count.to_string(),
            out_path.to_str().unwrap_or("out.gif"),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| KilnError::FfmpegFailed {
            code: None,
            stderr: error.to_string(),
        })?;
    let output = wait_ffmpeg_with_cancel(output, cancel.as_ref(), "streaming GIF palettegen")?;
    if !output.status.success() {
        return Err(KilnError::FfmpegFailed {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(300)
                .collect(),
        });
    }
    std::fs::read(&out_path).map_err(KilnError::Io)
}

fn encode_gif_staged_frames_rust(
    tmp: &std::path::Path,
    delay_path: &std::path::Path,
    frame_count: usize,
    width: u32,
    height: u32,
    gif_loops: u16,
    cancel: &Option<CancelToken>,
) -> KilnResult<Vec<u8>> {
    use std::io::Read as _;

    let mut delays = std::fs::File::open(delay_path).map_err(KilnError::Io)?;
    let mut out = Vec::with_capacity(gif_output_initial_capacity(width, height));
    let mut encoder = GifEncoder::new(&mut out);
    encoder
        .set_repeat(if gif_loops == 0 {
            Repeat::Infinite
        } else {
            Repeat::Finite(gif_loops)
        })
        .map_err(|error| KilnError::BadAnimation(format!("GIF 编码器初始化失败:{error}")))?;
    for index in 0..frame_count {
        guard_kiln(cancel, "streaming GIF Rust frame boundary")?;
        let mut delay_bytes = [0; 4];
        delays.read_exact(&mut delay_bytes).map_err(KilnError::Io)?;
        let delay_ms = u32::from_le_bytes(delay_bytes);
        let path = tmp.join(format!("f{index:05}.png"));
        let image = image::open(&path)
            .map_err(|error| KilnError::BadAnimation(format!("GIF 临时帧读取失败:{error}")))?
            .to_rgba8();
        if image.dimensions() != (width, height) {
            return Err(KilnError::BadAnimation("帧尺寸不一致".into()));
        }
        let frame = ImgFrame::from_parts(
            image,
            0,
            0,
            image::Delay::from_numer_denom_ms(delay_ms.max(20), 1),
        );
        encoder
            .encode_frame(frame)
            .map_err(|error| KilnError::BadAnimation(format!("GIF 帧编码失败:{error}")))?;
    }
    drop(encoder);
    Ok(out)
}

/// ffmpeg 调色板双通道 GIF(参照 WPI gif_exporter 实测方案)。
fn encode_gif_ffmpeg(ctx: &ExportContext) -> KilnResult<Vec<u8>> {
    // EXP-10:落盘点统一经 limits::temp_name(命名约定即注册,pid 可解析回收)
    let tmp = std::env::temp_dir().join(vb_browser::limits::temp_name("gif", ""));
    std::fs::create_dir_all(&tmp).map_err(KilnError::Io)?;

    let result = (|| -> KilnResult<Vec<u8>> {
        for (i, f) in ctx.frames.iter().enumerate() {
            guard_kiln(&ctx.cancel, &format!("GIF 帧落盘分段边界 {i}"))?;
            let img = image::RgbaImage::from_raw(f.width, f.height, f.rgba.clone())
                .ok_or_else(|| KilnError::BadAnimation("帧尺寸不一致".into()))?;
            img.save_with_format(tmp.join(format!("f{i:05}.png")), image::ImageFormat::Png)
                .map_err(|e| KilnError::Encode(format!("帧落盘失败:{e}")))?;
        }
        let out_path = tmp.join("out.gif");
        // UP-4b:`stats_mode` 必须是 `full`(默认),**不能用 `diff`**。
        //
        // `diff` 只把「相邻帧之间变化过的像素」纳入调色板统计。而 Kiln 自己的
        // 动效指导推荐**硬切**(`steps()` 卡点、`from`→`to` 整片瞬变),这类动画
        // 恰恰是「大片纯色整体切换」:从不变化的那部分对调色板零贡献,于是某些
        // 颜色根本进不了调色板,被静默映射到最接近的已有色 —— 颜色直接错掉。
        //
        // 实测(本机 ffmpeg,40 帧纯色 200x400,0-19 红 / 20-39 蓝):
        //   stats_mode=diff  → 40 帧全解码为红(蓝色整段丢失),2269B  ← 错
        //   stats_mode=full  → 第 20 帧起正确为蓝,2737B            ← 对
        // 与 dither 无关(dither=bayer / sierra2_4a 结果一致)。
        // 代价:调色板略大(2269B → 2737B)。`diff` 省的那点体积要用「颜色错掉」
        // 去换,不划算 —— 交付错色是静默失败,用户往往到成品才发现。
        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-framerate",
                &ctx.fps.to_string(),
                "-i",
                tmp.join("f%05d.png").to_str().unwrap_or("f%05d.png"),
                "-filter_complex",
                "[0:v]split[x][y];[x]palettegen=stats_mode=full[p];[y][p]paletteuse=dither=sierra2_4a",
                "-loop",
                &ctx.gif_loops.to_string(),
                out_path.to_str().unwrap_or("out.gif"),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| KilnError::FfmpegFailed {
                code: None,
                stderr: e.to_string(),
            })?;
        let output = wait_ffmpeg_cancellable(output, ctx, "GIF palettegen 编码")?;
        if !output.status.success() {
            return Err(KilnError::FfmpegFailed {
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .take(300)
                    .collect(),
            });
        }
        std::fs::read(&out_path).map_err(KilnError::Io)
    })();

    let _ = std::fs::remove_dir_all(&tmp);
    result
}

/// GIF 输出缓冲初始容量:512 KiB 至 32 MiB,按半个索引像素估算。
fn gif_output_initial_capacity(width: u32, height: u32) -> usize {
    const MIN_CAPACITY: usize = 512 * 1024;
    const MAX_INITIAL_CAPACITY: usize = 32 * 1024 * 1024;
    let pixels = (width as usize).saturating_mul(height as usize);
    (MIN_CAPACITY.max(pixels / 2)).min(MAX_INITIAL_CAPACITY)
}

/// 纯 Rust 回退:image 感知量化 + LZW(循环控制;帧延迟最小 20ms)。
fn encode_gif_image(ctx: &ExportContext) -> KilnResult<Vec<u8>> {
    let first = ctx
        .frames
        .first()
        .ok_or_else(|| KilnError::BadAnimation("空帧序列".into()))?;
    let mut out = Vec::with_capacity(gif_output_initial_capacity(first.width, first.height));
    let mut encoder = GifEncoder::new(&mut out);
    encoder
        .set_repeat(if ctx.gif_loops == 0 {
            Repeat::Infinite
        } else {
            Repeat::Finite(ctx.gif_loops)
        })
        .map_err(|e| KilnError::BadAnimation(format!("GIF 编码器初始化失败:{e}")))?;
    for f in &ctx.frames {
        guard_kiln(&ctx.cancel, "GIF 逐帧编码边界(纯 Rust 路径)")?;
        let img = RgbaImage::from_raw(f.width, f.height, f.rgba.clone())
            .ok_or_else(|| KilnError::BadAnimation("帧尺寸不一致".into()))?;
        let delay = image::Delay::from_numer_denom_ms(f.delay_ms.max(20), 1);
        let frame = ImgFrame::from_parts(img, 0, 0, delay);
        encoder
            .encode_frame(frame)
            .map_err(|e| KilnError::BadAnimation(format!("GIF 帧编码失败:{e}")))?;
    }
    drop(encoder);
    Ok(out)
}

/// RGBA 帧序列 → MP4(编码器候选链 yuv420p;帧 PNG 落临时目录 → ffmpeg 编码)。
///
/// 编码器不再硬编码 libx264:走 [`crate::animlane::usable_encoder_chain`]
/// (nvenc→amf→qsv→x264,含运行时探针)逐个尝试;ffmpeg 缺失或候选全败
/// 时降级 GIF 流(与既有语义一致,告警由调用方补)。
pub fn encode_mp4(ctx: &ExportContext) -> KilnResult<Vec<u8>> {
    encode_mp4_reporting(ctx).map(|(b, _)| b)
}

/// 同 `encode_mp4`,额外回传**降级成 GIF 流时的调色板路径声明**(UP-4)。
///
/// 降级产物是 GIF 流写进 `.mp4`,调色板质量与真 GIF 完全同源 —— 所以
/// 「走了哪条」在这条路径上同样需要声明,否则一个"MP4"文件悄悄用了单 pass
/// 量化而报告里只说 `mp4_downgraded_to_gif`,排错时会去找错方向。
/// 真出 MP4 时第二项为 `None`(调色板概念不存在)。
pub fn encode_mp4_reporting(ctx: &ExportContext) -> KilnResult<(Vec<u8>, Option<KilnWarning>)> {
    guard_kiln(&ctx.cancel, "encode_mp4 入口")?;
    if !ffmpeg_available_with_cancel(ctx.cancel.as_ref())? {
        // 降级:GIF 流(播放器大多兼容);告警由 Mp4Writer 补
        let o = encode_gif_reporting(ctx)?;
        let w = o.warning();
        return Ok((o.bytes, Some(w)));
    }
    // EXP-10:落盘点统一经 limits::temp_name
    let tmp = std::env::temp_dir().join(vb_browser::limits::temp_name("mp4", ""));
    std::fs::create_dir_all(&tmp).map_err(KilnError::Io)?;

    let result = (|| -> KilnResult<(Vec<u8>, Option<KilnWarning>)> {
        for (i, f) in ctx.frames.iter().enumerate() {
            guard_kiln(&ctx.cancel, &format!("MP4 帧落盘分段边界 {i}"))?;
            let img = RgbaImage::from_raw(f.width, f.height, f.rgba.clone())
                .ok_or_else(|| KilnError::BadAnimation("帧尺寸不一致".into()))?;
            img.save_with_format(tmp.join(format!("f{i:05}.png")), image::ImageFormat::Png)
                .map_err(|e| KilnError::Encode(format!("帧落盘失败:{e}")))?;
        }
        let mp4_path = tmp.join("out.mp4");
        let mut last_err: Option<KilnError> = None;
        let encoders = crate::animlane::usable_encoder_chain_with_cancel(&ctx.cancel)
            .map_err(|_| KilnError::Cancelled)?;
        for enc in encoders {
            guard_kiln(
                &ctx.cancel,
                &format!("MP4 编码分段边界({})", enc.codec_name()),
            )?;
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-y",
                "-loglevel",
                "error",
                "-framerate",
                &ctx.fps.to_string(),
                "-i",
                tmp.join("f%05d.png").to_str().unwrap_or("f%05d.png"),
                "-c:v",
                enc.codec_name(),
                "-b:v",
                &format!("{}k", ctx.mp4_bitrate_kbps),
                "-movflags",
                "+faststart",
            ]);
            // GOP/B 帧/像素格式(UP-4b):native 车道与浏览器车道**同一份参数**,
            // 默认 None = 落编码器默认,逐位保持旧行为。
            crate::animlane::push_gop_args(
                &mut cmd,
                ctx.mp4_gop,
                ctx.mp4_b_frames,
                Some(ctx.mp4_pix_fmt.as_deref().unwrap_or("yuv420p")),
                Some(enc.codec_name()),
            );
            crate::animlane::push_color_args_with(&mut cmd, ctx.mp4_color_tags);
            crate::animlane::apply_encoder_args(&mut cmd, enc, 1);
            cmd.arg(mp4_path.to_str().unwrap_or("out.mp4"));
            let child = cmd
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| KilnError::FfmpegFailed {
                    code: None,
                    stderr: e.to_string(),
                })?;
            let output = wait_ffmpeg_cancellable(child, ctx, "MP4 编码")?;
            if !output.status.success() {
                // 候选链语义:单个编码器失败不终局,记下原因沿表回退下一个
                last_err = Some(KilnError::FfmpegFailed {
                    code: output.status.code(),
                    stderr: String::from_utf8_lossy(&output.stderr)
                        .chars()
                        .take(400)
                        .collect(),
                });
                continue;
            }
            return Ok((std::fs::read(&mp4_path).map_err(KilnError::Io)?, None));
        }
        // 候选全败(含"无可用编码器"):降级 GIF 流,语义与"无 ffmpeg"一致
        if let Some(e) = last_err {
            eprintln!("kiln: MP4 编码失败({e}),降级 GIF 流");
        }
        // 降级产物是 GIF 流 → 调色板路径声明照样要带(UP-4)
        let o = encode_gif_reporting(ctx)?;
        let w = o.warning();
        Ok((o.bytes, Some(w)))
    })();

    let _ = std::fs::remove_dir_all(&tmp);
    result
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::codecs::gif::GifDecoder;
    use image::AnimationDecoder;

    use crate::cancel::CancelToken;
    use crate::context::Frame;
    use crate::error::KilnError;

    use super::{
        encode_gif_frames_reporting, encode_gif_frames_streaming_reporting,
        gif_output_initial_capacity, wait_ffmpeg_with_cancel,
    };

    #[test]
    fn gif_initial_capacity_does_not_multiply_pixel_estimate() {
        assert_eq!(gif_output_initial_capacity(1, 1), 512 * 1024);
        assert_eq!(gif_output_initial_capacity(1_700, 1_700), 1_445_000);
        assert_eq!(
            gif_output_initial_capacity(u32::MAX, u32::MAX),
            32 * 1024 * 1024
        );
    }

    fn frame(color: [u8; 4]) -> Frame {
        let mut rgba = Vec::new();
        for _ in 0..4 {
            rgba.extend_from_slice(&color);
        }
        Frame {
            rgba,
            width: 2,
            height: 2,
            delay_ms: 100,
        }
    }

    #[test]
    fn encodes_valid_gif_from_owned_rgba_frames() {
        let outcome = encode_gif_frames_reporting(
            vec![frame([255, 0, 0, 255]), frame([0, 0, 255, 255])],
            24,
            0,
            None,
        )
        .expect("encode two RGBA frames");
        assert!(outcome.bytes.starts_with(b"GIF"));
        let decoder = GifDecoder::new(Cursor::new(outcome.bytes)).expect("decode output GIF");
        let decoded = decoder
            .into_frames()
            .collect_frames()
            .expect("collect output frames");
        assert_eq!(decoded.len(), 2);
    }

    #[test]
    fn rejects_empty_or_malformed_frame_sequences() {
        assert!(matches!(
            encode_gif_frames_reporting(Vec::new(), 24, 0, None),
            Err(KilnError::BadAnimation(_))
        ));
        let malformed = Frame {
            rgba: vec![0; 3],
            width: 1,
            height: 1,
            delay_ms: 100,
        };
        assert!(matches!(
            encode_gif_frames_reporting(vec![malformed], 24, 0, None),
            Err(KilnError::BadAnimation(_))
        ));
    }

    #[test]
    fn rejects_raw_rgba_sequences_over_memory_budget_before_encoding() {
        let frame = Frame {
            rgba: Vec::new(),
            width: 8_192,
            height: 8_192,
            delay_ms: 100,
        };
        assert!(matches!(
            encode_gif_frames_reporting(vec![frame.clone(), frame.clone(), frame], 24, 0, None),
            Err(KilnError::BadAnimation(_))
        ));
    }

    #[test]
    fn observes_pre_cancelled_token_before_encoding() {
        let token = CancelToken::new();
        token.cancel();
        assert!(matches!(
            encode_gif_frames_reporting(vec![frame([255, 0, 0, 255])], 24, 0, Some(token)),
            Err(KilnError::Cancelled)
        ));
    }

    #[test]
    fn cancellation_child_wait_fixture() {
        if std::env::var_os("VB_KILN_CANCEL_CHILD").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
    }

    #[test]
    fn cancellable_wait_kills_running_child_under_one_second() {
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        let mut child = std::process::Command::new(
            std::env::current_exe().expect("resolve current test executable"),
        )
        .args([
            "--exact",
            "frames::tests::cancellation_child_wait_fixture",
            "--nocapture",
        ])
        .env("VB_KILN_CANCEL_CHILD", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn long-lived child test process");

        std::thread::sleep(Duration::from_millis(50));
        assert!(
            child.try_wait().expect("check child is alive").is_none(),
            "child fixture exited before cancellation"
        );

        let token = CancelToken::new();
        let child_token = token.clone();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            child_token.cancel();
        });
        let started = Instant::now();
        let result = wait_ffmpeg_with_cancel(child, Some(&token), "test child");
        let elapsed = started.elapsed();
        cancel_thread.join().expect("join cancellation thread");

        assert!(matches!(result, Err(KilnError::Cancelled)));
        assert!(
            elapsed < Duration::from_secs(1),
            "child cancellation took {elapsed:?}, expected under one second"
        );
    }

    #[test]
    fn streaming_encoder_consumes_frames_incrementally_and_emits_valid_gif() {
        use std::cell::{Cell, RefCell};

        let produced = Cell::new(0);
        let staged = RefCell::new(Vec::new());
        let encoding_started = Cell::new(false);
        let frames = (0..2).map(|index| {
            produced.set(produced.get() + 1);
            Ok(frame(if index == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            }))
        });
        let outcome = encode_gif_frames_streaming_reporting(
            frames,
            2,
            2,
            2,
            24,
            0,
            None,
            |count| {
                staged.borrow_mut().push(count);
                true
            },
            || {
                encoding_started.set(true);
                true
            },
        )
        .expect("encode streaming GIF frames");

        assert_eq!(produced.get(), 2);
        assert_eq!(*staged.borrow(), vec![1, 2]);
        assert!(encoding_started.get());
        assert!(outcome.bytes.starts_with(b"GIF"));
        let decoded = GifDecoder::new(Cursor::new(outcome.bytes))
            .expect("decode streaming GIF")
            .into_frames()
            .collect_frames()
            .expect("collect streaming GIF frames");
        assert_eq!(decoded.len(), 2);
    }

    #[test]
    fn streaming_encoder_stops_when_progress_consumer_cancels() {
        let frames = (0..2).map(|_| Ok(frame([255, 0, 0, 255])));
        assert!(matches!(
            encode_gif_frames_streaming_reporting(frames, 2, 2, 2, 24, 0, None, |_| false, || true,),
            Err(KilnError::Cancelled)
        ));
    }
}
