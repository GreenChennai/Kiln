//! WebCodecs 车道:canvas+SEEK 页面的页内渲染编码(0.13)。
//!
//! 与截图车道(animlane)的本质区别:像素不过 CPU。SEEK 绘制在
//! GPU 加速的 canvas2D 上,`new VideoFrame(canvas)` 是 GPU 位图引用
//! (零拷贝),`VideoEncoder` 走 D3D11VideoEncoder(AMF/NVENC/QSV 硬件),
//! 页内 AVCC→AnnexB 转换后经本地回环 POST 给静态服务,
//! ffmpeg `-c copy` 无损封装 MP4(纯 remux,秒级)。
//!
//! 资格与回退:仅当页面有 `SEEK` 类驱动函数 **且** 全屏 `<canvas>` 时
//! 尝试;`VideoEncoder.isConfigSupported` 探针失败、编码中途报错、上传
//! 失败一律 Err,由调用方回退截图车道(auto 语义)。
//!
//! 限制:H.264 MP4(无音频);RGB→YUV 的矩阵由浏览器编码器决定
//! 直接封装并保持原码流的色彩标记，
//! 与老素材混剪时的色度口径见 docs/gpu-full-acceleration-research.md。

use std::path::Path;
use std::time::Duration;

use super::animlane::{style_blocks_of_html, AnimLaneResult, AnimPipeOpts};
use crate::cancel::{guard_lane, lane_cancelled};

/// WebCodecs 车道资格探针 + 单帧节奏(供 auto 决策与告警)。
/// 返回 Err = 页面不符合资格(非 canvas/无驱动/编码器不可用)。
struct ProbeOutcome {
    seek_fn: String,
    canvas_w: u32,
    canvas_h: u32,
}

// 探针和编码帧使用同一判据。只编码 canvas 像素时不能漏掉瞬时字幕或装饰层。
const CANVAS_CHECK: &str = r#"canvas => {
    if (!canvas.isConnected || document.querySelector('canvas') !== canvas) return 'canvas-replaced';
    const box = canvas.getBoundingClientRect();
    if (Math.abs(box.x) > 0.5 || Math.abs(box.y) > 0.5 ||
        Math.abs(box.width-innerWidth) > 0.5 || Math.abs(box.height-innerHeight) > 0.5)
        return 'canvas-not-fullscreen';
    if (document.body.innerText.trim()) return 'mixed-dom-text';
    for (const el of document.querySelectorAll('html,body,body *')) {
        if (canvas.contains(el) && el !== canvas) continue;
        if (['SCRIPT','STYLE','LINK','BR'].includes(el.tagName)) continue;
        const s = getComputedStyle(el);
        if (el.contains(canvas)) {
            if (s.visibility !== 'visible' || s.opacity !== '1' || s.filter !== 'none' || s.transform !== 'none')
                return 'canvas-composited';
            for (const p of ['::before','::after']) {
                if (!['none','normal'].includes(getComputedStyle(el,p).content)) return 'mixed-dom-pseudo';
            }
            continue;
        }
        if (s.display === 'none' || s.visibility === 'hidden' || s.opacity === '0') continue;
        const r = el.getBoundingClientRect();
        if (r.width > 0 && r.height > 0) return 'mixed-dom';
    }
}"#;

fn probe_candidate(
    page: &mut vb_browser::page::PageSession,
    seek_fn: &Option<String>,
) -> Result<ProbeOutcome, String> {
    let crate::animlane::Driver::JsSeek(name) = crate::animlane::detect_driver(page, seek_fn)?
    else {
        return Err("需要全页截图驱动".into());
    };
    let js = format!(
        "(() => {{
            const canvas = document.querySelector('canvas');
            if (!canvas || canvas.width < 2 || canvas.height < 2)
                return JSON.stringify({{err:'no-canvas'}});
            if (typeof VideoEncoder === 'undefined')
                return JSON.stringify({{err:'no-webcodecs'}});
            const err = ({CANVAS_CHECK})(canvas);
            if (err) return JSON.stringify({{err}});
            return JSON.stringify({{w: canvas.width, h: canvas.height}});
        }})()"
    );
    let v = page.evaluate(&js, false)?;
    let parsed: serde_json::Value =
        serde_json::from_str(v.as_str().unwrap_or("")).map_err(|e| e.to_string())?;
    if let Some(err) = parsed.get("err").and_then(|x| x.as_str()) {
        return Err(format!("WebCodecs 资格不符: {err}"));
    }
    Ok(ProbeOutcome {
        seek_fn: name,
        canvas_w: parsed.get("w").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        canvas_h: parsed.get("h").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
    })
}

/// AVCC(body = [4B BE 描述长][avcC][拼接块流])→ Annex-B。
/// avcC:byte4 低 2 位 = 长度前缀字节数-1;随后 SPS/PPS 各自带 2 字节长度;
/// 块流:每个 NAL 带同宽长度前缀。全部换成 00 00 00 01 起始码。
fn annexb_header(body: &[u8]) -> Result<(Vec<u8>, usize), &'static str> {
    if body.len() < 4 {
        return Err("avcC 头截断");
    }
    let desc_len = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
    let desc_end = 4usize.checked_add(desc_len).ok_or("描述长度溢出")?;
    if body.len() < desc_end {
        return Err("描述长度超出 body");
    }
    let desc = &body[4..desc_end];
    if desc.len() < 5 {
        return Err("avcC 过短");
    }
    let len_size = (desc[4] & 0x03) as usize + 1;
    let mut out = Vec::with_capacity(body.len() + 64);
    const SC: [u8; 4] = [0, 0, 0, 1];
    // avcC:byte5 = (reserved<<5)|(numSPS & 0x1f);随后逐个 2B 长 + NAL;
    // 然后 numPPS(1B)+ 逐个 2B 长 + NAL
    let mut p = 5usize;
    for k in 0..2 {
        if p >= desc.len() {
            return Err("avcC 截断(NAL 计数)");
        }
        let cnt = if k == 0 { desc[p] & 0x1f } else { desc[p] };
        p += 1;
        for _ in 0..cnt {
            if p + 2 > desc.len() {
                return Err("avcC 截断(NAL 长度)");
            }
            let l = u16::from_be_bytes([desc[p], desc[p + 1]]) as usize;
            p += 2;
            if p + l > desc.len() {
                return Err("avcC 截断(NAL 数据)");
            }
            out.extend_from_slice(&SC);
            out.extend_from_slice(&desc[p..p + l]);
            p += l;
        }
    }
    Ok((out, len_size))
}

fn stream_annexb(
    path: &Path,
    size: usize,
    mut output: impl std::io::Write,
    opts: &AnimPipeOpts,
) -> Result<(), String> {
    use std::io::{BufReader, Read};
    let io_error = |e: std::io::Error| format!("WebCodecs 流式转换失败: {e}");
    let file = std::fs::File::open(path).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.len() != size as u64 || size < 4 {
        return Err("WebCodecs 上传长度不匹配".into());
    }
    let mut input = BufReader::new(file);
    let mut prefix = [0; 4];
    input.read_exact(&mut prefix).map_err(io_error)?;
    let len = u32::from_be_bytes(prefix) as usize;
    if len > 1 << 20 || len >= size - 4 {
        return Err("avcC 长度非法".into());
    }
    let mut desc = prefix.to_vec();
    desc.resize(4 + len, 0);
    input.read_exact(&mut desc[4..]).map_err(io_error)?;
    let (sps, width) = annexb_header(&desc)?;
    output.write_all(&sps).map_err(io_error)?;
    let mut remaining = size - 4 - len;
    while remaining > 0 {
        guard_lane(&opts.cancel, "WebCodecs 码流转换")?;
        let mut bytes = [0; 4];
        input
            .read_exact(&mut bytes[4 - width..])
            .map_err(io_error)?;
        let n = u32::from_be_bytes(bytes) as usize;
        if n == 0 || n > remaining.saturating_sub(width) {
            return Err("AVCC 块流截断".into());
        }
        output.write_all(&[0, 0, 0, 1]).map_err(io_error)?;
        if std::io::copy(&mut input.by_ref().take(n as u64), &mut output).map_err(io_error)?
            != n as u64
        {
            return Err("NAL 数据截断".into());
        }
        remaining -= width + n;
    }
    Ok(())
}

/// WebCodecs 车道导出(MP4)。`opts` 复用 AnimPipeOpts 的宽高/fps/码率等
/// 字段;workers/截屏相关字段忽略(单实例页内编码)。
///
/// 协作取消:Rust 侧唯一边界是**批边界**(60 帧/批,帧循环在页内 JS,
/// 单帧粒度不可达)——取消最迟在下一批边界生效;页内批中途的取消要等
/// 本批 evaluate 返回。命中即关页/收割浏览器/清扫 sink,不落半截产物。
pub fn export_anim_webcodecs(source: &Path, opts: &AnimPipeOpts) -> Result<AnimLaneResult, String> {
    export_inner(source, opts, None)
}

pub fn export_webcodecs_file(
    source: &Path,
    opts: &AnimPipeOpts,
    output: &Path,
) -> Result<AnimLaneResult, String> {
    export_inner(source, opts, Some(output))
}

fn export_inner(
    source: &Path,
    opts: &AnimPipeOpts,
    output: Option<&Path>,
) -> Result<AnimLaneResult, String> {
    guard_lane(&opts.cancel, "WebCodecs 车道入口")?;
    let t_start = std::time::Instant::now();
    let (mount_dir, html_path) = crate::domexport::resolve_source(source)?;
    let work = match output {
        Some(dst) => crate::anim_pool::work_dir(dst)?,
        None => tempfile::tempdir().map_err(|e| e.to_string())?,
    };
    let sink = work.path().join("upload.avcc");
    let srv = vb_browser::staticsrv::StaticServer::start_with_upload(&mount_dir, sink.clone())?;
    let url = if source.is_dir() {
        srv.url_for_dir()?
    } else {
        let name = html_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("源文件名非法")?;
        format!(
            "http://127.0.0.1:{}/{}",
            srv.port(),
            crate::domexport::url_encode(name)
        )
    };
    let exe = vb_browser::discover_browser(None)
        .ok_or("未发现系统浏览器(Edge/Chrome);WebCodecs 车道不可用")?;

    let fps = opts.fps.clamp(1, 60);
    let n = opts.frames(fps);
    let vw = if opts.width > 0 { opts.width } else { 1080 };
    let vh = if opts.height > 0 { opts.height } else { vw };
    let dsf = opts.scale.clamp(1, 8);

    let preference = if opts.gpu {
        "prefer-hardware"
    } else {
        "prefer-software"
    };
    let proc = vb_browser::browser::BrowserProcess::launch_with(
        &exe,
        vb_browser::browser::LaunchOptions {
            gpu: opts.gpu,
            webgpu: opts.webgpu,
            // 页面内编码依赖正常 rAF，渲染器不会在这条路线发送 beginFrame。
            begin_frame_control: false,
        },
    )?;
    let browser = proc.version();
    let mut page = vb_browser::page::PageSession::attach(&proc)?;
    if let Some(token) = opts.cancel.clone() {
        page.set_cancel_probe(std::sync::Arc::new(move || token.is_cancelled()));
    }
    page.set_device_metrics(vw, vh, dsf)?;
    opts.init(&mut page)?;
    page.navigate(&url)?;
    page.wait_network_idle(Duration::from_secs(5));
    if opts.webgpu && !page.webgpu_adapter_available()? {
        return Err("WebGPU 已请求,但当前 headless 浏览器没有可用 adapter (检查 GPU 驱动)".into());
    }
    if opts.webgpu {
        page.wait_webgpu_content_ready()?;
    }
    opts.ready(&mut page)?;

    let mut warnings: Vec<String> = Vec::new();
    let probe =
        probe_candidate(&mut page, &opts.seek_fn).map_err(|e| format!("WebCodecs 车道: {e}"))?;
    if probe.canvas_w != vw * dsf || probe.canvas_h != vh * dsf {
        return Err("canvas 与请求的实际像素尺寸不一致".into());
    }

    // 分批驱动:每批 BATCH 帧在一次 evaluate 内完成(SEEK→VideoFrame→
    // encode),批间回 Rust 控制超时与存活检查 —— 单次 evaluate 不会
    // 超过 cdp 死亡线,长片也能推进。
    const BATCH: usize = 60;
    let bitrate = opts.bitrate_kbps.max(500) * 1000;
    let keyframe_interval = (fps as usize * 5).max(30);
    for start in (0..n).step_by(BATCH) {
        // 批边界协作取消(硬骨头 #6):关页 + 收割浏览器 + 清扫 sink,
        // 页内已编码但未封装的字节一并丢弃(不落半截产物)
        if let Some(tok) = &opts.cancel {
            if tok.is_cancelled() {
                page.close();
                drop(proc);
                let _ = std::fs::remove_file(&sink);
                let _ = std::fs::remove_file(sink.with_extension("mp4"));
                return Err(lane_cancelled(&format!("WebCodecs 批边界 {start}")));
            }
        }
        let end = (start + BATCH).min(n);
        // 批内脚本:Seek 编码 [start, end);首帧初始化解码器配置,
        // 末帧把累计 AnnexB 追加进 window.__vbAnnexB
        let js = format!(
            r#"(async () => {{
  if (!window.__vbWc) {{
    const canvas = document.querySelector('canvas');
    const cfg = {{
      codec: 'avc1.42002A',
      width: canvas.width,
      height: canvas.height,
      bitrate: {bitrate},
      framerate: {fps},
      hardwareAcceleration: '{preference}',
    }};
    let sup;
    try {{ sup = await VideoEncoder.isConfigSupported(cfg); }}
    catch (e) {{ return JSON.stringify({{err:'cfg:' + e.message}}); }}
    if (!sup.supported) return JSON.stringify({{err:'encoder-unsupported'}});
    window.__vbWc = {{ cfg, canvas, bytes: [], n: 0, desc: null, drawMs: 0, encErr: null }};
    window.__vbEnc = new VideoEncoder({{
      output: (chunk, meta) => {{
        if (meta && meta.decoderConfig && !window.__vbWc.desc) {{
          window.__vbWc.desc = meta.decoderConfig.description;
        }}
        const u8 = new Uint8Array(chunk.byteLength);
        chunk.copyTo(u8);
        window.__vbWc.bytes.push(u8);
        window.__vbWc.n++;
      }},
      error: (e) => {{ window.__vbWc.encErr = String(e); }},
    }});
    window.__vbEnc.configure(cfg);
    window.__vbWc.enc = window.__vbEnc;
    // GPU 同步探针:加速 canvas 的绘制命令是异步提交,VideoFrame 抓取
    // 可能早于 GPU 执行(实测产物全黑残影)。读 1px 强制管线 flush。
    let c2 = canvas.getContext('2d');
    let gl = c2 ? null : (canvas.getContext('webgl') || canvas.getContext('experimental-webgl'));
    if (c2) {{
      window.__vbFlush = () => {{ c2.getImageData(0, 0, 1, 1); }};
    }} else if (gl) {{
      window.__vbFlush = () => {{ gl.readPixels(0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4)); }};
    }}
  }}
  const st = window.__vbWc;
  if (st.encErr) return JSON.stringify({{err:'enc:' + st.encErr}});
  const a = performance.now();
  const times = {times};
  for (let i = {start}; i < {end}; i++) {{
    try {{ await window.{seek}(times[i - {start}]); }}
    catch (_) {{ return JSON.stringify({{err:'seek failed at frame '+i}}); }}
    const painted = await new Promise(resolve => {{
      const timer = setTimeout(() => resolve(false), 250);
      requestAnimationFrame(() => requestAnimationFrame(() => {{clearTimeout(timer); resolve(true);}}));
    }});
    if (!painted) return JSON.stringify({{err:'repaint-timeout:'+i}});
    const mismatch = ({CANVAS_CHECK})(st.canvas);
    if (mismatch || st.canvas.width !== st.cfg.width || st.canvas.height !== st.cfg.height)
      return JSON.stringify({{err:(mismatch || 'canvas-resized')+' at frame '+i}});
    if (window.__vbFlush) window.__vbFlush();
    const frame = new VideoFrame(st.canvas, {{
      timestamp: Math.round(i * 1e6 / {fps}),
      duration: Math.round(1e6 / {fps}),
    }});
    st.enc.encode(frame, {{ keyFrame: i % {kf} === 0 }});
    frame.close();
    while (window.__vbEnc.encodeQueueSize > 8) {{
      await new Promise((r) => setTimeout(r, 0));
    }}
    if (st.encErr) return JSON.stringify({{err:'enc:' + st.encErr}});
  }}
  st.drawMs += performance.now() - a;
  return JSON.stringify({{done: {end}, queued: window.__vbEnc.encodeQueueSize}});
}})()"#,
            seek = probe.seek_fn,
            start = start,
            end = end,
            fps = fps,
            bitrate = bitrate,
            kf = keyframe_interval,
            times = serde_json::json!((start..end)
                .map(|i| opts.sample(i, fps, n))
                .collect::<Vec<_>>()),
        );
        let v = page.evaluate(&js, true)?;
        let parsed: serde_json::Value =
            serde_json::from_str(v.as_str().unwrap_or("{}")).map_err(|e| e.to_string())?;
        if let Some(err) = parsed.get("err").and_then(|x| x.as_str()) {
            return Err(format!("WebCodecs 编码失败(帧 {start}):{err}"));
        }
        let _ = &parsed;
    }
    // flush + 上传(一次 evaluate):body = [4 字节 BE 描述长度][avcC 描述]
    // [拼接的 AVCC 块流];AVCC→AnnexB 转换在 Rust 侧做(DataView 逐字节
    // 解析在页内 RangeError 过,且 Rust 侧可调试)。
    let flush_js = format!(
        r#"(async () => {{
  try {{
    const st = window.__vbWc;
    if (st.encErr) return JSON.stringify({{err:'enc:' + st.encErr}});
    await window.__vbEnc.flush();
    window.__vbEnc.close();
    if (!st.desc) return JSON.stringify({{err:'no-decoder-config'}});
    const parts = [new Uint8Array(4)];
    new DataView(parts[0].buffer).setUint32(0, st.desc.byteLength);
    parts.push(new Uint8Array(st.desc));
    for (const u8 of st.bytes) parts.push(u8);
    const blob = new Blob(parts);
    const t0 = performance.now();
    const up = await fetch('/__kiln-upload', {{ method: 'POST', body: blob }});
    if (!up.ok) return JSON.stringify({{err: 'upload ' + up.status}});
    return JSON.stringify({{
      bytes: blob.size,
      chunks: st.n,
      draw_per_frame_ms: +(st.drawMs / {n}).toFixed(1),
      upload_ms: +(performance.now() - t0).toFixed(0),
    }});
  }} catch (e) {{
    return JSON.stringify({{err:'page:' + (e && e.message || e)}});
  }}
}})()"#,
        n = n,
    );
    let v = page.evaluate(&flush_js, true)?;
    let parsed: serde_json::Value =
        serde_json::from_str(v.as_str().unwrap_or("{}")).map_err(|e| e.to_string())?;
    if let Some(err) = parsed.get("err").and_then(|x| x.as_str()) {
        return Err(format!("WebCodecs 收尾失败:{err}"));
    }
    let total_bytes = parsed.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
    let total_chunks = parsed.get("chunks").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
    let per_frame_ms = parsed
        .get("draw_per_frame_ms")
        .and_then(|x| x.as_f64())
        .unwrap_or(0.0);
    warnings.push(format!(
        "WebCodecs 页内编码:{n} 帧,绘制约 {per_frame_ms}ms/帧,产物 {total_bytes} 字节/{total_chunks} chunks"
    ));

    page.close();
    drop(proc);

    if total_chunks != n {
        return Err(format!("WebCodecs 上传对账失败:{total_chunks}/{n} 帧"));
    }
    let mp4_path = work.path().join("result.mp4");
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-v",
        "error",
        "-f",
        "h264",
        "-framerate",
        &fps.to_string(),
        "-i",
        "-",
        "-c:v",
        "copy",
        "-movflags",
        "+faststart",
        "result.mp4",
    ]);
    crate::anim_pool::process(&mut cmd, work.path(), opts, |pipe| {
        stream_annexb(&sink, total_bytes, pipe, opts)
    })?;
    let bytes = if let Some(dst) = output {
        crate::anim_pool::publish(&mp4_path, dst, opts)?;
        Vec::new()
    } else {
        std::fs::read(&mp4_path).map_err(|e| format!("读取成片失败:{e}"))?
    };

    warnings.extend(
        srv.take_not_found()
            .iter()
            .map(|s| vb_browser::staticsrv::asset_not_found_message(s)),
    );
    warnings.push(format!(
        "动画流水线:{n} 帧 @ {fps}fps,总耗时 {:.1}s({:.1} 帧/s)",
        t_start.elapsed().as_secs_f32(),
        n as f32 / t_start.elapsed().as_secs_f32().max(1e-3),
    ));
    let anim_coverage = crate::anim::AnimCoverage::from_keyframes(
        &crate::anim::parse_keyframes(&style_blocks_of_html(&html_path)),
        "browser",
    );
    Ok(AnimLaneResult {
        bytes,
        frames: n,
        browser,
        encoder_used: Some(format!("h264(WebCodecs {preference})")),
        warnings,
        anim_coverage,
        instances: Vec::new(),
        width: None,
        height: None,
        transparent: Some(false),
    })
}
