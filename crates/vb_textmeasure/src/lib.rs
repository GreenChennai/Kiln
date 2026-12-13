//! 文本量测与整形(C4,ADR-0017 兑付;COUP-01 自 vb_render::text 上收):
//! fontique 字体发现 + swash 整形与轮廓缩放。CPU 导出用**真字形**替换
//! 占位条;画布文本继续由 vb_app 的 egui 覆盖层渲染(其自身已渲染真
//! 文本,见 ADR-0017)。
//!
//! 分层(2026-10-05 迭代审查 COUP-01,ADR-0053):本 crate 是布局与渲染
//! 共同依赖的**底层量测设施**——vb_layout 原为 `measure_text_weighted`
//! 一处调用而反向依赖 vb_render(vello/wgpu 编译面),现改为双方共同
//! 下依赖本 crate;`vb_render::text` 保留为纯 re-export 门面,下游调用
//! 点零改动。
//!
//! # 字体注册表实例化(COUP-06)
//!
//! 全部字体状态收进 [`FontRegistry`] 实例:项目 webfont(@font-face)表、
//! 字重感知选字缓存、fontique `Collection`/`SourceCache` 复用体、缺字体
//! 清单(DOC-10)。传递方式二选一:
//!
//! - **持实例**(推荐):`FontRegistry::new()` + 方法调用;导出任务持有
//!   自己的实例,随任务生灭,跨项目零残留,并行任务互不阻塞;
//! - **作用域上下文**:[`enter_font_scope`] 把实例压入当前线程作用域栈,
//!   下方列出的**便捷自由函数**在作用域内改走该实例(管道式代码不必逐层
//!   改签名,kiln 导出链即此用法)。Drop 时弹出,panic 安全。
//!
//! 自由函数(`shape_text_weighted`/`register_font_file`/…)是**兼容层**,
//! 语义上已废弃(deprecated):委托进程默认实例,仅适合「一进程一项目」
//! 的调用形态(vb_app 画布 / vb_agent CLI / vb_web 壳,均无实例改造余地
//! ——其公共 API 被禁改约束钉死)。多项目/多任务的调用方必须走实例或
//! 作用域,**不要**再依赖默认实例的进程级残留。
//!
//! v0.3 已知限制(诚实清单):
//! - 单字体运行:整个文本节点用一个字体覆盖(混合文字取第一个可覆盖
//!   全部的字体;覆盖不了出 .notdef)。逐字符回退留后续。
//! - LTR 方向;RTL 文本按 LTR 输出(落位由浏览器导出路径兜底)。
//! - 换行:v0.1 文本节点不自动换行(单行),与画布近似行为一致。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use swash::shape::Direction;
use swash::{shape, text::Script, FontRef, GlyphId};

use vb_common::geom::{BezPath, Point};

// ---------- 字体注册表(COUP-06 实例化;DOC-10 不静默) ----------

/// 选字缓存键:(家庭小写, 字重, 斜体样式, 参与覆盖检查的文本)。
/// 文本参与键是因为选字按「能否覆盖全部字符」取舍;缓存命中的第二收益是
/// 免去 fontique 全库扫描 + 整份字体字节拷贝(PERF-01/DOC-09 主热点)。
type ResolveKey = (String, u16, bool, String);

/// 一个已解析字体:字体文件字节(共享) + ttc 内的 face 索引。
type ResolvedFont = (Arc<Vec<u8>>, usize);

/// 项目 webfont 表:家庭(小写)→ (字重 → 字体文件字节)。
type WebfontTable = HashMap<String, Vec<(u16, bool, Arc<Vec<u8>>)>>;

/// 缓存条目上限(超出整体清空)。选字缓存服务的是「同一文本在布局/渲染/
/// 导出阶段被反复整形」的热路径,单任务内 distinct 文本数远小于此。
const RESOLVE_CACHE_CAP: usize = 256;

#[derive(Default)]
struct RegistryInner {
    /// 项目 webfont(@font-face)表。
    webfonts: WebfontTable,
    /// 字重感知选字缓存(含负缓存:系统也找不到的族反复查询是大头)。
    resolved: HashMap<ResolveKey, Option<ResolvedFont>>,
    /// fontique 枚举 + 字体源缓存(DOC-09:此前每次整形重建,全库重扫)。
    system: Option<(fontique::Collection, fontique::SourceCache)>,
    /// swash 整形上下文(内部缓冲复用;输出与每次新建逐位一致)。
    shape_ctx: shape::ShapeContext,
    /// swash 轮廓缩放上下文(同上)。
    scale_ctx: swash::scale::ScaleContext,
    /// DOC-10:@font-face 读盘/解析失败清单(不静默;kiln 并入导出告警,
    /// GUI 后续可接「字体缺失」对话框)。
    missing: Vec<String>,
}

/// 字体注册表实例:项目 webfont 注册 + 系统字体选字缓存 + 缺字体清单。
///
/// 一实例 = 一作用域(导出任务 / 项目会话)。所有方法 `&self`(内部
/// `Mutex`;锁中毒按恢复处理——字体注册不该因一次 panic 永久失能)。
pub struct FontRegistry {
    inner: Mutex<RegistryInner>,
}

impl Default for FontRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl FontRegistry {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RegistryInner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 注册项目内字体文件(@font-face 导入侧调用;立即读盘)。
    ///
    /// DOC-10:读盘失败**不再静默成 0 字节字体**——返回 `Err`(消息含
    /// 家庭/字重/路径/原因),并记入 [`Self::missing_fonts`] 清单。
    pub fn register_font_file(
        &self,
        family: &str,
        weight: u16,
        path: PathBuf,
    ) -> Result<(), String> {
        let data = std::fs::read(&path).map_err(|e| {
            let msg = format!(
                "@font-face 字体读取失败: family={family} weight={weight} path={} : {e}",
                path.display()
            );
            let mut inner = self.lock();
            if !inner.missing.contains(&msg) {
                inner.missing.push(msg.clone());
            }
            msg
        })?;
        if data.is_empty() {
            let msg = format!(
                "@font-face 字体为空文件: family={family} weight={weight} path={}",
                path.display()
            );
            let mut inner = self.lock();
            if !inner.missing.contains(&msg) {
                inner.missing.push(msg.clone());
            }
            return Err(msg);
        }
        self.register_font_bytes(family, weight, data);
        Ok(())
    }

    /// 直接注册字体字节(wasm 无文件系统,web 壳经 fetch 拿字节后注册);
    /// 语义与 [`Self::register_font_file`] 一致(同键去重、就近字重匹配)。
    pub fn register_font_bytes(&self, family: &str, weight: u16, bytes: Vec<u8>) {
        self.register_font_bytes_with_style(family, weight, false, bytes);
    }

    /// Register a webfont face with an explicit italic style for span shaping.
    pub fn register_font_bytes_with_style(
        &self,
        family: &str,
        weight: u16,
        italic: bool,
        bytes: Vec<u8>,
    ) {
        if bytes.is_empty() {
            return;
        }
        let key = family.trim().to_ascii_lowercase();
        let mut inner = self.lock();
        // 换字体源后旧选字缓存全部失效(字节可能是同名同重的另一文件)
        inner.resolved.clear();
        let slot = inner.webfonts.entry(key).or_default();
        if !slot
            .iter()
            .any(|(w, face_italic, _)| *w == weight && *face_italic == italic)
        {
            slot.push((weight, italic, Arc::new(bytes)));
            slot.sort_by_key(|(w, face_italic, _)| (*w, *face_italic));
        }
    }

    /// 清空注册表(换项目导入时)。系统字体缓存保留(与项目无关)。
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.webfonts.clear();
        inner.resolved.clear();
        inner.missing.clear();
    }

    /// 取本实例的缺字体清单(DOC-10;不消费,清单随实例存活)。
    pub fn missing_fonts(&self) -> Vec<String> {
        self.lock().missing.clone()
    }

    /// 按家庭+字重取字体字节(CSS 字重匹配:就近,先高后低;公开,PDF
    /// CID 嵌入用)。
    pub fn font_data_for(&self, family: &str, weight: u16) -> Option<(Arc<Vec<u8>>, usize)> {
        self.resolve_weighted(family, weight, " ")
    }

    /// Resolve a font face by family, weight, and italic style.
    pub fn font_data_for_style(
        &self,
        family: &str,
        weight: u16,
        italic: bool,
    ) -> Option<(Arc<Vec<u8>>, usize)> {
        self.resolve_weighted_with_style(family, weight, italic, " ")
    }

    /// 字重感知选字:项目注册表优先,系统字体回退;带缓存(PERF-01)。
    fn resolve_weighted(
        &self,
        family: &str,
        weight: u16,
        text: &str,
    ) -> Option<(Arc<Vec<u8>>, usize)> {
        self.resolve_weighted_with_style(family, weight, false, text)
    }

    fn resolve_weighted_with_style(
        &self,
        family: &str,
        weight: u16,
        italic: bool,
        text: &str,
    ) -> Option<(Arc<Vec<u8>>, usize)> {
        let key = (
            family.trim().to_ascii_lowercase(),
            weight,
            italic,
            text.to_string(),
        );
        let mut inner = self.lock();
        if let Some(hit) = inner.resolved.get(&key) {
            return hit.clone();
        }
        let out = resolve_uncached(&mut inner, family, weight, italic, text);
        if inner.resolved.len() >= RESOLVE_CACHE_CAP {
            inner.resolved.clear();
        }
        inner.resolved.insert(key, out.clone());
        out
    }

    /// 文本 → 字形运行(单字体;C4 已知限制见模块注释)。weight 参与选字。
    pub fn shape_text_weighted(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
    ) -> Option<ShapedRun> {
        self.shape_text_weighted_with_features(
            text,
            font_family,
            font_size,
            weight,
            TextFeatures::default(),
        )
    }

    /// Shape with opt-in OpenType numeric and East Asian width features.
    pub fn shape_text_weighted_with_features(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        features: TextFeatures,
    ) -> Option<ShapedRun> {
        self.shape_text_weighted_with_style_and_features(
            text,
            font_family,
            font_size,
            weight,
            false,
            features,
        )
    }

    /// Shape a run with an explicit italic face request and OpenType features.
    pub fn shape_text_weighted_with_style_and_features(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        italic: bool,
        features: TextFeatures,
    ) -> Option<ShapedRun> {
        self.shape_with_clusters(text, font_family, font_size, weight, italic, features)
            .map(|(run, _)| run)
    }

    fn shape_with_clusters(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        italic: bool,
        features: TextFeatures,
    ) -> Option<(ShapedRun, Vec<SourceCluster>)> {
        if text.trim().is_empty() || font_size <= 0.0 {
            return None;
        }
        let (font_data, font_index) =
            self.resolve_weighted_with_style(font_family, weight, italic, text)?;
        let font = FontRef::from_index(&font_data[..], font_index)?;
        // Shape U+200B as a space, then zero its cluster; retain source-byte mapping.
        let shape_text = text
            .contains('\u{200B}')
            .then(|| text.replace('\u{200B}', " "));
        let shape_source = shape_text.as_deref().unwrap_or(text);

        // 统一走 Latin 引擎(cmap 映射 + 字距):CJK 无复杂整形需求,
        // Han 引擎在部分字体上产出空字形(实测);复杂脚本留后续。
        // 变量字体必须显式设 wght 轴:否则 NotoSerifSC-VF 之类永远取默认
        // 实例(≈400),`font-weight:900` 的大标题会渲染成细体(非变量字体为 no-op)。
        // 整形在实例锁内完成(swash ctx 复用 + FontRef 生命周期约束);
        // 锁随实例走,任务间不串行。
        let mut inner = self.lock();
        let mut builder = inner
            .shape_ctx
            .builder(font)
            .size(font_size)
            .script(Script::Latin)
            .direction(Direction::LeftToRight)
            .variations([("wght", weight as f32)]);
        if features.tabular_nums || features.proportional_width {
            let enabled = [
                ("tnum", features.tabular_nums),
                ("palt", features.proportional_width),
            ]
            .into_iter()
            .filter_map(|(tag, on)| on.then_some((tag, 1u16)));
            builder = builder.features(enabled);
        }
        let mut shaper = builder.build();
        let metrics = shaper.metrics();
        let mut glyphs: Vec<ShapedGlyph> = Vec::new();
        let mut pen_x = 0.0f32;
        // Translate offsets in the substituted shaping string back to the original bytes.
        let mut offsets = vec![(0usize, 0usize)];
        let mut shaped_offset = 0;
        for (source_offset, ch) in text.char_indices() {
            shaped_offset += if ch == '\u{200B}' { 1 } else { ch.len_utf8() };
            offsets.push((shaped_offset, source_offset + ch.len_utf8()));
        }
        let source_byte = |offset: usize| {
            offsets
                .binary_search_by_key(&offset, |(s, _)| *s)
                .ok()
                .map(|i| offsets[i].1)
                .unwrap_or(text.len())
        };
        let mut clusters = Vec::new();
        shaper.add_str(shape_source);
        shaper.shape_with(|cluster| {
            let start = source_byte(cluster.source.start as usize);
            let end = source_byte(cluster.source.end as usize);
            let glyph_start = glyphs.len();
            let marker = text.get(start..end) == Some("\u{200B}");
            for g in cluster.glyphs {
                glyphs.push(ShapedGlyph {
                    id: if marker { 0 } else { g.id },
                    x: pen_x + g.x,
                    y: g.y,
                    advance: if marker { 0.0 } else { g.advance },
                });
                if !marker {
                    pen_x += g.advance;
                }
            }
            clusters.push(SourceCluster {
                start,
                end,
                glyph_start,
                glyph_end: glyphs.len(),
            });
        });
        if glyphs.is_empty() {
            return None;
        }
        Some((
            ShapedRun {
                // PERF-01:直接复用选字缓存的 Arc,不再整份再拷一次字体字节
                font_data,
                font_index,
                glyphs,
                ascent: metrics.ascent,
                descent: metrics.descent,
                weight,
            },
            clusters,
        ))
    }

    /// 字形 id → kurbo 路径(字体单位已按 size 缩放;Y 向下即直填)。
    pub fn glyph_outline(
        &self,
        font_data: &[u8],
        font_index: usize,
        size: f32,
        glyph_id: u16,
    ) -> Option<BezPath> {
        self.glyph_outline_weighted(font_data, font_index, size, glyph_id, 400)
    }

    /// 字重感知的字形轮廓:变量字体按 wght 轴实例化,与整形同一实例
    /// (否则整形用 900 的 advance、轮廓却取默认 400,字形与排布错配)。
    pub fn glyph_outline_weighted(
        &self,
        font_data: &[u8],
        font_index: usize,
        size: f32,
        glyph_id: u16,
        weight: u16,
    ) -> Option<BezPath> {
        let font = FontRef::from_index(font_data, font_index)?;
        let gid = GlyphId::from(glyph_id);
        let mut inner = self.lock();
        let mut scaler = inner
            .scale_ctx
            .builder(font)
            .size(size)
            .variations([("wght", weight as f32)])
            .build();
        let outline = scaler.scale_outline(gid)?;
        let mut out = BezPath::new();
        use zeno::PathData;
        for cmd in outline.path().commands() {
            // swash 轮廓是 Y 向上(字体约定),这里翻成画布 Y 向下
            let p = |pt: zeno::Point| Point::new(pt.x as f64, -(pt.y as f64));
            match cmd {
                zeno::Command::MoveTo(p0) => out.move_to(p(p0)),
                zeno::Command::LineTo(p0) => out.line_to(p(p0)),
                zeno::Command::QuadTo(c, p0) => out.quad_to(p(c), p(p0)),
                zeno::Command::CurveTo(c1, c2, p0) => out.curve_to(p(c1), p(c2), p(p0)),
                zeno::Command::Close => out.close_path(),
            }
        }
        Some(out)
    }

    /// 布局量测:与 cpu.rs 渲染同一贪心断行策略(CJK 逐字可断、空白/标点后断,
    /// 行首空白丢弃),另支持 `\n` 硬断行。返回(最长行宽 px, 行数)。
    /// `max_width` 为 f32::MAX 时不折行(max-content)。
    pub fn measure_text(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        max_width: f32,
        letter_spacing: f32,
    ) -> (f32, usize) {
        self.measure_text_weighted(text, font_family, font_size, 400, max_width, letter_spacing)
    }

    /// 布局量测(字重感知版):返回(最长行宽 px, 行数)。
    pub fn measure_text_weighted(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
    ) -> (f32, usize) {
        let hard_lines = self.layout_text_lines(
            text,
            font_family,
            font_size,
            weight,
            max_width,
            letter_spacing,
        );
        let mut max_line_w = 0.0f32;
        let mut count = 0usize;
        for (_, run, visual_lines) in &hard_lines {
            for line in visual_lines {
                count += 1;
                // DOC-11:空行/越界索引守卫(此前的 expect("nonempty") 依赖
                // 调用方保证;守卫在 API 内,行为对非空行完全一致)
                let Some(&first_i) = line.first() else {
                    continue;
                };
                let Some(&last_i) = line.last() else {
                    continue;
                };
                let (Some(first), Some(last)) = (run.glyphs.get(first_i), run.glyphs.get(last_i))
                else {
                    continue;
                };
                let w = (last.x + last.advance) - first.x + letter_spacing;
                max_line_w = max_line_w.max(w);
            }
        }
        if count == 0 {
            count = 1;
        }
        (max_line_w, count)
    }

    /// 按硬行(`\n`)分段整形并断行:每硬行 = (行字符串, run, 视觉行字形索引集)。
    /// 同一硬行的多个视觉行共享 run(一次整形,断行只挑索引)。
    #[allow(clippy::too_many_arguments)]
    pub fn measure_text_weighted_with_keep_all(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
    ) -> (f32, usize) {
        self.measure_text_weighted_with_keep_all_and_features(
            text,
            font_family,
            font_size,
            weight,
            max_width,
            letter_spacing,
            word_break_keep_all,
            line_break_mode,
            TextFeatures::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn measure_text_weighted_with_keep_all_and_features(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
        features: TextFeatures,
    ) -> (f32, usize) {
        let hard_lines = self.layout_text_lines_with_keep_all_and_features(
            text,
            font_family,
            font_size,
            weight,
            max_width,
            letter_spacing,
            word_break_keep_all,
            line_break_mode,
            features,
        );
        let mut max_line_w = 0.0f32;
        let mut count = 0usize;
        for (_, run, visual_lines) in &hard_lines {
            for line in visual_lines {
                count += 1;
                let Some(&first_i) = line.first() else {
                    continue;
                };
                let Some(&last_i) = line.last() else { continue };
                let (Some(first), Some(last)) = (run.glyphs.get(first_i), run.glyphs.get(last_i))
                else {
                    continue;
                };
                let w = (last.x + last.advance) - first.x + letter_spacing;
                max_line_w = max_line_w.max(w);
            }
        }
        if count == 0 {
            count = 1;
        }
        (max_line_w, count)
    }

    pub fn layout_text_lines(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
    ) -> Vec<(String, ShapedRun, Vec<Vec<usize>>)> {
        text.split('\n')
            .map(|hard| {
                match self.shape_with_clusters(
                    hard,
                    font_family,
                    font_size,
                    weight,
                    false,
                    TextFeatures::default(),
                ) {
                    Some((run, clusters)) => {
                        let lines = cluster_glyph_lines(
                            &break_clusters(
                                hard,
                                &run,
                                &clusters,
                                max_width,
                                letter_spacing,
                                false,
                                LineBreakMode::Normal,
                            ),
                            &clusters,
                        );
                        (hard.to_string(), run, lines)
                    }
                    None => (
                        hard.to_string(),
                        ShapedRun {
                            font_data: Arc::new(Vec::new()),
                            font_index: 0,
                            glyphs: Vec::new(),
                            ascent: font_size * 0.8,
                            descent: font_size * 0.2,
                            weight,
                        },
                        vec![Vec::new()],
                    ),
                }
            })
            .collect()
    }

    /// 视觉行遍历(写出器共用):按硬行整形 + 贪心断行,逐视觉行回调
    /// `(视觉行序, 硬行文本, run, 字形索引, 硬行字节基址)`。
    #[allow(clippy::too_many_arguments)]
    pub fn layout_text_lines_with_keep_all(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
    ) -> Vec<(String, ShapedRun, Vec<Vec<usize>>)> {
        self.layout_text_lines_with_keep_all_and_features(
            text,
            font_family,
            font_size,
            weight,
            max_width,
            letter_spacing,
            word_break_keep_all,
            line_break_mode,
            TextFeatures::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn layout_text_lines_with_keep_all_and_features(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
        features: TextFeatures,
    ) -> Vec<(String, ShapedRun, Vec<Vec<usize>>)> {
        text.split('\n')
            .map(|hard| {
                match self.shape_with_clusters(
                    hard,
                    font_family,
                    font_size,
                    weight,
                    false,
                    features,
                ) {
                    Some((run, clusters)) => {
                        let cluster_lines = break_clusters(
                            hard,
                            &run,
                            &clusters,
                            max_width,
                            letter_spacing,
                            word_break_keep_all,
                            line_break_mode,
                        );
                        let lines = cluster_glyph_lines(&cluster_lines, &clusters);
                        (hard.to_string(), run, lines)
                    }
                    None => (
                        hard.to_string(),
                        ShapedRun {
                            font_data: Arc::new(Vec::new()),
                            font_index: 0,
                            glyphs: Vec::new(),
                            ascent: font_size * 0.8,
                            descent: font_size * 0.2,
                            weight,
                        },
                        vec![Vec::new()],
                    ),
                }
            })
            .collect()
    }

    /// Truncate after the requested visible line and append an ellipsis that fits.
    #[allow(clippy::too_many_arguments)]
    pub fn clamp_text_with_ellipsis(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
        max_lines: usize,
    ) -> String {
        self.clamp_text_with_ellipsis_and_source_end(
            text,
            font_family,
            font_size,
            weight,
            max_width,
            letter_spacing,
            word_break_keep_all,
            line_break_mode,
            max_lines,
        )
        .0
    }

    /// Return the clamped text and the retained source byte count before ellipsis.
    #[allow(clippy::too_many_arguments)]
    pub fn clamp_text_with_ellipsis_and_source_end(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
        max_lines: usize,
    ) -> (String, usize) {
        self.clamp_text_with_ellipsis_and_source_end_with_features(
            text,
            font_family,
            font_size,
            weight,
            max_width,
            letter_spacing,
            word_break_keep_all,
            line_break_mode,
            max_lines,
            TextFeatures::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn clamp_text_with_ellipsis_and_source_end_with_features(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
        max_lines: usize,
        features: TextFeatures,
    ) -> (String, usize) {
        if max_lines == 0 {
            return (String::new(), 0);
        }
        if max_width.is_nan() {
            return (text.to_string(), text.len());
        }
        let hard_lines = self.layout_text_lines_with_keep_all_and_features(
            text,
            font_family,
            font_size,
            weight,
            max_width,
            letter_spacing,
            word_break_keep_all,
            line_break_mode,
            features,
        );
        let line_count: usize = hard_lines.iter().map(|(_, _, lines)| lines.len()).sum();
        if line_count <= max_lines {
            return (text.to_string(), text.len());
        }
        let Some(ellipsis) =
            self.shape_text_weighted_with_features("…", font_family, font_size, weight, features)
        else {
            return (text.to_string(), text.len());
        };
        let ellipsis_width: f32 = ellipsis
            .glyphs
            .iter()
            .map(|glyph| glyph.advance + letter_spacing)
            .sum();
        if !ellipsis_width.is_finite() {
            return (text.to_string(), text.len());
        }

        let mut remaining = max_lines;
        let mut byte_base = 0usize;
        for (hard, run, lines) in hard_lines {
            if remaining > lines.len() {
                remaining -= lines.len();
                byte_base = byte_base.saturating_add(hard.len().saturating_add(1));
                continue;
            }
            let Some(line) = lines.get(remaining - 1) else {
                return (text.to_string(), text.len());
            };
            let Some((_, clusters)) =
                self.shape_with_clusters(&hard, font_family, font_size, weight, false, features)
            else {
                return (text.to_string(), text.len());
            };
            let first = line.first().and_then(|&g| {
                clusters
                    .iter()
                    .find(|c| c.glyph_start <= g && g < c.glyph_end)
            });
            let line_start_byte = byte_base + first.map_or(0, |c| c.start);
            if ellipsis_width > max_width {
                let retained = text.get(..line_start_byte).unwrap_or(text);
                return (retained.to_string(), retained.len());
            }
            let mut used_width = ellipsis_width;
            let mut end_byte = line_start_byte;
            for cluster in &clusters {
                if cluster.glyph_start == cluster.glyph_end || !line.contains(&cluster.glyph_start)
                {
                    continue;
                }
                let cluster_width: f32 = run.glyphs[cluster.glyph_start..cluster.glyph_end]
                    .iter()
                    .map(|g| g.advance + letter_spacing)
                    .sum();
                if used_width + cluster_width > max_width {
                    break;
                }
                used_width += cluster_width;
                end_byte = byte_base + cluster.end;
            }
            let retained = text.get(..end_byte).unwrap_or(text);
            let mut clipped = String::with_capacity(retained.len().saturating_add('…'.len_utf8()));
            clipped.push_str(retained);
            clipped.push('…');
            return (clipped, retained.len());
        }
        (text.to_string(), text.len())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn for_each_visual_line(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        mut f: impl FnMut(usize, &str, &ShapedRun, &[usize], usize),
    ) {
        let mut vi = 0usize;
        let mut byte_base = 0usize;
        for hard in text.split('\n') {
            if let Some((run, clusters)) = self.shape_with_clusters(
                hard,
                font_family,
                font_size,
                weight,
                false,
                TextFeatures::default(),
            ) {
                for line in cluster_glyph_lines(
                    &break_clusters(
                        hard,
                        &run,
                        &clusters,
                        max_width,
                        letter_spacing,
                        false,
                        LineBreakMode::Normal,
                    ),
                    &clusters,
                ) {
                    if !line.is_empty() {
                        f(vi, hard, &run, &line, byte_base);
                    }
                    vi += 1;
                }
            } else {
                vi += 1;
            }
            byte_base += hard.len() + 1;
        }
    }

    /// 富文本行布局:逐段用自己的字体整形。行划分仍用基础整形的断行结果;
    /// dom 路线行由 '\n' 硬换承载且画板够宽,不会触发软换(21 篇 T2)。
    #[allow(clippy::too_many_arguments)]
    pub fn for_each_visual_line_with_keep_all(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
        f: impl FnMut(usize, &str, &ShapedRun, &[usize], usize),
    ) {
        self.for_each_visual_line_with_keep_all_and_features(
            text,
            font_family,
            font_size,
            weight,
            max_width,
            letter_spacing,
            word_break_keep_all,
            line_break_mode,
            TextFeatures::default(),
            f,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn for_each_visual_line_with_keep_all_and_features(
        &self,
        text: &str,
        font_family: &str,
        font_size: f32,
        weight: u16,
        max_width: f32,
        letter_spacing: f32,
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
        features: TextFeatures,
        mut f: impl FnMut(usize, &str, &ShapedRun, &[usize], usize),
    ) {
        let mut vi = 0usize;
        let mut byte_base = 0usize;
        for hard in text.split('\n') {
            if let Some((run, clusters)) =
                self.shape_with_clusters(hard, font_family, font_size, weight, false, features)
            {
                for line in cluster_glyph_lines(
                    &break_clusters(
                        hard,
                        &run,
                        &clusters,
                        max_width,
                        letter_spacing,
                        word_break_keep_all,
                        line_break_mode,
                    ),
                    &clusters,
                ) {
                    if !line.is_empty() {
                        f(vi, hard, &run, &line, byte_base);
                    }
                    vi += 1;
                }
            } else {
                vi += 1;
            }
            byte_base += hard.len() + 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn for_each_styled_line(
        &self,
        text: &str,
        base_family: &str,
        base_size: f32,
        base_weight: u16,
        max_width: f32,
        ls: f32,
        spans: &[StyleSpan],
        f: impl FnMut(usize, &[StyledPart]),
    ) {
        self.for_each_styled_line_with_keep_all(
            text,
            base_family,
            base_size,
            base_weight,
            max_width,
            ls,
            spans,
            false,
            LineBreakMode::Normal,
            f,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn for_each_styled_line_with_keep_all(
        &self,
        text: &str,
        base_family: &str,
        base_size: f32,
        base_weight: u16,
        max_width: f32,
        ls: f32,
        spans: &[StyleSpan],
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
        f: impl FnMut(usize, &[StyledPart]),
    ) {
        self.for_each_styled_line_with_keep_all_and_features(
            text,
            base_family,
            base_size,
            base_weight,
            max_width,
            ls,
            spans,
            word_break_keep_all,
            line_break_mode,
            TextFeatures::default(),
            f,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn for_each_styled_line_with_keep_all_and_features(
        &self,
        text: &str,
        base_family: &str,
        base_size: f32,
        base_weight: u16,
        max_width: f32,
        ls: f32,
        spans: &[StyleSpan],
        word_break_keep_all: bool,
        line_break_mode: LineBreakMode,
        features: TextFeatures,
        mut f: impl FnMut(usize, &[StyledPart]),
    ) {
        let mut vi = 0usize;
        let mut byte_base = 0usize;
        for hard in text.split('\n') {
            let base_run = self.shape_with_clusters(
                hard,
                base_family,
                base_size,
                base_weight,
                false,
                features,
            );
            let visual: Vec<Vec<usize>> = match &base_run {
                Some((run, clusters)) => break_clusters(
                    hard,
                    run,
                    clusters,
                    max_width,
                    ls,
                    word_break_keep_all,
                    line_break_mode,
                ),
                None => vec![(0..hard.chars().count()).collect()],
            };
            // PERF-01:字符序 → 字节偏移前缀表(单趟),替代逐索引 O(n²) 求和
            let offs = char_offsets(hard);
            for line in &visual {
                if line.is_empty() {
                    vi += 1;
                    continue;
                }
                // 该视觉行的字节范围(相对 hard)
                let s0c = line[0];
                let e0c = line[line.len() - 1];
                let (lb, le) = match &base_run {
                    Some((_, clusters)) => (clusters[s0c].start, clusters[e0c].end),
                    None => (
                        char_byte(&offs, s0c, hard.len()),
                        char_byte(&offs, e0c + 1, hard.len()),
                    ),
                };
                let mut parts: Vec<StyledPart> = Vec::new();
                let mut x = 0f64;
                let mut b = lb;
                while b < le {
                    let abs = byte_base + b;
                    let span_i = spans.iter().position(|s| abs >= s.start && abs < s.end);
                    // 切片终点:段边界 ∩ 行尾
                    let mut e = le;
                    match span_i {
                        Some(si) => {
                            let se = spans[si].end.saturating_sub(byte_base);
                            e = e.min(se.max(b + 1));
                        }
                        None => {
                            if let Some(next) = spans
                                .iter()
                                .map(|s| s.start.saturating_sub(byte_base))
                                .filter(|&v| v > b)
                                .min()
                            {
                                e = e.min(next);
                            }
                        }
                    }
                    if e <= b {
                        break;
                    }
                    let slice = &hard[b..e];
                    let (fam, size, weight, italic) = match span_i {
                        Some(si) => (
                            if spans[si].font_family.is_empty() {
                                base_family
                            } else {
                                spans[si].font_family.as_str()
                            },
                            spans[si].font_size.map(|v| v as f32).unwrap_or(base_size),
                            match spans[si].bold {
                                Some(true) => 700u16,
                                Some(false) => 400,
                                None => base_weight,
                            },
                            spans[si].italic.unwrap_or(false),
                        ),
                        None => (base_family, base_size, base_weight, false),
                    };
                    if let Some(sr) = self.shape_text_weighted_with_style_and_features(
                        slice, fam, size, weight, italic, features,
                    ) {
                        let adv: f32 = sr.glyphs.iter().map(|g| g.advance).sum();
                        parts.push(StyledPart {
                            text: slice.to_string(),
                            seg: span_i,
                            x,
                            gids: sr.glyphs.iter().map(|g| g.id).collect(),
                            advances: sr.glyphs.iter().map(|g| g.advance).collect(),
                            font_family: fam.to_string(),
                            font_size: size,
                            weight,
                            italic,
                            ascent: sr.ascent,
                            descent: sr.descent,
                        });
                        x += (adv + ls * sr.glyphs.len() as f32) as f64;
                    }
                    b = e;
                }
                if !parts.is_empty() {
                    f(vi, &parts);
                }
                vi += 1;
            }
            byte_base += hard.len() + 1;
        }
    }
}

/// 系统字体选字(无缓存;调用方需持 [`FontRegistry`] 锁)。
fn resolve_uncached(
    inner: &mut RegistryInner,
    family: &str,
    weight: u16,
    italic: bool,
    text: &str,
) -> Option<(Arc<Vec<u8>>, usize)> {
    // 项目注册表优先
    if let Some(hit) = registry_font(inner, family, weight, italic) {
        return Some(hit);
    }
    use fontique::{
        Attributes, Collection, CollectionOptions, FontStyle, FontWeight, QueryStatus, SourceCache,
        SourceCacheOptions,
    };

    // fontique 枚举/字体源缓存复用(DOC-09:此前每次整形全库重扫)
    if inner.system.is_none() {
        inner.system = Some((
            Collection::new(CollectionOptions::default()),
            SourceCache::new(SourceCacheOptions::default()),
        ));
    }
    let (collection, sources) = inner.system.as_mut()?;

    // 候选族:用户指定族 → 常见中英文族(CJK 兜底,Windows 优先名)
    let trimmed = family.trim().trim_matches('"').trim_matches('\'');
    let user = if trimmed.is_empty() {
        "Segoe UI".to_string()
    } else {
        // font-family 可能是逗号列表:取首族
        trimmed
            .split(',')
            .next()
            .unwrap_or(trimmed)
            .trim()
            .to_string()
    };
    // 候选族跨平台兜底链:用户族缺失时按 Windows → macOS → Linux 顺序找
    // 真实存在的替代族。此前只有 Windows 名(YaHei/SimHei/Segoe/Arial),
    // linux/精简容器上一个都不存在 → 直接回落占位条(真字形管线白装)。
    // 顺序即优先级:CJK 字形必须优先命中,拉丁族只做最后兜底。
    let candidates = [
        user.clone(),
        "Microsoft YaHei".to_string(),
        "SimHei".to_string(),
        "PingFang SC".to_string(),
        "Hiragino Sans GB".to_string(),
        "Noto Sans CJK SC".to_string(),
        "Source Han Sans SC".to_string(),
        "WenQuanYi Micro Hei".to_string(),
        "Segoe UI".to_string(),
        "Arial".to_string(),
        "Helvetica".to_string(),
        "Liberation Sans".to_string(),
        "DejaVu Sans".to_string(),
        "Noto Sans".to_string(),
        "Times New Roman".to_string(),
    ];

    let mut picked: Option<(Arc<Vec<u8>>, usize)> = None;
    for fam in candidates {
        let mut full_coverage: Option<(Arc<Vec<u8>>, usize)> = None;
        let mut first: Option<(Arc<Vec<u8>>, usize)> = None;
        let mut query = collection.query(sources);
        query.set_families([fam.as_str()]);
        query.set_attributes(Attributes {
            style: if italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
            weight: FontWeight::new(weight as f32),
            ..Attributes::default()
        });
        query.matches_with(|qf| {
            let data = qf.blob.data();
            let Some(font) = FontRef::from_index(data, qf.index as usize) else {
                return QueryStatus::Continue;
            };
            let entry = (Arc::new(data.to_vec()), qf.index as usize);
            if first.is_none() {
                first = Some(entry.clone());
            }
            // 覆盖检查:全部字符都有字形才算完全命中
            if text
                .chars()
                .filter(|c| !c.is_control())
                .all(|c| font.charmap().map(c) != 0)
            {
                full_coverage = Some(entry);
                QueryStatus::Stop
            } else {
                QueryStatus::Continue
            }
        });
        if let Some(e) = full_coverage.or_else(|| picked.clone()) {
            return Some(e);
        }
        if picked.is_none() {
            picked = first;
        }
    }
    picked
}

/// 按家庭+字重取注册字体(CSS 字重匹配:就近,先高后低)。
fn registry_font(
    inner: &RegistryInner,
    family: &str,
    weight: u16,
    italic: bool,
) -> Option<(Arc<Vec<u8>>, usize)> {
    let key = family.trim().to_ascii_lowercase();
    let faces = inner.webfonts.get(&key)?;
    if faces.is_empty() {
        return None;
    }
    let pick = faces
        .iter()
        .min_by_key(|(w, face_italic, _)| {
            // Prefer the requested style, then the nearest weight (ties choose lighter weight).
            let style_mismatch = usize::from(*face_italic != italic);
            let weight_distance = (*w as i32 - weight as i32).abs();
            (style_mismatch, weight_distance, *w)
        })
        .map(|(_, _, bytes)| bytes)?;
    if pick.is_empty() {
        return None;
    }
    Some((pick.clone(), 0))
}

// ---------- 默认实例 + 线程作用域(COUP-06 兼容层) ----------

fn default_registry() -> &'static Arc<FontRegistry> {
    static INIT: OnceLock<Arc<FontRegistry>> = OnceLock::new();
    INIT.get_or_init(|| Arc::new(FontRegistry::new()))
}

thread_local! {
    /// 线程局部作用域栈:每个导出任务线程可持有自己的实例
    /// (kiln 动画分段并行 worker 各自注册各自的 @font-face,互不污染)。
    static SCOPE: RefCell<Vec<Arc<FontRegistry>>> = const { RefCell::new(Vec::new()) };
}

/// 便捷自由函数当前生效的实例:作用域栈顶 > 进程默认实例。
fn current_registry() -> Arc<FontRegistry> {
    SCOPE
        .with(|s| s.borrow().last().cloned())
        .unwrap_or_else(|| default_registry().clone())
}

/// [`enter_font_scope`] 返回的守卫:Drop 时弹出作用域(panic 安全)。
#[must_use = "作用域守卫被丢弃 = 作用域立即结束"]
pub struct FontScopeGuard {
    /// 防 FCO(formal construction outside);仅由 enter_font_scope 构造。
    _priv: (),
}

impl Drop for FontScopeGuard {
    fn drop(&mut self) {
        SCOPE.with(|s| {
            s.borrow_mut().pop();
        });
    }
}

/// 把实例压入当前线程作用域栈:守卫存活期间,本线程的**便捷自由函数**
/// 全部改走该实例。kiln 导出链用法:任务开始处进入作用域,函数结束
/// (含 panic)自动弹出,实例随任务生灭,跨项目零残留。
pub fn enter_font_scope(reg: Arc<FontRegistry>) -> FontScopeGuard {
    SCOPE.with(|s| {
        s.borrow_mut().push(reg);
    });
    FontScopeGuard { _priv: () }
}

// ---------- 便捷自由函数(兼容层;语义废弃,见模块注释) ----------
//
// 以下函数委托「当前线程生效实例」;仅供 vb_app/vb_agent/vb_web 等
// 单实例调用形态(vb_app 零改动约束)。新代码请持 FontRegistry 实例。

/// 注册项目内字体文件(@font-face 导入侧调用;立即读盘)。
/// **兼容便捷入口(已废弃语义)**:作用于默认实例;多项目调用方请持
/// [`FontRegistry`] 实例或用 [`enter_font_scope`]。
/// DOC-10:读盘失败返回 `Err` 并记入实例缺字体清单,不再静默。
pub fn register_font_file(family: &str, weight: u16, path: PathBuf) -> Result<(), String> {
    current_registry().register_font_file(family, weight, path)
}

/// 直接注册字体字节(K2 Web,05-11-2):wasm32 无文件系统,web 壳经
/// fetch / 文件选择器拿到字节后由此注册;语义与 [`register_font_file`]
/// 完全一致(同键去重、就近字重匹配)。桌面端不必使用。
/// **兼容便捷入口(已废弃语义)**:作用于默认实例。
pub fn register_font_bytes(family: &str, weight: u16, bytes: Vec<u8>) {
    current_registry().register_font_bytes(family, weight, bytes)
}

/// Register webfont bytes with an explicit italic face style.
pub fn register_font_bytes_with_style(family: &str, weight: u16, italic: bool, bytes: Vec<u8>) {
    current_registry().register_font_bytes_with_style(family, weight, italic, bytes)
}

/// 清空注册表(换项目导入时)。**兼容便捷入口(已废弃语义)**。
pub fn clear_font_registry() {
    current_registry().clear()
}

/// 便捷入口的缺字体清单(DOC-10):默认实例(或当前作用域实例)自
/// [`register_font_file`] 以来记录的读取失败项。
pub fn missing_fonts() -> Vec<String> {
    current_registry().missing_fonts()
}

/// CSS line-break 行首规则。`normal/loose` 使用当前保守禁则子集;
/// `strict` 额外禁止小假名起行,`anywhere` 允许任意字符边界。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LineBreakMode {
    #[default]
    Normal,
    Loose,
    Strict,
    Anywhere,
}

impl LineBreakMode {
    pub fn from_css(value: &str) -> Self {
        let value = value.trim();
        if value.eq_ignore_ascii_case("strict") {
            Self::Strict
        } else if value.eq_ignore_ascii_case("loose") {
            Self::Loose
        } else if value.eq_ignore_ascii_case("anywhere") {
            Self::Anywhere
        } else {
            Self::Normal
        }
    }
}

/// Optional OpenType features that affect glyph advances as well as outlines.
/// Both default to false so legacy shaping and layout remain unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextFeatures {
    pub tabular_nums: bool,
    pub proportional_width: bool,
}

#[derive(Clone, Debug)]
struct SourceCluster {
    start: usize,
    end: usize,
    glyph_start: usize,
    glyph_end: usize,
}

/// 字形(位置为**文本起点相对**坐标,Y 向下)。
#[derive(Debug, Clone)]
pub struct ShapedGlyph {
    pub id: u16,
    pub x: f32,
    pub y: f32,
    pub advance: f32,
}

/// 一个字形运行(单一字体)。
#[derive(Debug, Clone)]
pub struct ShapedRun {
    pub font_data: Arc<Vec<u8>>,
    pub font_index: usize,
    pub glyphs: Vec<ShapedGlyph>,
    pub ascent: f32,
    pub descent: f32,
    /// 整形所用字重(变量字体 wght 轴;字形轮廓必须用同一实例)。
    pub weight: u16,
}

/// swash FontRef 生命周期问题的解法:整形在锁内一次完成,输出拷贝。
/// 按家庭+字重取字体字节(公开;PDF CID 嵌入用)。**兼容便捷入口**。
pub fn font_data_for(family: &str, weight: u16) -> Option<(Arc<Vec<u8>>, usize)> {
    current_registry().font_data_for(family, weight)
}

/// Resolve a font face by family, weight, and italic style.
pub fn font_data_for_style(
    family: &str,
    weight: u16,
    italic: bool,
) -> Option<(Arc<Vec<u8>>, usize)> {
    current_registry().font_data_for_style(family, weight, italic)
}

/// 文本 → 字形运行(默认字重 400;兼容旧调用方)。**兼容便捷入口**。
pub fn shape_text(text: &str, font_family: &str, font_size: f32) -> Option<ShapedRun> {
    current_registry().shape_text_weighted(text, font_family, font_size, 400)
}

/// 文本 → 字形运行(单字体;C4 已知限制见模块注释)。weight 参与选字。
/// **兼容便捷入口**。
pub fn shape_text_weighted(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
) -> Option<ShapedRun> {
    current_registry().shape_text_weighted(text, font_family, font_size, weight)
}

pub fn shape_text_weighted_with_features(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    features: TextFeatures,
) -> Option<ShapedRun> {
    current_registry().shape_text_weighted_with_features(
        text,
        font_family,
        font_size,
        weight,
        features,
    )
}

/// Shape a run with an explicit italic face request and OpenType features.
pub fn shape_text_weighted_with_style_and_features(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    italic: bool,
    features: TextFeatures,
) -> Option<ShapedRun> {
    current_registry().shape_text_weighted_with_style_and_features(
        text,
        font_family,
        font_size,
        weight,
        italic,
        features,
    )
}

/// 字形 id → kurbo 路径(字体单位已按 size 缩放;Y 向下即直填)。
/// **兼容便捷入口**。
pub fn glyph_outline(
    font_data: &[u8],
    font_index: usize,
    size: f32,
    glyph_id: u16,
) -> Option<BezPath> {
    current_registry().glyph_outline(font_data, font_index, size, glyph_id)
}

/// 字重感知的字形轮廓:变量字体按 wght 轴实例化,与整形同一实例。
/// **兼容便捷入口**。
pub fn glyph_outline_weighted(
    font_data: &[u8],
    font_index: usize,
    size: f32,
    glyph_id: u16,
    weight: u16,
) -> Option<BezPath> {
    current_registry().glyph_outline_weighted(font_data, font_index, size, glyph_id, weight)
}

/// 从 CSS font-family 提取首族名(供 shape_text;引擎共用)。
pub fn first_family(style_get: impl Fn(&str) -> Option<String>) -> String {
    style_get("font-family").unwrap_or_default()
}

/// 布局量测:与 cpu.rs 渲染同一贪心断行策略(CJK 逐字可断、空白/标点后断,
/// 行首空白丢弃),另支持 `\n` 硬断行。返回(最长行宽 px, 行数)。
/// `max_width` 为 f32::MAX 时不折行(max-content)。**兼容便捷入口**。
pub fn measure_text(
    text: &str,
    font_family: &str,
    font_size: f32,
    max_width: f32,
    letter_spacing: f32,
) -> (f32, usize) {
    current_registry().measure_text(text, font_family, font_size, max_width, letter_spacing)
}

/// 布局量测(字重感知版):返回(最长行宽 px, 行数)。**兼容便捷入口**。
pub fn measure_text_weighted(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
) -> (f32, usize) {
    current_registry().measure_text_weighted(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
    )
}

/// 按硬行(`\n`)分段整形并断行:每硬行 = (行字符串, run, 视觉行字形索引集)。
/// **兼容便捷入口**。
pub fn layout_text_lines(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
) -> Vec<(String, ShapedRun, Vec<Vec<usize>>)> {
    current_registry().layout_text_lines(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
    )
}

/// 视觉行遍历(写出器共用):按硬行整形 + 贪心断行,逐视觉行回调
/// `(视觉行序, 硬行文本, run, 字形索引, 硬行字节基址)`。**兼容便捷入口**。
pub fn for_each_visual_line(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    f: impl FnMut(usize, &str, &ShapedRun, &[usize], usize),
) {
    current_registry().for_each_visual_line(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        f,
    )
}

/// 富文本行布局:逐段用自己的字体整形(与「基础字体整行整形后切片」的
/// 旧口径不同——旧口径里 SegStyle 的字号/字重/字体全部失效,重点字被
/// 统一成正文,21 篇 T2)。**兼容便捷入口**。
#[allow(clippy::too_many_arguments)]
pub fn for_each_styled_line(
    text: &str,
    base_family: &str,
    base_size: f32,
    base_weight: u16,
    max_width: f32,
    ls: f32,
    spans: &[StyleSpan],
    f: impl FnMut(usize, &[StyledPart]),
) {
    current_registry().for_each_styled_line(
        text,
        base_family,
        base_size,
        base_weight,
        max_width,
        ls,
        spans,
        f,
    )
}

/// Keep-all-aware measurement for layout and rendering clients.
#[allow(clippy::too_many_arguments)]
pub fn measure_text_weighted_with_keep_all(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
) -> (f32, usize) {
    current_registry().measure_text_weighted_with_keep_all(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        word_break_keep_all,
        line_break_mode,
    )
}

/// Keep-all-aware hard-line layout.
#[allow(clippy::too_many_arguments)]
pub fn layout_text_lines_with_keep_all(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
) -> Vec<(String, ShapedRun, Vec<Vec<usize>>)> {
    current_registry().layout_text_lines_with_keep_all(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        word_break_keep_all,
        line_break_mode,
    )
}

/// Clamp text to a visible line limit and append an ellipsis when needed.
#[allow(clippy::too_many_arguments)]
pub fn clamp_text_with_ellipsis(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
    max_lines: usize,
) -> String {
    current_registry().clamp_text_with_ellipsis(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        word_break_keep_all,
        line_break_mode,
        max_lines,
    )
}

/// Clamp text and return the retained source byte count before ellipsis.
#[allow(clippy::too_many_arguments)]
pub fn clamp_text_with_ellipsis_and_source_end(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
    max_lines: usize,
) -> (String, usize) {
    current_registry().clamp_text_with_ellipsis_and_source_end(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        word_break_keep_all,
        line_break_mode,
        max_lines,
    )
}

/// Keep-all-aware shared visual-line iterator.
#[allow(clippy::too_many_arguments)]
pub fn for_each_visual_line_with_keep_all(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
    f: impl FnMut(usize, &str, &ShapedRun, &[usize], usize),
) {
    current_registry().for_each_visual_line_with_keep_all(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        word_break_keep_all,
        line_break_mode,
        f,
    )
}

/// Keep-all-aware shared visual-line iterator for rich text.
#[allow(clippy::too_many_arguments)]
pub fn for_each_styled_line_with_keep_all(
    text: &str,
    base_family: &str,
    base_size: f32,
    base_weight: u16,
    max_width: f32,
    ls: f32,
    spans: &[StyleSpan],
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
    f: impl FnMut(usize, &[StyledPart]),
) {
    current_registry().for_each_styled_line_with_keep_all(
        text,
        base_family,
        base_size,
        base_weight,
        max_width,
        ls,
        spans,
        word_break_keep_all,
        line_break_mode,
        f,
    )
}

/// Measure with inherited wrapping and OpenType feature settings.
#[allow(clippy::too_many_arguments)]
pub fn measure_text_weighted_with_keep_all_and_features(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
    features: TextFeatures,
) -> (f32, usize) {
    current_registry().measure_text_weighted_with_keep_all_and_features(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        word_break_keep_all,
        line_break_mode,
        features,
    )
}

/// Layout hard lines with inherited wrapping and OpenType feature settings.
#[allow(clippy::too_many_arguments)]
pub fn layout_text_lines_with_keep_all_and_features(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
    features: TextFeatures,
) -> Vec<(String, ShapedRun, Vec<Vec<usize>>)> {
    current_registry().layout_text_lines_with_keep_all_and_features(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        word_break_keep_all,
        line_break_mode,
        features,
    )
}

/// Clamp text while preserving the exact source range before ellipsis.
#[allow(clippy::too_many_arguments)]
pub fn clamp_text_with_ellipsis_and_source_end_with_features(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
    max_lines: usize,
    features: TextFeatures,
) -> (String, usize) {
    current_registry().clamp_text_with_ellipsis_and_source_end_with_features(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        word_break_keep_all,
        line_break_mode,
        max_lines,
        features,
    )
}

/// Iterate visual lines using the same OpenType features as layout.
#[allow(clippy::too_many_arguments)]
pub fn for_each_visual_line_with_keep_all_and_features(
    text: &str,
    font_family: &str,
    font_size: f32,
    weight: u16,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
    features: TextFeatures,
    f: impl FnMut(usize, &str, &ShapedRun, &[usize], usize),
) {
    current_registry().for_each_visual_line_with_keep_all_and_features(
        text,
        font_family,
        font_size,
        weight,
        max_width,
        letter_spacing,
        word_break_keep_all,
        line_break_mode,
        features,
        f,
    )
}

/// Iterate rich-text visual lines using identical OpenType shaping features.
#[allow(clippy::too_many_arguments)]
pub fn for_each_styled_line_with_keep_all_and_features(
    text: &str,
    base_family: &str,
    base_size: f32,
    base_weight: u16,
    max_width: f32,
    ls: f32,
    spans: &[StyleSpan],
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
    features: TextFeatures,
    f: impl FnMut(usize, &[StyledPart]),
) {
    current_registry().for_each_styled_line_with_keep_all_and_features(
        text,
        base_family,
        base_size,
        base_weight,
        max_width,
        ls,
        spans,
        word_break_keep_all,
        line_break_mode,
        features,
        f,
    )
}

// ---------- 断行与行内切片(纯函数,不涉注册表) ----------

/// 共享贪心断行(与 cpu.rs 渲染同策略):CJK 逐字可断、空白/ASCII 标点后断、
/// 禁则処理(行首禁则字不换行,悬挂在上一行行末)。
/// 输入必须是单个硬行(不含 `\n`;调用方先用 [`layout_text_lines`] 拆分,
/// 避免整形器跳过控制字符导致的字形/字符错位)。返回每行的字形索引。
pub fn break_lines(
    text: &str,
    run: &ShapedRun,
    max_width: f32,
    letter_spacing: f32,
) -> Vec<Vec<usize>> {
    break_lines_with_keep_all(
        text,
        run,
        max_width,
        letter_spacing,
        false,
        LineBreakMode::Normal,
    )
}

/// Shared line breaking with CSS word-break and line-break policies.
#[must_use]
pub fn break_lines_with_keep_all(
    text: &str,
    run: &ShapedRun,
    max_width: f32,
    letter_spacing: f32,
    word_break_keep_all: bool,
    line_break_mode: LineBreakMode,
) -> Vec<Vec<usize>> {
    let chars: Vec<char> = text.chars().collect();
    let mut lines: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut cur_w = 0.0f32;
    let mut last_soft_break = None;
    let finite = max_width.is_finite();
    for gi in 0..run.glyphs.len() {
        let ch = chars.get(gi).copied().unwrap_or(' ');
        if ch == '\u{200B}' {
            // HTML <wbr> becomes a zero-width soft-break marker, never a glyph.
            last_soft_break = Some(cur.len());
            continue;
        }
        let gw = run.glyphs[gi].advance + letter_spacing;
        let too_wide = finite && cur_w + gw > max_width && !cur.is_empty();
        let cjk = (ch as u32) > 0x2E00;
        let anywhere = line_break_mode == LineBreakMode::Anywhere;
        let ordinary_opportunity = ch.is_whitespace()
            || (cjk && (!word_break_keep_all || anywhere))
            || ch.is_ascii_punctuation();
        if too_wide && (ordinary_opportunity || anywhere) {
            if is_forbidden_line_start_for_mode(ch, line_break_mode) {
                cur.push(gi);
                cur_w += gw;
                continue;
            }
            lines.push(std::mem::take(&mut cur));
            cur_w = 0.0;
            last_soft_break = None;
            if ch.is_whitespace() {
                continue;
            }
        } else if too_wide {
            if let Some(split) = last_soft_break.filter(|&index| index > 0) {
                let next = cur
                    .get(split)
                    .and_then(|&index| chars.get(index))
                    .copied()
                    .unwrap_or(ch);
                if !is_forbidden_line_start_for_mode(next, line_break_mode) {
                    let tail = cur.split_off(split);
                    lines.push(std::mem::replace(&mut cur, tail));
                    cur_w = cur
                        .iter()
                        .map(|&index| run.glyphs[index].advance + letter_spacing)
                        .sum();
                    last_soft_break = None;
                }
            }
        }
        cur.push(gi);
        cur_w += gw;
    }
    // Keep the established trailing empty hard-line count semantics.
    lines.push(cur);
    lines
}

// Reuse the public compatibility breaker on one synthetic glyph per source cluster.
// The result indexes clusters; callers expand them to real glyph indices.
fn break_clusters(
    text: &str,
    run: &ShapedRun,
    clusters: &[SourceCluster],
    width: f32,
    spacing: f32,
    keep: bool,
    mode: LineBreakMode,
) -> Vec<Vec<usize>> {
    let chars: String = clusters
        .iter()
        .map(|c| {
            text.get(c.start..c.end)
                .and_then(|s| s.chars().next())
                .unwrap_or(' ')
        })
        .collect();
    let mut proxy = run.clone();
    proxy.glyphs = clusters
        .iter()
        .map(|c| ShapedGlyph {
            id: 0,
            x: 0.0,
            y: 0.0,
            advance: run.glyphs[c.glyph_start..c.glyph_end]
                .iter()
                .map(|g| g.advance + spacing)
                .sum::<f32>()
                - spacing,
        })
        .collect();
    break_lines_with_keep_all(&chars, &proxy, width, spacing, keep, mode)
}
fn cluster_glyph_lines(lines: &[Vec<usize>], clusters: &[SourceCluster]) -> Vec<Vec<usize>> {
    lines
        .iter()
        .map(|line| {
            line.iter()
                .flat_map(|&i| clusters[i].glyph_start..clusters[i].glyph_end)
                .collect()
        })
        .collect()
}

fn is_forbidden_line_start_for_mode(ch: char, mode: LineBreakMode) -> bool {
    if mode == LineBreakMode::Anywhere {
        return false;
    }
    if is_forbidden_line_start(ch) {
        return true;
    }
    mode == LineBreakMode::Strict
        && matches!(
            ch,
            'ぁ' | 'ぃ'
                | 'ぅ'
                | 'ぇ'
                | 'ぉ'
                | 'っ'
                | 'ゃ'
                | 'ゅ'
                | 'ょ'
                | 'ゎ'
                | 'ァ'
                | 'ィ'
                | 'ゥ'
                | 'ェ'
                | 'ォ'
                | 'ッ'
                | 'ャ'
                | 'ュ'
                | 'ョ'
                | 'ヮ'
                | 'ヵ'
                | 'ヶ'
                | 'ー'
        )
}

/// 禁则:不允许出现在行首的字符(CJK 闭标点 + 行尾符号)。
fn is_forbidden_line_start(ch: char) -> bool {
    matches!(
        ch,
        '。' | '、'
            | '！'
            | '？'
            | '：'
            | '；'
            | '）'
            | '】'
            | '》'
            | '〉'
            | '」'
            | '』'
            | '〕'
            | '〗'
            | '〙'
            | '〛'
            | '・'
            | '～'
            | ','
            | '.'
            | ':'
            | ';'
            | '!'
            | '?'
            | ')'
            | ']'
            | '}'
            | '%'
    )
}

/// 字符序 → 字节偏移前缀表(PERF-01 热路径工具,单趟 O(n) 建表):
/// `offs[i]` = 第 i 个字符的字节起点,`offs[chars().count()]` = `s.len()`。
/// 配套 [`char_byte`] 查表。此前热路径的 `chars().nth(gi)` /
/// `chars().take(gi).map(len_utf8).sum()` 都是逐次 O(n),合计 O(n²)。
pub fn char_offsets(s: &str) -> Vec<usize> {
    let mut v = Vec::with_capacity(s.chars().count() + 1);
    v.push(0);
    let mut off = 0usize;
    for c in s.chars() {
        off += c.len_utf8();
        v.push(off);
    }
    v
}

/// 查 [`char_offsets`] 表:第 `i` 个字符的字符内字节偏移;`i` 超出字符数时
/// 返回 `total`(与旧 `chars().take(i).map(len_utf8).sum()` 语义逐位一致)。
fn char_byte(offs: &[usize], i: usize, total: usize) -> usize {
    offs.get(i).copied().unwrap_or(total)
}

/// 第 `gi` 个字符(越界得 `' '`,与旧 `chars().nth(gi).unwrap_or(' ')` 一致)。
fn char_at(s: &str, offs: &[usize], gi: usize) -> char {
    match offs.get(gi).and_then(|&b| s.get(b..)) {
        Some(rest) => rest.chars().next().unwrap_or(' '),
        None => ' ',
    }
}

/// 行内富文本段切片:连续同段(或段外)字形合为一个部件。
pub struct LinePart<'a> {
    pub text: &'a str,
    /// 段在 `segments` 中的索引;None = 段外(继承节点样式)。
    pub seg: Option<usize>,
    /// 部件起点相对行首的 x 偏移(含字距)。
    pub x: f64,
    /// 部件覆盖的字形 id(与 text 字符一一对应;CID 嵌入用)。
    pub gids: Vec<u16>,
    /// 对应字形 advance(px)。
    pub advances: Vec<f32>,
}

/// 把一个视觉行按段边界切片(供 SVG/PDF/PPTX 逐段上色)。
/// `segments`: 字节区间表;`byte_base`: 硬行在全文中的字节基址;
/// `char_offsets`: 行内字形序 → 行内字符序的字节宽(逐字形累计)。
pub fn split_line_segments<'a>(
    hard: &'a str,
    line: &[usize],
    run: &ShapedRun,
    byte_base: usize,
    segments: &[(usize, usize)],
    ls: f32,
) -> Vec<LinePart<'a>> {
    // DOC-11:空行 / 首字形越界守卫(此前 `line[0]` 依赖调用方保证非空)
    let Some(&first_gi) = line.first() else {
        return Vec::new();
    };
    let Some(first_glyph) = run.glyphs.get(first_gi) else {
        return Vec::new();
    };
    let line_x0 = first_glyph.x as f64;
    // PERF-01:字形序 → 字节偏移一次建表(替代循环内 chars().nth + take().sum())
    let offs = char_offsets(hard);
    let mut parts: Vec<LinePart> = Vec::new();
    // 每字形的行内字节偏移
    let mut char_offsets_in_line: Vec<usize> = Vec::with_capacity(line.len());
    let mut acc = 0usize;
    for &gi in line {
        char_offsets_in_line.push(acc);
        acc += char_at(hard, &offs, gi).len_utf8();
    }
    let mut p0 = 0usize;
    while p0 < line.len() {
        let b = byte_base + char_offsets_in_line[p0];
        let seg = segments.iter().position(|sg| b >= sg.0 && b < sg.1);
        let mut p1 = p0 + 1;
        while p1 < line.len() {
            let b1 = byte_base + char_offsets_in_line[p1];
            let s1 = segments.iter().position(|sg| b1 >= sg.0 && b1 < sg.1);
            if s1 != seg {
                break;
            }
            p1 += 1;
        }
        let first = &run.glyphs[line[p0]];
        let start_in_hard = char_byte(&offs, line[p0], hard.len());
        let end_in_hard = char_byte(&offs, line[p1 - 1] + 1, hard.len());
        parts.push(LinePart {
            text: &hard[start_in_hard..end_in_hard],
            seg,
            x: (first.x as f64 + p0 as f64 * ls as f64) - line_x0,
            gids: line[p0..p1].iter().map(|&gi| run.glyphs[gi].id).collect(),
            advances: line[p0..p1]
                .iter()
                .map(|&gi| run.glyphs[gi].advance)
                .collect(),
        });
        p0 = p1;
    }
    parts
}

// ---------- 富文本逐段整形(T2,21 篇)----------

/// 行内段样式快照(写入器从 TextSpanHint 映射;字节区间同 split_line_segments)。
#[derive(Debug, Clone)]
pub struct StyleSpan {
    pub start: usize,
    pub end: usize,
    pub color: Option<[f32; 4]>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub font_size: Option<f64>,
    /// 空 = 继承节点字体。
    pub font_family: String,
}

/// 逐段整形后的行内部件:每段用自己的字体/字号/字重/斜体,x 为段前累计推进。
pub struct StyledPart {
    pub text: String,
    /// 段索引;None = 段外(节点样式)。
    pub seg: Option<usize>,
    /// 相对行首的 x(含字距)。
    pub x: f64,
    pub gids: Vec<u16>,
    pub advances: Vec<f32>,
    pub font_family: String,
    pub font_size: f32,
    pub weight: u16,
    pub italic: bool,
    pub ascent: f32,
    pub descent: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_advance_run(glyph_count: usize) -> ShapedRun {
        ShapedRun {
            font_data: Arc::new(Vec::new()),
            font_index: 0,
            glyphs: (0..glyph_count)
                .map(|_| ShapedGlyph {
                    id: 0,
                    x: 0.0,
                    y: 0.0,
                    advance: 1.0,
                })
                .collect(),
            ascent: 1.0,
            descent: 0.0,
            weight: 400,
        }
    }

    #[test]
    fn forbidden_cjk_punctuation_does_not_start_next_line() {
        let run = unit_advance_run(3);
        assert_eq!(
            break_lines("甲。乙", &run, 1.0, 0.0),
            vec![vec![0, 1], vec![2]]
        );
    }

    #[test]
    fn word_break_keep_all_disables_emergency_cjk_wrap() {
        let run = unit_advance_run(2);
        assert_eq!(break_lines("甲乙", &run, 1.0, 0.0), vec![vec![0], vec![1]]);
        assert_eq!(
            break_lines_with_keep_all("甲乙", &run, 1.0, 0.0, true, LineBreakMode::Normal,),
            vec![vec![0, 1]]
        );
    }

    #[test]
    fn italic_span_selects_registered_italic_face_without_cache_collision() {
        let registry = FontRegistry::new();
        let family = "Vellum Italic Style Test";
        let regular_bytes = include_bytes!("../../../assets/fonts/Inter-Regular.otf").to_vec();
        // This distinct bundled face is registered as the italic style to verify face routing.
        let italic_bytes = include_bytes!("../../../assets/fonts/MiSans-Regular.ttf").to_vec();
        registry.register_font_bytes(family, 400, regular_bytes.clone());
        registry.register_font_bytes_with_style(family, 400, true, italic_bytes.clone());

        let regular = registry
            .shape_text_weighted_with_features("A", family, 36.0, 400, TextFeatures::default())
            .expect("registered regular face should shape");
        let italic = registry
            .shape_text_weighted_with_style_and_features(
                "A",
                family,
                36.0,
                400,
                true,
                TextFeatures::default(),
            )
            .expect("registered italic face should shape");
        assert_eq!(regular.font_data.as_slice(), regular_bytes);
        assert_eq!(italic.font_data.as_slice(), italic_bytes);

        let spans = [StyleSpan {
            start: 0,
            end: 1,
            color: None,
            bold: None,
            italic: Some(true),
            font_size: None,
            font_family: String::new(),
        }];
        let mut advances = Vec::new();
        let mut italic_flags = Vec::new();
        registry.for_each_styled_line_with_keep_all_and_features(
            "A",
            family,
            36.0,
            400,
            100.0,
            0.0,
            &spans,
            false,
            LineBreakMode::Normal,
            TextFeatures::default(),
            |_line, parts| {
                advances.extend(parts.iter().flat_map(|part| part.advances.iter().copied()));
                italic_flags.extend(parts.iter().map(|part| part.italic));
            },
        );
        assert_eq!(italic_flags, vec![true]);
        assert_eq!(
            advances,
            italic
                .glyphs
                .iter()
                .map(|glyph| glyph.advance)
                .collect::<Vec<_>>()
        );
        assert_ne!(
            advances,
            regular
                .glyphs
                .iter()
                .map(|glyph| glyph.advance)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn tabular_nums_uses_the_registered_inter_feature_table() {
        let registry = FontRegistry::new();
        registry.register_font_bytes(
            "Vellum Feature Test Inter",
            400,
            include_bytes!("../../../assets/fonts/Inter-Regular.otf").to_vec(),
        );
        let shape = |features| {
            registry
                .shape_text_weighted_with_features(
                    "10",
                    "Vellum Feature Test Inter",
                    32.0,
                    400,
                    features,
                )
                .expect("the committed Inter test font should shape digits")
        };
        let proportional = shape(TextFeatures::default());
        let tabular = shape(TextFeatures {
            tabular_nums: true,
            proportional_width: false,
        });
        assert!(
            (proportional.glyphs[0].advance - proportional.glyphs[1].advance).abs() > 0.5,
            "Inter proportional digits should have different advances"
        );
        assert!(
            (tabular.glyphs[0].advance - tabular.glyphs[1].advance).abs() < 1.0e-3,
            "tnum should make the digit advances identical"
        );
    }

    #[test]
    fn proportional_width_feature_shapes_bundled_misans_text() {
        let registry = FontRegistry::new();
        registry.register_font_bytes(
            "Vellum Feature Test MiSans",
            400,
            include_bytes!("../../../assets/fonts/MiSans-Regular.ttf").to_vec(),
        );
        let text = "「你好。」";
        let run = registry
            .shape_text_weighted_with_features(
                text,
                "Vellum Feature Test MiSans",
                24.0,
                400,
                TextFeatures {
                    tabular_nums: false,
                    proportional_width: true,
                },
            )
            .expect("the committed MiSans test font should shape CJK punctuation");
        assert_eq!(run.glyphs.len(), text.chars().count());
        assert!(run.glyphs.iter().all(|glyph| glyph.advance.is_finite()));
    }

    #[test]
    fn line_clamp_one_two_three_appends_a_fitting_ellipsis() {
        let registry = FontRegistry::new();
        if registry
            .shape_text_weighted("…", "sans-serif", 16.0, 400)
            .is_none()
        {
            return;
        }
        let text = "word ".repeat(60);
        let width = 84.0;
        let count_lines = |value: &str| {
            registry
                .layout_text_lines_with_keep_all(
                    value,
                    "sans-serif",
                    16.0,
                    400,
                    width,
                    0.0,
                    false,
                    LineBreakMode::Normal,
                )
                .iter()
                .map(|(_, _, lines)| lines.len())
                .sum::<usize>()
        };
        assert!(
            count_lines(&text) > 3,
            "fixture must wrap beyond three lines"
        );
        for max_lines in 1..=3 {
            let clipped = registry.clamp_text_with_ellipsis(
                &text,
                "sans-serif",
                16.0,
                400,
                width,
                0.0,
                false,
                LineBreakMode::Normal,
                max_lines,
            );
            assert!(
                clipped.ends_with('…'),
                "line clamp {max_lines}: {clipped:?}"
            );
            assert!(
                count_lines(&clipped) <= max_lines,
                "line clamp {max_lines}: {clipped:?}"
            );
            assert!(clipped.len() < text.len());
        }
        assert_eq!(
            registry.clamp_text_with_ellipsis(
                "short",
                "sans-serif",
                16.0,
                400,
                400.0,
                0.0,
                false,
                LineBreakMode::Normal,
                1,
            ),
            "short"
        );
    }

    #[test]
    fn wbr_soft_break_is_used_when_text_overflows_and_marker_is_not_rendered() {
        let run = unit_advance_run(5);
        assert_eq!(
            break_lines_with_keep_all("ab\u{200B}cd", &run, 2.0, 0.0, false, LineBreakMode::Normal,),
            vec![vec![0, 1], vec![3, 4]]
        );
    }

    #[test]
    fn line_break_modes_apply_strict_kinsoku_and_anywhere_breaks() {
        let run = unit_advance_run(2);
        assert_eq!(
            break_lines_with_keep_all("漢ぁ", &run, 1.0, 0.0, false, LineBreakMode::Normal),
            vec![vec![0], vec![1]]
        );
        assert_eq!(
            break_lines_with_keep_all("漢ぁ", &run, 1.0, 0.0, false, LineBreakMode::Strict),
            vec![vec![0, 1]]
        );
        assert_eq!(
            break_lines_with_keep_all("甲乙", &run, 1.0, 0.0, true, LineBreakMode::Anywhere),
            vec![vec![0], vec![1]]
        );
    }

    #[test]
    fn zero_width_space_keeps_a_nonrendering_shaped_placeholder() {
        let registry = FontRegistry::new();
        let Some(with_wbr) = registry.shape_text_weighted("a\u{200B}b", "sans-serif", 16.0, 400)
        else {
            eprintln!("font unavailable; skipping shaped wbr placeholder check");
            return;
        };
        let Some(without_wbr) = registry.shape_text_weighted("ab", "sans-serif", 16.0, 400) else {
            eprintln!("font unavailable; skipping shaped wbr placeholder check");
            return;
        };
        assert_eq!(with_wbr.glyphs.len(), 3);
        assert_eq!(with_wbr.glyphs[1].id, 0);
        assert_eq!(with_wbr.glyphs[1].advance, 0.0);
        assert!((with_wbr.glyphs[2].x - without_wbr.glyphs[1].x).abs() < 1.0e-3);
    }

    /// PERF-01 等价性:表查询与旧 O(n²) 实现逐位一致(含越界/多字节)。
    #[test]
    fn char_offsets_match_naive_sum() {
        for s in ["", "a", "绘台 Vellum", "é中\0文🦀", "line\nbreak"] {
            let offs = char_offsets(s);
            let n = s.chars().count();
            assert_eq!(offs.len(), n + 1);
            for i in 0..=n + 2 {
                let naive: usize = s.chars().take(i).map(|c| c.len_utf8()).sum();
                assert_eq!(char_byte(&offs, i, s.len()), naive, "s={s:?} i={i}");
            }
        }
    }

    #[test]
    fn char_at_matches_naive_nth() {
        let s = "绘台a🦀b";
        let offs = char_offsets(s);
        for i in 0..s.chars().count() + 2 {
            let naive = s.chars().nth(i).unwrap_or(' ');
            assert_eq!(char_at(s, &offs, i), naive, "i={i}");
        }
    }

    /// COUP-06:实例隔离——A 实例注册的 webfont 在 B 实例不可见。
    /// (注意不能用 `font_data_for == None` 断言隔离:选字有系统回退链,
    /// 未知族也会命中系统字体。)
    #[test]
    fn registries_are_isolated() {
        let a = FontRegistry::new();
        let b = FontRegistry::new();
        a.register_font_bytes(
            "TestOnlyFamily",
            700,
            b"not a real font but nonempty".to_vec(),
        );
        assert!(a.lock().webfonts.contains_key("testonlyfamily"));
        assert!(!b.lock().webfonts.contains_key("testonlyfamily"));
        // 注册表命中返回注册字节本身
        assert_eq!(
            a.font_data_for("TestOnlyFamily", 700).map(|(d, _)| d.len()),
            Some(28)
        );
        // 负缓存不跨实例泄漏(b 的选字缓存里没有 a 的注册)
        let (bd, _i) = b
            .font_data_for("TestOnlyFamily", 700)
            .expect("系统回退必有命中");
        assert_ne!(bd.len(), 28, "b 命中的必须是系统回退而非 a 的注册");
    }

    /// COUP-06:作用域进出——自由函数在作用域内走实例,弹出后回默认。
    #[test]
    fn font_scope_routes_free_functions() {
        let reg = Arc::new(FontRegistry::new());
        let bogus = std::env::temp_dir().join(format!(
            "vb-textmeasure-scope-{}-{}.ttf",
            std::process::id(),
            std::time::SystemTime::now()
                .elapsed()
                .unwrap_or_default()
                .as_nanos()
        ));
        let default_missing_before = missing_fonts().len();
        {
            let _g = enter_font_scope(reg.clone());
            // 读盘失败落在作用域实例(自由函数被作用域改道)
            assert!(register_font_file("MissingFamily", 400, bogus).is_err());
            assert_eq!(missing_fonts().len(), default_missing_before + 1);
        }
        // 弹出后回默认实例:默认实例未受影响
        assert_eq!(missing_fonts().len(), default_missing_before);
        assert_eq!(reg.missing_fonts().len(), 1);
    }

    /// DOC-10:读盘失败 → Err + 清单记录,不再静默成 0 字节字体。
    #[test]
    fn missing_font_file_is_reported() {
        let reg = FontRegistry::new();
        let bogus = std::env::temp_dir().join(format!(
            "vb-textmeasure-missing-{}-{}.ttf",
            std::process::id(),
            std::time::SystemTime::now()
                .elapsed()
                .unwrap_or_default()
                .as_nanos()
        ));
        let r = reg.register_font_file("MissingFamily", 400, bogus);
        assert!(r.is_err(), "读盘失败必须返回 Err");
        let missing = reg.missing_fonts();
        assert!(
            missing.iter().any(|m| m.contains("MissingFamily")),
            "失败必须进缺字体清单: {missing:?}"
        );
        // 未注册出空字节字体条目(旧 unwrap_or_default 行为已根除)
        assert!(!reg.lock().webfonts.contains_key("missingfamily"));
    }

    /// PERF-01:选字缓存命中(同输入第二次 resolve 不再走全库扫描)。
    #[test]
    fn resolve_cache_hits_and_bounded() {
        let reg = FontRegistry::new();
        let first = reg.font_data_for("Microsoft YaHei", 400);
        let second = reg.font_data_for("Microsoft YaHei", 400);
        assert_eq!(
            first.map(|(d, i)| (d.len(), i)),
            second.map(|(d, i)| (d.len(), i))
        );
        // 上限:灌满后整体清空,不无限增长
        for i in 0..(RESOLVE_CACHE_CAP + 8) {
            reg.resolve_weighted("fam", 400, &format!("t{i}"));
        }
        assert!(reg.lock().resolved.len() <= RESOLVE_CACHE_CAP);
    }

    /// DOC-11:measure 空行/越界守卫不 panic,且计数行为不变。
    #[test]
    fn measure_guards_do_not_panic() {
        let reg = FontRegistry::new();
        // 空文本 / 全空白 / 纯换行:不 panic
        let (_w, n) = reg.measure_text_weighted("", "Microsoft YaHei", 16.0, 400, 100.0, 0.0);
        assert!(n >= 1);
        let (_w, n) = reg.measure_text_weighted("\n\n", "Microsoft YaHei", 16.0, 400, 100.0, 0.0);
        assert!(n >= 3);
    }

    /// 负缓存 + webfont 优先:注册后立即命中注册表,清空后回系统。
    #[test]
    fn webfont_overrides_system_then_clear() {
        let reg = FontRegistry::new();
        // 系统路径可解析(本机存在 YaHei;CI 精简容器退化为占位条,同样通过)
        let sys = reg.font_data_for("Microsoft YaHei", 400);
        reg.register_font_bytes("Microsoft YaHei", 400, b"override".to_vec());
        let hit = reg.font_data_for("Microsoft YaHei", 400);
        assert_eq!(hit.map(|(d, _)| d.len()), Some(8), "webfont 必须优先于系统");
        reg.clear();
        let after = reg.font_data_for("Microsoft YaHei", 400);
        assert_eq!(
            after.map(|(d, _)| d.len()),
            sys.map(|(d, _)| d.len()),
            "clear 后应回系统选字"
        );
    }
}
