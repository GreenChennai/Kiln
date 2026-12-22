//! DOM v2 的坐标均为未变换的画板 CSS 像素。组矩阵在绘制时逐级相乘。
use crate::{
    cancel::CancelToken,
    domexport::{meta_warnings, resolve_source, url_encode, DomExportResult},
    dompaint::DomPaintMeta,
    Format, KilnReport,
};
use base64::Engine;
use serde::Deserialize;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) type Rect = [f32; 4];
pub(crate) type Color = [u8; 4];
pub(crate) type Radii = [[f32; 2]; 4];
#[derive(Deserialize)]
pub(crate) struct FontFace {
    pub family: String,
    pub min: u16,
    pub max: u16,
    pub italic: bool,
    pub asset: usize,
    #[serde(default)]
    pub ranges: Vec<[u32; 2]>,
}
impl FontFace {
    pub fn covers(&self, ch: char) -> bool {
        self.ranges.is_empty()
            || self
                .ranges
                .iter()
                .any(|&[lo, hi]| (lo..=hi).contains(&(ch as u32)))
    }
}
#[derive(Deserialize)]
pub(crate) struct Clip {
    pub rect: Rect,
    pub radii: Radii,
}
#[derive(Deserialize)]
pub(crate) struct Shadow {
    pub dx: f32,
    pub dy: f32,
    pub blur: f32,
    pub color: Color,
}
#[derive(Deserialize)]
pub(crate) struct Text {
    pub family: String,
    pub size: f32,
    pub weight: u16,
    pub italic: bool,
    pub axes: Vec<(String, f32)>,
    pub baseline: f32,
    pub color: Color,
    pub text: String,
    pub advances: Vec<f32>,
    pub decoration: String,
    pub shadows: Vec<Shadow>,
    pub writing: String,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Node {
    Group {
        name: String,
        layer: Option<String>,
        transform: Option<[f32; 6]>,
        opacity: f32,
        blend: String,
        clip: Option<Clip>,
        #[serde(default)]
        polygon: Option<Vec<[f32; 2]>>,
        children: Vec<Node>,
    },
    Box {
        rect: Rect,
        radii: Radii,
        color: Color,
        #[serde(default)]
        blur: f32,
        exclude: Option<Clip>,
    },
    Gradient {
        rect: Rect,
        radii: Radii,
        coords: Vec<f32>,
        stops: Vec<(f32, Color)>,
    },
    Border {
        rect: Rect,
        radii: Radii,
        sides: [(f32, String, Color); 4],
    },
    Image {
        rect: Rect,
        asset: usize,
        svg: bool,
        clip: Clip,
    },
    Svg {
        rect: Rect,
        markup: String,
    },
    Raster {
        rect: Rect,
        index: usize,
    },
    Text {
        rect: Rect,
        #[serde(flatten)]
        run: Text,
    },
}
#[derive(Deserialize)]
pub(crate) struct PaintScene {
    pub root: Vec<Node>,
    pub faces: Vec<FontFace>,
    pub title: String,
    pub warnings: Vec<String>,
    #[serde(skip)]
    pub assets: Vec<Arc<Vec<u8>>>,
    #[serde(skip)]
    pub images: Vec<Vec<u8>>,
    #[serde(skip)]
    pub width: f32,
    pub height: f32,
}
impl PaintScene {
    pub fn asset(&self, id: usize) -> Result<&Arc<Vec<u8>>, String> {
        self.assets.get(id).ok_or_else(|| "场景资源越界".into())
    }
}

#[allow(clippy::too_many_arguments)]
pub fn export(
    sources: &[PathBuf],
    fmt: Format,
    transparent: bool,
    width: u32,
    height: u32,
    scale: u32,
    cancel: CancelToken,
    budget: Option<Duration>,
) -> Result<DomExportResult, String> {
    if sources.is_empty() || !matches!(fmt, Format::Ai | Format::Pdf) {
        return Err("dom-v2 需要 PDF 或 AI 画板".into());
    }
    let exe = vb_browser::discover_browser(None).ok_or("未找到浏览器")?;
    let mut writer = crate::pdf_v2::Writer::new(fmt == Format::Ai);
    let mut report = KilnReport::new();
    let mut warnings = Vec::new();
    let mut scene_typed: Vec<crate::error::KilnWarning> = Vec::new();
    let mut meta = DomPaintMeta::default();
    let (mut w, mut h) = (0f32, 0f32);
    let process = vb_browser::browser::BrowserProcess::launch(&exe)?;
    for source in sources {
        if cancel.is_cancelled() {
            return Err(crate::cancel::lane_cancelled("场景采集"));
        }
        let (dir, html) = resolve_source(source)?;
        let server = vb_browser::staticsrv::StaticServer::start(&dir)?;
        let url = if source.is_dir() {
            server.url_for_dir()?
        } else {
            format!(
                "http://127.0.0.1:{}/{}",
                server.port(),
                url_encode(
                    html.file_name()
                        .and_then(|s| s.to_str())
                        .ok_or("源文件名非法")?
                )
            )
        };
        let (vw, vh, reset) = crate::abprobe::viewport_plan(source, width, height);
        let mut page = vb_browser::page::PageSession::attach(&process)?;
        let token = cancel.child();
        page.set_cancel_probe(Arc::new(move || token.is_cancelled()));
        if let Some(time) = budget {
            page.set_overall_deadline(Instant::now() + time);
        }
        page.set_device_metrics(vw, vh, scale.clamp(1, 8))?;
        page.navigate(&url)?;
        if reset {
            page.evaluate(vb_browser::page::BODY_MARGIN_RESET_JS, false)?;
        }
        let settled = vb_browser::capture::settle(&mut page)?;
        warnings.extend(settled.warnings);
        let (mut raw, images) = vb_browser::capture::capture_scene(&mut page)?;
        page.close();
        let assets = raw["assets"]
            .take()
            .as_array()
            .ok_or("场景资源表缺失")?
            .iter()
            .map(|v| {
                base64::engine::general_purpose::STANDARD
                    .decode(v.as_str().ok_or("非法场景资源")?)
                    .map(Arc::new)
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut scene: PaintScene =
            serde_json::from_value(raw).map_err(|e| format!("场景解析失败：{e}"))?;
        scene.assets = assets;
        scene.images = images;
        scene.width = vw as f32;
        if height > 0 || reset {
            scene.height = vh as f32;
        } else {
            scene.height = scene.height.max(vh as f32);
        }
        w = w.max(scene.width);
        h = h.max(scene.height);
        for w in &scene.warnings {
            if w.contains("栅格化") {
                scene_typed.push(crate::error::KilnWarning::RasterIsolated {
                    detail: w.clone(),
                });
            }
        }
        warnings.append(&mut scene.warnings);
        let mut stats = DomPaintMeta::default();
        writer.page(&scene, transparent, &mut stats)?;
        report
            .warnings
            .extend(meta_warnings(&stats, fmt, &server.take_not_found()));
        meta.line_count += stats.line_count;
        meta.clip_demand += stats.clip_demand;
        meta.raster_count += stats.raster_count;
        warnings.extend(stats.warnings);
    }
    if cancel.is_cancelled() {
        return Err(crate::cancel::lane_cancelled("场景写入"));
    }
    report.warnings.extend(scene_typed);
    report.degraded = !warnings.is_empty()
        || meta.raster_count != 0
        || report.warnings.iter().any(|w| w.is_degrading());
    for w in &report.warnings {
        let msg = w.message();
        if !warnings.iter().any(|existing| existing == &msg) {
            warnings.push(msg);
        }
    }
    Ok(DomExportResult {
        bytes: writer.finish(),
        width: w.into(),
        height: h.into(),
        browser: process.version(),
        meta,
        report,
        warnings,
    })
}
