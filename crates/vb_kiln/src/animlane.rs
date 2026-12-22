//! 车道 B 动画逐帧(MP4 流水线版;WPI 理论 + 确定性渲染方法论)。
//!
//! ## 两条采样路线
//!
//! - **确定性寻址(默认)**:加载后 `document.getAnimations()` 全部
//!   `pause()`,逐帧设 `currentTime = t*1000` —— 任意时刻画面是时间的
//!   纯函数(SEEK(t)),帧与帧零状态依赖。收益:① 输出帧严格落在
//!   1/fps 网格上,无墙钟重采样的跳帧/复制帧;② 时间段可独立渲染,
//!   分段并行成为可能。仅覆盖 CSS/WAAPI 动画(本产品动画模型即
//!   CSS @keyframes,ADR-0043);JS rAF 驱动的动画不适用,可用
//!   `--wall` 回退。
//! - **墙钟实时采样(`--wall`)**:旧行为,浏览器实时播放、按节奏截屏、
//!   墙钟重采样。截屏慢于帧间隔时输出时间与真实播放一致,但帧序不
//!   落网格,且单帧耗时直接拖慢全程。
//!
//! ## MP4 流水线(内存 O(1))
//!
//! 旧实现把全部帧解成 RGBA 驻留内存(1080p 一帧 8.3MB,3 分钟 60fps
//! ≈ 90GB,靠页面交换硬扛)再整体落盘 PNG。现改为:CDP 截图字节
//! (PNG 无损 / JPEG 直出)**不经解码**直接写 ffmpeg stdin
//! (`-f image2pipe`),ffmpeg 边收边编,每段产出独立 mp4,最后 concat
//! 无缝拼接(`-c copy`,零重编码)。
//!
//! ## 分段并行
//!
//! 确定性寻址下任意时间段独立渲染 → 总帧数均分 W 段,W 个 headless
//! 实例各自渲染编码自己的段。W 默认自动(CPU/2,上限 4;每实例
//! 常驻 1–3GB,内存是第一瓶颈),`--workers` 显式覆盖。
//!
//! ## GPU 光栅化
//!
//! `--gpu` / `VB_GPU=1` 时浏览器走 ANGLE→D3D11(NVIDIA/AMD/Intel 通用),
//! 光栅与合成落在显卡;默认软件光栅保持跨机逐像素可复现(ADR-0022),
//! GPU 路径与软件路径存在固定 AA 微差(MAD ≈ 1/255,肉眼无别,同路径
//! 自身可复现)。

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::cancel::{guard_lane, lane_cancelled, CancelToken};
use crate::context::{ExportContext, Frame};
use crate::error::KilnWarning;
use crate::report::{summarize_intervals, FrameIntervalStats, InstanceStats};
use crate::writer::Format;
use vb_render::encode::DrawList;

pub struct AnimLaneResult {
    pub bytes: Vec<u8>,
    pub frames: usize,
    pub browser: String,
    /// 实际用于段编码的 H.264 编码器(nvenc/amf/qsv/libx264)。
    pub encoder_used: Option<String>,
    pub warnings: Vec<String>,
    /// 动画覆盖矩阵(VB-3):浏览器车道全量播放,`animated` = 源中声明的
    /// 全部关键帧属性;无动画声明时为 None。
    pub anim_coverage: Option<crate::anim::AnimCoverage>,
    /// 逐实例帧间隔统计(硬骨头 #18;截图车道每 headless 实例一条,
    /// GIF 内存车道恒 index 0,WebCodecs 车道为空——帧循环在页内,
    /// Rust 侧无逐帧边界可采样)。kiln-cli 并入结果 JSON `instances`。
    pub instances: Vec<InstanceStats>,
    /// 真实最终产物尺寸(解码帧口径;None = 由调用方按请求/画板回填)。
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// 真实最终产物是否含透明通道(None = 未知)。
    pub transparent: Option<bool>,
}

/// 动画导出选项(MP4 流水线;GIF 走内存路径忽略其中大部分)。
#[derive(Debug, Clone)]
pub struct AnimPipeOpts {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub duration_s: f64,
    pub scale: u32,
    pub bitrate_kbps: u32,
    /// 并行分段数;0 = 自动(CPU/2,上限 4)。1 = 串行。
    pub workers: u32,
    /// GPU 光栅化(`--gpu` / `VB_GPU=1`)。
    pub gpu: bool,
    /// 显式启用 WebGPU/Dawn(仅可信本地网页,需要可用 GPU adapter)。
    pub webgpu: bool,
    /// 中间帧格式:None = PNG(CDP 直出,无损管道);
    /// Some(q) = JPEG(q 为质量 1-100,预览提速档,4:2:0 色度损失)。
    pub jpeg_quality: Option<u8>,
    /// H.264 编码器选择。
    pub encoder: EncChoice,
    /// true = 墙钟实时采样(旧行为);false = 确定性寻址(默认)。
    pub wall_clock: bool,
    /// JS 驱动函数名(如 "SEEK"):页面自带确定性时间轴时的逐帧入口
    /// (`SEEK(t)` 把整片画成一帧,是确定性渲染工作流的约定接口)。
    /// None = 自动探测 window.SEEK / window.seek;显式指定优先。
    pub seek_fn: Option<String>,
    /// 保留旧调用方字段；MP4 失败不再隐式写出 GIF。
    pub gif_fallback_loops: u16,
    pub sampling: Option<Sampling>,
    pub ready_budget: Option<Duration>,
    /// 协作式取消令牌(硬骨头 #6;None = 不可取消)。检查点:截图车道
    /// 每帧边界 + worker 拉起/门控/聚合边界 + concat 运行期;GIF 内存
    /// 车道每帧边界;WebCodecs 车道每批(60 帧)边界。命中即停止并
    /// 清扫临时/分段文件,返回「导出已取消」标记错误。
    pub cancel: Option<CancelToken>,
    /// GOP 长度(关键帧间隔帧数,UP-4b)。`None` = 不下发,落编码器默认
    /// (libx264 ≈250、nvenc/amf/qsv 各不相同)。给值会同时下发 `-g` 与
    /// `-forced-idr 1`（libx264），使强制的镜头切点独立可解码。
    /// 影响:seek 精度、多段 `-c copy` 拼接的兼容性(段间 GOP 不一致会
    /// 出拼接/解码问题,故多段车道应显式给值)。
    pub gop: Option<u32>,
    /// B 帧数(UP-4b)。`None` = 不下发,落编码器默认(libx264 = 3)。
    /// B 帧会让流开头的 DTS 变负,部分播放器/硬件解码器**首帧黑**(音频先响、
    /// 画面不动)。要规避首帧黑就显式给 `Some(0)`。
    pub b_frames: Option<u32>,
    /// 像素格式(UP-4b)。`None` = `yuv420p`(唯一被实机验证的档位)。
    /// 填 `yuv444p`/`yuv422p` 会显著增大体积且部分播放器不支持。
    pub pix_fmt: Option<String>,
    /// 是否写 bt709 色彩标签(`-colorspace`/`-color_primaries`/`-color_trc`/
    /// `-color_range` + `h264_metadata` BSF)。默认 true。关掉可避免
    /// 部分播放器二次改色,但色彩空间信息就丢了。
    pub color_tags: bool,
    /// 用户请求透明背景(PNG/GIF;GIF 内存车道会白底展平并告警)。
    pub transparent: bool,
}

impl Default for AnimPipeOpts {
    fn default() -> Self {
        AnimPipeOpts {
            width: 0,
            height: 0,
            fps: 25,
            duration_s: 2.0,
            scale: 1,
            bitrate_kbps: 8000,
            workers: 0,
            gif_fallback_loops: 0,
            jpeg_quality: None,
            encoder: EncChoice::Auto,
            // 动画车道默认 GPU 光栅:逐帧导出没有跨机逐像素复现的诉求,
            // 而"CPU 99% / GPU 7%"的实测(下游 9070 GRE)说明软件光栅把
            // 渲染器全压在 CPU 上。AA 微差 MAD ≈ 1/255(与 Playwright
            // 实测一致);要旧口径用 --no-gpu。
            gpu: true,
            webgpu: false,
            wall_clock: false,
            seek_fn: None,
            sampling: None,
            ready_budget: None,
            cancel: None,
            gop: None,
            b_frames: None,
            pix_fmt: None,
            color_tags: true,
            transparent: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sampling {
    Loop,
    Hold,
}

impl AnimPipeOpts {
    pub(crate) fn frames(&self, fps: u32) -> usize {
        match self.sampling {
            None => (fps as f32 * (self.duration_s as f32).max(0.1))
                .ceil()
                .max(1.0) as usize,
            Some(_) => {
                // 直接比较秒域的半帧分界，与 Python 一致，不给临界值加容差。
                let rate = f64::from(fps);
                let whole = (rate * self.duration_s).floor();
                let round_up = self.duration_s >= (whole + 0.5) / rate;
                (whole as usize)
                    .saturating_add(usize::from(round_up))
                    .max(1)
            }
        }
    }

    pub(crate) fn sample(&self, i: usize, fps: u32, n: usize) -> f64 {
        match self.sampling {
            None => frame_time_ms(i, fps, n, self.duration_s as f32) as f64 / 1000.0,
            Some(Sampling::Hold) if i + 1 == n && n > 1 => self.duration_s,
            Some(_) => i as f64 / fps as f64,
        }
    }

    pub(crate) fn init(&self, page: &mut vb_browser::page::PageSession) -> Result<(), String> {
        if !self.wall_clock {
            page.add_init_script("window.__seekRender = true; window.__recording = true;")?;
        }
        Ok(())
    }

    pub(crate) fn ready(&self, page: &mut vb_browser::page::PageSession) -> Result<(), String> {
        let start = std::time::Instant::now();
        let budget = self.ready_budget.unwrap_or(Duration::from_secs(15));
        loop {
            if self.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                return Err(lane_cancelled("READY"));
            }
            let ready = page.evaluate("window.READY !== false && (!document.fonts || document.fonts.status === 'loaded') && Array.from(document.images).every(im=>im.complete)", false)?;
            if ready.as_bool() == Some(true) {
                return Ok(());
            }
            if start.elapsed() >= budget {
                return Err("READY/字体/图片准备超时".into());
            }
            page.sleep(20);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Driver {
    /// 页面自带 JS 确定性时间轴:逐帧调 `fn(t)`(秒)。
    JsSeek(String),
    /// CSS/WAAPI 动画:pause 后逐帧 currentTime 定位(计数仅供参考)。
    CssAnims(u32),
    /// 页面无任何可寻址内容:回退墙钟节奏(输出可能为静止画面)。
    WallFallback,
}

pub(crate) fn detect_driver(
    page: &mut vb_browser::page::PageSession,
    seek_fn: &Option<String>,
) -> Result<Driver, String> {
    let names = match seek_fn.as_deref() {
        Some(f) => vec![f],
        None => vec!["SEEK", "__SEEK__", "seek", "VB_SEEK", "__ab.seek", "render"],
    };
    for name in names {
        if !name.split('.').all(|p| {
            !p.is_empty()
                && !matches!(p, "constructor" | "prototype" | "__proto__")
                && p.bytes().enumerate().all(|(i, c)| {
                    c.is_ascii_alphabetic()
                        || c == b'_'
                        || c == b'$'
                        || (i > 0 && c.is_ascii_digit())
                })
        }) {
            return Err("seek 函数名无效".into());
        }
        let expr = name.replace('.', "?.");
        let contract = if seek_fn.is_none() && name == "render" {
            " && Number.isFinite(window.DUR) && window.DUR > 0"
        } else {
            ""
        };
        if page
            .evaluate(
                &format!("typeof window.{expr} === 'function'{contract}"),
                false,
            )?
            .as_bool()
            == Some(true)
        {
            return Ok(Driver::JsSeek(name.into()));
        }
    }
    if seek_fn.is_none() {
        let count = page
            .evaluate("document.getAnimations().length", false)?
            .as_u64()
            .unwrap_or(0);
        if count > 0 {
            return Ok(Driver::CssAnims(count as u32));
        }
    }
    Err("找不到确定性 seek 驱动；实时录制请显式选择 --wall".into())
}

/// 逐帧驱动:JS SEEK 同步绘制;CSS 动画 currentTime 定位;墙钟不动作。
/// seek 后等一次 repaint(双 rAF,250ms 兜底)再返回 —— SEEK 只改状态
/// 而绘制发生在下一渲染帧的页面(异步字体/位图/rAF 绘制)也能截到
/// 正确画面;同步绘制的页面只多花一次 rAF 往返。
pub(crate) fn drive_frame(
    page: &mut vb_browser::page::PageSession,
    driver: &Driver,
    frame: usize,
    fps: u32,
    n_frames: usize,
    opts: &AnimPipeOpts,
    need_repaint: bool,
) -> Result<(), String> {
    let timing = std::env::var("VB_ANIM_TIMING").is_ok();
    let t0 = std::time::Instant::now();
    let t = opts.sample(frame, fps, n_frames);
    let t_ms = t * 1000.0;
    match driver {
        Driver::JsSeek(name) => {
            // 与 Playwright 侧同一约定:`t => window.SEEK(t)`(SEEK 是纯函数)
            page.evaluate(&format!("(async()=>{{await window.{name}({t})}})()"), true)
                .map_err(|e| format!("seek {name} 帧 {frame}: {e}"))?;
        }
        Driver::CssAnims(_) => {
            let js = format!("window.__vbAnims.forEach(a=>{{a.pause(); a.currentTime={t_ms}}})");
            page.evaluate(&js, false)
                .map_err(|e| format!("CSS seek 帧 {frame}: {e}"))?;
        }
        Driver::WallFallback => return Ok(()),
    }
    // 等一次 repaint —— **captureScreenshot 路径必须等**。
    //
    // UP-3 的第三处根因:这个等待原先挂在 `VB_NO_BEGINFRAME` 环境变量上,
    // 于是「不启用 beginFrame」时**恰好不执行** —— 而不启用 beginFrame 正是
    // 现代 Chromium(Edge 154 等已移除 `HeadlessExperimental.beginFrame`)的
    // **唯一**可行路径。结果:状态(`currentTime`)改完了,截图却发生在浏览器
    // 把它提交成新表面之前 → 每帧都拿到上一帧 → GIF 40 帧全停在 from 色,
    // 而 MP4 车道因为历史上恰好带 beginFrame 反而正确 —— 差异不在车道,
    // 在这个等待是否被触发。
    //
    // beginFrame 路径不需要:它本身就是"CDP 显式产一帧",已含提交。
    // 页面无 rAF 流时 setTimeout(250) 兜底,不挂死。
    if need_repaint {
        let wait_js = "() => new Promise(res => { let n = 0;                     const tick = () => { if (++n >= 2) return res(true); requestAnimationFrame(tick); };                     requestAnimationFrame(tick);                     setTimeout(() => res(false), 250); })";
        if page.evaluate(&format!("({wait_js})()"), true)?.as_bool() != Some(true) {
            return Err(format!("帧 {frame} 重绘超时"));
        }
    }
    if timing {
        eprintln!("[timing] frame {frame}: drive+repaint {:?}", t0.elapsed());
    }
    Ok(())
}

/// 帧 `i` 的采样时刻(ms)。
///
/// **UP-3 的第二处根因**:网格 `i/fps` 的最大值是 `(n-1)/fps`,**恒小于片长**。
/// 于是「动画时长 == 片长」的 `forwards` 动画 —— 也就是卡点硬切最常见的写法
/// (`animation: jump 2s steps(1,end) forwards` 配 `--duration 2`) —— 终值态
/// **一次都采不到**,`steps()` 下就是全片停在 from 色。
///
/// 末帧单独落到片长终点,中间帧仍按均匀网格:不动既有时序,只补上缺失的终点。
/// 注意时长会有**一帧**的重量(末帧多停留 `1/fps`),对 GIF/MP4 的总时长影响
/// 在 1 帧以内(末帧 delay 本来就是 1/fps),可接受。
pub fn frame_time_ms(frame: usize, fps: u32, n_frames: usize, duration_s: f32) -> u64 {
    if n_frames > 0 && frame + 1 == n_frames {
        return (duration_s.max(0.0) * 1000.0).round() as u64;
    }
    (frame as f64 * 1_000.0 / fps as f64).round() as u64
}

/// 逐帧产帧(UP-3 修复的核心)。
///
/// 此前 **GIF 车道恒走 `Page.captureScreenshot`**,而浏览器**无条件**带
/// `--enable-begin-frame-control`(`browser.rs:244`):合成器被 BeginFrame 门控,
/// 不发 BeginFrame 就不会产生新表面,`captureScreenshot` 拿到的永远是
/// 「最后一次已提交表面」—— 首帧。这正是 `steps()` 硬跳变 40 帧全停在
/// from 色的原因:**时刻算对了**(frame 20 恰好 2000ms = 动画终点),
/// 但画面根本没更新。MP4 车道一直是对的,因为它走
/// `HeadlessExperimental.beginFrame` 显式产帧。
///
/// 这里把 GIF 车道对齐到**同一条已被实证正确的路径**:beginFrame 优先,
/// 不可用时回退 captureScreenshot 并**显式等一次 repaint**(状态改完到
/// 绘制提交之间隔着一个渲染帧,不等就会截到上一帧 —— 这正是 beginFrame
/// 替我们做掉的事)。`bf_broken` 缓存"beginFrame 不可用"这一结论,
/// 此前每帧重试一次必然失败的调用再退回,等于每帧多付一次死往返。
/// 逐帧截屏(**MP4 分段车道与 GIF 内存车道共用的唯一实现**)。
///
/// UP-3 修复过程中的一条教训:最初给 GIF 车道**另写**了一份截屏逻辑
/// (多一个 rAF 等待、多一个 `--disable-features=CalculateNativeWinOcclusion`
/// 启动 flag、没用 `screenshot_fast_png`),结果 MP4 车道正常而 GIF 车道
/// **帧 0 就 `Page.captureScreenshot 等待响应超时`**。根因不是 beginFrame,
/// 而是那份实现里回退路径上的**额外 rAF 等待**把 CDP 等待拖死
/// (`page.evaluate(js, true)` 等 promise,在被 BeginFrame 门控的渲染器上
/// 迟迟不返回)。所以这里把 MP4 车道**已验证**的序列原样提取成共享函数,
/// 两条车道都走它 —— 一份实现、不会分叉,GIF 自动继承 MP4 实测正确的细节:
///
/// 1. `beginFrame` 显式产帧(CDP 主动出帧,空闲页面不再等合成器调度);
///    不带 `clip`(clip 会强制重光栅化裁剪区,实测每帧 +150ms 以上)。
/// 2. beginFrame 失败 → **缓存结论**(`bf_broken`)。此前每帧都重试一次必然
///    失败的调用再退回,等于每帧多付一次死往返。
/// 3. PNG 走 `screenshot_fast_png()`(`optimizeForSpeed`,Chrome 125+),
///    无 JPEG 的 4:2:0 色度损失 —— 文字密集页交付的正解;失败再退普通截图。
///
/// `bf_broken` 由调用方持有并在同一实例的各帧间共享(不是每帧重置)。
fn capture_anim_frame_png(
    page: &mut vb_browser::page::PageSession,
    bf_broken: &std::cell::Cell<bool>,
    shot_format: &str,
    shot_quality: Option<u8>,
    frame_idx: usize,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>, String> {
    let err_ctx = |e: String| format!("逐帧截屏失败(帧 {frame_idx}):{e}");
    if !bf_broken.get() {
        match page.begin_frame_screenshot(shot_format, shot_quality) {
            Ok(b) => return Ok(b),
            Err(e) => {
                bf_broken.set(true);
                // 每实例只报一次,否则会刷出 N 条同因告警
                if warnings.is_empty() {
                    warnings.push(format!("beginFrame 不可用,退回 captureScreenshot: {e}"));
                }
            }
        }
    }
    if shot_format == "png" {
        page.screenshot_fast_png()
            .or_else(|_| page.screenshot(shot_format, shot_quality, None, false, false))
            .map_err(err_ctx)
    } else {
        page.screenshot(shot_format, shot_quality, None, false, false)
            .map_err(err_ctx)
    }
}

/// CSS 动画路线的一次性准备:全部 pause + 缓存清单;无动画返回 0。
pub(crate) fn pause_all_animations(page: &mut vb_browser::page::PageSession) -> i64 {
    let pause_js = "(() => { const anims = document.getAnimations({subtree:true});         anims.forEach(a => { try { a.pause(); } catch (e) {} });         window.__vbAnims = anims; return anims.length; })()";
    page.evaluate(pause_js, false)
        .ok()
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
}

/// H.264 编码器:Auto 依次探测 nvenc(N 卡)/ amf(A 卡)/ qsv(Intel),
/// 都缺则 libx264(CPU)。硬件编码把 x264 的编码耗时一并卸到显卡。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncChoice {
    Auto,
    X264,
    Nvenc,
    Amf,
    Qsv,
}

impl EncChoice {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "auto" => EncChoice::Auto,
            "x264" | "cpu" | "libx264" => EncChoice::X264,
            "nvenc" | "nvidia" => EncChoice::Nvenc,
            "amf" | "amd" => EncChoice::Amf,
            "qsv" | "intel" => EncChoice::Qsv,
            _ => return None,
        })
    }

    pub fn codec_name(self) -> &'static str {
        match self {
            EncChoice::X264 => "libx264",
            EncChoice::Nvenc => "h264_nvenc",
            EncChoice::Amf => "h264_amf",
            EncChoice::Qsv => "h264_qsv",
            EncChoice::Auto => "libx264",
        }
    }

    /// Auto → 运行时探针出**全部可用**编码器,按 nvenc→amf→qsv→x264 排成
    /// 候选表(编译进来 ≠ 有硬件;探针 = 编 2 帧测试片)。渲染段首选失败
    /// 时沿表回退 —— 消费级 N 卡有并发编码会话数上限(老卡 1–3 个),
    /// 多分段并行时硬件编码器可能个别段开不出会话,须能落到 x264。
    /// 显式选择也探针,不可用即 Err —— 宁可失败得清楚,不许半路炸掉
    /// 已跑了几分钟的渲染。
    pub(crate) fn resolve(self, cancel: &Option<CancelToken>) -> Result<Vec<Self>, String> {
        let caps = ffmpeg_caps_with_cancel(cancel)?;
        let usable = |c: EncChoice| -> Result<bool, String> {
            let compiled = match c {
                EncChoice::Nvenc => caps.h264_nvenc,
                EncChoice::Amf => caps.h264_amf,
                EncChoice::Qsv => caps.h264_qsv,
                EncChoice::X264 => caps.libx264,
                EncChoice::Auto => false,
            };
            guard_lane(cancel, "encoder probe")?;
            if compiled {
                probe_encoder(c.codec_name(), cancel)
            } else {
                Ok(false)
            }
        };
        match self {
            EncChoice::Auto => {
                let all = [
                    EncChoice::Nvenc,
                    EncChoice::Amf,
                    EncChoice::Qsv,
                    EncChoice::X264,
                ];
                let mut cands = Vec::new();
                for c in all {
                    if usable(c)? {
                        cands.push(c);
                    }
                }
                if cands.is_empty() {
                    return Err("无可用的 H.264 编码器(ffmpeg 缺 libx264 且硬件编码器均不可用);请安装完整版 ffmpeg 或用 --encoder 显式指定".into());
                }
                Ok(cands)
            }
            c => {
                if usable(c)? {
                    Ok(vec![c])
                } else {
                    Err(format!(
                        "编码器 {} 在本机不可用(ffmpeg 未编译或硬件缺失);--encoder auto 可自动回退",
                        c.codec_name()
                    ))
                }
            }
        }
    }
}

// Drain the capability listing concurrently; discard probe output and all stderr so
// a full pipe cannot prevent the child from exiting. Cancellation kills/reaps the
// direct child; a descendant holding stdout may outlive the detached reader.
pub(crate) fn run_probe(
    cmd: &mut Command,
    cancel: &Option<CancelToken>,
    capture_stdout: bool,
) -> Result<Option<(std::process::ExitStatus, Vec<u8>)>, String> {
    guard_lane(cancel, "ffmpeg encoder probe")?;
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    cmd.stdout(if capture_stdout {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => {
            guard_lane(cancel, "ffmpeg encoder probe")?;
            return Ok(None);
        }
    };
    let receiver = child.stdout.take().map(|mut stdout| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = stdout.read_to_end(&mut bytes).map(|_| bytes);
            let _ = tx.send(result);
        });
        rx
    });
    let mut status = None;
    let mut output = if capture_stdout {
        None
    } else {
        Some(Vec::new())
    };
    loop {
        if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(lane_cancelled("ffmpeg encoder probe"));
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(s) => status = s,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(None);
                }
            }
        }
        if output.is_none() {
            if let Some(rx) = &receiver {
                match rx.try_recv() {
                    Ok(Ok(bytes)) => output = Some(bytes),
                    Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Ok(None);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
            }
        }
        if let Some(s) = status {
            if let Some(bytes) = output.take() {
                return Ok(Some((s, bytes)));
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 编码器**运行时可用**探针:编 2 帧测试片实测(lavfi 黑帧 → null muxer)。
fn probe_encoder(codec: &str, cancel: &Option<CancelToken>) -> Result<bool, String> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:r=25:d=0.08",
        "-frames:v",
        "2",
        "-c:v",
        codec,
        "-f",
        "null",
        "-",
    ]);
    Ok(run_probe(&mut cmd, cancel, false)?.is_some_and(|(status, _)| status.success()))
}

/// 可用编码器候选链(编译探测 + 运行时探针;Auto 语义)。供 frames.rs 的
/// native MP4 路径复用 —— 此前该路径硬编码 libx264,裁剪版 ffmpeg(剪映等
/// 常见发行)上 MP4 直接报废。
pub fn usable_encoder_chain() -> Vec<EncChoice> {
    EncChoice::Auto.resolve(&None).unwrap_or_default()
}

pub(crate) fn usable_encoder_chain_with_cancel(
    cancel: &Option<CancelToken>,
) -> Result<Vec<EncChoice>, String> {
    match EncChoice::Auto.resolve(cancel) {
        Err(e) if crate::cancel::is_lane_cancelled(&e) => Err(e),
        result => Ok(result.unwrap_or_default()),
    }
}

/// 输出色彩口径:NLE/拼接安全(下游实测反馈 #3)。
/// 源是 RGB(全程 0-255),swscale 显式压到 limited(MPEG)色程并打全
/// bt709 标记 —— 此前输出 yuvj420p + color_range=pc + transfer/primaries
/// unknown,与电视范围素材(典型 YMIN/YMAX≈16/235)拼接或进 NLE 会
/// 电平不匹配。
/// 输出色彩口径:`enabled=false` 时不下发任何色彩标签(UP-4b:`--no-color-tags`)。
///
/// 拆出 `enabled` 是为了**一条命令同时覆盖两种情况** —— 关掉不是"写 unknown"
/// 而是"不写":显式给 `-colorspace unknown` 会让部分播放器按未标记处理,与不写
/// 不等价。只保留 `scale` 的色程压缩(那是像素级必需,与标签无关)。
pub(crate) fn push_color_args_with(cmd: &mut Command, enabled: bool) {
    // 色程压缩始终要:源是 RGB 全程 0-255,不压到 limited 会与电视范围素材
    // 拼接时电平不匹配(与标签无关,是像素值本身)。
    push_color_filter(cmd, enabled, "");
}

pub(crate) fn push_color_filter(cmd: &mut Command, enabled: bool, suffix: &str) {
    cmd.arg("-vf").arg(format!(
        "scale=in_range=full:out_range=mpeg:out_color_matrix=bt709{suffix}"
    ));
    if !enabled {
        return;
    }
    cmd.arg("-color_range")
        .arg("tv")
        .arg("-colorspace")
        .arg("bt709")
        .arg("-color_primaries")
        .arg("bt709")
        .arg("-color_trc")
        .arg("bt709");
    // VUI 兜底:硬件编码器(nvenc/amf/qsv)不一定回填 transfer/primaries
    // (下游实测 color_space=bt709 但 transfer/primaries=unknown)。bsf 直接
    // 改写 H.264 SPS 的 VUI,与编码器无关。1 = BT.709(数值见 ITU-T H.264 表 E-1)
    cmd.arg("-bsf:v")
        .arg("h264_metadata=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1");
}

/// GOP / B 帧 / 像素格式(UP-4b)。三个都只在 `Some` 时下发 —— 不下发才是
/// 「落编码器默认」的诚实表达;硬塞默认值会改变现有成片的字节流。
///
/// `-g` 设定 GOP 上限。镜头分界由 `-force_key_frames` 指定；libx264 需要
/// FFmpeg 层的 `-forced-idr 1` 才能以独立 IDR 开始，不能把它传给 x264 的参数解析器。
pub(crate) fn push_gop_args(
    cmd: &mut Command,
    gop: Option<u32>,
    b_frames: Option<u32>,
    pix_fmt: Option<&str>,
    codec: Option<&str>,
) {
    let x264 = codec.is_some_and(|c| c == "libx264");
    if let Some(g) = gop.filter(|g| *g > 0) {
        cmd.arg("-g").arg(g.to_string());
        if x264 {
            cmd.args(["-forced-idr", "1"]);
        }
    }
    if let Some(bf) = b_frames {
        // 0 也必须下发:「关 B 帧」正是要显式表达的意思
        cmd.arg("-bf").arg(bf.to_string());
    }
    if let Some(p) = pix_fmt.filter(|p| !p.is_empty()) {
        cmd.arg("-pix_fmt").arg(p);
    }
}

/// 给 ffmpeg 命令挂编码器参数(与 render_segment 同一份口径)。
pub(crate) fn apply_encoder_args(cmd: &mut Command, enc: EncChoice, workers: usize) {
    match enc {
        EncChoice::X264 => {
            let cores = std::thread::available_parallelism()
                .map(|c| c.get())
                .unwrap_or(4);
            cmd.arg("-preset")
                .arg("faster")
                .arg("-threads")
                .arg((cores / workers.max(1)).clamp(1, 16).to_string());
        }
        EncChoice::Nvenc => {
            cmd.arg("-preset").arg("p4");
        }
        EncChoice::Amf => {
            cmd.arg("-quality").arg("balanced");
        }
        EncChoice::Qsv => {
            cmd.arg("-preset").arg("medium");
        }
        EncChoice::Auto => {}
    }
}

/// ffmpeg 能力探测(编码器清单;一次探测,全程复用)。
#[derive(Debug, Default, Clone, Copy)]
pub struct FfmpegCaps {
    pub h264_nvenc: bool,
    pub h264_amf: bool,
    pub h264_qsv: bool,
    pub libx264: bool,
}

pub fn ffmpeg_caps() -> FfmpegCaps {
    ffmpeg_caps_with_cancel(&None).unwrap_or_default()
}

fn ffmpeg_caps_with_cancel(cancel: &Option<CancelToken>) -> Result<FfmpegCaps, String> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-encoders"]);
    let list = run_probe(&mut cmd, cancel, true)?
        .map(|(_, stdout)| String::from_utf8_lossy(&stdout).to_string())
        .unwrap_or_default();
    Ok(FfmpegCaps {
        h264_nvenc: list.contains("h264_nvenc"),
        h264_amf: list.contains("h264_amf"),
        h264_qsv: list.contains("h264_qsv"),
        libx264: list.contains("libx264"),
    })
}

/// 从 HTML 源提取 `<style>` 块内容(anim_coverage 判定用;不入 Document,
/// 只读文本,与浏览器实际播放的声明同源——内联 style 块)。
pub(crate) fn style_blocks_of_html(html: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(text) = std::fs::read_to_string(html) else {
        return out;
    };
    let mut rest = text.as_str();
    while let Some(start) = rest.find("<style") {
        let Some(open_rel) = rest[start..].find('>') else {
            break;
        };
        let after = start + open_rel + 1;
        let Some(close) = rest[after..].find("</style>") else {
            break;
        };
        out.push(rest[after..after + close].to_string());
        rest = &rest[after + close + "</style>".len()..];
    }
    out
}

/// 动画导出入口:GIF 走内存路径(调色板需全帧统计),MP4 走流式并行管道。
#[allow(clippy::too_many_arguments)]
pub fn export_anim(
    source: &Path,
    format: Format,
    width: u32,
    height: u32,
    fps: u32,
    duration_s: f32,
    scale: u32,
    bitrate_kbps: u32,
    gif_loops: u16,
) -> Result<AnimLaneResult, String> {
    let opts = AnimPipeOpts {
        width,
        height,
        fps,
        duration_s: f64::from(duration_s),
        scale,
        bitrate_kbps,
        gif_fallback_loops: gif_loops,
        ..AnimPipeOpts::default()
    };
    match format {
        Format::Mp4 => export_anim_pipe(source, &opts),
        _ => export_anim_inmemory(source, format, gif_loops, &opts),
    }
}

/// 完整选项版入口(kiln-cli `--workers/--gpu/--img/--encoder/--wall`)。
pub fn export_anim_pipe(source: &Path, opts: &AnimPipeOpts) -> Result<AnimLaneResult, String> {
    export_pipe_inner(source, opts, None)
}

/// 文件调用者直接发布同卷成片；旧库入口仍可获取完整字节。
pub fn export_anim_file(
    source: &Path,
    opts: &AnimPipeOpts,
    dest: &Path,
) -> Result<AnimLaneResult, String> {
    export_pipe_inner(source, opts, Some(dest))
}

fn export_pipe_inner(
    source: &Path,
    opts: &AnimPipeOpts,
    dest: Option<&Path>,
) -> Result<AnimLaneResult, String> {
    guard_lane(&opts.cancel, "动画流水线入口")?;
    let t_start = std::time::Instant::now();
    let (mount_dir, html_path) = crate::domexport::resolve_source(source)?;
    let srv = vb_browser::staticsrv::StaticServer::start(&mount_dir)?;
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
        .ok_or("未发现系统浏览器(Edge/Chrome);动画浏览器路线不可用")?;

    let fps = opts.fps.clamp(1, 60);
    let n = opts.frames(fps);
    let vw = if opts.width > 0 {
        opts.width
    } else {
        vb_browser::limits::VIEWPORT_FALLBACK_PX
    };
    let vh = if opts.height > 0 { opts.height } else { vw };
    let dsf = opts.scale.clamp(1, 8);

    if !crate::frames::ffmpeg_available_with_cancel(opts.cancel.as_ref())
        .map_err(|_| lane_cancelled("ffmpeg availability"))?
    {
        return Err("ffmpeg 不可用，无法导出 MP4；如需 GIF 请明确选择 GIF 格式".into());
    }
    let enc_cands = opts.encoder.resolve(&opts.cancel)?;
    let mut warnings: Vec<String> = Vec::new();
    let chain: Vec<String> = enc_cands
        .iter()
        .map(|c| {
            let tag = if *c == EncChoice::X264 {
                "CPU"
            } else {
                "硬件"
            };
            format!("{}({})", c.codec_name(), tag)
        })
        .collect();
    warnings.push(format!("编码器候选:{}", chain.join(" → ")));
    if let Some(q) = opts.jpeg_quality {
        warnings.push(format!(
            "中间帧 JPEG(q={q},4:2:0 色度损失;交付建议 --img png)"
        ));
    }

    // 实时录制无法回跳；每段从零开始会重复播放片头。
    let workers = if opts.wall_clock {
        1
    } else {
        opts.workers.clamp(1, 16) as usize
    }
    .min(n);
    warnings.push(format!(
        "分段并行:{workers} 实例 × {} 帧(确定性={}, GPU={};默认 1,并发经 --workers 显式开启)",
        n.div_ceil(workers),
        if opts.wall_clock { "关" } else { "开" },
        if opts.gpu { "开" } else { "关" },
    ));

    // 临时工作区:段 mp4 + concat 清单
    let work = match dest {
        Some(path) => crate::anim_pool::work_dir(path)?,
        None => tempfile::tempdir().map_err(|e| e.to_string())?,
    };
    let tmp = work.path();

    // 共享状态进 scope 线程:同一静态服务,W 个独立浏览器实例。
    // **首帧门控派生**:worker i+1 等 worker i 抓到首帧(页面就绪)才拉起
    // —— 冷启动彻底串行化,渲染在各自就绪后并行。盲等 600ms 挡不住
    // 弱机上的并发冷启动雪崩(下游 w4 Page.navigate 超时)。
    let seg_results: Vec<SegResult> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        // 全部 tx 克隆共用一条就绪通道;主循环顺序收 N-1 个信号
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        // 取消即停止拉起后续实例:已拉起的 worker 各自在帧边界退出
        let cancelled_now = || opts.cancel.as_ref().is_some_and(|t| t.is_cancelled());
        for wi in 0..workers {
            if cancelled_now() {
                break;
            }
            // 门控:i>0 等前一个实例就绪(30s 兜底,防前实例挂死拖垮全队;
            // 等待期每 300ms 查一次取消,取消则不再拉起后继实例)
            if wi > 0 {
                let gate = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    if cancelled_now() {
                        break;
                    }
                    match ready_rx.recv_timeout(Duration::from_millis(300)) {
                        Ok(()) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if std::time::Instant::now() >= gate {
                                break;
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                if cancelled_now() {
                    break;
                }
            }
            // 均分取整:逐帧边界落在 wi*n/workers 网格上。此前 div_ceil 会让
            // 尾段 worker 拿到 a>=n 的空区间(n=5/w=4 → per=2 → 6..5):
            // 确定性寻址下空段喂 ffmpeg 直接 "Output file is empty" 全链失败;
            // 墙钟下更糟——空段塞 8 个探针帧进成片(内容污染)。
            let a = wi * n / workers;
            let b = (wi + 1) * n / workers;
            let url = url.clone();
            let exe = exe.clone();
            let enc_cands = enc_cands.clone();
            let seg_path = tmp.join(format!("seg_{wi:04}.mp4"));
            let ready_tx = if wi + 1 < workers {
                Some(ready_tx.clone())
            } else {
                None
            };
            let srv_ref = &srv;
            handles.push(scope.spawn(move || {
                render_segment(
                    &exe, srv_ref, &url, &seg_path, a, b, n, fps, vw, vh, dsf, opts, &enc_cands,
                    wi, ready_tx,
                )
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("渲染线程崩溃".into())))
            .collect()
    });

    let mut failed = None;
    let mut encoder_used: Option<String> = None;
    let mut browser_real: Option<String> = None;
    let mut instances: Vec<InstanceStats> = Vec::new();
    for (wi, r) in seg_results.iter().enumerate() {
        match r {
            Ok((enc_used, ws, ver, stats)) => {
                if browser_real.is_none() && !ver.is_empty() {
                    browser_real = Some(ver.clone());
                }
                if encoder_used.is_none() {
                    encoder_used = Some(enc_used.codec_name().to_string());
                }
                if let Some(s) = stats {
                    instances.push(s.clone());
                }
                warnings.extend(ws.iter().cloned());
            }
            Err(e) => {
                failed = Some(format!("分段 {wi} 渲染失败:{e}"));
                break;
            }
        }
    }
    // 取消优先于失败判读:任一 worker 报取消,或聚合时令牌已置位,都按
    // 取消收口——清扫临时/分段文件,不落半截产物(与失败同路径清扫)
    let cancelled_hit = seg_results
        .iter()
        .any(|r| matches!(r, Err(e) if crate::cancel::CancelState::of_error(e).is_cancelled()))
        || opts.cancel.as_ref().is_some_and(|t| t.is_cancelled());
    if cancelled_hit {
        return Err(lane_cancelled("分段并行(聚合收口)"));
    }
    if let Some(e) = failed {
        return Err(e);
    }

    // concat 无缝拼接(同编码参数 CFR,-c copy 零重编码)
    let out_path = tmp.join("out.mp4");
    let concat_result = (|| -> Result<(), String> {
        guard_lane(&opts.cancel, "concat 边界")?;
        if workers == 1 {
            std::fs::rename(tmp.join("seg_0000.mp4"), &out_path)
                .map_err(|e| format!("段文件改名失败:{e}"))?;
            return Ok(());
        }
        let list = tmp.join("list.txt");
        let mut text = String::new();
        for wi in 0..workers {
            text.push_str(&format!("file 'seg_{wi:04}.mp4'\n"));
        }
        std::fs::write(&list, text).map_err(|e| format!("写 concat 清单失败:{e}"))?;
        let mut cmd = Command::new("ffmpeg");
        cmd.current_dir(tmp)
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "concat",
                "-safe",
                "1",
                "-i",
                "list.txt",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                "out.mp4",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = cmd
            .spawn()
            .map_err(|e| format!("ffmpeg concat 启动失败:{e}"))?;
        // concat 运行期同样可取消(轮询;取消即 kill + wait 收尸不泄漏进程)
        let mut child = child;
        let output = loop {
            if let Ok(Some(_)) = child.try_wait() {
                break child
                    .wait_with_output()
                    .map_err(|e| format!("ffmpeg concat 等待失败:{e}"))?;
            }
            if opts.cancel.as_ref().is_some_and(|t| t.is_cancelled()) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(lane_cancelled("concat 运行期"));
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if !output.status.success() {
            return Err(format!(
                "ffmpeg concat 失败: {}",
                String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .take(300)
                    .collect::<String>()
            ));
        }
        Ok(())
    })();
    concat_result?;
    let bytes = if let Some(path) = dest {
        crate::anim_pool::publish(&out_path, path, opts)?;
        Vec::new()
    } else {
        guard_lane(&opts.cancel, "读取成片")?;
        std::fs::read(&out_path).map_err(|e| format!("读取成片失败:{e}"))?
    };

    warnings.push(format!(
        "动画流水线:{n} 帧 @ {fps}fps,总耗时 {:.1}s({:.1} 帧/s)",
        t_start.elapsed().as_secs_f32(),
        n as f32 / t_start.elapsed().as_secs_f32().max(1e-3),
    ));

    // VB-1:静态资源 404 不许静默;VB-3:覆盖矩阵随结果输出
    warnings.extend(
        srv.take_not_found()
            .iter()
            .map(|s| vb_browser::staticsrv::asset_not_found_message(s)),
    );
    // 报告用真实内核版本(/json/version,由 worker 0 带回);拿不到时
    // 退回 exe 路径(0.12.x 口径——`msedge --version` 会挂起,不能子进程探测)
    let browser = vb_browser::browser::browser_version(&exe);
    let anim_coverage = crate::anim::AnimCoverage::from_keyframes(
        &crate::anim::parse_keyframes(&style_blocks_of_html(&html_path)),
        "browser",
    );
    Ok(AnimLaneResult {
        bytes,
        frames: n,
        browser: browser_real.unwrap_or(browser),
        encoder_used,
        warnings,
        anim_coverage,
        instances,
        width: None,
        height: None,
        transparent: Some(false),
    })
}

/// 单段渲染结果:(实际用上的编码器, 段告警, 浏览器内核版本, 逐实例统计)。
type SegResult = Result<(EncChoice, Vec<String>, String, Option<InstanceStats>), String>;

/// 渲染一个帧区间 [a, b) 到独立 mp4:独立浏览器实例 + image2pipe 直通编码。
/// 编码失败(如 N 卡并发会话超限)沿候选表回退整段重试;确定性寻址下
/// 重试就是重新 seek,结果与首跑一致。返回(实际用上的编码器,告警)。
///
/// 协作取消:入口边界 + 帧边界(见 capture_and_encode)检查令牌;取消
/// 时放行门控信号并返回取消标记错误,浏览器实例随线程退出整树收割。
#[allow(clippy::too_many_arguments)]
fn render_segment(
    exe: &Path,
    srv: &vb_browser::staticsrv::StaticServer,
    url: &str,
    seg_path: &Path,
    a: usize,
    b: usize,
    // UP-3:全片总帧数。末帧按它判「是不是最后一帧」才能落到片长终点。
    // 分段车道必须传**全片**帧数而非段内帧数,否则每段末帧都被当成全片末帧
    // —— 多段并行时会把段间中间帧全钉到片长终点。
    n_total: usize,
    fps: u32,
    vw: u32,
    vh: u32,
    dsf: u32,
    opts: &AnimPipeOpts,
    enc_cands: &[EncChoice],
    wi: usize,
    ready_tx: Option<std::sync::mpsc::Sender<()>>,
) -> SegResult {
    let _ = srv; // 静态服务由调用方持有保活;连接经 URL,无需逐段操作
    let mut warnings = Vec::new();
    // 启动/attach/navigate 任一步失败也要放行门控信号:否则后继 worker
    // 各空烧 30s(0.13.1 前快速失败的前实例会把整队串行拖 30s×N)
    let signal_ready = || {
        if let Some(tx) = &ready_tx {
            let _ = tx.send(());
        }
    };
    // 分段边界检查(硬骨头 #6):取消后不再拉起本实例的浏览器进程
    if let Err(e) = guard_lane(&opts.cancel, &format!("实例 {wi} 分段边界(拉起前)")) {
        signal_ready();
        return Err(e);
    }
    warnings.push(format!(
        "实例 {wi}:区间 {a}..{b},驱动 {}",
        if opts.wall_clock {
            "墙钟"
        } else {
            "确定性"
        }
    ));
    let proc = match vb_browser::browser::BrowserProcess::launch_with(
        exe,
        vb_browser::browser::LaunchOptions {
            gpu: opts.gpu,
            webgpu: opts.webgpu,
            // 普通截图由浏览器负责合成；显式控制可能令后台页面永久等不到 rAF。
            begin_frame_control: false,
        },
    ) {
        Ok(p) => p,
        Err(e) => {
            signal_ready();
            return Err(e);
        }
    };
    let browser_version = proc.version();
    let mut page = match vb_browser::page::PageSession::attach(&proc) {
        Ok(p) => p,
        Err(e) => {
            signal_ready();
            return Err(e);
        }
    };
    if let Some(token) = opts.cancel.clone() {
        page.set_cancel_probe(std::sync::Arc::new(move || token.is_cancelled()));
    }
    if let Err(e) = page
        .set_device_metrics(vw, vh, dsf)
        .and_then(|()| opts.init(&mut page))
        .and_then(|()| page.navigate(url))
    {
        signal_ready();
        return Err(e);
    }
    page.wait_network_idle(Duration::from_secs(3));
    if opts.webgpu {
        match page.webgpu_adapter_available() {
            Ok(true) => {}
            Ok(false) => {
                signal_ready();
                return Err(
                    "WebGPU 已请求,但当前 headless 浏览器没有可用 adapter (检查 GPU 驱动)".into(),
                );
            }
            Err(e) => {
                signal_ready();
                return Err(e);
            }
        }
        if let Err(e) = page.wait_webgpu_content_ready() {
            signal_ready();
            return Err(e);
        }
    }
    if let Err(e) = opts.ready(&mut page) {
        signal_ready();
        return Err(e);
    }
    // 首帧门控:本实例页面就绪,放行下一个实例拉起(彻底串行化冷启动)
    signal_ready();

    // 帧驱动探测:JS 确定性时间轴(SEEK 约定)> CSS 动画寻址 > 墙钟回退
    let driver = if opts.wall_clock {
        Driver::WallFallback
    } else {
        let d = detect_driver(&mut page, &opts.seek_fn)?;
        match &d {
            Driver::JsSeek(name) => {
                warnings.push(format!(
                    "帧驱动:window.{name}(JS 确定性时间轴,分段并行安全)"
                ));
            }
            Driver::CssAnims(count) => {
                let paused = pause_all_animations(&mut page);
                warnings.push(format!(
                    "帧驱动:CSS/WAAPI 动画寻址({count} 条,已暂停 {paused})"
                ));
            }
            Driver::WallFallback => {
                warnings.push(
                    "页面无 window.SEEK 且无 CSS 动画:退回墙钟节奏(页面无自驱动时输出为静止画面)"
                        .into(),
                );
            }
        }
        d
    };

    let mut last_err = String::new();
    for (ci, &enc) in enc_cands.iter().enumerate() {
        match capture_and_encode(
            &mut page, seg_path, a, b, n_total, fps, opts, enc, &driver, wi,
        ) {
            Ok((ws, stats)) => {
                warnings.extend(ws);
                if ci > 0 {
                    warnings.push(format!(
                        "段编码回退:{} 不可用,已用 {} 完成",
                        enc_cands[0].codec_name(),
                        enc.codec_name()
                    ));
                }
                page.close();
                drop(proc);
                return Ok((enc, warnings, browser_version, stats));
            }
            Err(e) => {
                // 取消是终态:候选链回退没有意义,直接收口
                if crate::cancel::CancelState::of_error(&e).is_cancelled() {
                    page.close();
                    drop(proc);
                    return Err(e);
                }
                last_err = e;
                // 渲染器崩溃对编码器候选链是终态:同一个死页换几个编码器
                // 都是全段超时,直接终止,错误信息里带上真因
                if page.ensure_alive().is_err() {
                    return Err(format!("{last_err}(页面已崩溃,编码器候选链终止)"));
                }
                if ci + 1 < enc_cands.len() {
                    warnings.push(format!(
                        "编码器 {} 失败,尝试 {}",
                        enc.codec_name(),
                        enc_cands[ci + 1].codec_name()
                    ));
                }
            }
        }
    }
    Err(last_err)
}

/// 单次"采集 [a,b) + 直通编码"尝试:截图字节 → ffmpeg stdin → mp4。
/// 返回(段告警, 逐实例帧间隔统计;取消/失败时 None)。
#[allow(clippy::too_many_arguments)]
fn capture_and_encode(
    page: &mut vb_browser::page::PageSession,
    seg_path: &Path,
    a: usize,
    b: usize,
    n_total: usize,
    fps: u32,
    opts: &AnimPipeOpts,
    enc: EncChoice,
    driver: &Driver,
    wi: usize,
) -> Result<(Vec<String>, Option<InstanceStats>), String> {
    // 每实例帧间隔统计(串行点自证:多实例下单实例节奏显著劣化会直接
    // 反映在这行数据里;结构化分布见 InstanceStats/硬骨头 #18)
    let mut warnings = Vec::new();
    let (shot_format, in_codec) = if opts.jpeg_quality.is_some() {
        ("jpeg", "mjpeg")
    } else {
        ("png", "png")
    };
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-loglevel",
        "error",
        "-f",
        "image2pipe",
        "-probesize",
        "32",
        "-analyzeduration",
        "1",
        "-fpsprobesize",
        "0",
        "-c:v",
        in_codec,
        "-framerate",
        &fps.to_string(),
        "-i",
        "-",
        "-c:v",
        enc.codec_name(),
        "-b:v",
        &format!("{}k", opts.bitrate_kbps),
    ]);
    // GOP/B 帧/像素格式(UP-4b):只在显式给值时下发,默认逐位保持旧行为。
    // 注意 `-pix_fmt` 放在 push_gop_args 里而非上面的定长 args 里 ——
    // 后者按 `&str` 定长数组收,塞不进运行时决定的字符串。
    crate::animlane::push_gop_args(
        &mut cmd,
        opts.gop,
        opts.b_frames,
        Some(opts.pix_fmt.as_deref().unwrap_or("yuv420p")),
        Some(enc.codec_name()),
    );
    push_color_args_with(&mut cmd, opts.color_tags);
    apply_encoder_args(
        &mut cmd,
        enc,
        if opts.wall_clock {
            1
        } else {
            opts.workers as usize
        },
    );
    cmd.args(["-movflags", "+faststart"]).arg(seg_path);
    // 旧库接口支持独立分段。每个编码进程有自己的日志，避免并行覆盖。
    let parent = seg_path.parent().ok_or("缺少段文件目录")?;
    let log_dir = tempfile::tempdir_in(parent).map_err(|e| e.to_string())?;
    let mut intervals_ms = Vec::with_capacity((b - a).saturating_sub(1));
    let stats_frames = b - a;
    let elapsed = crate::anim_pool::process(&mut cmd, log_dir.path(), opts, |mut stdin| {
        let mut start = std::time::Instant::now();
        let mut prev = start;
        let mut last = Vec::new();
        let bf_disabled = std::cell::Cell::new(true);
        for i in a..b {
            guard_lane(&opts.cancel, "逐帧采集")?;
            page.ensure_alive()?;
            let mut repeat = false;
            if *driver == Driver::WallFallback {
                // 第 0 帧立即采集，后续按首帧落盘时刻起的绝对时间调度；避免冷启动首帧
                // 耗时吞掉整段预算导致后续帧全部退化为突发重用。
                let offset = (i - a) as f64 / f64::from(fps);
                let due = Duration::from_secs_f64(offset);
                while let Some(delay) = due.checked_sub(start.elapsed()) {
                    guard_lane(&opts.cancel, "等待实时帧")?;
                    std::thread::sleep(delay.min(Duration::from_millis(25)));
                }
                repeat = !last.is_empty()
                    && start.elapsed().as_secs_f64() >= offset + 1. / f64::from(fps);
            } else {
                drive_frame(page, driver, i, fps, n_total, opts, true)?;
            }
            let now = std::time::Instant::now();
            if i > a {
                intervals_ms.push(now.duration_since(prev).as_secs_f64() * 1000.);
            }
            prev = now;
            if !repeat {
                last = capture_anim_frame_png(
                    page,
                    &bf_disabled,
                    shot_format,
                    opts.jpeg_quality,
                    i,
                    &mut warnings,
                )?;
                if i == a && *driver == Driver::WallFallback {
                    start = std::time::Instant::now();
                    prev = start;
                }
            }
            stdin
                .write_all(&last)
                .map_err(|e| format!("写入 ffmpeg 管道失败(帧 {i}):{e}"))?;
        }
        Ok(start.elapsed().as_secs_f64())
    })?;
    warnings.push(format!("实例 {wi} 统计:{stats_frames} 帧 / {elapsed:.1}s"));
    // 逐实例结构化统计(硬骨头 #18):老 warnings 行保持原样,新增
    // 分位数 + 直方图;判读方法见 FrameIntervalStats 文档注释
    let stats = InstanceStats {
        index: wi,
        frames: stats_frames,
        wall_seconds: elapsed,
        fps: stats_frames as f64 / elapsed.max(1e-3),
        frame_interval_ms: summarize_intervals(&intervals_ms).unwrap_or(FrameIntervalStats::EMPTY),
    };
    Ok((warnings, Some(stats)))
}

/// GIF / 兼容路径:内存帧序列(调色板需全帧统计;长片内存大,MP4 勿走此路)。
#[allow(clippy::too_many_arguments)]
/// GIF/静态格式内存车道:浏览器逐帧采集全帧 → 统计调色板 → 量化输出。
/// (GIF 调色板需全帧统计,无法流式;导出入口 `export_anim` 对非 MP4 走这里。)
pub fn export_anim_inmemory(
    source: &Path,
    format: Format,
    gif_loops: u16,
    opts: &AnimPipeOpts,
) -> Result<AnimLaneResult, String> {
    guard_lane(&opts.cancel, "GIF 内存车道入口")?;
    // 尺寸与静态车道一致:显式 --width/--height 优先,否则缩画板声明尺寸
    let (vw, vh, _artboard) = crate::abprobe::viewport_plan(source, opts.width, opts.height);
    let fps = opts.fps.clamp(1, 60);
    let n = opts.frames(fps);
    // P0-2:分配前总字节预算门(checked_mul + KILN_MAX_ANIM_RGBA_BYTES)
    crate::context::check_animation_rgba_budget(vw, vh, n, "browser-gif")
        .map_err(|e| e.to_string())?;
    let (mount_dir, html_path) = crate::domexport::resolve_source(source)?;
    let srv = vb_browser::staticsrv::StaticServer::start(&mount_dir)?;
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
        .ok_or("未发现系统浏览器(Edge/Chrome);动画浏览器路线不可用")?;
    // UP-3 修复的关键判断:**现代 Chromium(含 Edge 154、`--headless=new`)已移除
    // `HeadlessExperimental.beginFrame`**,调用返回 `-32601 wasn't found`。
    // 若仍下发 `--enable-begin-frame-control`,合成器就只在收到 BeginFrame 时
    // 产新表面 —— 而没人能发起 → `Page.captureScreenshot` 永久阻塞。
    // 实测(Edg/154.0.4258.62,2026-10-08):不关这个 flag 时 GIF 车道帧 0 就
    // `captureScreenshot 等待响应超时`,静态车道同样全挂(单次 encode_ms 813143)。
    //
    // 故:Edge 一律关 flag、直接走 captureScreenshot(它自己会驱动合成);
    // 确有该域的浏览器(chrome-headless-shell 等)才开,逐帧能压到毫秒级。
    let is_edge = exe
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase().contains("msedge"))
        .unwrap_or(false);
    let proc = vb_browser::browser::BrowserProcess::launch_with(
        &exe,
        vb_browser::browser::LaunchOptions {
            gpu: opts.gpu,
            webgpu: opts.webgpu,
            begin_frame_control: !is_edge,
        },
    )?;
    let browser = proc.version();
    let mut page = vb_browser::page::PageSession::attach(&proc)?;
    let dsf = opts.scale.clamp(1, 8);
    page.set_device_metrics(vw, vh, dsf)?;
    opts.init(&mut page)?;
    page.navigate(&url)?;
    page.wait_network_idle(Duration::from_secs(3));
    if opts.webgpu && !page.webgpu_adapter_available()? {
        return Err("WebGPU 已请求,但当前 headless 浏览器没有可用 adapter (检查 GPU 驱动)".into());
    }
    if opts.webgpu {
        page.wait_webgpu_content_ready()?;
    }
    opts.ready(&mut page)?;

    // 实时采样:首帧立即,其后按 1/fps 节奏;截图慢于间隔则不等待(自适应)。
    // GIF 的调色板需要全帧统计,保持内存路径;确定性驱动同样适用
    // (JS SEEK / CSS 动画寻址,采样节奏不再影响画面内容)。
    let interval = 1.0f64 / fps as f64;
    let driver = if opts.wall_clock {
        Driver::WallFallback
    } else {
        let d = detect_driver(&mut page, &opts.seek_fn)?;
        if let Driver::CssAnims(_) = d {
            pause_all_animations(&mut page);
        }
        d
    };
    let mut captures: Vec<Frame> = Vec::with_capacity(n.min(4096));
    let wall_t0 = std::time::Instant::now();
    let mut prev_t: Option<std::time::Instant> = None;
    let mut intervals_ms: Vec<f64> = Vec::with_capacity(n.saturating_sub(1));
    let stats_t0 = std::time::Instant::now();
    // UP-3:beginFrame 只在**确有该域**时可用。Edge 上已在 LaunchOptions
    // 关掉 flag(否则 captureScreenshot 永久阻塞),这里同步跳过 beginFrame
    // 调用本身 —— 「flag 关 + 仍去调 beginFrame」是自相矛盾的两半。
    let bf_broken = std::cell::Cell::new(is_edge);
    let mut capture_warnings: Vec<String> = Vec::new();
    if is_edge {
        capture_warnings.push(
            "Edge 无 HeadlessExperimental 域,逐帧走 captureScreenshot(beginFrame 通道不可用)"
                .into(),
        );
    }
    for i in 0..n {
        // 协作取消(硬骨头 #6,GIF 内存车道每帧边界检查):无临时帧
        // 文件,直接停采;浏览器实例随 Drop 整树收割,产物不落盘
        if let Some(tok) = &opts.cancel {
            if tok.is_cancelled() {
                page.close();
                drop(proc);
                return Err(lane_cancelled(&format!("GIF 内存车道 帧边界 {i}")));
            }
        }
        if driver == Driver::WallFallback {
            if i > 0 {
                std::thread::sleep(Duration::from_secs_f64(interval));
            }
        } else {
            drive_frame(&mut page, &driver, i, fps, n, opts, bf_broken.get())?;
        }
        let frame_t = std::time::Instant::now();
        if let Some(prev) = prev_t {
            intervals_ms.push(frame_t.duration_since(prev).as_secs_f64() * 1000.0);
        }
        prev_t = Some(frame_t);
        let png =
            capture_anim_frame_png(&mut page, &bf_broken, "png", None, i, &mut capture_warnings)?;
        let mut img = image::load_from_memory(&png)
            .map_err(|e| format!("帧解码失败(帧 {i}):{e}"))?
            .to_rgba8();
        // 白底展平(与 capture_png 非透明口径一致)
        for px in img.pixels_mut() {
            if px[3] < 255 {
                let a = px[3] as f32 / 255.0;
                for c in 0..3 {
                    px[c] = (px[c] as f32 * a + 255.0 * (1.0 - a)).round() as u8;
                }
                px[3] = 255;
            }
        }
        let (fw_i, fh_i) = (img.width(), img.height());
        captures.push(Frame {
            rgba: img.into_raw(),
            width: fw_i,
            height: fh_i,
            delay_ms: (1000.0 / fps as f64).round() as u32,
        });
    }
    page.close();
    drop(proc);
    if captures.is_empty() {
        return Err("采样得到 0 帧".into());
    }
    // 墙钟记账:帧延迟按实测总耗时均值(速度正确;此前固定 1/fps,
    // 采样慢于网格时成片快放)
    if driver == Driver::WallFallback {
        let real_delay = (wall_t0.elapsed().as_secs_f64() * 1000.0 / n as f64).round() as u32;
        for f in captures.iter_mut() {
            f.delay_ms = real_delay.max(20);
        }
    }
    // 尺寸一致性守卫(ffmpeg 要求恒定帧尺寸;异常帧裁到首帧尺寸)
    let (fw, fh) = (captures[0].width, captures[0].height);
    let mut warnings: Vec<String> = Vec::new();
    if opts.transparent {
        warnings.push(
            "transparent_ignored:GIF 内存车道以白底展平输出,透明背景已忽略(输出不透明)".into(),
        );
    }
    // UP-3:beginFrame 不可用时的回退告警要进结果(否则调用方以为走了快路径)
    warnings.append(&mut capture_warnings);
    for f in captures.iter_mut() {
        if f.width != fw || f.height != fh {
            warnings.push(format!(
                "帧尺寸漂移 {}x{}→{fw}x{fh},已裁齐",
                f.width, f.height
            ));
            if let Some(img) =
                image::RgbaImage::from_raw(f.width, f.height, std::mem::take(&mut f.rgba))
            {
                let cw = fw.min(f.width);
                let ch = fh.min(f.height);
                let cropped = image::imageops::crop_imm(&img, 0, 0, cw, ch).to_image();
                f.width = cropped.width();
                f.height = cropped.height();
                f.rgba = cropped.into_raw();
            }
        }
    }

    let n_captured = captures.len();
    let ctx = ExportContext {
        artboard_name: String::new(),
        doc_title: String::new(),
        logical_w: vw as f64,
        logical_h: vh as f64,
        out_w: fw,
        out_h: fh,
        scale: dsf,
        transparent: false,
        requested_transparent: opts.transparent,
        list: DrawList {
            w: vw as f64,
            h: vh as f64,
            background: [1.0, 1.0, 1.0, 1.0],
            items: Vec::new(),
        },
        frames: captures,
        fps,
        duration_s: opts.duration_s as f32,
        gif_loops,
        mp4_bitrate_kbps: opts.bitrate_kbps,
        mp4_gop: opts.gop,
        mp4_b_frames: opts.b_frames,
        mp4_color_tags: opts.color_tags,
        mp4_pix_fmt: opts.pix_fmt.clone(),
        jpeg_quality: 92,
        build_warnings: Vec::new(),
        anim_coverage: None,
        project_dir: None,
        cancel: opts.cancel.clone(),
    };
    // UP-4:回传实际调色板路径,并把「走了哪条」写进 encoder_used ——
    // 此前 GIF 车道恒为 None,CLI 打印成 "encoder":"unknown",下游无从判断
    // 「这台机器没 ffmpeg」还是「ffmpeg 桥失败已回退」。
    let (bytes, palette_path, extra_warnings) = match format {
        Format::Mp4 => {
            let (b, w) = crate::frames::encode_mp4_reporting(&ctx).map_err(|e| e.to_string())?;
            (b, None, w.into_iter().collect::<Vec<_>>())
        }
        _ => {
            let o = crate::frames::encode_gif_reporting(&ctx).map_err(|e| e.to_string())?;
            let w = o.warning();
            (o.bytes, Some(o.path), vec![w])
        }
    };
    warnings.extend(extra_warnings.iter().map(|w: &KilnWarning| w.message()));
    warnings.extend(
        srv.take_not_found()
            .iter()
            .map(|s| vb_browser::staticsrv::asset_not_found_message(s)),
    );
    let anim_coverage = crate::anim::AnimCoverage::from_keyframes(
        &crate::anim::parse_keyframes(&style_blocks_of_html(&html_path)),
        "browser",
    );
    // 逐实例统计(硬骨头 #18):单实例车道,index 恒 0
    let wall_seconds = stats_t0.elapsed().as_secs_f64();
    let instances = vec![InstanceStats {
        index: 0,
        frames: n_captured,
        wall_seconds,
        fps: n_captured as f64 / wall_seconds.max(1e-3),
        frame_interval_ms: summarize_intervals(&intervals_ms).unwrap_or(FrameIntervalStats::EMPTY),
    }];
    Ok(AnimLaneResult {
        bytes,
        frames: n,
        browser,
        encoder_used: palette_path.map(|p| p.as_str().to_string()),
        warnings,
        anim_coverage,
        instances,
        width: Some(fw),
        height: Some(fh),
        transparent: Some(false),
    })
}

/// 逐帧截屏(**MP4 分段车道与 GIF 内存车道共用的唯一实现**)。
///
/// UP-3 修复过程中的一条教训:最初给 GIF 车道**另写**了一份截屏逻辑
/// (多一个 rAF 等待、多一个 `--disable-features=CalculateNativeWinOcclusion`
/// 启动 flag、没用 `screenshot_fast_png`),结果 MP4 车道正常而 GIF 车道
/// **帧 0 就 `Page.captureScreenshot 等待响应超时`**。根因不是 beginFrame,
/// 而是自己那份实现里的额外 rAF 等待把 CDP 等待拖死。
///
#[cfg(test)]
mod tests {
    use super::*;

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// UP-4b:GOP / B 帧 / 像素格式的**下发口径**。
    /// 只测参数拼装(不开 ffmpeg、不跑编码)—— 纯函数,可靠且快。
    #[test]
    fn gop_and_bframes_are_configurable() {
        // 1. 全 None:不出现 -g / -bf,但像素格式仍落 yuv420p
        let mut cmd = Command::new("ffmpeg");
        push_gop_args(&mut cmd, None, None, Some("yuv420p"), Some("libx264"));
        let args = args_of(&cmd);
        assert!(!args.iter().any(|a| a == "-g"), "GOP 为 None 时不应下发 -g");
        assert!(
            !args.iter().any(|a| a == "-bf"),
            "B 帧为 None 时不应下发 -bf"
        );
        assert!(args.iter().any(|a| a == "yuv420p"), "应下发 yuv420p");

        // 2. 给了值就下发,且 x264 链上 -g 必须成对带 forced-idr
        let mut cmd = Command::new("ffmpeg");
        push_gop_args(
            &mut cmd,
            Some(30),
            Some(0),
            Some("yuv422p"),
            Some("libx264"),
        );
        let args = args_of(&cmd);
        assert!(args.iter().any(|a| a == "-g"), "给了 GOP 就该下发 -g");
        assert!(args.iter().any(|a| a == "30"), "GOP 值应下发");
        assert!(
            args.windows(2)
                .any(|a| a[0] == "-forced-idr" && a[1] == "1"),
            "FFmpeg 必须收到带显式布尔值的 forced-idr，编码器私有参数会被忽略"
        );
        // b_frames = Some(0) 也必须下发 —— 「关 B 帧」正是要显式表达的意思
        assert!(
            args.iter().any(|a| a == "-bf"),
            "Some(0) 也必须下发 -bf(关 B 帧是显式意图,不是缺省)"
        );
        assert!(args.iter().any(|a| a == "0"), "B 帧值 0 应下发");
        assert!(args.iter().any(|a| a == "yuv422p"), "像素格式应可配");

        // 3. 硬件编码器不认 x264-params,故不下发 forced-idr(但 -g 仍要下发)
        let mut cmd = Command::new("ffmpeg");
        push_gop_args(&mut cmd, Some(30), None, None, Some("h264_nvenc"));
        let args = args_of(&cmd);
        assert!(args.iter().any(|a| a == "-g"), "硬件链也要能配 GOP");
        assert!(
            !args.iter().any(|a| a == "-forced-idr"),
            "硬件编码器不得套用 libx264 专用选项"
        );

        // 4. gop=Some(0) 是无意义输入,必须被过滤掉(否则 -g 0 会被 ffmpeg 拒)
        let mut cmd = Command::new("ffmpeg");
        push_gop_args(&mut cmd, Some(0), None, None, Some("libx264"));
        let args = args_of(&cmd);
        assert!(
            !args.iter().any(|a| a == "-g"),
            "GOP=0 应被过滤(无意义,且 ffmpeg 会拒)"
        );
    }

    /// UP-4b:关色彩标签不是"写 unknown",而是完全不写;色程压缩必须保留。
    #[test]
    fn color_tags_toggle_keeps_range_compression() {
        let mut on = Command::new("ffmpeg");
        push_color_args_with(&mut on, true);
        let args = args_of(&on);
        assert!(args.iter().any(|a| a == "bt709"), "开标签应下发 bt709");
        // BSF 是**带值**单参(`-bsf:v h264_metadata=...`),不是裸串
        assert!(
            args.iter().any(|a| a.starts_with("h264_metadata=")),
            "开标签应下发 VUI 兜底 BSF,实际 args={args:?}"
        );

        let mut off = Command::new("ffmpeg");
        push_color_args_with(&mut off, false);
        let args = args_of(&off);
        assert!(
            !args.iter().any(|a| a == "-colorspace"),
            "关标签时不应下发 -colorspace"
        );
        assert!(
            !args.iter().any(|a| a.starts_with("h264_metadata=")),
            "关标签时不应下发 h264_metadata BSF"
        );
        // 色程压缩是像素级必需(源是 RGB 全 0-255),与标签无关,必须保留
        assert!(
            args.iter().any(|a| a.contains("out_range=mpeg")),
            "色程压缩必须保留(与标签无关,是像素值本身)"
        );
    }
}
