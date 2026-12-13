//! 确定性 MP4。按需启动独立 headless-shell 工作实例（共享作业配额与内存水位限制），单编码器按帧序消费各实例的有界队列。
use crate::{
    anim_cache::Cache,
    animlane::{self as lane, AnimPipeOpts, Driver, EncChoice},
    cancel::guard_lane,
    report::{summarize_intervals, InstanceStats},
};
use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};
use vb_browser::{
    browser::{BrowserProcess, LaunchOptions},
    page::PageSession,
    staticsrv::StaticServer,
};

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub(crate) fn work_dir(output: &Path) -> Result<tempfile::TempDir, String> {
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(err)?;
    tempfile::Builder::new()
        .prefix(".kiln-")
        .tempdir_in(parent.canonicalize().map_err(err)?)
        .map_err(err)
}
pub(crate) fn publish(src: &Path, output: &Path, opts: &AnimPipeOpts) -> Result<u64, String> {
    let size = fs::metadata(src).map_err(err)?.len();
    if size < 32 {
        return Err("成片为空".into());
    }
    guard_lane(&opts.cancel, "成片发布")?;
    fs::rename(src, output).map_err(|e| format!("原子发布失败：{e}"))?;
    Ok(size)
}
#[derive(Clone, Copy, PartialEq)]
struct Band {
    top: u32,
    bottom: u32,
}
impl Band {
    fn probe(page: &mut PageSession, o: &AnimPipeOpts) -> Option<Self> {
        let [top, bottom]: [u32; 2] = serde_json::from_value(
            page.evaluate("window.__ab.horizontalBand?.() ?? null", false)
                .ok()?,
        )
        .ok()?;
        if [top, bottom]
            .iter()
            .any(|&v| v < 16 || v > o.height / 2 || v % 16 != 0)
            || top + bottom >= o.height
        {
            return None;
        }
        Some(Self { top, bottom })
    }
    fn rect(self, o: &AnimPipeOpts) -> [u32; 4] {
        [0, self.top, o.width, o.height - self.top - self.bottom]
    }
}
struct Tab {
    page: PageSession,
    driver: Driver,
    clock: bool,
    band: Option<Band>,
}
impl Tab {
    fn open(proc: &BrowserProcess, url: &str, o: &AnimPipeOpts, dsf: f64) -> Result<Self, String> {
        guard_lane(&o.cancel, "打开标签页")?;
        let mut page = PageSession::attach(proc)?;
        if let Some(token) = o.cancel.clone() {
            page.set_cancel_probe(Arc::new(move || token.is_cancelled()));
        }
        page.set_scaled_viewport(o.width, o.height, dsf)?;
        o.init(&mut page)?;
        page.track_resources();
        page.navigate(url)?;
        page.wait_network_idle(Duration::from_secs(3));
        o.ready(&mut page)?;
        if o.webgpu {
            if !page.webgpu_adapter_available()? {
                return Err("WebGPU adapter 不可用".into());
            }
            page.wait_webgpu_content_ready()?;
        }
        let driver = lane::detect_driver(&mut page, &o.seek_fn)?;
        if matches!(driver, Driver::CssAnims(_)) && lane::pause_all_animations(&mut page) == 0 {
            return Err("CSS 动画暂停失败".into());
        }
        let clock = matches!(&driver,Driver::JsSeek(s) if s=="__ab.seek")
            && page
                .evaluate("typeof __ab.seekAndPaint==='function'", false)?
                .as_bool()
                == Some(true);
        let band = if clock
            && dsf == 1.
            && o.jpeg_quality.is_some()
            && !o.gpu
            && !o.webgpu
            && o.pix_fmt.as_deref().unwrap_or("yuv420p") == "yuv420p"
            && o.height.is_multiple_of(16)
        {
            Band::probe(&mut page, o)
        } else {
            None
        };
        Ok(Self {
            page,
            driver,
            clock,
            band,
        })
    }
    fn capture(&mut self, o: &AnimPipeOpts, i: usize, n: usize) -> Result<Vec<u8>, String> {
        guard_lane(&o.cancel, "帧采集")?;
        if self.clock {
            let t = o.sample(i, o.fps, n);
            if self
                .page
                .evaluate(&format!("window.__ab.seekAndPaint({t})"), true)?
                .as_bool()
                != Some(true)
            {
                return Err(format!("帧 {i} 重绘失败"));
            }
        } else {
            lane::drive_frame(&mut self.page, &self.driver, i, o.fps, n, o, true)?;
        }
        match o.jpeg_quality {
            Some(q) => {
                let clip = self.band.map(|b| {
                    let [x, y, w, h] = b.rect(o).map(f64::from);
                    (x, y, w, h)
                });
                self.page.screenshot("jpeg", Some(q), clip, false, false)
            }
            None => self.page.screenshot_fast_png(),
        }
    }
}

fn repeats(page: &mut PageSession, o: &AnimPipeOpts, n: usize) -> Result<Vec<bool>, String> {
    let mut flags = Vec::with_capacity(n);
    for start in (0..n).step_by(1024) {
        let times: Vec<_> = (start.saturating_sub(1)..n.min(start + 1024))
            .map(|i| o.sample(i, o.fps, n))
            .collect();
        let js=format!("(()=>{{let last=null;return {times:?}.map(t=>{{let s=window.__ab.frameSignature?.(t);let same=typeof s==='string' && s===last;last=s;return same}})}})()");
        let block: Vec<bool> = serde_json::from_value(page.evaluate(&js, false)?).map_err(err)?;
        if block.len() != times.len() {
            return Err("静帧表长度错误".into());
        }
        flags.extend_from_slice(&block[usize::from(start != 0)..]);
    }
    Ok(flags)
}

// 队列按非重复帧序号轮询；为每个生产者保留独立位置，避免迟到帧堵死重排。
#[derive(Default)]
struct ReorderBuffer {
    queues: Vec<mpsc::Receiver<Result<Vec<u8>, String>>>,
}
impl ReorderBuffer {
    fn producer(&mut self) -> mpsc::SyncSender<Result<Vec<u8>, String>> {
        let (tx, rx) = mpsc::sync_channel(2);
        self.queues.push(rx);
        tx
    }

    fn write(
        self,
        frames: &[(usize, bool)],
        o: &AnimPipeOpts,
        mut stdin: impl Write,
    ) -> Result<Duration, String> {
        let mut last = Vec::new();
        let mut seq = 0;
        let mut writing = Duration::ZERO;
        for &(_, repeat) in frames {
            guard_lane(&o.cancel, "编码队列")?;
            if !repeat {
                last = self.queues[seq % self.queues.len()]
                    .recv()
                    .map_err(|_| "截图标签意外停止")??;
                seq += 1;
            }
            if last.is_empty() {
                return Err("空帧或首帧不可重复".into());
            }
            let start = Instant::now();
            stdin
                .write_all(&last)
                .map_err(|e| format!("FFmpeg 管道断开：{e}"))?;
            writing += start.elapsed();
        }
        Ok(writing)
    }
}

#[derive(Default)]
struct PipelineStats {
    instances: Vec<InstanceStats>,
    tabs: Vec<serde_json::Value>,
    pipe: Duration,
    writing: Duration,
}

fn pipe(
    tabs: &mut [Tab],
    o: &AnimPipeOpts,
    n: usize,
    frames: &[(usize, bool)],
    stdin: impl Write + Send,
) -> Result<PipelineStats, String> {
    let started = Instant::now();
    let work: Vec<_> = frames
        .iter()
        .filter_map(|&(i, repeat)| (!repeat).then_some(i))
        .collect();
    let count = tabs.len().min(work.len());
    if count == 0 {
        return Err("片段缺少首帧".into());
    }
    thread::scope(|scope| {
        let mut reorder = ReorderBuffer::default();
        let mut workers = Vec::new();
        for (index, tab) in tabs.iter_mut().take(count).enumerate() {
            let tx = reorder.producer();
            let jobs = work.iter().copied().skip(index).step_by(count);
            workers.push(scope.spawn(move || {
                let start = Instant::now();
                let mut prev = start;
                let mut gaps = Vec::new();
                let mut capture = Duration::ZERO;
                for i in jobs {
                    let result = tab.capture(o, i, n);
                    capture += prev.elapsed();
                    let failed = result.is_err();
                    if tx.send(result).is_err() || failed {
                        break;
                    }
                    gaps.push(prev.elapsed().as_secs_f64() * 1000.);
                    prev = Instant::now();
                }
                let wall_seconds = start.elapsed().as_secs_f64();
                let frames = gaps.len();
                summarize_intervals(&gaps).map(|frame_interval_ms| {
                    (
                        InstanceStats {
                            index,
                            frames,
                            wall_seconds,
                            fps: frames as f64 / wall_seconds.max(1e-6),
                            frame_interval_ms,
                        },
                        capture,
                    )
                })
            }));
        }
        let writer = scope.spawn(move || reorder.write(frames, o, stdin));
        // 先回收 Writer；提前失败时先释放全部接收端，让阻塞在 send 的生产者退出。
        let writing = writer.join().map_err(|_| "编码写入线程异常")??;
        let mut stats = PipelineStats {
            writing,
            ..Default::default()
        };
        for worker in workers {
            let (instance, capture) = worker
                .join()
                .map_err(|_| "截图线程异常")?
                .ok_or("标签未输出帧")?;
            stats.tabs.push(serde_json::json!({
                "capture":capture.as_millis(),
                "queue":Duration::from_secs_f64(instance.wall_seconds).saturating_sub(capture).as_millis()
            }));
            stats.instances.push(instance);
        }
        stats.pipe = started.elapsed();
        Ok(stats)
    })
}

// 由监控线程持有子进程。取消时即使管道写入阻塞也能终止编码器，解除反压。
pub(crate) fn process<T>(
    cmd: &mut Command,
    dir: &Path,
    o: &AnimPipeOpts,
    feed: impl FnOnce(std::process::ChildStdin) -> Result<T, String>,
) -> Result<T, String> {
    let log = dir.join("ffmpeg.log");
    let mut child = cmd
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).map_err(err)?)
        .spawn()
        .map_err(err)?;
    let stdin = child.stdin.take().ok_or("FFmpeg 管道不可用")?;
    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let wait = scope.spawn(move || -> io::Result<_> {
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                if o.cancel.as_ref().is_some_and(|c| c.is_cancelled()) || rx.try_recv().is_ok() {
                    let _ = child.kill();
                    return child.wait();
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
        let result = feed(stdin);
        if result.is_err() {
            let _ = tx.send(());
        }
        let status = wait
            .join()
            .map_err(|_| "编码器监控线程异常")?
            .map_err(err)?;
        guard_lane(&o.cancel, "编码结束")?;
        if !status.success() {
            let diagnostic = fs::read_to_string(log).unwrap_or_default();
            return Err(format!(
                "{} {}",
                result.err().unwrap_or_else(|| format!("FFmpeg {status}")),
                diagnostic.chars().take(500).collect::<String>()
            ));
        }
        result
    })
}

// 解码、色程转换只做一次。按输入帧号恢复原时间戳，最后的保持段没有下一帧，用 tpad 补足。
// 高度碎片化时限制表达式大小，回到有界队列重复写入，避免超过 Windows 命令行上限。
fn hold_filter(frames: &[(usize, bool)], fps: u32) -> Option<String> {
    let mut pts = String::new();
    let mut repeats = 0;
    let mut input = 0;
    for &(_, repeat) in frames {
        if repeat {
            repeats += 1;
        } else {
            if repeats > 0 {
                if input == 0 || pts.len() > 2048 {
                    return None;
                }
                pts.push_str(&format!("+{repeats}*gte(N\\,{input})"));
                repeats = 0;
            }
            input += 1;
        }
    }
    if input == 0 || input == frames.len() {
        return None;
    }
    let mut filter = if pts.is_empty() {
        String::new()
    } else {
        format!(",setpts=N{pts},fps={fps}")
    };
    if repeats > 0 {
        filter.push_str(&format!(",tpad=stop_mode=clone:stop={repeats}"));
    }
    Some(filter)
}

#[allow(clippy::too_many_arguments)]
fn encode(
    dir: &Path,
    tabs: &mut [Tab],
    o: &AnimPipeOpts,
    enc: EncChoice,
    threads: usize,
    draft: bool,
    frames: &[(usize, bool)],
    cuts: &[usize],
    cached: bool,
    hold: Option<&str>,
) -> Result<PipelineStats, String> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-v",
        "error",
        "-filter_threads",
        "2",
        "-threads",
        "2",
        "-f",
        "image2pipe",
        // 编码格式和帧率已确定。默认探测会先吞下约 5 秒输入，再阻塞所有标签补编码。
        "-probesize",
        "32",
        "-analyzeduration",
        "1",
        "-fpsprobesize",
        "0",
        "-c:v",
        if o.jpeg_quality.is_some() {
            "mjpeg"
        } else {
            "png"
        },
        "-framerate",
        &o.fps.to_string(),
        "-i",
        "-",
        "-c:v",
        enc.codec_name(),
    ]);
    if enc == EncChoice::X264 && o.bitrate_kbps == 0 {
        cmd.args(["-crf", "18"]);
    } else {
        cmd.args([
            "-b:v",
            &format!(
                "{}k",
                if o.bitrate_kbps == 0 {
                    8000
                } else {
                    o.bitrate_kbps
                }
            ),
        ]);
    }
    lane::push_gop_args(
        &mut cmd,
        o.gop.or(Some(o.fps)),
        o.b_frames.or(Some(0)),
        Some(o.pix_fmt.as_deref().unwrap_or("yuv420p")),
        Some(enc.codec_name()),
    );
    // 在原始色程转换后扩展常量边缘，避免按 CSS 颜色重新换算造成色带。
    let mut suffix = String::new();
    if let Some(Band { top, bottom }) = tabs[0].band {
        suffix = format!(
            ",format=yuv420p,pad=iw:{}:0:{top},fillborders=top={top}:bottom={bottom}:mode=smear",
            o.height
        );
    }
    suffix.push_str(hold.unwrap_or_default());
    lane::push_color_filter(&mut cmd, o.color_tags, &suffix);
    if enc == EncChoice::X264 {
        cmd.args([
            "-preset",
            if draft { "ultrafast" } else { "faster" },
            "-threads",
            &threads.to_string(),
        ]);
    } else {
        lane::apply_encoder_args(&mut cmd, enc, 1);
    }
    if !cuts.is_empty() {
        let force = cuts
            .iter()
            .map(|i| format!("eq(n,{i})"))
            .collect::<Vec<_>>()
            .join("+");
        let numbers = cuts
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",");
        cmd.args([
            "-flags",
            "+cgop",
            "-force_key_frames",
            &format!("expr:{force}"),
            "-f",
            "segment",
            "-segment_frames",
            &numbers,
            "-reset_timestamps",
            "1",
            "part%d.mp4",
        ]);
    } else {
        cmd.args([
            "-movflags",
            "+faststart",
            if cached { "part0.mp4" } else { "result.mp4" },
        ]);
    }
    process(&mut cmd, dir, o, |stdin| {
        pipe(tabs, o, o.frames(o.fps), frames, stdin)
    })
}

fn join(cache: &Cache, dir: &Path, o: &AnimPipeOpts) -> Result<(), String> {
    let mut list = String::new();
    let mut dirty = 0;
    for (i, s) in cache.segments.iter().enumerate() {
        if !s.hit {
            fs::rename(
                dir.join(format!("part{dirty}.mp4")),
                dir.join(format!("shot{i}.mp4")),
            )
            .map_err(err)?;
            dirty += 1;
        }
        list.push_str(&format!(
            "file shot{i}.mp4\nduration {:.9}\n",
            (s.end - s.start) as f64 / o.fps as f64
        ));
    }
    fs::write(dir.join("concat.txt"), list).map_err(err)?;
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-xerror",
        "-y",
        "-f",
        "concat",
        "-safe",
        "1",
        "-i",
        "concat.txt",
        "-c",
        "copy",
        "-movflags",
        "+faststart",
        "result.mp4",
    ]);
    process(&mut cmd, dir, o, |_| Ok(()))
}

pub fn export(
    source: &Path,
    output: &Path,
    opts: &AnimPipeOpts,
    draft: bool,
    budget: u32,
    cache: bool,
    dedup: bool,
) -> Result<serde_json::Value, String> {
    let started = Instant::now();
    let mut opts = opts.clone();
    let o = &mut opts;
    o.fps = o.fps.clamp(1, if draft { 15 } else { 60 });
    if o.width == 0 {
        o.width = vb_browser::limits::VIEWPORT_FALLBACK_PX;
    }
    if o.height == 0 {
        o.height = o.width;
    }
    let mut dsf = o.scale.clamp(1, 8) as f64;
    if draft {
        dsf = dsf
            .min(1280. / o.width.max(o.height) as f64)
            .min(720. / o.width.min(o.height) as f64);
    }
    let n = o.frames(o.fps);
    if n == 0 || n > 10_000_000 || o.wall_clock {
        return Err("确定性帧数或模式无效".into());
    }
    let (root, html) = crate::domexport::resolve_source(source)?;
    let server = StaticServer::start(&root)?;
    let url = if source.is_dir() {
        server.url_for_dir()?
    } else {
        server.url_for_file(&html)
    };
    let exe = std::env::var_os("VB_BROWSER_PATH")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(vb_browser::browser::discover_headless_shell)
        .or_else(|| vb_browser::discover_browser(None))
        .ok_or("未发现浏览器")?;
    let chain = o.encoder.resolve(&o.cancel)?;
    let launch_opts = LaunchOptions {
        gpu: o.gpu,
        webgpu: o.webgpu,
        begin_frame_control: false,
    };
    let mut procs = vec![BrowserProcess::launch_with(&exe, launch_opts)?];
    let browser = procs[0].version();
    let mut tabs = vec![Tab::open(&procs[0], &url, o, dsf)?];
    let flags = if dedup && tabs[0].clock {
        repeats(&mut tabs[0].page, o, n)?
    } else {
        vec![false; n]
    };
    let mut warnings = Vec::new();
    let mut last_error = String::new();
    for enc in chain {
        guard_lane(&o.cancel, "编码器选择")?;
        let temp = work_dir(output)?;
        let dir = temp.path();
        // 普通 headless 窗口的后台页可能永远等不到 rAF，只有独立 shell 开多标签。
        let requested = if vb_browser::browser::is_headless_shell(&exe) {
            o.workers
        } else {
            if o.workers > 1 {
                warnings.push("当前浏览器的后台页可能暂停重绘，使用单标签".into());
            }
            1
        };
        let (workers, threads) =
            crate::os_throttle::plan(budget, requested, enc != EncChoice::X264);
        let params=format!("{browser}|{dsf}|{draft}|{enc:?}|{threads}|{}|{}|{}|{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{}|{}",o.width,o.height,o.fps,o.duration_s,o.bitrate_kbps,o.gpu,o.sampling,o.jpeg_quality,o.gop,o.b_frames,o.pix_fmt,o.color_tags,o.webgpu);
        let store = if cache && dedup && tabs[0].clock && o.b_frames.unwrap_or(0) == 0 {
            Cache::load(&mut tabs[0].page, o, n, dsf, &params, dir)
        } else {
            None
        };
        let mut frames = Vec::new();
        let mut cuts = Vec::new();
        let mut hits = 0;
        if let Some(store) = &store {
            for s in &store.segments {
                if s.hit {
                    hits += 1;
                    continue;
                }
                if !frames.is_empty() {
                    cuts.push(frames.len());
                }
                frames.extend((s.start..s.end).map(|i| (i, i != s.start && flags[i])));
            }
        } else {
            frames.extend(flags.iter().copied().enumerate());
        }
        let captured = frames.iter().filter(|f| !f.1).count();
        // 先用首个标签核验缓存。只为未命中帧准备额外标签，并让它们并行等待资源就绪。
        let extra = workers.min(captured).saturating_sub(tabs.len());
        if extra != 0 {
            let peak = crate::os_throttle::peak_commit().unwrap_or_default();
            let reserve = peak.max(128_000_000) / tabs.len();
            let allowed = (0..extra)
                .take_while(|i| {
                    crate::os_throttle::can_add_tab(
                        peak.saturating_add(reserve.saturating_mul(i + 1)),
                        o.width,
                        o.height,
                        dsf,
                    )
                })
                .count();
            if allowed < extra {
                warnings.push(format!(
                    "内存水位限制，使用 {} 个标签",
                    tabs.len() + allowed
                ));
            }
            thread::scope(|scope| -> Result<(), String> {
                let pending: Vec<_> = (0..allowed)
                    .map(|_| {
                        scope.spawn(|| {
                            let proc = BrowserProcess::launch_with(&exe, launch_opts)?;
                            let tab = Tab::open(&proc, &url, o, dsf)?;
                            Ok::<_, String>((proc, tab))
                        })
                    })
                    .collect();
                for handle in pending {
                    let (proc, tab) = handle.join().map_err(|_| "初始化标签线程异常")??;
                    if tab.driver != tabs[0].driver {
                        return Err("各标签页寻址协议不一致".into());
                    }
                    procs.push(proc);
                    tabs.push(tab);
                }
                Ok(())
            })?;
        }
        let workers = workers.min(tabs.len());
        if tabs.iter().any(|t| t.band != tabs[0].band) {
            for tab in &mut tabs {
                tab.band = None;
            }
        }
        let encoded = frames.len();
        let hold = hold_filter(&frames, o.fps);
        if hold.is_some() {
            frames.retain(|&(_, repeat)| !repeat);
        }
        let setup = started.elapsed();
        let stats = if frames.is_empty() {
            PipelineStats::default()
        } else {
            match encode(
                dir,
                &mut tabs[..workers.min(captured)],
                o,
                enc,
                threads,
                draft,
                &frames,
                &cuts,
                store.is_some(),
                hold.as_deref(),
            ) {
                Ok(s) => s,
                Err(e) => {
                    guard_lane(&o.cancel, "编码失败")?;
                    if !e.contains("FFmpeg") {
                        return Err(e);
                    }
                    warnings.push(format!("{}: {e}", enc.codec_name()));
                    last_error = e;
                    continue;
                }
            }
        };
        if let Some(store) = &store {
            join(store, dir, o)?;
        }
        let missing = server.take_not_found();
        warnings.extend(
            missing
                .iter()
                .map(|s| vb_browser::staticsrv::asset_not_found_message(s)),
        );
        if let Some(store) = &store {
            if tabs
                .iter_mut()
                .any(|tab| tab.page.resource_urls() != Some(&store.resources))
            {
                warnings.push("采集期间资源清单变化，跳过缓存写入".into());
            } else if missing.is_empty() {
                if let Err(e) = store.save(dir) {
                    warnings.push(format!("缓存写入失败：{e}"));
                }
            }
        }
        let coverage = crate::anim::AnimCoverage::from_keyframes(
            &crate::anim::parse_keyframes(&lane::style_blocks_of_html(&html)),
            "browser",
        );
        for w in &warnings {
            eprintln!("{}", serde_json::json!({"domwarn":w}));
        }
        let instances: serde_json::Value =
            serde_json::from_str(&InstanceStats::array_json(&stats.instances)).map_err(err)?;
        let mut report = serde_json::json!({
            "timing_ms":{"setup":setup.as_millis(),"pipe":stats.pipe.as_millis(),
                "write":stats.writing.as_millis(),"tabs":stats.tabs,
                "other":started.elapsed().saturating_sub(setup + stats.pipe).as_millis()},
            "ok":true, "format":"MP4", "path":output.to_string_lossy(),
            "width":o.width, "height":o.height, "scale":dsf, "fps":o.fps, "frames":n,
            "engine":"browser-anim", "profile":if draft{"draft"}else{"final"},
            "browser":browser, "encoder":enc.codec_name(), "gpu":o.gpu, "webgpu":o.webgpu,
            "rate_control":if enc == EncChoice::X264 && o.bitrate_kbps == 0 {"crf18"} else {"bitrate"},
            "warnings":warnings.len(), "degraded":!missing.is_empty(), "degraded_artboard":false, "transparent":false,
            "anim_coverage":coverage.map(|c|c.to_json()), "instances":instances,
            "captured":captured, "pipe_frames":frames.len(), "reused":encoded-captured,
            "peak_job_commit":crate::os_throttle::peak_commit(),
            "capture_rect":tabs[0].band.map(|b| b.rect(o)),
            "cache_hits":hits, "segments":store.as_ref().map_or(0,|v|v.segments.len()), "tabs":tabs.len()
        });
        report["bytes"] = publish(&dir.join("result.mp4"), output, o)?.into();
        return Ok(report);
    }
    Err(last_error)
}
