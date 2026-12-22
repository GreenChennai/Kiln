//! Kiln-noGUI-CLI:无 GUI 纯命令行导出器(WPI 参数兼容)。
//!
//! 与 artboard 技能的调用约定对齐:同款 `--source/--output/--format/
//! --width/--scale/--transparent/--max-wait` 参数面,同款单行 JSON 结果
//! ({format,path,width,height,warnings,frames,...}),导出引擎换成
//! Kiln 原生九格式(无浏览器/Python 依赖;MP4/GIF 桥需可选 ffmpeg)。
//!
//! 独有扩展:`--jpeg-quality`、`--fps`、`--duration`、`--loop`、
//! `--bitrate`、`--selfcheck`。

use std::path::PathBuf;
use std::time::Instant;

use clap::{Parser, Subcommand};
use vb_doc::import::import_project;
use vb_kiln::{ExportRequest, Format};

/// 导出期间收到取消指令的退出码(128 + SIGINT 惯例;三态之一:
/// 成功 0 / 失败非 0(2/3/4)/ 取消 130)。
const EXIT_CANCELLED: i32 = 130;

/// 告警类别计数 → JSON 对象文本(VB-5;键 = KilnWarning::kind 稳定键)。
fn kinds_json(map: &std::collections::BTreeMap<String, usize>) -> String {
    serde_json::to_string(map).unwrap_or_else(|_| "{}".into())
}

#[derive(Parser)]
#[command(
    name = "Kiln-noGUI-cli",
    version = env!("CARGO_PKG_VERSION"),
    about = "Kiln 无 GUI 命令行导出器:HTML 项目 → PNG/JPG/GIF/MP4/SVG/PDF/EPS/Ai/PPTX"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

// CLI 启动时只解析一个子命令；为缩小单个枚举而给导出参数加堆分配没有收益。
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Cmd {
    /// 导出(WPI 参数兼容)
    #[command(after_help = concat!(
        "环境变量:\n",
        "  VB_BROWSER_PATH   指定浏览器可执行文件(Chrome/Edge 绝对路径),\n",
        "                    优先于自动探测;Edge 探测存疑时用它直接换 Chrome\n",
        "  PDFIUM_DLL        指定 pdfium.dll(import 子命令读 PDF/AI 时用)\n",
        "说明:\n",
        "  浏览器车道(engine=auto/browser)依赖系统 Edge/Chrome;不可用时\n",
        "  engine=auto 会降级自研引擎并在结果 JSON 置 engine_fallback:true\n",
        "协作取消:\n",
        "  导出期间在 stdin 输入单独一行 c(或 q)触发协作取消,导出在最近的\n",
        "  帧/分段边界尽快停止,不留半截产物文件(最终产物只经原子写落盘);\n",
        "  R0 收口(硬骨头 #3)后静态单页 PNG/JPG/PDF/AI 截图车道同样可取消:\n",
        "  浏览器 CDP 长等待(截图 180s/printToPDF 300s)按 ≤100ms 分片轮询,\n",
        "  取消时收割浏览器进程,退出码:成功 0、失败非 0、取消 130(取消时\n",
        "  stderr 输出 {\"ok\":false,\"cancelled\":true,...} 供脚本判定)\n",
        "逐实例帧间隔直方图(硬骨头 #18):\n",
        "  动画浏览器车道结果 JSON 含 instances 数组(index/frames/\n",
        "  wall_seconds/fps/frame_interval_ms{p50,p95,p99,max,histogram}),\n",
        "  用于终判「GPU 读回驱动级串行 vs CPU 真饱和」;老 warnings 行不变\n",
    ))]
    Export {
        /// 源 HTML 文件或项目目录(可重复:多源 = 多画板,仅 dom 矢量路线)
        #[arg(long = "source", required = true)]
        sources: Vec<PathBuf>,
        /// 输出文件路径
        #[arg(long)]
        output: PathBuf,
        /// 格式:PNG|JPG|GIF|MP4|SVG|PDF|EPS|AI|PPTX(与 --output 扩展名二选一)
        #[arg(long)]
        format: Option<String>,
        /// 画板宽度(逻辑 px;默认自适应画板)
        #[arg(long, default_value_t = 0)]
        width: u32,
        /// 分辨率倍率 1..=8
        #[arg(long, default_value_t = 1)]
        scale: u32,
        /// 保留透明背景(PNG/GIF/SVG/PDF)
        #[arg(long, default_value_t = false)]
        transparent: bool,
        /// 最大等待秒(EXP-02):浏览器车道 settle/截图/printToPDF/采集的
        /// 总预算上限 —— 各阶段等待被 min(默认上限, 剩余预算) 收口,预算
        /// 耗尽立即失败(不再静默挂满 180s/300s)。未给出 = 各阶段默认
        /// 上限(5s/180s/300s);0 = 同未给出。
        #[arg(long)]
        max_wait: Option<f32>,
        /// 高度锁定(CSS px;0=整页。浏览器车道有效)
        #[arg(long, default_value_t = 0)]
        height: u32,
        /// 导出引擎:auto=浏览器可用即用(默认)|browser=强制浏览器|native=强制自研
        #[arg(long, default_value = "auto")]
        engine: String,
        /// 矢量 PDF/AI 路线:auto(默认对 PDF/AI 走 dom-v2,SVG/EPS 走 dom)|dom-v2|dom(旧版)|chrome(打印版)
        #[arg(long, default_value = "auto")]
        vector: String,
        /// JPG 质量 1..=100
        #[arg(long, default_value_t = 92)]
        jpeg_quality: u8,
        /// GIF/MP4 帧率
        #[arg(long, default_value_t = 25)]
        fps: u32,
        /// GIF/MP4 时长(秒)
        #[arg(long, default_value_t = 2.0)]
        duration: f64,
        /// GIF 循环次数(0=无限)
        #[arg(long, default_value_t = 0)]
        r#loop: u16,
        /// MP4 码率 kbps。确定性截图 x264 默认 CRF 18，其他路线默认 8000。
        #[arg(long, value_parser=clap::value_parser!(u32).range(1..))]
        bitrate: Option<u32>,
        /// MP4 GOP 长度。确定性截图默认每秒一个 GOP，其他路线按编码器默认。
        /// FFmpeg 使用 -g；libx264 还会用 -forced-idr 1 保证强制切点可独立解码。
        /// 需要 seek 精度、或多段 -c copy 拼接时建议显式给
        #[arg(long)]
        gop: Option<u32>,
        /// MP4 B 帧数。确定性截图默认 0。--bf 0 = 关 B 帧,
        /// 规避部分播放器/硬件解码器「首帧黑(音频先响、画面不动)」
        #[arg(long)]
        bf: Option<u32>,
        /// MP4 像素格式(默认 yuv420p,唯一被实机验证的档位)。
        /// yuv444p/yuv422p 体积显著更大且部分播放器不支持
        #[arg(long)]
        pix_fmt: Option<String>,
        /// 不写 bt709 色彩标签(部分播放器二次改色时可试;色彩空间信息会丢失)
        #[arg(long, default_value_t = false)]
        no_color_tags: bool,
        /// 视频预览或交付。draft 保留布局视口，缩至 720p/15fps 以内。
        #[arg(long, default_value="final", value_parser=["draft","final"])]
        profile: String,
        /// CPU 预算百分比
        #[arg(long, default_value_t=70, value_parser=clap::value_parser!(u32).range(1..=100))]
        cpu_budget: u32,
        #[arg(long, default_value="below-normal",value_parser=["normal","below-normal"])]
        priority: String,
        /// 禁用增量缓存
        #[arg(long)]
        no_cache: bool,
        /// 禁用静帧复用，供逐帧校验
        #[arg(long)]
        no_dedup: bool,
        /// MP4 确定性截图并发标签页数（0 自动，最多 4）
        #[arg(long, default_value_t = 0)]
        workers: u32,
        /// GPU 光栅化（确定性 MP4 截图默认软件光栅；VB_GPU=1 等价）。
        /// 软件光栅的旧口径用 --no-gpu
        #[arg(long, default_value_t = false)]
        gpu: bool,
        /// 关闭 GPU 光栅化,回到软件光栅(跨机逐像素可复现口径)
        #[arg(long, default_value_t = false)]
        no_gpu: bool,
        /// 浏览器车道显式启用 WebGPU/Dawn (PNG/GIF/MP4; 默认软件渲染不变)
        #[arg(long, default_value_t = false)]
        webgpu: bool,
        /// 中间帧格式:jpeg=默认(快 ~6×,q95 二次编码后损失通常不可见)|
        /// png=无损管道(画质敏感交付用;每帧截屏成本显著更高)
        #[arg(long, default_value = "jpeg")]
        img: String,
        /// 中间帧 JPEG 质量 1..=100(--img jpeg 时生效)
        #[arg(long, default_value_t = 95)]
        jpeg_q: u8,
        /// H.264 编码器:auto=探测 nvenc→amf→qsv→x264(默认)|
        /// x264|nvenc(N 卡)|amf(A 卡)|qsv
        #[arg(long, default_value = "auto")]
        encoder: String,
        /// 墙钟实时采样(旧行为)。默认确定性寻址(暂停+逐帧 seek,
        /// 帧落 1/fps 网格且可并行);JS rAF 驱动的动画才需要 --wall
        #[arg(long, default_value_t = false)]
        wall: bool,
        /// JS 帧驱动函数名(页面自带确定性时间轴时;默认自动探测
        /// window.SEEK / window.__SEEK__ / window.seek,确定性渲染
        /// 工作流的约定接口)。接受 "SEEK" 或 "window.SEEK" 写法
        #[arg(long)]
        seek_fn: Option<String>,
        /// auto=纯画布优先 WebCodecs，不支持时回退截图；
        /// webcodecs=强制页内编码（--no-gpu 偏好软件编码）；
        /// screenshot=强制截图车道
        #[arg(long, default_value = "auto")]
        render: String,
        /// --seek-fn 的别名(下游约定名):逐帧 seek 到 t=i/fps →
        /// 等一次 repaint → 截屏
        #[arg(long)]
        seek_hook: Option<String>,
        /// loop 不重复首帧，hold 末帧到终点；省略沿用旧采样。
        #[arg(long, value_parser = ["loop", "hold"])]
        sampling: Option<String>,
    },
    /// 导入外部 PDF/AI/SVG → 规范化 HTML 项目(M4 反向能力)
    Import {
        /// 源文件(pdf/ai)
        #[arg(long)]
        source: PathBuf,
        /// 输出项目目录(写入 index.html + styles/main.css + assets/)
        #[arg(long)]
        output: PathBuf,
    },
    /// 位图工具箱:crop/stitch/blur/pad/info(M4.5 系列物料后处理)
    Img {
        #[command(subcommand)]
        op: ImgOp,
    },
    /// 内置样例自检:验证部署环境与九格式引擎
    Selfcheck,
}

#[derive(Subcommand)]
enum ImgOp {
    /// 裁剪(--box l,t,r,b 像素;或 --trim #bg 自动去边)
    Crop {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long = "box", group = "crop_mode")]
        box_spec: Option<String>,
        #[arg(long, group = "crop_mode")]
        trim: Option<String>,
    },
    /// 拼接(垂直/水平,--inputs 逗号分隔)
    Stitch {
        #[arg(long, value_delimiter = ',')]
        inputs: Vec<PathBuf>,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value = "vertical")]
        direction: String,
        #[arg(long, default_value_t = 0)]
        gap: u32,
        #[arg(long, default_value = "#ffffff")] // vb-token-ok:CLI 默认底色,非 UI 主题色
        bg: String,
        #[arg(long, default_value = "start")]
        align: String,
    },
    /// 高斯模糊(整图或区域)
    Blur {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 8.0)]
        radius: f32,
        #[arg(long = "box")]
        box_spec: Option<String>,
    },
    /// 画布填充(把图像放到指定尺寸画布上)
    Pad {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        width: u32,
        #[arg(long)]
        height: u32,
        #[arg(long, default_value = "#ffffff")] // vb-token-ok:CLI 默认底色,非 UI 主题色
        bg: String,
        #[arg(long, default_value = "center")]
        align: String,
    },
    /// 图像信息(宽×高)
    Info {
        #[arg(long)]
        input: PathBuf,
    },
}

/// 最小 JSON 字符串转义。
///
/// 本 CLI 的结果 JSON 由 `format!` 手拼(末行单行 JSON 契约),`{}` 里塞的是
/// **任意文本**(输出路径 / 浏览器指纹)。此前直接 `output.display()` 插入,
/// Windows 路径里的 `\` 不转义 → 产出非法 JSON(`json.loads` 报
/// `Invalid \escape`)→ 调用方永远解析不到 width/height/engine。这里是根修。
///
/// 注意:调用方末尾还有一次 `.replace('\'', "\"")`(把格式串里的 `'` 占位
/// 换成 `"`),因此单引号转义成 `\u0027` 而不是 `\'`,避免被那次替换吃掉。
/// UP-7: 浏览器静态/动画车道按告警语义判定是否发生降级（资源 404、字体回退、未收敛/无限动画等），
/// 不再硬编码 `degraded: false`；纯诊断信息（分段并行、编码器候选、帧驱动统计）不触发降级。
fn warnings_imply_degraded(warnings: &[String]) -> bool {
    warnings.iter().any(|w| {
        let l = w.to_ascii_lowercase();
        l.contains("404")
            || l.contains("not found")
            || w.contains("未找到")
            || w.contains("资源缺失")
            || w.contains("未加载")
            || w.contains("字体")
            || w.contains("回退")
            || w.contains("降级")
            || w.contains("未收敛")
            || w.contains("无限动画")
            || l.contains("infinite")
            || w.contains("超时")
            || w.contains("丢弃")
            || l.contains("transparent_ignored")
            || w.contains("透明背景已忽略")
    })
}

fn jesc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\'' => out.push_str("\\u0027"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// 取消指令监听核心(可测纯逻辑):从逐行读取器读指令,单独一行
/// `c` 或 `q`(大小写不敏感)→ 触发协作取消并经 `notify` 提示。
/// EOF / IO 错误静默结束(不取消——stdin 关闭是脚本调用的常态)。
/// 返回是否因收到取消指令而退出。
fn listen_cancel_commands<R: std::io::BufRead>(
    r: &mut R,
    token: &vb_kiln::cancel::CancelToken,
    notify: &mut dyn FnMut(&str),
) -> bool {
    let mut line = String::new();
    loop {
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) => return false,
            Ok(_) => {
                if matches!(line.trim().to_ascii_lowercase().as_str(), "c" | "q") {
                    token.cancel();
                    notify("已请求取消:导出将在最近的帧/分段边界尽快停止(不留半截产物文件)…");
                    return true;
                }
                // 其他行忽略:stdin 可能承载无关输出,不做语义猜测
            }
            Err(_) => return false,
        }
    }
}

/// 拉起 stdin 取消监听线程(仅 export 子命令;阻塞读不碍导出,进程
/// 退出时线程随内核回收)。标准库 thread + stdin,零新依赖。
fn spawn_cancel_listener(token: vb_kiln::cancel::CancelToken) {
    std::thread::spawn(move || {
        let mut r = std::io::stdin().lock();
        let _ = listen_cancel_commands(&mut r, &token, &mut |msg| eprintln!("{msg}"));
    });
}

/// 车道失败统一收口(三态判定):取消令牌已置位或错误串带取消标记
/// → 结构化 cancelled JSON + 退出码 130;真失败 → 沿用既有
/// {"ok":false,...} + 退出码 4(失败码不变,下游兼容)。
fn lane_failure_exit(cancel: &vb_kiln::cancel::CancelToken, msg: &str) -> i32 {
    if cancel.is_cancelled() || vb_kiln::cancel::CancelState::of_error(msg).is_cancelled() {
        eprintln!(
            "{{\"ok\":false,\"cancelled\":true,\"error\":\"{}\"}}",
            jesc(msg)
        );
        EXIT_CANCELLED
    } else {
        eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(msg));
        4
    }
}

/// native 车道(KilnError)失败收口:同 lane_failure_exit 的三态判定。
fn native_failure_exit(cancel: &vb_kiln::cancel::CancelToken, e: &vb_kiln::KilnError) -> i32 {
    lane_failure_exit(cancel, &e.to_string())
}

/// 统一成功落盘口:写前检查取消 + `write_atomic_cancellable`(逐块轮询 +
/// begin_commit 原子提交门禁)。提交前取消返回 rc=130,旧目标逐字节不变、
/// 临时文件由原子写入器清除。
fn write_output_atomic(
    cancel: &vb_kiln::cancel::CancelToken,
    output: &std::path::Path,
    bytes: &[u8],
) -> Result<(), i32> {
    if cancel.is_cancelled() {
        return Err(lane_failure_exit(cancel, "写入前取消"));
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let token = cancel.clone();
    match vb_common::atomic::write_atomic_cancellable(
        output,
        bytes,
        || token.is_cancelled(),
        || !token.is_cancelled(),
    ) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted || cancel.is_cancelled() => {
            Err(lane_failure_exit(cancel, "提交前取消"))
        }
        Err(e) => {
            eprintln!(
                "{{\"ok\":false,\"error\":\"写文件失败:{}\"}}",
                jesc(&e.to_string())
            );
            Err(4)
        }
    }
}

fn main() {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            use clap::error::ErrorKind;
            match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                    let _ = e.print();
                    std::process::exit(if e.use_stderr() { 2 } else { 0 });
                }
                _ => {
                    let detail = e.to_string();
                    let detail = detail.trim();
                    eprintln!(
                        "{{\"ok\":false,\"error\":\"参数解析失败:{}\"}}",
                        jesc(detail)
                    );
                    std::process::exit(2);
                }
            }
        }
    };
    let code = match cli.cmd {
        Cmd::Export {
            sources,
            output,
            format,
            width,
            scale,
            transparent,
            max_wait,
            height,
            engine,
            vector,
            jpeg_quality,
            fps,
            duration,
            r#loop,
            bitrate,
            gop,
            bf,
            pix_fmt,
            no_color_tags,
            workers,
            profile,
            cpu_budget,
            priority,
            no_cache,
            no_dedup,
            gpu,
            img,
            jpeg_q,
            encoder,
            wall,
            seek_fn,
            seek_hook,
            sampling,
            no_gpu,
            webgpu,
            render,
        } => run_export(
            sources,
            output,
            format,
            width,
            scale,
            transparent,
            max_wait,
            height,
            engine,
            vector,
            jpeg_quality,
            fps,
            duration,
            r#loop,
            bitrate,
            gop,
            bf,
            pix_fmt,
            no_color_tags,
            workers,
            profile,
            cpu_budget,
            priority,
            no_cache,
            no_dedup,
            gpu,
            img,
            jpeg_q,
            encoder,
            wall,
            seek_fn.or(seek_hook),
            sampling,
            no_gpu,
            webgpu,
            render,
        ),
        Cmd::Import { source, output } => run_import(source, output),
        Cmd::Img { op } => run_img(op),
        Cmd::Selfcheck => run_selfcheck(),
    };
    std::process::exit(code);
}

/// 车道放行计划(EXP-13 单一权威点):auto/browser/native × 格式 ×
/// 矢量路线 × 渲染路线的放行矩阵此前散落 run_export 六处
/// (want_dom / anim 门 / webcodecs 门 / static 门 / browser 白名单 /
/// dom-光栅错配告警),调整一处漏一处即车道矩阵漂移。本函数**纯判定**,
/// 无 IO 无副作用;执行侧(降级标记、JSON、退出码)只按计划行动。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LanePlan {
    /// 矢量 dom 路线(AI/PDF/SVG/EPS × vector auto/dom × 非 native)。
    try_dom: bool,
    /// dom 失败后允许降级(vector=dom 为显式指定,失败即硬失败)。
    dom_degradable: bool,
    /// `--vector dom` 用在光栅格式上(预期路线错配:发警告不阻断)。
    dom_on_raster: bool,
    /// 动画浏览器车道(GIF/MP4 × 非 native)。
    try_anim: bool,
    /// MP4 先试 WebCodecs(auto/webcodecs;GIF 调色板需全帧统计不走)。
    try_webcodecs: bool,
    /// 静态截图车道(PNG/JPG/PDF/AI × 非 native)。
    try_static: bool,
    /// `--engine browser` 但格式不被静态车道支持(PNG/JPG/PDF/AI 之外):
    /// 全部浏览器路线尝试后按参数错误退出(保持既有放行次序)。
    browser_static_mismatch: bool,
}

fn resolve_engine_mode(
    engine: &str,
    format: &str,
    webgpu: bool,
    no_gpu: bool,
) -> Result<String, String> {
    let requested = engine.trim().to_ascii_lowercase();
    if !webgpu {
        return Ok(requested);
    }
    if no_gpu {
        return Err("--webgpu 与 --no-gpu 冲突".into());
    }
    if requested == "native" {
        return Err("--webgpu 需要浏览器引擎,不能与 --engine native 同用".into());
    }
    if !matches!(requested.as_str(), "auto" | "browser") {
        return Err("--webgpu 的 --engine 仅支持 auto|browser".into());
    }
    let format = format.to_ascii_uppercase();
    if !matches!(format.as_str(), "PNG" | "GIF" | "MP4") {
        return Err("--webgpu 当前仅支持 PNG/GIF/MP4 浏览器导出".into());
    }
    Ok("browser".into())
}

impl LanePlan {
    /// `render` 非法仅在动画车道确实参与时才报错(与既有行为一致)。
    fn resolve(fmt_upper: &str, engine: &str, vector: &str, render: &str) -> Result<Self, String> {
        let native = engine == "native";
        if matches!(vector, "dom-v2" | "strict") && (native || !matches!(fmt_upper, "PDF" | "AI")) {
            return Err(format!("--vector {vector} 仅支持浏览器 PDF 和 AI 导出"));
        }
        let static_formats = matches!(fmt_upper, "PNG" | "JPG" | "JPEG" | "PDF" | "AI");
        let plan = LanePlan {
            try_dom: matches!(fmt_upper, "AI" | "PDF" | "SVG" | "EPS")
                && matches!(vector, "auto" | "dom" | "dom-v2" | "strict")
                && !native,
            dom_degradable: !matches!(vector, "dom" | "dom-v2" | "strict"),
            dom_on_raster: vector == "dom" && matches!(fmt_upper, "PNG" | "JPG"),
            try_anim: matches!(fmt_upper, "GIF" | "MP4") && !native,
            try_webcodecs: fmt_upper == "MP4" && matches!(render, "auto" | "webcodecs"),
            try_static: static_formats && !native,
            browser_static_mismatch: engine == "browser" && !static_formats,
        };
        if plan.try_anim && !matches!(render, "auto" | "webcodecs" | "screenshot") {
            return Err(format!(
                "--render 取值须为 auto|webcodecs|screenshot(当前 {render})"
            ));
        }
        Ok(plan)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_export(
    sources: Vec<PathBuf>,
    output: PathBuf,
    format: Option<String>,
    width: u32,
    scale: u32,
    transparent: bool,
    max_wait: Option<f32>,
    height: u32,
    engine: String,
    vector: String,
    jpeg_quality: u8,
    fps: u32,
    duration: f64,
    r#loop: u16,
    bitrate: Option<u32>,
    gop: Option<u32>,
    bf: Option<u32>,
    pix_fmt: Option<String>,
    no_color_tags: bool,
    workers: u32,
    profile: String,
    cpu_budget: u32,
    priority: String,
    no_cache: bool,
    no_dedup: bool,
    gpu: bool,
    img: String,
    jpeg_q: u8,
    encoder: String,
    wall: bool,
    seek_fn: Option<String>,
    sampling: Option<String>,
    no_gpu: bool,
    webgpu: bool,
    render: String,
) -> i32 {
    let t0 = Instant::now();
    // 协作取消(硬骨头 #6):export 期间监听 stdin,单独一行 c/q 触发;
    // 令牌全链路透传(动画/WebCodecs/GIF 内存车道 + native 写出器)
    let cancel = vb_kiln::cancel::CancelToken::new();
    spawn_cancel_listener(cancel.child());
    // EXP-02:--max-wait 接线 —— None/0 = 各阶段默认上限(旧口径)。
    // 覆盖静态车道(settle/截图/printToPDF)与 dom 采集车道;动画车道
    // 总时长 = 帧数/fps 属产物语义,不套此预算(逐帧等待本就有界)。
    if !duration.is_finite()
        || duration <= 0.0
        || fps == 0
        || duration * f64::from(fps) > 10_000_000.0
        || max_wait.is_some_and(|s| !s.is_finite() || s < 0.0 || s > 86400.0)
        || !(1..=100).contains(&jpeg_quality)
        || (wall && (sampling.is_some() || seek_fn.is_some()))
    {
        eprintln!("{{\"ok\":false,\"error\":\"片长、帧率、等待预算、JPEG 质量无效或实时与寻址选项冲突\"}}");
        return 2;
    }
    // --max-wait 0 = 同未给出(与 --help 契约一致);仅负数/超大值拒绝
    let max_wait = match max_wait {
        Some(v) if v == 0.0 => None,
        other => other,
    };
    let max_wait_budget = max_wait.map(std::time::Duration::from_secs_f32);
    let source = sources[0].clone(); // 单源兼容:各路线内部用第一源
    let dir = if source.is_dir() {
        source.clone()
    } else {
        match source.parent() {
            Some(p) if p.is_dir() => p.to_path_buf(),
            _ => PathBuf::from("."),
        }
    };
    // 单文件入口:直接以该文件导入(此前把父目录当项目根,强制要求
    // index.html,别名 HTML 一律报「目录中无 index.html」—— G1)
    let import_path = if source.is_dir() {
        dir.clone()
    } else {
        source.clone()
    };

    // 格式解析:--format 优先,否则扩展名
    let ext = output
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let fmt_str = format
        .as_deref()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| ext.clone());
    let Some(fmt) = Format::from_ext(&fmt_str) else {
        eprintln!(
            "{{\"ok\":false,\"error\":\"未知格式:{fmt_str}(支持 PNG/JPG/GIF/MP4/SVG/PDF/EPS/AI/PPTX)\"}}"
        );
        return 2;
    };

    // 取消先决检查:监听线程已收到 c/q(如脚本预先写入 stdin)则不起跑
    if cancel.is_cancelled() {
        return lane_failure_exit(&cancel, "导出已取消(起跑前)");
    }

    // ---------------- 车道 B(浏览器车道,ADR-0020):PNG/JPG/PDF/AI 高保真导出 ----------------
    // auto=浏览器可用即用(保真优先);browser=强制;native=跳过本段
    let vector_mode = vector.trim().to_ascii_lowercase();
    let strict_vector = vector_mode == "strict";
    let render_mode = render.trim().to_ascii_lowercase();
    let fmt_up = fmt_str.to_uppercase();
    // 显式 WebGPU 是能力要求,auto 不得静默切回不支持原始上游 shader 的自研车道。
    let engine_mode = match resolve_engine_mode(&engine, &fmt_up, webgpu, no_gpu) {
        Ok(mode) => mode,
        Err(message) => {
            eprintln!("{{\"ok\":false,\"error\":\"{message}\"}}");
            return 2;
        }
    };
    // EXP-13:车道决策单一权威点 —— 放行矩阵(dom/anim/webcodecs/static/
    // browser 白名单/错配告警)在此一次算定,run_export 只按计划执行。
    let plan = match LanePlan::resolve(&fmt_up, &engine_mode, &vector_mode, &render_mode) {
        Ok(p) => p,
        Err(m) => {
            eprintln!("{{\"ok\":false,\"error\":\"{m}\"}}");
            return 2;
        }
    };
    // auto 车道失败后落到自研引擎的显式标记:自研引擎对真实海报页会丢照片/
    // 渐变/绝对定位(实测只剩系统字体堆叠),必须让调用方看得见,不能 ok:true
    // 静默混过去(Bug B)。`--engine native` 是用户主动选择,不算降级。
    let mut lane_fallback_native = false;
    // ---- P0-3 尺寸门:画板声明尺寸探测(与 vb_doc 导入器同一识别口径)----
    // 浏览器两道的取景尺寸不再依赖「有无 vb-artboard 标记」:显式标记与
    // P0-1 启发式容器同口径下发声明尺寸;缺显式标记只影响诚实降级标注。
    // 显式 --width/--height 仍最高优先(自定取景,保持 WPI 通用行为)。
    let probe = vb_kiln::abprobe::probe_artboard(&source);
    let lane_degraded_artboard = !probe.as_ref().is_some_and(|p| p.explicit);
    let lane_w = if width > 0 {
        width
    } else {
        probe.as_ref().and_then(|p| p.width).unwrap_or(0)
    };
    let lane_h = if height > 0 {
        height
    } else {
        probe.as_ref().and_then(|p| p.height).unwrap_or(0)
    };
    // 画板取景 = 宽来自画板声明(用户显式给宽则视为自定取景)
    let artboard_frame = width == 0 && probe.as_ref().is_some_and(|p| p.width.is_some());
    // ---- ADR-0021/ADR-0022:期望路线表(auto 的放行范围按格式显式定义)----
    // AI/SVG/EPS(可编辑矢量)→ dom;PDF(打印阅读 + 可编辑)→ dom;
    // PNG/JPG(光栅)→ 浏览器原生截屏,不入本闸门(ADR-0022:曾因 PNG 走
    // dom 使 G1 均分 99.93→93.94,消融证明 chrome 逐例复现历史分)。
    // 结构保证:整行文本一个 CID Tj(零逐字断字)、双 OCG 图层、零 Type3、
    // 渐变位图化(pdfium/AI 兼容)、blend 文字矢量救活。
    if plan.dom_on_raster {
        eprintln!("{{\"warn\":\"{fmt_str} 为光栅格式,期望路线为浏览器原生截屏(ADR-0022),--vector dom 不适用\"}}");
    }
    if plan.try_dom {
        let use_dom_v2 = matches!(vector_mode.as_str(), "dom-v2" | "strict")
            || (vector_mode == "auto" && matches!(fmt, Format::Pdf | Format::Ai));
        // 硬骨头 #3 收口:DOM 快照车道(单页/多页)接同一取消令牌——
        // 入口/采集/写出边界 + CDP 长等待分片轮询;stdin 'c' 一通道生效
        let dom_result = if use_dom_v2 {
            vb_kiln::scene::export(
                &sources,
                fmt,
                transparent,
                width,
                height,
                scale,
                cancel.child(),
                max_wait_budget,
            )
        } else if sources.len() > 1 {
            if !matches!(fmt, Format::Pdf | Format::Ai) {
                eprintln!(
                    "{{\"ok\":false,\"error\":\"多源导出仅支持可多页合体的 PDF/AI;{} 为单页格式,不支持多画板合并(请逐源导出或改用 PDF/AI)\"}}",
                    fmt_str.to_uppercase()
                );
                return 2;
            }
            vb_kiln::domexport::export_dom_pages_for_format_with_cancel(
                &sources,
                fmt,
                transparent,
                width,
                scale,
                height,
                Some(cancel.child()),
                max_wait_budget,
            )
        } else {
            vb_kiln::domexport::export_dom_with_cancel(
                &source,
                fmt,
                transparent,
                width,
                scale,
                height,
                Some(cancel.child()),
                max_wait_budget,
            )
        };
        match dom_result {
            Ok(out) => {
                for w in &out.warnings {
                    eprintln!("{{\"domwarn\":\"{}\"}}", jesc(w));
                }
                if strict_vector {
                    let kinds = out.report.warnings_by_kind();
                    let blocked = out.report.degraded
                        || !out.warnings.is_empty()
                        || out.meta.raster_count > 0
                        || kinds.get("unsupported_dropped").copied().unwrap_or(0) > 0
                        || kinds.get("image_missing").copied().unwrap_or(0) > 0
                        || kinds.get("raster_isolated").copied().unwrap_or(0) > 0;
                    if blocked {
                        eprintln!(
                            "{}",
                            serde_json::json!({
                                "ok": false,
                                "error": format!("--vector strict 拒绝导出:存在降级/栅格化/丢失原语(warnings={}, degraded={}, raster_items={}, warnings_by_kind={})",
                                    out.warnings.len(), out.report.degraded, out.meta.raster_count, kinds_json(&kinds)),
                                "degraded": out.report.degraded,
                                "warnings": out.warnings.len(),
                                "warnings_by_kind": kinds,
                                "raster_items": out.meta.raster_count
                            })
                        );
                        return 4;
                    }
                }
                if let Err(code) = write_output_atomic(&cancel, &output, &out.bytes) {
                    return code;
                }
                // 宽高口径与车道 B 一致:光栅 = 画板逻辑尺寸 × scale;矢量 = 逻辑尺寸
                let route = if use_dom_v2 { "dom-v2" } else { "dom" };
                let raster_out = matches!(fmt_str.to_uppercase().as_str(), "PNG" | "JPG");
                let (ow, oh) = if raster_out {
                    (out.width * scale as f64, out.height * scale as f64)
                } else {
                    (out.width, out.height)
                };
                let pages = if sources.len() > 1 { sources.len() } else { 1 };
                let json = format!(
                    "{{'ok':true,'format':'{}','path':'{}','width':{:.0},'height':{:.0},'scale':{},'transparent':{},'warnings':{},'degraded':{},'warnings_by_kind':{},'frames':1,'degraded_artboard':{},'bytes':{},'encode_ms':{},'engine':'browser-dom','browser':'{}','webgpu':false,'vector':'{route}','text_lines':{},'clip_demand':{},'raster_items':{},'sources_total':{},'pages':{}}}",
                    fmt_str.to_uppercase(),
                    jesc(&output.display().to_string()),
                    ow,
                    oh,
                    scale.clamp(1, 8),
                    transparent,
                    out.warnings.len(),
                    out.report.degraded,
                    kinds_json(&out.report.warnings_by_kind()),
                    lane_degraded_artboard,
                    out.bytes.len(),
                    0,
                    jesc(&out.browser),
                    out.meta.line_count,
                    out.meta.clip_demand,
                    out.meta.raster_count,
                    sources.len(),
                    pages,
                )
                .replace('\'', "\"");
                println!("{json}");
                return 0;
            }
            Err(e) => {
                let es = e.to_string();
                // 取消错误第一优先级短路:严禁进入降级链或打印误导 warn
                if cancel.is_cancelled()
                    || vb_kiln::cancel::CancelState::of_error(&es).is_cancelled()
                {
                    return lane_failure_exit(&cancel, &format!("DOM 快照路线失败:{es}"));
                }
                // 多源失败:禁止静默降级为仅含首源的单页稿覆盖旧目标
                if sources.len() > 1 {
                    return lane_failure_exit(
                        &cancel,
                        &format!("多源 DOM 导出失败(共 {} 源,保留旧目标):{es}", sources.len()),
                    );
                }
                if !plan.dom_degradable {
                    return lane_failure_exit(&cancel, &format!("DOM 快照路线失败:{es}"));
                }
                lane_fallback_native = true;
                eprintln!(
                    "{{\"warn\":\"DOM 快照路线失败,降级 printToPDF:{}\"}}",
                    jesc(&es)
                );
            }
        }
    }
    // ---- 车道 B 动画逐帧(WPI 理论):GIF/MP4 主路 ----
    // Lane K 静态求值只覆盖 4 类动画轨道(35 分根因),此处让动画在真
    // 浏览器里实时播放并按 1/fps 截屏;无浏览器/native 时降级 Lane K。
    if plan.try_anim {
        // 0.12.2 起动画车道默认 GPU 光栅;--no-gpu / VB_GPU=0 显式关闭
        let gpu_disabled_by_env = std::env::var("VB_GPU")
            .ok()
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off"));
        let out_gpu = webgpu || (!no_gpu && (gpu || !gpu_disabled_by_env));
        // --render 合法性已在 LanePlan::resolve 判定(EXP-13)
        let seek_norm = seek_fn.map(|f| f.trim().trim_start_matches("window.").trim().to_string());
        let draft = profile == "draft";
        if draft && (fmt_up != "MP4" || wall || render_mode == "webcodecs") {
            return lane_failure_exit(&cancel, "draft 仅支持确定性 MP4 截图导出");
        }
        if fmt_up == "MP4" {
            if let Err(e) = vb_kiln::os_throttle::apply(cpu_budget, priority == "normal") {
                eprintln!(
                    "{}",
                    serde_json::json!({"warn":format!("系统配额不可用，仅限制线程数：{e}")})
                );
            }
        }
        let fps = if draft { fps.min(15) } else { fps };
        let jpeg_q = if draft { jpeg_q.min(80) } else { jpeg_q };
        let anim_opts = vb_kiln::animlane::AnimPipeOpts {
            width,
            height,
            fps,
            duration_s: duration,
            scale,
            bitrate_kbps: bitrate.unwrap_or(8000),
            workers,
            gpu: out_gpu,
            webgpu,
            jpeg_quality: if img.eq_ignore_ascii_case("jpeg") {
                Some(jpeg_q.clamp(1, 100))
            } else {
                None
            },
            encoder: vb_kiln::animlane::EncChoice::parse(&encoder)
                .unwrap_or(vb_kiln::animlane::EncChoice::Auto),
            wall_clock: wall,
            seek_fn: seek_norm,
            sampling: sampling.as_deref().map(|s| {
                if s == "hold" {
                    vb_kiln::animlane::Sampling::Hold
                } else {
                    vb_kiln::animlane::Sampling::Loop
                }
            }),
            ready_budget: max_wait_budget,
            gif_fallback_loops: r#loop,
            cancel: Some(cancel.child()),
            gop,
            b_frames: bf,
            pix_fmt: pix_fmt.clone(),
            color_tags: !no_color_tags,
            transparent,
        };
        // WebCodecs：纯画布页内编码，上传后转换 Annex B 并用 FFmpeg 封装。
        // auto 遇到不支持的配置或不合格的画布时自动回退
        // 截图车道;仅 MP4(GIF 调色板需全帧统计,仍走截图车道)。
        if plan.try_webcodecs && !wall && !draft {
            match vb_kiln::webcodecs_lane::export_webcodecs_file(&source, &anim_opts, &output) {
                Ok(out) => {
                    for w in &out.warnings {
                        eprintln!("{{\"domwarn\":\"{}\"}}", jesc(w));
                    }
                    let file_len = match std::fs::metadata(&output) {
                        Ok(meta) => meta.len(),
                        Err(e) => return lane_failure_exit(&cancel, &e.to_string()),
                    };
                    let anim_cov = out
                        .anim_coverage
                        .as_ref()
                        .map(|c| c.to_json().to_string())
                        .unwrap_or_else(|| "null".into());
                    let instances_json = vb_kiln::report::InstanceStats::array_json(&out.instances);
                    let resolved_w = if width > 0 {
                        width
                    } else if lane_w > 0 {
                        lane_w
                    } else {
                        vb_browser::limits::VIEWPORT_FALLBACK_PX
                    };
                    let resolved_h = if height > 0 {
                        height
                    } else if lane_h > 0 {
                        lane_h
                    } else {
                        resolved_w
                    };
                    let degraded = warnings_imply_degraded(&out.warnings);
                    let json = format!(
                        "{{'ok':true,'format':'{}','path':'{}','width':{},'height':{},'scale':{},'transparent':{},'warnings':{},'frames':{},'degraded':{},'degraded_artboard':{},'anim_coverage':{},'instances':{},'bytes':{},'encode_ms':{},'engine':'browser-anim-webcodecs','browser':'{}','encoder':'{}','gpu':{},'webgpu':{}}}",
                        fmt_str.to_uppercase(),
                        jesc(&output.display().to_string()),
                        resolved_w,
                        resolved_h,
                        scale.clamp(1, 8),
                        transparent,
                        out.warnings.len(),
                        out.frames,
                        degraded,
                        lane_degraded_artboard,
                        anim_cov,
                        instances_json,
                        file_len,
                        t0.elapsed().as_millis(),
                        jesc(&out.browser),
                        jesc(out.encoder_used.as_deref().unwrap_or("h264")),
                        out_gpu,
                        webgpu,
                    )
                    .replace('\'', "\"");
                    println!("{json}");
                    return 0;
                }
                Err(e) => {
                    if cancel.is_cancelled()
                        || vb_kiln::cancel::CancelState::of_error(&e).is_cancelled()
                    {
                        return lane_failure_exit(&cancel, &format!("WebCodecs 车道失败:{e}"));
                    }
                    if render_mode == "webcodecs"
                        || e.contains("seek failed")
                        || e.contains("READY")
                    {
                        return lane_failure_exit(&cancel, &format!("WebCodecs 车道失败:{e}"));
                    }
                    eprintln!("{{\"warn\":\"WebCodecs 车道不可用({e}),回退截图车道\"}}");
                }
            }
        }
        if fmt_up == "MP4" && !wall {
            // 截图与硬件编码独立选择。自动截图默认软件光栅，避免无显示器时的 GPU 同步等待。
            let mut screenshot_opts = anim_opts;
            // 仅截图路线以零表示自动质量，显式码率优先。
            screenshot_opts.bitrate_kbps = bitrate.unwrap_or(0);
            screenshot_opts.gpu =
                webgpu || (!no_gpu && vb_browser::browser::gpu_requested(Some(gpu).filter(|v| *v)));
            return match vb_kiln::anim_pool::export(
                &source,
                &output,
                &screenshot_opts,
                draft,
                cpu_budget,
                !no_cache,
                !no_dedup,
            ) {
                Ok(mut info) => {
                    info["encode_ms"] = serde_json::json!(t0.elapsed().as_millis());
                    println!("{info}");
                    0
                }
                Err(e) => lane_failure_exit(&cancel, &format!("动画浏览器路线失败:{e}")),
            };
        }
        // GIF 必须走内存车道(全帧统计调色板):export_anim_pipe 永远产
        // H.264 MP4 字节,0.13.1 前浏览器车道 GIF 会把 MP4 流写进 .gif 文件
        // (且输出格式随 ffmpeg 是否在场漂移)。
        let anim = if matches!(fmt, vb_kiln::writer::Format::Gif) {
            vb_kiln::animlane::export_anim_inmemory(
                &source,
                vb_kiln::writer::Format::Gif,
                r#loop,
                &anim_opts,
            )
        } else {
            vb_kiln::animlane::export_anim_file(&source, &anim_opts, &output)
        };
        match anim {
            Ok(out) => {
                for w in &out.warnings {
                    eprintln!("{{\"domwarn\":\"{}\"}}", jesc(w));
                }
                if cancel.is_cancelled() {
                    return lane_failure_exit(&cancel, "写入前取消");
                }
                if fmt_up == "MP4" && out.bytes.is_empty() && cancel.is_cancelled() {
                    return lane_failure_exit(&cancel, "提交前取消");
                }
                let file_len = if fmt_up == "MP4" {
                    match std::fs::metadata(&output) {
                        Ok(meta) => meta.len(),
                        Err(e) => return lane_failure_exit(&cancel, &e.to_string()),
                    }
                } else {
                    if let Err(code) = write_output_atomic(&cancel, &output, &out.bytes) {
                        return code;
                    }
                    out.bytes.len() as u64
                };
                let anim_cov = out
                    .anim_coverage
                    .as_ref()
                    .map(|c| c.to_json().to_string())
                    .unwrap_or_else(|| "null".into());
                let instances_json = vb_kiln::report::InstanceStats::array_json(&out.instances);
                let resolved_w = out.width.unwrap_or(if width > 0 {
                    width
                } else if lane_w > 0 {
                    lane_w
                } else {
                    vb_browser::limits::VIEWPORT_FALLBACK_PX
                });
                let resolved_h = out.height.unwrap_or(if height > 0 {
                    height
                } else if lane_h > 0 {
                    lane_h
                } else {
                    resolved_w
                });
                let actual_transparent = out.transparent.unwrap_or(transparent);
                let degraded = warnings_imply_degraded(&out.warnings)
                    || (transparent && !actual_transparent);
                let json = format!(
                    "{{'ok':true,'format':'{}','path':'{}','width':{},'height':{},'scale':{},'transparent':{},'warnings':{},'frames':{},'degraded':{},'degraded_artboard':{},'anim_coverage':{},'instances':{},'bytes':{},'encode_ms':{},'engine':'browser-anim','browser':'{}','encoder':'{}','gpu':{},'webgpu':{}}}",

                    fmt_str.to_uppercase(),
                    jesc(&output.display().to_string()),
                    resolved_w,
                    resolved_h,
                    scale.clamp(1, 8),
                    actual_transparent,
                    out.warnings.len(),
                    out.frames,
                    degraded,
                    lane_degraded_artboard,
                    anim_cov,
                    instances_json,
                    file_len,
                    t0.elapsed().as_millis(),
                    jesc(&out.browser),
                    jesc(out.encoder_used.as_deref().unwrap_or("unknown")),
                    out_gpu,
                    webgpu,
                )
                .replace('\'', "\"");
                println!("{json}");
                return 0;
            }
            Err(e) => {
                if engine_mode == "browser" {
                    return lane_failure_exit(&cancel, &format!("动画浏览器路线失败:{e}"));
                }
                // 自研逐帧(Lane K)只覆盖 4 类动画轨道,对真实动画页面
                // 的产物是"1 帧 + 尺寸瞎猜"的废片(下游实测教训)——
                // 宁可显式失败并给原因,不做静默降级。确要 Lane K 的
                // 场景请显式 --engine native。
                return lane_failure_exit(
                    &cancel,
                    &format!(
                        "动画浏览器路线失败:{e};自研引擎只覆盖 4 类轨道,不再静默降级出废片。可设 VB_BROWSER_PATH 指定浏览器后重试,或显式 --engine native 接受降级产物"
                    ),
                );
            }
        }
    }
    if plan.browser_static_mismatch {
        eprintln!("{{\"ok\":false,\"error\":\"浏览器车道仅支持 PNG/JPG/PDF/AI,格式 {fmt_str} 请用 auto/native\"}}");
        return 2;
    }
    if plan.try_static {
        // EXP-05:白名单判定已上收 resolve_lane;此处解析失败按参数契约
        // 退出码 2 报错,不再 expect(退出码 101 漂移)。
        let jpg = matches!(fmt_up.as_str(), "JPG" | "JPEG");
        let transparent = transparent && !jpg;
        let Some(lane_format) = vb_browser::LaneFormat::parse(if jpg { "PNG" } else { &fmt_str })
        else {
            eprintln!(
                "{{\"ok\":false,\"error\":\"格式 {fmt_str} 不被浏览器静态车道支持(PNG/JPG/PDF/AI)\"}}"
            );
            return 2;
        };
        let req = vb_browser::LaneRequest {
            format: lane_format,
            width: lane_w,
            height: lane_h,
            scale: scale.clamp(1, 8),
            transparent,
            artboard: artboard_frame,
            artboard_index: 0,
            webgpu,
        };
        // 硬骨头 #3 收口:单页 PNG/JPG/PDF/AI 截图车道接取消令牌——CDP 长等待
        // (截图 180s/printToPDF 300s)分片轮询,stdin 'c' 同通道生效;
        // 取消路径浏览器整树收割 + 产物不落盘(lane_failure_exit 三态收口)
        let probe: vb_browser::CancelProbe = {
            let t = cancel.clone();
            std::sync::Arc::new(move || t.is_cancelled())
        };
        match vb_browser::export_source_cancellable_bounded(&source, &req, probe, max_wait_budget) {
            Ok(mut outcome) => {
                if jpg {
                    outcome.bytes =
                        match vb_kiln::formats::jpg::from_png(&outcome.bytes, jpeg_quality) {
                            Ok(bytes) => bytes,
                            Err(e) => {
                                return lane_failure_exit(&cancel, &format!("JPEG 编码失败:{e}"))
                            }
                        };
                }
                if cancel.is_cancelled() {
                    return lane_failure_exit(&cancel, "写入前取消");
                }
                // 车道 B 告警逐条留痕:此前只报计数,告警内容被吞,
                // 违反「降级必须可观测」(ADR-0046)
                for w in &outcome.warnings {
                    eprintln!("{{\"domwarn\":\"{}\"}}", jesc(w));
                }
                if let Err(code) = write_output_atomic(&cancel, &output, &outcome.bytes) {
                    return code;
                }
                let degraded = warnings_imply_degraded(&outcome.warnings);
                let json = format!(
                    "{{'ok':true,'format':'{}','path':'{}','width':{},'height':{},'scale':{},'transparent':{},'warnings':{},'frames':1,'degraded':{},'degraded_artboard':{},'bytes':{},'encode_ms':{},'engine':'browser','browser':'{}','webgpu':{}}}",

                    fmt_str.to_uppercase(),
                    jesc(&output.display().to_string()),
                    outcome.width,
                    outcome.height,
                    req.scale,
                    transparent,
                    outcome.warnings.len(),
                    degraded,
                    lane_degraded_artboard,
                    outcome.bytes.len(),
                    t0.elapsed().as_millis(),
                    jesc(&outcome.engine_hint),
                    webgpu,
                )
                .replace('\'', "\"");
                println!("{json}");
                return 0;
            }
            Err(e) => {
                let es = e.to_string();
                if cancel.is_cancelled()
                    || vb_kiln::cancel::CancelState::of_error(&es).is_cancelled()
                {
                    return lane_failure_exit(&cancel, &format!("浏览器车道失败:{es}"));
                }
                if engine_mode == "browser" {
                    return lane_failure_exit(&cancel, &format!("浏览器车道失败:{es}"));
                }
                lane_fallback_native = true;
                eprintln!(
                    "{{\"warn\":\"浏览器车道不可用,降级自研引擎:{}\"}}",
                    jesc(&es)
                );
            }
        }
    }
    // ---------------- 车道 K(自研引擎):原有路径 ----------------

    let mut imported = match import_project(&import_path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "{{\"ok\":false,\"error\":\"导入失败:{}\"}}",
                jesc(&e.to_string())
            );
            return 3;
        }
    };
    let Some(ab) = imported.doc.artboards.first().copied() else {
        eprintln!("{{\"ok\":false,\"error\":\"项目无画板\"}}");
        return 3;
    };

    // 项目 webfont(@font-face)注册:家庭+字重 → 字体文件。
    // woff2(压缩容器,ttf 解析器不识别)自动尝试同名 .ttf/.otf——
    // GEO 存量项目 @font-face 全为 woff2,不回退则中文整篇走系统兜底
    // COUP-06:字体注册收进本任务私有实例并进入线程作用域(布局/光栅在
    // 本线程随后进行);实例随 run_export 结束销毁,跨项目零残留。
    // DOC-10:读盘失败不再静默——如实打 warn 行(CLI 契约 stderr JSON)。
    let fonts = std::sync::Arc::new(vb_render::text::FontRegistry::new());
    for f in &imported.font_faces {
        let path = dir.join(&f.src);
        let is_woff2 = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("woff2") || e.eq_ignore_ascii_case("woff"))
            .unwrap_or(false);
        if is_woff2 {
            let mut registered = false;
            for ext in ["ttf", "otf"] {
                let cand = path.with_extension(ext);
                if cand.is_file() {
                    if let Err(e) = fonts.register_font_file(&f.family, f.weight, cand) {
                        eprintln!("{{\"warn\":\"{}\"}}", jesc(&e));
                    }
                    registered = true;
                    break;
                }
            }
            if registered {
                continue;
            }
        }
        if let Err(e) = fonts.register_font_file(&f.family, f.weight, path) {
            eprintln!("{{\"warn\":\"{}\"}}", jesc(&e));
        }
    }
    let _font_scope = vb_render::text::enter_font_scope(fonts);

    // 文档流布局求值(M1.0):flow/flex/absolute → 具体矩形写回 geom;
    // 矢量模式文档(全显式定位)求值结果与作者输入一致,无副作用
    let synthetic = imported.synthetic_artboard;
    // P0-1:缺 vb-artboard 标记(合成兜底或启发式识别)= 画板语义降级,
    // 结构化标记诚实输出(degraded_artboard),不静默
    let mut degraded_artboard = imported.warnings.iter().any(|w| w.contains("画板标记"));
    for w in &imported.warnings {
        eprintln!("{{\"warn\":\"{}\"}}", jesc(w));
    }
    for w in vb_layout::apply_to_doc(&mut imported.doc, ab, Some(&dir), synthetic) {
        // 画板尺寸回填 / 裁剪 / grid 降级 = 合成画板与作者声明可能不一致,
        // 输出结构化标记供脚本判定(此前静默 ok:true,存量项目失真无告警)
        if w.contains("尺寸回填") || w.contains("裁剪") || w.contains("grid") {
            degraded_artboard = true;
        }
        eprintln!("{{\"warn\":\"{}\"}}", jesc(&w));
    }

    let req = ExportRequest {
        format: fmt,
        scale: scale.clamp(1, 8),
        transparent,
        jpeg_quality,
        fps,
        duration_s: duration as f32,
        gif_loops: r#loop,
        mp4_bitrate_kbps: bitrate.unwrap_or(8000),
        mp4_gop: gop,
        mp4_b_frames: bf,
        mp4_color_tags: !no_color_tags,
        mp4_pix_fmt: pix_fmt.clone(),
    };
    let (bytes, report) = match vb_kiln::export_artboard_with_cancel(
        &imported.doc,
        ab,
        &req,
        Some(&dir),
        Some(cancel.child()),
    ) {
        Ok(r) => r,
        Err(e) => {
            return native_failure_exit(&cancel, &e);
        }
    };
    // 原生库保留旧版 GIF 回退契约，CLI 不能将其作为 MP4 提交。
    if matches!(fmt, Format::Mp4) && bytes.get(4..8) != Some(b"ftyp") {
        return lane_failure_exit(&cancel, "ffmpeg 不可用或编码失败：未生成 MP4，保留原文件");
    }
    if let Err(code) = write_output_atomic(&cancel, &output, &bytes) {
        return code;
    }

    // 输出尺寸:光栅格式 = 像素;矢量格式 = 逻辑尺寸 × scale
    let logical_w = report.engine.len(); // 占位防 unused;实际宽高见下
    let _ = logical_w;
    let Some(ab_geom) = imported.doc.node(ab).map(|n| n.geom) else {
        // 结构不可达(ab 来自 artboards.first()),但按契约诚实收口而非 unwrap
        eprintln!("{{\"ok\":false,\"error\":\"画板节点缺失(内部状态不一致)\"}}");
        return 3;
    };
    let (w, h) = raster_dims_of(ab_geom, &req);
    let _ = width; // WPI 兼容:Kiln 以画板几何为准
    let _ = &report; // 下述 JSON 多处借用

    // VB-3/VB-5:动画覆盖矩阵与告警类别计数随结果输出(门禁可编程判定)
    let anim_cov = report
        .anim_coverage
        .as_ref()
        .map(|c| c.to_json().to_string())
        .unwrap_or_else(|| "null".into());
    let kinds = kinds_json(&report.warnings_by_kind());

    let json = format!(
        "{{'ok':true,'format':'{}','path':'{}','width':{},'height':{},'scale':{},'transparent':{},'warnings':{},'frames':{},'degraded':{},'warnings_by_kind':{},'anim_coverage':{},'degraded_artboard':{},'bytes':{},'encode_ms':{},'engine':'kiln','webgpu':false,'engine_fallback':{}}}",
        fmt_str.to_uppercase(),
        jesc(&output.display().to_string()),
        w,
        h,
        req.scale,
        transparent,
        report.warnings.len(),
        report.frame_count,
        report.degraded || lane_fallback_native,
        kinds,
        anim_cov,
        degraded_artboard,
        bytes.len(),
        t0.elapsed().as_millis(),
        lane_fallback_native
    )
    .replace('\'', "\"");
    println!("{json}");
    0
}

/// 输出宽高(与 ExportContext 一致的公式;EXP-05:改为对 geom 的全函数,
/// 节点缺失由调用方按退出码 3 收口,不再 unwrap)。
fn raster_dims_of(geom: vb_doc::model::Geom, req: &ExportRequest) -> (u32, u32) {
    let w = ((geom.w * req.scale as f64).round() as u32).max(1);
    let h = ((geom.h * req.scale as f64).round() as u32).max(1);
    (w, h)
}

fn run_import(source: PathBuf, output: PathBuf) -> i32 {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let assets = output.join("assets");
    let result = match ext.as_str() {
        // K2(05-11-2):pdfium 原生绑定仅桌面可用(wasm32 下不编译
        // import_pdf,见 lib.rs);落到 other 分支得到明确报错,不 panic。
        #[cfg(not(target_arch = "wasm32"))]
        "pdf" | "ai" => vb_kiln::import_pdf::import_pdf_to_doc(&source, Some(&assets))
            .map(|(doc, warns)| (doc, warns, Vec::<vb_kiln::KilnWarning>::new())),
        "svg" => vb_kiln::import_svg::import_svg_to_doc(&source, Some(&assets)),
        other => {
            eprintln!("{{\"ok\":false,\"error\":\"import 不支持 .{other}(支持 pdf/ai/svg)\"}}");
            return 2;
        }
    };
    match result {
        Ok((mut doc, mut warnings, typed)) => {
            // 布局求值:导入文档全为绝对定位,此调用保持几何并回填画板尺寸
            let abs: Vec<vb_doc::model::NodeId> = doc.artboards.clone();
            for &ab in &abs {
                warnings.extend(vb_layout::apply_to_doc(&mut doc, ab, Some(&output), true));
            }
            match vb_doc::export::write_project(&doc, &output) {
                Ok(files) => {
                    let list: Vec<String> = files
                        .iter()
                        .map(|p| jesc(&p.display().to_string().replace('\\', "/")))
                        .collect();
                    // 05-6:跳过/近似清单必须用户可见 —— 随结果 JSON 一并输出
                    // (此前 warnings 被静默丢弃,违反「导入不静默降级」)。
                    let warns: Vec<String> = warnings
                        .iter()
                        .map(|w| format!("\"{}\"", jesc(w)))
                        .collect();
                    // VB-4:import 结果与 export 同构 —— 强类型告警聚合为
                    // KilnReport,输出 degraded + warnings_by_kind(门禁可判定)。
                    let mut report = vb_kiln::KilnReport::new();
                    report.warnings = typed;
                    report.degraded = report.warnings.iter().any(|w| w.is_degrading());
                    let kinds = kinds_json(&report.warnings_by_kind());
                    println!(
                        "{{\"ok\":true,\"files\":[\"{}\"],\"count\":{},\"warnings\":[{}],\"degraded\":{},\"warnings_by_kind\":{}}}",
                        list.join("\",\""),
                        list.len(),
                        warns.join(","),
                        report.degraded,
                        kinds
                    );
                    0
                }
                Err(e) => {
                    eprintln!(
                        "{{\"ok\":false,\"error\":\"HTML 写出失败:{}\"}}",
                        jesc(&e.to_string())
                    );
                    4
                }
            }
        }
        Err(e) => {
            eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
            3
        }
    }
}

fn parse_box(s: &str) -> Result<(u32, u32, u32, u32), String> {
    let nums: Vec<u32> = s
        .split(',')
        .map(|v| {
            v.trim()
                .parse::<u32>()
                .map_err(|e| format!("坐标解析失败: {e}"))
        })
        .collect::<Result<_, _>>()?;
    if nums.len() != 4 {
        return Err(format!("--box 需要 4 个值 l,t,r,b: got {}", nums.len()));
    }
    Ok((nums[0], nums[1], nums[2], nums[3]))
}

fn run_img(op: ImgOp) -> i32 {
    use vb_kiln::img;
    match op {
        ImgOp::Crop {
            input,
            output,
            box_spec,
            trim,
        } => {
            let box_v = box_spec.as_deref().map(parse_box).transpose();
            let trim_v = trim.as_deref().map(img::parse_hex_color).transpose();
            match (box_v, trim_v) {
                (Ok(b), Ok(t)) => match img::crop(&input, &output, b, t) {
                    Ok(img) => {
                        println!(
                            "{{\"ok\":true,\"width\":{},\"height\":{}}}",
                            img.width(),
                            img.height()
                        );
                        0
                    }
                    Err(e) => {
                        eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
                        1
                    }
                },
                (Err(e), _) | (_, Err(e)) => {
                    eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
                    2
                }
            }
        }
        ImgOp::Stitch {
            inputs,
            output,
            direction,
            gap,
            bg,
            align,
        } => {
            let color = match img::parse_hex_color(&bg) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
                    return 2;
                }
            };
            let vertical = direction == "vertical";
            match img::stitch(&inputs, &output, vertical, gap, color, &align) {
                Ok(img) => {
                    println!(
                        "{{\"ok\":true,\"width\":{},\"height\":{}}}",
                        img.width(),
                        img.height()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
                    1
                }
            }
        }
        ImgOp::Blur {
            input,
            output,
            radius,
            box_spec,
        } => {
            let box_v = box_spec.as_deref().map(parse_box).transpose();
            match box_v {
                Ok(b) => match img::blur(&input, &output, radius, b) {
                    Ok(()) => {
                        println!("{{\"ok\":true}}");
                        0
                    }
                    Err(e) => {
                        eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
                        1
                    }
                },
                Err(e) => {
                    eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
                    2
                }
            }
        }
        ImgOp::Pad {
            input,
            output,
            width,
            height,
            bg,
            align,
        } => {
            let color = match img::parse_hex_color(&bg) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
                    return 2;
                }
            };
            match img::pad(&input, &output, width, height, color, &align) {
                Ok(()) => {
                    println!("{{\"ok\":true,\"width\":{width},\"height\":{height}}}");
                    0
                }
                Err(e) => {
                    eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
                    1
                }
            }
        }
        ImgOp::Info { input } => match img::info(&input) {
            Ok((w, h)) => {
                println!("{{\"ok\":true,\"width\":{w},\"height\":{h}}}");
                0
            }
            Err(e) => {
                eprintln!("{{\"ok\":false,\"error\":\"{}\"}}", jesc(&e.to_string()));
                1
            }
        },
    }
}

fn run_selfcheck() -> i32 {
    let t0 = Instant::now();
    // 内置最小样例:渐变卡片 + 文本 + 圆角按钮
    let mut doc = vb_doc::Document::new_empty("Kiln selfcheck", "zh-CN");
    let ab = doc.new_artboard("check", 320.0, 200.0);
    let sid_card = doc.alloc_sid();
    let card = doc.nodes.insert(vb_doc::model::Node::new(
        vb_doc::model::NodeKind::Box,
        "卡片",
        sid_card,
    ));
    {
        // EXP-05:节点均为本函数刚插入,访问失败属内部不一致——按退出码 3
        // 诚实收口,不 unwrap(退出码 101 漂移破坏脚本判定)。
        use vb_doc::model::Geom;
        let Some(n) = doc.nodes.get_mut(card) else {
            eprintln!("{{\"ok\":false,\"error\":\"selfcheck 内部不一致:节点缺失\"}}");
            return 3;
        };
        n.geom = Geom {
            x: 20.0,
            y: 20.0,
            w: 280.0,
            h: 120.0,
        };
        n.style_set("background-color", "rgb(16,185,129)"); // vb-token-ok selfcheck 样例数据
        n.style_set("border-radius", "12px");
        let Some(ab_node) = doc.nodes.get_mut(ab) else {
            eprintln!("{{\"ok\":false,\"error\":\"selfcheck 内部不一致:画板节点缺失\"}}");
            return 3;
        };
        ab_node.children.push(card);
        // (ab_node 借用随块内最后一次使用自然结束,再取 card 节点)
        let Some(card_node) = doc.nodes.get_mut(card) else {
            eprintln!("{{\"ok\":false,\"error\":\"selfcheck 内部不一致:节点缺失\"}}");
            return 3;
        };
        card_node.parent = Some(ab);
    }
    // 逐格式校验真实容器魔数(MP4 必须 ftyp;无 ffmpeg 时 native MP4
    // 只回退 GIF 流,不得再虚报 formats:9 全绿)
    let ffmpeg_ok = vb_kiln::frames::ffmpeg_available();
    let mut formats_ok = 0usize;
    let mut failed_formats: Vec<&'static str> = Vec::new();
    let mut mp4_magic = false;
    for fmt in Format::all() {
        let req = ExportRequest {
            format: fmt,
            scale: 1,
            fps: 6,
            duration_s: 0.5,
            ..Default::default()
        };
        let ok = match vb_kiln::export_artboard(&doc, ab, &req, None) {
            Ok((bytes, _)) => match fmt {
                Format::Png => bytes.starts_with(&[0x89, b'P', b'N', b'G']),
                Format::Jpg => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
                Format::Gif => bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a"),
                Format::Mp4 => {
                    let is_mp4 = bytes.get(4..8) == Some(b"ftyp");
                    if is_mp4 {
                        mp4_magic = true;
                    }
                    is_mp4 && ffmpeg_ok
                }
                Format::Svg => bytes.windows(4).any(|w| w == b"<svg"),
                Format::Pdf | Format::Ai => bytes.starts_with(b"%PDF-"),
                Format::Eps => bytes.starts_with(b"%!PS"),
                Format::Pptx => bytes.starts_with(b"PK"),
            },
            Err(_) => false,
        };
        if ok {
            formats_ok += 1;
        } else {
            failed_formats.push(fmt.ext());
        }
    }
    let mp4_available = mp4_magic && ffmpeg_ok;
    let passed = failed_formats.is_empty();
    // 浏览器车道探活(ADR-0020):发现 → 起进程 → 空页截图
    let browser_lane = match vb_browser::discover_browser(None) {
        Some(exe) => match vb_browser::browser::BrowserProcess::launch(&exe) {
            Ok(proc) => {
                let hint = proc.version();
                match vb_browser::page::PageSession::attach(&proc) {
                    Ok(mut page) => {
                        let shot = page
                            .set_device_metrics(64, 64, 1)
                            .and_then(|_| page.screenshot("png", None, None, false, false))
                            .is_ok();
                        page.close();
                        serde_json::Value::String(format!("ok({shot}) {hint}"))
                    }
                    Err(e) => serde_json::Value::String(format!("attach 失败: {e}")),
                }
            }
            Err(e) => serde_json::Value::String(format!("启动失败: {e}")),
        },
        None => serde_json::Value::String("missing(安装 Edge/Chrome 或设 VB_BROWSER_PATH)".into()),
    };
    // 编码器lane报告(诊断"GPU 没用上"类问题:硬件编码是否真的可用)
    let encoders =
        serde_json::Value::String(match vb_kiln::animlane::usable_encoder_chain().first() {
            Some(c) => {
                let tag = if *c == vb_kiln::animlane::EncChoice::X264 {
                    "CPU 编码器"
                } else {
                    "硬件编码器"
                };
                format!("{}({tag})", c.codec_name())
            }
            None => "none(无法导出 MP4，建议安装完整版 ffmpeg)".to_string(),
        });
    let failed_json = serde_json::to_string(&failed_formats).unwrap_or_else(|_| "[]".into());
    let json = format!(
        "{{'ok':{},'engine':'kiln','formats':{},'formats_total':9,'mp4_available':{},'failed_formats':{},'ms':{},'browser_lane':{},'encoder_lane':{}}}",
        passed,
        formats_ok,
        mp4_available,
        failed_json,
        t0.elapsed().as_millis(),
        browser_lane,
        encoders
    )
    .replace('\'', "\"");
    println!("{json}");
    if passed {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webgpu_request_forces_browser_and_is_scoped_to_browser_formats() {
        assert_eq!(
            resolve_engine_mode("auto", "PNG", true, false).as_deref(),
            Ok("browser")
        );
        assert_eq!(
            resolve_engine_mode("browser", "MP4", true, false).as_deref(),
            Ok("browser")
        );
        assert_eq!(
            resolve_engine_mode("auto", "MP4", false, false).as_deref(),
            Ok("auto")
        );
        assert!(resolve_engine_mode("native", "PNG", true, false).is_err());
        assert!(resolve_engine_mode("typo", "PNG", true, false).is_err());
        assert!(resolve_engine_mode("auto", "PDF", true, false).is_err());
        assert!(resolve_engine_mode("auto", "PNG", true, true).is_err());
    }

    /// EXP-13:车道放行矩阵钉死(ADR-0021/0022 的执行口径)。
    #[test]
    fn lane_plan_matrix() {
        // auto + PDF:dom 主路(可降级)+ static 兜底
        let p = LanePlan::resolve("PDF", "auto", "auto", "auto").unwrap();
        assert!(p.try_dom && p.dom_degradable && p.try_static);
        assert!(!p.try_anim && !p.browser_static_mismatch && !p.dom_on_raster);
        // --vector dom:失败即硬失败
        let p = LanePlan::resolve("PDF", "auto", "dom", "auto").unwrap();
        assert!(p.try_dom && !p.dom_degradable);
        // --vector dom 用在 PNG = 错配告警,且 dom 不放行(光栅不入闸门)
        let p = LanePlan::resolve("PNG", "auto", "dom", "auto").unwrap();
        assert!(p.dom_on_raster && !p.try_dom && p.try_static);
        // native:全部浏览器路线关闭
        let p = LanePlan::resolve("PDF", "native", "auto", "auto").unwrap();
        assert!(!p.try_dom && !p.try_anim && !p.try_static);
        // MP4 auto:动画 + webcodecs;GIF:无 webcodecs
        let p = LanePlan::resolve("MP4", "auto", "auto", "auto").unwrap();
        assert!(p.try_anim && p.try_webcodecs && !p.try_dom && !p.try_static);
        let p = LanePlan::resolve("GIF", "auto", "auto", "auto").unwrap();
        assert!(p.try_anim && !p.try_webcodecs);
        // engine=browser + SVG:dom 仍可试,static 白名单外 → 尝试后报错
        let p = LanePlan::resolve("SVG", "browser", "auto", "auto").unwrap();
        assert!(p.try_dom && !p.try_static && p.browser_static_mismatch);
        // engine=browser + PNG:正常静态车道
        let p = LanePlan::resolve("PNG", "browser", "auto", "auto").unwrap();
        assert!(p.try_static && !p.browser_static_mismatch);
    }

    /// EXP-13:--render 非法仅在动画车道参与时报错(native 不受影响)。
    #[test]
    fn lane_plan_render_validation() {
        assert!(LanePlan::resolve("MP4", "auto", "auto", "bogus").is_err());
        assert!(LanePlan::resolve("GIF", "auto", "auto", "bogus").is_err());
        // native 关闭动画车道:render 值不参与判定
        let p = LanePlan::resolve("MP4", "native", "auto", "bogus").unwrap();
        assert!(!p.try_anim);
        // 静态格式 + 非法 render:不报错(render 与该路线无关)
        assert!(LanePlan::resolve("PNG", "auto", "auto", "bogus").is_ok());
    }
    use std::io::Cursor;

    use vb_kiln::cancel::CancelToken;

    /// 进程内模拟 stdin:单独一行 c 触发协作取消(硬骨头 #6 CLI 入口)。
    #[test]
    fn listen_cancels_on_bare_c_line() {
        let token = CancelToken::new();
        let mut r = Cursor::new(b"hello\nc\nmore".to_vec());
        let mut notes: Vec<String> = Vec::new();
        let hit = listen_cancel_commands(&mut r, &token, &mut |m| notes.push(m.to_string()));
        assert!(hit, "c 行必须触发取消返回");
        assert!(token.is_cancelled());
        assert_eq!(notes.len(), 1, "取消时必须给 stderr 提示:{notes:?}");
        assert!(notes[0].contains("已请求取消"));
    }

    #[test]
    fn listen_accepts_q_and_case_insensitive_trimmed_lines() {
        for line in ["q", "Q", "  c  ", "\r\nq\r\n"] {
            let token = CancelToken::new();
            let mut r = Cursor::new(line.as_bytes().to_vec());
            let hit = listen_cancel_commands(&mut r, &token, &mut |_| {});
            assert!(hit, "行 {line:?} 应触发取消");
            assert!(token.is_cancelled());
        }
    }

    #[test]
    fn listen_eof_and_errors_do_not_cancel() {
        let token = CancelToken::new();
        let mut r = Cursor::new(b"export running\n".to_vec());
        let hit = listen_cancel_commands(&mut r, &token, &mut |_| {});
        assert!(!hit, "EOF 静默结束,不取消");
        assert!(!token.is_cancelled());
        // 空输入(脚本调用 stdin 关闭的常态)
        let token = CancelToken::new();
        let mut r = Cursor::new(Vec::new());
        assert!(!listen_cancel_commands(&mut r, &token, &mut |_| {}));
        assert!(!token.is_cancelled());
    }

    #[test]
    fn child_handle_sees_cancel_from_listener() {
        // 监听器拿派生句柄(与 run_export 同构),父令牌必须同步可见
        let parent = CancelToken::new();
        let child = parent.child();
        let mut r = Cursor::new(b"c\n".to_vec());
        assert!(listen_cancel_commands(&mut r, &child, &mut |_| {}));
        assert!(parent.is_cancelled());
    }

    /// 三态退出码:真失败 4(不变)/ 取消 130。
    #[test]
    fn failure_exit_codes_distinguish_cancelled_from_failed() {
        let token = CancelToken::new();
        assert_eq!(
            lane_failure_exit(&token, "ffmpeg 编码失败: …"),
            4,
            "真失败沿用退出码 4"
        );
        // 错误串带取消标记(车道返回)→ 130
        let token = CancelToken::new();
        assert_eq!(
            lane_failure_exit(&token, &vb_kiln::cancel::lane_cancelled("帧边界 12")),
            EXIT_CANCELLED
        );
        // 令牌已置位(即使错误串普通)→ 130:用户意图优先
        let token = CancelToken::new();
        token.cancel();
        assert_eq!(
            lane_failure_exit(&token, "动画浏览器路线失败:x"),
            EXIT_CANCELLED
        );
        assert_eq!(EXIT_CANCELLED, 130);
    }

    /// native 车道 KilnError::Cancelled → 130(经 to_string 走同一收口)。
    #[test]
    fn native_cancelled_error_maps_to_130() {
        let token = CancelToken::new();
        token.cancel();
        let e = vb_kiln::KilnError::Cancelled;
        assert_eq!(native_failure_exit(&token, &e), EXIT_CANCELLED);
        let token = CancelToken::new();
        let e = vb_kiln::KilnError::BadParam("scale".into());
        assert_eq!(native_failure_exit(&token, &e), 4);
    }
}
