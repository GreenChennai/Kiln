//! DOM 快照导出编排(ADR-0021):浏览器布局 → Kiln 矢量写入。
//!
//! 流程:静态服务挂载 → 浏览器 settle → domsnap(PaintList)+ 整页截图 →
//! @font-face 注册 → paintlist_to_document → export_artboard(AI/PDF)。
//! 文本按行建节点:写入器一行一个 CID Tj(零逐字断字)。

use std::path::{Path, PathBuf};

use crate::abprobe::viewport_plan;
use crate::dompaint::{paintlist_to_document, DomPaintMeta};
use crate::error::KilnWarning;
use crate::report::KilnReport;
use crate::{ExportRequest, Format};

pub struct DomExportResult {
    pub bytes: Vec<u8>,
    pub width: f64,
    pub height: f64,
    pub meta: DomPaintMeta,
    pub warnings: Vec<String>,
    pub browser: String,
    /// 结构化告警 + degraded(VB-1/VB-2/VB-5):AssetNotFound、
    /// InlineSvgRasterized、UnsupportedPropertyDropped 等的强类型来源,
    /// 供结果 JSON 输出 warnings_by_kind 与降级判定。
    pub report: KilnReport,
}

/// VB-1/VB-2:采集/转换期降级计数 → 强类型告警(format/lane 在此定型)。
/// - `not_found`:staticsrv 收集的 404 资源路径 → AssetNotFound;
/// - `meta.inline_svg_rasterized` → InlineSvgRasterized{format};
/// - `meta.transform3d_dropped` → UnsupportedPropertyDropped{prop:"transform"}。
pub fn meta_warnings(meta: &DomPaintMeta, fmt: Format, not_found: &[String]) -> Vec<KilnWarning> {
    let mut w = Vec::new();
    for src in not_found {
        w.push(KilnWarning::AssetNotFound { src: src.clone() });
    }
    if meta.inline_svg_rasterized > 0 {
        w.push(KilnWarning::InlineSvgRasterized {
            count: meta.inline_svg_rasterized as usize,
            format: fmt.ext(),
        });
    }
    if meta.transform3d_dropped > 0 {
        w.push(KilnWarning::UnsupportedPropertyDropped {
            prop: "transform".into(),
            count: meta.transform3d_dropped as usize,
            lane: "vector",
        });
    }
    w
}

/// 单源导出(AI 默认走此路线;PDF 可选)。不可取消兼容入口。
pub fn export_dom(
    source: &Path,
    format: Format,
    transparent: bool,
    width: u32,
    scale: u32,
    height: u32,
) -> Result<DomExportResult, String> {
    export_dom_with_cancel(
        source,
        format,
        transparent,
        width,
        scale,
        height,
        None,
        None,
    )
}

/// 可取消版单源导出(硬骨头 #3 静态快照车道收口):`cancel = Some` 时,
/// 入口/采集/写出三段边界 + 浏览器内全部 CDP 长等待(≤100ms 泵片轮询,
/// 见 `vb_browser::cancel`)均可协作中止;取消错误串带「导出已取消」
/// 前缀,三态可判;浏览器随作用域 Drop 整树收割,产物不写半截。
/// `max_wait`(EXP-02,`--max-wait`)= 采集/长等待总预算,收口同静态车道。
#[allow(clippy::too_many_arguments)]
pub fn export_dom_with_cancel(
    source: &Path,
    format: Format,
    transparent: bool,
    width: u32,
    scale: u32,
    height: u32,
    cancel: Option<crate::cancel::CancelToken>,
    max_wait: Option<std::time::Duration>,
) -> Result<DomExportResult, String> {
    // 入口边界:预取消不起静态服务、不拉浏览器(与 cancel_lanes 同风格)
    if let Some(t) = &cancel {
        if t.is_cancelled() {
            return Err(crate::cancel::lane_cancelled("DOM 快照车道入口"));
        }
    }
    let (mount_dir, html_path) = resolve_source(source)?;
    let srv = vb_browser::staticsrv::StaticServer::start(&mount_dir)?;
    let url = if source.is_dir() {
        srv.url_for_dir()?
    } else {
        let name = html_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("源文件名非法")?;
        format!("http://127.0.0.1:{}/{}", srv.port(), url_encode(name))
    };
    let prefix = format!("http://127.0.0.1:{}/", srv.port());

    let exe = vb_browser::discover_browser(None)
        .ok_or("未发现系统浏览器(Edge/Chrome);DOM 快照路线不可用")?;
    let proc = vb_browser::browser::BrowserProcess::launch(&exe)?;
    let browser_ver = proc.version();
    let mut page = vb_browser::page::PageSession::attach(&proc)?;
    // 采集/写出全链共用一个探针:CancelToken → CancelProbe 闭包
    if let Some(t) = &cancel {
        let t = t.clone();
        page.set_cancel_probe(std::sync::Arc::new(move || t.is_cancelled()));
    }
    // EXP-02:--max-wait 总预算(采集/长等待统一收口)
    if let Some(d) = max_wait {
        page.set_overall_deadline(std::time::Instant::now() + d);
    }
    // 采集视口(P0-3 尺寸门):显式 --width/--height 优先,否则按画板声明
    // 尺寸取景(abprobe,与导入器同一识别口径),再否则历史兜底 1080。
    // 此前视口宽固定 1080:1920 宽内容被裁掉 44%(PDF 页只剩 1080×1080)。
    let (vw, vh, artboard) = viewport_plan(source, width, height);
    // 视口高 = --height 锁定值(动画卡 100vh 型必须锁,否则 100vh 撑成视口宽)。
    // 采集 DSF:位图降级裁剪的分辨率上限;超长页(易拉宝 11812px)按 1 兜底,
    // 否则整页截图会超过浏览器单帧上限。矢量与图片项不受影响(后者原生分辨率)。
    let mut dsf = scale.clamp(1, 8);
    if (vh as u64 * dsf as u64) > vb_browser::limits::CAPTURE_MAX_EDGE_PX
        || (vw as u64 * dsf as u64) > vb_browser::limits::CAPTURE_MAX_EDGE_PX
    {
        dsf = 1;
    }
    page.set_device_metrics(vw, vh, dsf)?;
    page.navigate(&url)?;
    if artboard {
        // 画板即画布(P0-3):页边距属页面 chrome,重置后与画板声明几何对齐
        // (与 native 车道同语义;缺显式标记仍以 degraded_artboard 诚实标注)
        let _ = page.evaluate(vb_browser::page::BODY_MARGIN_RESET_JS, false);
        page.sleep(120);
    }
    page.wait_network_idle(std::time::Duration::from_secs(3));
    page.sleep(200);
    let cap = vb_browser::capture::capture_dom(&mut page, &url)?;
    page.close();
    drop(proc);

    // 视口宽对齐内容:重设一次视口为内容宽,让 fixed 元素矩形与内容同帧
    let mut warnings = cap.warnings.clone();

    // @font-face 注册(family 名与采集一致,写入器才能 CID 嵌入)。
    // COUP-06:实例作用域——注册进本任务私有实例并进入线程作用域,
    // 实例随导出任务生灭,跨项目零残留;并行分段 worker 各持实例,
    // 不再互踩进程级注册表(旧 clear_font_registry 全局副作用已除)。
    // DOC-10:读盘失败不再静默,失败清单如实并入导出告警。
    let fonts = std::sync::Arc::new(vb_render::text::FontRegistry::new());
    for (family, weight, path) in collect_font_faces(&html_path, &mount_dir) {
        if let Err(e) = fonts.register_font_file(&family, weight, path) {
            warnings.push(e);
        }
    }
    let _font_scope = vb_render::text::enter_font_scope(fonts);

    if std::env::var("KILN_DUMP_PAINTLIST").is_ok() {
        // 调试转储落系统临时目录(K4:不写源工程目录)
        let dump = std::env::temp_dir().join(vb_browser::limits::temp_name("paintlist", ".json"));
        eprintln!("{{\"domwarn\":\"paintlist dump: {}\"}}", dump.display());
        let _ = std::fs::write(
            dump,
            serde_json::to_string_pretty(&cap.list).unwrap_or_default(),
        );
    }
    let dom = paintlist_to_document(
        &cap.list,
        &mount_dir,
        Some(&cap.page_png),
        &prefix,
        dsf as f64,
        vh as f64,
        // 画板取景时声明宽是唯一真相(透明容器不产生绘制项,启发式会低估)
        if artboard { vw as f64 } else { 0.0 },
    )?;
    if std::env::var("KILN_DUMP_DRAWLIST").is_ok() {
        if let Ok(list) = vb_render::encode::encode_artboard_opts(&dom.doc, dom.artboard, false) {
            for (i, it) in list.items.iter().enumerate() {
                let fill = match &it.fill {
                    Some(vb_render::encode::FillDef::Solid(c)) => {
                        format!("solid({:.2},{:.2},{:.2},{:.2})", c[0], c[1], c[2], c[3])
                    }
                    Some(vb_render::encode::FillDef::LinearGradient { angle_css, stops }) => {
                        format!("linear({angle_css}) stops={}", stops.len())
                    }
                    Some(vb_render::encode::FillDef::RadialGradient { .. }) => "radial".into(),
                    Some(vb_render::encode::FillDef::ConicGradient { .. }) => "conic".into(),
                    None => "none".into(),
                };
                eprintln!("[draw{i}] {:?} {:?} {}", it.kind, it.rect, fill);
            }
        }
    }
    let (w, h) = (
        dom.doc
            .nodes
            .get(dom.artboard)
            .map(|n| n.geom.w)
            .unwrap_or(0.0),
        dom.doc
            .nodes
            .get(dom.artboard)
            .map(|n| n.geom.h)
            .unwrap_or(0.0),
    );
    let req = ExportRequest {
        format,
        // 几何是 CSS px:光栅按 --scale 放大(与车道 B 的像素口径一致),
        // 矢量写入器只用 logical_w/h,不受影响
        scale: scale.clamp(1, 8),
        transparent,
        ..Default::default()
    };
    let export_res = crate::export_artboard_with_cancel(
        &dom.doc,
        dom.artboard,
        &req,
        Some(&mount_dir),
        cancel.clone(),
    )
    .map_err(|e| format!("DOM 快照导出失败: {e}"));
    cleanup_intermediate(&dom.raster_dir);
    let (bytes, mut report) = export_res?;
    // VB-1/VB-2:404 与采集期降级并入强类型报告(先于 message 汇总,
    // 结果 JSON 的 warnings 计数因此包含它们)
    report
        .warnings
        .extend(meta_warnings(&dom.meta, format, &srv.take_not_found()));
    report.degraded |= report.warnings.iter().any(KilnWarning::is_degrading);
    warnings.extend(report.warnings.iter().map(|w| w.message()));
    warnings.extend(dom.meta.warnings.iter().cloned());
    Ok(DomExportResult {
        bytes,
        width: w,
        height: h,
        meta: dom.meta,
        warnings,
        browser: browser_ver,
        report,
    })
}

/// 副产物清理(K4):导出结束即删临时目录;`KILN_KEEP_INTERMEDIATE` 显式保留。
fn cleanup_intermediate(dir: &Option<std::path::PathBuf>) {
    if std::env::var("KILN_KEEP_INTERMEDIATE").is_ok() {
        return;
    }
    if let Some(d) = dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

pub fn resolve_source(source: &Path) -> Result<(PathBuf, PathBuf), String> {
    if source.is_dir() {
        for idx in ["index.html", "index.htm"] {
            let p = source.join(idx);
            if p.is_file() {
                return Ok((source.to_path_buf(), p));
            }
        }
        let mut htmls: Vec<PathBuf> = std::fs::read_dir(source)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"))
                    .unwrap_or(false)
            })
            .collect();
        htmls.sort();
        // 无 index 时取字母序第一个(与 vb_browser::staticsrv::resolve_index
        // 同口径):此前 pop() 取最后一个,PNG 车道与 PDF/AI 车道可能
        // 渲染同一目录的不同 HTML
        htmls
            .into_iter()
            .next()
            .map(|p| (source.to_path_buf(), p))
            .ok_or_else(|| format!("目录中无 HTML: {}", source.display()))
    } else {
        let parent = source
            .parent()
            .filter(|p| p.is_dir())
            .ok_or("源文件无父目录")?
            .to_path_buf();
        Ok((parent, source.to_path_buf()))
    }
}

/// 字体回退搜索目录:环境变量 VB_FONT_FALLBACK_DIRS(分号分隔)+ 内置常见位。
/// 场景:@font-face 只带 woff2 而 Rust 解析器只认 ttf/otf 时,按
/// 「同名 ttf → 同 stem ttf → weight 后缀名」在回退目录里找实体。
fn font_fallback_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var("VB_FONT_FALLBACK_DIRS")
        .unwrap_or_default()
        .split(';')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Ok(home) = std::env::var("USERPROFILE") {
        dirs.push(PathBuf::from(home).join(".agents/skills/artboard/fonts"));
    }
    dirs
}

fn weight_suffix(weight: u16) -> &'static str {
    match weight {
        100..=350 => "Light",
        351..=450 => "Regular",
        451..=550 => "Medium",
        551..=650 => "Semibold",
        651..=750 => "Bold",
        751..=850 => "Heavy",
        _ => "Black",
    }
}

/// 从 HTML(含内联 style)解析 @font-face:family/weight/src。
/// woff2/woff 回退链:同目录同名 ttf/otf → VB_FONT_FALLBACK_DIRS 全局搜
/// (同 stem → family 名 × weight 后缀,如 MiSans-Bold.ttf)。
fn collect_font_faces(html: &Path, base: &Path) -> Vec<(String, u16, PathBuf)> {
    let mut out = Vec::new();
    let Ok(text) = std::fs::read_to_string(html) else {
        return out;
    };
    let mut i = 0usize;
    while let Some(pos) = text[i..].find("@font-face") {
        let start = i + pos;
        let end = text[start..]
            .find('}')
            .map(|e| start + e)
            .unwrap_or(text.len());
        let block = &text[start..end.min(text.len())];
        let family = extract_quoted_after(block, "font-family")
            .or_else(|| extract_unquoted_after(block, "font-family"));
        let weight = extract_unquoted_after(block, "font-weight")
            .and_then(|w| w.trim().parse::<u16>().ok())
            .unwrap_or(400);
        let src =
            extract_quoted_after(block, "src").or_else(|| extract_unquoted_after(block, "src"));
        if let (Some(family), Some(src)) = (family, src) {
            let rel = src.split('?').next().unwrap_or(&src);
            let rel = rel.trim_start_matches("./");
            let path = base.join(rel);
            let resolved = if path.is_file() {
                Some(path)
            } else if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("woff2") | Some("woff")
            ) {
                ["ttf", "otf"]
                    .iter()
                    .map(|e| path.with_extension(e))
                    .find(|p| p.is_file())
                    .or_else(|| global_font_lookup(&family, weight))
            } else {
                None
            };
            if let Some(p) = resolved {
                out.push((family, weight, p));
            }
        }
        i = end;
    }
    out
}

/// 回退目录里按 family×weight 找实体字体(文件名模式 Family-Suffix.ttf)。
fn global_font_lookup(family: &str, weight: u16) -> Option<PathBuf> {
    let fam = family.trim().trim_matches('"').trim_matches('\'');
    let suffixes = [weight_suffix(weight), "Regular", "Bold"];
    for dir in font_fallback_dirs() {
        for sub in [
            "",
            "misans",
            "source-han-sans",
            "source-han-serif",
            "alibaba-puhuiti",
        ] {
            let root = if sub.is_empty() {
                dir.clone()
            } else {
                dir.join(sub)
            };
            if !root.is_dir() {
                continue;
            }
            for suffix in suffixes {
                let cand = root.join(format!("{fam}-{suffix}.ttf"));
                if cand.is_file() {
                    return Some(cand);
                }
                // 大小写不敏感兜底
                if let Ok(entries) = std::fs::read_dir(&root) {
                    for e in entries.flatten() {
                        let name = e.file_name().to_string_lossy().to_string();
                        if name.eq_ignore_ascii_case(&format!("{fam}-{suffix}.ttf")) {
                            return Some(e.path());
                        }
                    }
                }
            }
        }
    }
    None
}

fn extract_quoted_after(block: &str, prop: &str) -> Option<String> {
    let idx = block.find(prop)?;
    let rest = &block[idx + prop.len()..];
    let rest = rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let inner = &rest[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

fn extract_unquoted_after(block: &str, prop: &str) -> Option<String> {
    let idx = block.find(prop)?;
    let rest =
        block[idx + prop.len()..].trim_start_matches(|c: char| c == ':' || c.is_whitespace());
    let end = rest
        .find(|c: char| c == ';' || c == '}' || c.is_whitespace())
        .unwrap_or(rest.len());
    let v = rest[..end].trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 多源导出(N4 多画板):每源一页(浏览器采集 → 单页 PDF)→ 合并 →
/// AI 头在头部之内落笔。Illustrator 中 PDF 页 = 画板。不可取消兼容入口。
pub fn export_dom_pages(
    sources: &[PathBuf],
    transparent: bool,
    width: u32,
    scale: u32,
    height: u32,
) -> Result<DomExportResult, String> {
    export_dom_pages_for_format_with_cancel(
        sources,
        Format::Ai,
        transparent,
        width,
        scale,
        height,
        None,
        None,
    )
}

/// 可取消版多源导出(硬骨头 #3):逐源采集/写出边界 + CDP 长等待可中止。
/// `max_wait` 为**每个源**的采集预算(EXP-02;与单源口径一致)。
#[allow(clippy::too_many_arguments)]
pub fn export_dom_pages_with_cancel(
    sources: &[PathBuf],
    transparent: bool,
    width: u32,
    scale: u32,
    height: u32,
    cancel: Option<crate::cancel::CancelToken>,
    max_wait: Option<std::time::Duration>,
) -> Result<DomExportResult, String> {
    export_dom_pages_for_format_with_cancel(
        sources,
        Format::Ai,
        transparent,
        width,
        scale,
        height,
        cancel,
        max_wait,
    )
}

/// 格式感知的多源导出:仅 PDF/AI 可多页合体。SVG/EPS 等单页格式显式拒绝,
/// 绝不把 PDF+AI 头字节写进非 PDF 目标。
#[allow(clippy::too_many_arguments)]
pub fn export_dom_pages_for_format_with_cancel(
    sources: &[PathBuf],
    format: Format,
    transparent: bool,
    width: u32,
    scale: u32,
    height: u32,
    cancel: Option<crate::cancel::CancelToken>,
    max_wait: Option<std::time::Duration>,
) -> Result<DomExportResult, String> {
    if !matches!(format, Format::Pdf | Format::Ai) {
        return Err(format!(
            "多源导出仅支持可多页合体的 PDF/AI;{} 为单页格式,不支持多画板合并",
            format.ext().to_uppercase()
        ));
    }
    if sources.is_empty() {
        return Err("多源导出至少需要一个 --source".into());
    }
    if sources.len() == 1 {
        return export_dom_with_cancel(
            &sources[0],
            format,
            transparent,
            width,
            scale,
            height,
            cancel,
            max_wait,
        );
    }
    let mut page_pdfs: Vec<Vec<u8>> = Vec::new();
    let mut meta = DomPaintMeta::default();
    let mut warnings = Vec::new();
    let mut typed: Vec<KilnWarning> = Vec::new();
    let mut browser = String::new();
    let mut w0 = 0f64;
    let mut h0 = 0f64;
    for src in sources {
        // 入口边界:预取消不再拉起下一源的浏览器会话
        if let Some(t) = &cancel {
            if t.is_cancelled() {
                return Err(crate::cancel::lane_cancelled(&format!(
                    "DOM 快照多页车道(源 {})",
                    src.display()
                )));
            }
        }
        // 逐源走单页导出(浏览器会话各自起落;效率列 carry-forward)
        let r = export_dom_pdf_bytes(src, transparent, width, height, cancel.as_ref(), max_wait)?;
        meta.line_count += r.meta.line_count;
        meta.clip_demand += r.meta.clip_demand;
        meta.raster_count += r.meta.raster_count;
        meta.inline_svg_rasterized += r.meta.inline_svg_rasterized;
        meta.transform3d_dropped += r.meta.transform3d_dropped;
        warnings.extend(r.warnings);
        typed.extend(r.typed);
        browser = r.browser;
        w0 = w0.max(r.w);
        h0 = h0.max(r.h);
        page_pdfs.push(r.bytes);
    }
    let head = if format == Format::Ai {
        crate::pdf::AI_HEAD
    } else {
        ""
    };
    let bytes = crate::pdf::merge_pdf_pages_head(&page_pdfs, head)
        .map_err(|e| format!("多页合并失败: {e}"))?;
    let mut report = KilnReport::new();
    report.warnings = typed;
    report.degraded = report.warnings.iter().any(KilnWarning::is_degrading);
    Ok(DomExportResult {
        bytes,
        width: w0,
        height: h0,
        meta,
        warnings,
        browser,
        report,
    })
}

/// 单源浏览器采集 → 单页 PDF 字节(多源导出的内层;告警分强弱类型两路)。
struct DomPageOut {
    meta: DomPaintMeta,
    /// 文本告警(浏览器采集 + 转换层,不可归类的自由文本)。
    warnings: Vec<String>,
    /// 强类型告警(VB-1/VB-2:404、内联 SVG 栅格化、3D transform 丢弃)。
    typed: Vec<KilnWarning>,
    browser: String,
    w: f64,
    h: f64,
    bytes: Vec<u8>,
}

fn export_dom_pdf_bytes(
    src: &Path,
    transparent: bool,
    width: u32,
    height: u32,
    cancel: Option<&crate::cancel::CancelToken>,
    max_wait: Option<std::time::Duration>,
) -> Result<DomPageOut, String> {
    let (mount_dir, html_path) = resolve_source(src)?;
    let srv = vb_browser::staticsrv::StaticServer::start(&mount_dir)?;
    let url = if src.is_dir() {
        srv.url_for_dir()?
    } else {
        let name = html_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("源文件名非法")?;
        format!("http://127.0.0.1:{}/{}", srv.port(), url_encode(name))
    };
    let prefix = format!("http://127.0.0.1:{}/", srv.port());
    let exe = vb_browser::discover_browser(None)
        .ok_or("未发现系统浏览器(Edge/Chrome);DOM 快照路线不可用")?;
    let proc = vb_browser::browser::BrowserProcess::launch(&exe)?;
    let browser_ver = proc.version();
    let mut page = vb_browser::page::PageSession::attach(&proc)?;
    if let Some(t) = cancel {
        let t = t.clone();
        page.set_cancel_probe(std::sync::Arc::new(move || t.is_cancelled()));
    }
    if let Some(d) = max_wait {
        page.set_overall_deadline(std::time::Instant::now() + d);
    }
    // P0-3:逐源取画板声明尺寸(多画板按各自尺寸),显式 --width/--height 优先
    let (vw, vh, artboard) = viewport_plan(src, width, height);
    page.set_device_metrics(vw, vh, 1)?;
    page.navigate(&url)?;
    if artboard {
        let _ = page.evaluate(vb_browser::page::BODY_MARGIN_RESET_JS, false);
        page.sleep(120);
    }
    page.wait_network_idle(std::time::Duration::from_secs(3));
    page.sleep(200);
    let cap = vb_browser::capture::capture_dom(&mut page, &url)?;
    page.close();
    drop(proc);
    let mut warnings = cap.warnings.clone();
    // COUP-06/DOC-10:同 export_dom——实例作用域注册 + 失败清单告警
    let fonts = std::sync::Arc::new(vb_render::text::FontRegistry::new());
    for (family, weight, path) in collect_font_faces(&html_path, &mount_dir) {
        if let Err(e) = fonts.register_font_file(&family, weight, path) {
            warnings.push(e);
        }
    }
    let _font_scope = vb_render::text::enter_font_scope(fonts);
    let dom = paintlist_to_document(
        &cap.list,
        &mount_dir,
        Some(&cap.page_png),
        &prefix,
        1.0,
        vh as f64,
        if artboard { vw as f64 } else { 0.0 },
    )?;
    let (w, h) = (
        dom.doc
            .nodes
            .get(dom.artboard)
            .map(|n| n.geom.w)
            .unwrap_or(0.0),
        dom.doc
            .nodes
            .get(dom.artboard)
            .map(|n| n.geom.h)
            .unwrap_or(0.0),
    );
    let req = ExportRequest {
        format: Format::Pdf,
        scale: 1,
        transparent,
        ..Default::default()
    };
    let export_res = crate::export_artboard_with_cancel(
        &dom.doc,
        dom.artboard,
        &req,
        Some(&mount_dir),
        cancel.cloned(),
    )
    .map_err(|e| format!("DOM 快照导出失败: {e}"));
    cleanup_intermediate(&dom.raster_dir);
    let (bytes, mut report) = export_res?;
    let typed = meta_warnings(&dom.meta, Format::Pdf, &srv.take_not_found());
    report.warnings.extend(typed.iter().cloned());
    report.degraded |= report.warnings.iter().any(KilnWarning::is_degrading);
    warnings.extend(report.warnings.iter().map(|wm| wm.message()));
    warnings.extend(dom.meta.warnings.iter().cloned());
    Ok(DomPageOut {
        meta: dom.meta,
        warnings,
        typed,
        browser: browser_ver,
        w,
        h,
        bytes,
    })
}

// AI 识别注释现由写入器在头部之内落笔(`pdf::AI_HEAD`):事后插入会让
// 全表 xref 偏移整体错位(见 `pdf::write_pdf_head` 注释)。
