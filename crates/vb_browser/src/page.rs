//! 页面会话:CDP 高层操作 + WPI 捕获协议十要素移植(design/19 附录 A)。
//!
//! 十要素映射(WPI 行号 → 本文件):
//!  1 load+networkidle      → `navigate_and_settle_load`(`capture_engine.py:89-94`)
//!  2 视口只定宽不撑高      → `set_device_metrics`(`controller.py:156-157`)
//!  3 DSF 原生倍率          → `set_device_metrics`(`browser_host.py:99-103`)
//!  4 单拍/分块滚动拼接     → `capture.rs`(`capture_engine.py:232-336`)
//!  5 fonts.ready 资源等待  → `WAIT_ASSETS_JS`(`:394-433`)
//!  6 滚动触发 reveal       → `trigger_scroll_reveals`(`:465-510`)
//!  7 有限动画 finish 定格  → `freeze_animations`(`:435-463`)
//!  8 视觉稳定哈希兜底      → `wait_visual_stability`(`:541-577`)
//!  9 透明/白底展平         → `capture.rs`(`png_exporter.py:15-22`)
//! 10 rAF 节流+reduced-motion → `RAF_THROTTLE_JS` + `emulate_static`(`:45-52`,`:86`)

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::b64;
use crate::browser::BrowserProcess;
use crate::cdp::Cdp;
use crate::limits;

/// rAF 节流注入(页面脚本执行前;WPI `_RENDER_THROTTLE_JS`,16ms)。
pub const RAF_THROTTLE_JS: &str = r#"(() => {
    if (window.__wpiRafThrottled) return;
    window.__wpiRafThrottled = true;
    window.requestAnimationFrame = (cb) =>
        setTimeout(() => cb(performance.now()), 16);
    window.cancelAnimationFrame = (id) => clearTimeout(id);
})();"#;

/// Explicit WebGPU readiness contract. Static canvases are detected immediately;
/// dynamic pages may declare intent on html/body before mounting the canvas.
const WEBGPU_CONTENT_READY_JS: &str = r#"(async () => {
    const selector = 'canvas[data-webgpu-required="true"]';
    const started = Date.now();
    let deadline = null;
    const rootDeclaresWebGPU = () =>
        document.documentElement?.dataset.webgpuRequired === 'true' ||
        document.body?.dataset.webgpuRequired === 'true';
    const check = (resolve) => {
        const nodes = Array.from(document.querySelectorAll(selector));
        const declared = rootDeclaresWebGPU();
        if (deadline === null && (declared || nodes.length)) deadline = Date.now() + 10000;
        if (nodes.length) {
            const failed = nodes.find(node => node.dataset.webgpuStatus === 'failed');
            if (failed) return resolve({required:true,ok:false,error:failed.dataset.webgpuError || 'WebGPU page component failed'});
            if (nodes.every(node => node.dataset.webgpuStatus === 'ready')) return resolve({required:true,ok:true});
        }
        if (deadline !== null && Date.now() >= deadline) {
            const error = nodes.length
                ? 'Timed out waiting for WebGPU page components to render a frame'
                : 'WebGPU page declared required content but mounted no required canvas';
            return resolve({required:true,ok:false,error});
        }
        // Give short hydration/mount work a chance to add a marked canvas.
        // Slower pages must declare data-webgpu-required=true on html/body up front.
        if (deadline === null && Date.now() - started >= 250) return resolve({required:false});
        setTimeout(() => check(resolve), 25);
    };
    return await new Promise(resolve => check(resolve));
})()"#;

/// 字体/图片资源等待(WPI `wait_assets` JS 移植):竞速上限参数化
/// (EXP-11)—— settle 侧把 3s/5s 钳进剩余预算,调用方生成脚本。
pub fn wait_assets_js(fonts_ms: u64, imgs_ms: u64) -> String {
    format!(
        r#"(async () => {{
    try {{
        if (document.fonts && document.fonts.ready) {{
            await Promise.race([
                document.fonts.ready,
                new Promise(r => setTimeout(r, {fonts_ms})),
            ]);
        }}
    }} catch (e) {{}}
    const lazy = document.querySelectorAll('img[loading="lazy"]');
    for (const i of lazy) {{ try {{ i.loading = 'eager'; }} catch (e) {{}} }}
    const imgs = Array.from(document.images);
    const pending = imgs.filter(i => !i.complete || i.naturalWidth === 0);
    if (pending.length) {{
        await Promise.race([
            Promise.all(pending.map(i => new Promise(res => {{
                if (i.complete && i.naturalWidth) return res();
                const done = () => res();
                i.addEventListener('load', done, {{once: true}});
                i.addEventListener('error', done, {{once: true}});
            }}))),
            new Promise(r => setTimeout(r, {imgs_ms})),
        ]);
    }}
    return true;
}})"#
    )
}

/// 有限动画 finish(WPI `freeze_animations` JS;返回仍在跑的无限动画数)。
pub const FREEZE_ANIMATIONS_JS: &str = r#"(() => {
    if (typeof document.getAnimations !== 'function') return 0;
    let inf = 0;
    for (const a of document.getAnimations()) {
        if (a.playState !== 'running') continue;
        let isInf = false;
        try {
            const eff = a.effect;
            const t = eff && typeof eff.getTiming === 'function' ? eff.getTiming() : null;
            isInf = !!(t && (t.iterations === Infinity || t.duration === Infinity));
        } catch (e) {}
        if (isInf) { inf += 1; continue; }
        try { a.finish(); } catch (e) {}
    }
    return inf;
})()"#;

/// 内容尺寸(WPI `content_size` JS)。
pub const CONTENT_SIZE_JS: &str = r#"(() => [
    Math.max(document.documentElement.scrollWidth,
             document.body ? document.body.scrollWidth : 0),
    Math.max(document.documentElement.scrollHeight,
             document.body ? document.body.scrollHeight : 0),
])()"#;

/// 顶部小条隐藏/恢复(WPI `_toggle_fixed_topbar` JS)。
pub const TOGGLE_FIXED_TOPBAR_JS: &str = r#"(hide) => {
    for (const el of document.querySelectorAll('*')) {
        try {
            if (getComputedStyle(el).position !== 'fixed') continue;
            const r = el.getBoundingClientRect();
            if (r.top <= 120 && r.height <= 200) {
                el.style.setProperty('visibility', hide ? 'hidden' : '', 'important');
            }
        } catch (e) {}
    }
}"#;

/// 视口外 canvas 探测(WPI `has_below_fold_canvas` JS)。
pub const BELOW_FOLD_CANVAS_JS: &str = r#"(vh) => {
    for (const c of document.querySelectorAll('canvas')) {
        const r = c.getBoundingClientRect();
        if (r.width > 0 && r.top >= vh) return true;
    }
    return false;
}"#;

/// 外链资源失败收集(WPI `collect_resource_warnings` JS)。
///
/// 判据要「**已经**失败」而不是「还没加载完」,所以调用方必须在 settle 之后调
/// (见 `capture.rs::capture_png` / `print.rs` 的顺序说明)。
///
/// 字体(UP-2)此前**完全不在检测范围内**:`@font-face` 加载失败不会让任何元素
/// 的 `naturalWidth` 变 0,`document.fonts` 里那条 status 变 `error`/`unloaded`,
/// 而这里一个都不查 —— 于是自定义字体掉回系统字体,**零告警**。这是最隐蔽的
/// 一类损坏:版面看着差不多,只有逐字对比才发现字重/字距全错。
/// 现在按 `document.fonts` 的 status 报,并在消息里点名 family/weight/src。
pub const RESOURCE_WARNINGS_JS: &str = r#"() => {
    const out = [];
    for (const el of document.querySelectorAll('img,video,audio,source,link,script,iframe')) {
        const src = el.currentSrc || el.src || el.href;
        if (!src) continue;
        const tag = el.tagName.toLowerCase();
        if (tag === 'img' && el.complete && el.naturalWidth === 0) {
            // 装饰性追踪像素常是 1x1,报它只会淹没真问题(与 artboard 侧门禁同口径)
            const r = el.getBoundingClientRect();
            if (r.width < 2 || r.height < 2) continue;
            // 区分**绝对 file:// URI** 与**相对路径**:两者解析后往往是同一个
            // URL 字符串,混报会让排查者把锅甩错地方(下游实测就误判过一次 —
            // 以为相对路径失效、其实相对路径好好的,是 absolute file:// 被拦)。
            // Chromium 禁止 file:// 页面加载 file:// 绝对 URI 子资源;相对路径
            // (经目录联接)则畅通 —— 改法是去掉 file:/// 前缀。
            const abs = /^file:\/\//i.test(src);
            out.push((abs ? '[绝对 file:// URI,Chromium 必拦,改相对路径] ' : '') + src);
        } else if (tag === 'link' && !el.sheet) {
            out.push(src);
        }
    }
    // @font-face 失败:静默降级成系统字体,产物看着正常、字形全错。
    // status: 'loaded' | 'unloaded'(未用到/未加载) | 'loading' | 'error'
    // 只报 error 与 unloaded —— 后者在页面上真的用到过该 face 时才是问题。
    if (document.fonts) {
        for (const f of document.fonts) {
            if (f.status === 'loaded' || f.status === 'loading') continue;
            let src = '';
            try { src = (f.family || '?') + ' ' + (f.style || 'normal') + ' ' + (f.weight || '400'); } catch (e) {}
            out.push('@font-face ' + f.family + ' [' + f.status + '] ' + src);
        }
    }
    return out;
}"#;

/// 画板取景:重置 body 页边距(P0-3)。页边距属页面 chrome 而非画板画布,
/// 与 native 车道「画板即画布」同语义;仅在画板声明尺寸取景时注入。
pub const BODY_MARGIN_RESET_JS: &str = r#"(() => {
    const s = document.createElement('style');
    s.textContent = 'body { margin: 0 !important; }';
    document.head.appendChild(s);
    return true;
})()"#;

/// 画板矩形定位(P0-3):优先显式 `vb-artboard` 标记(含旧前缀),否则在
/// body 顶层元素里找边界盒与声明尺寸一致者(与 vb_doc 导入器的启发式同
/// 口径的采集侧镜像)。返回视口相对坐标(调用方保证 scrollY=0,即文档坐标)。
pub const ARTBOARD_RECT_JS: &str = r#"(w, h, i = 0) => {
    const SELS = ['.vb-artboard', '.vs-artboard', '.vsm-artboard'];
    let el = null;
    for (const s of SELS) {
        // i = 第几个画板(0 起;03-4 浏览器校对要取当前画板,多画板文档
        // 不再固定第一个)。缺省 0 与旧行为一致。
        const list = document.querySelectorAll(s);
        el = (list.length > 0) ? list[Math.min(i, list.length - 1)] : null;
        if (el) break;
    }
    if (!el && document.body) {
        for (const c of document.body.children) {
            const r = c.getBoundingClientRect();
            if (r.width > 0 && Math.abs(r.width - w) < 1 && (h <= 0 || Math.abs(r.height - h) < 1)) {
                el = c;
                break;
            }
        }
    }
    if (!el) return null;
    const r = el.getBoundingClientRect();
    return [r.x, r.y, r.width, r.height];
}"#;

/// 页面会话:一条 CDP 连接 + 协议级状态(load/网络活动)。
pub struct PageSession {
    pub cdp: Cdp,
    load_fired: bool,
    last_net_activity: Instant,
    // 只在需要镜头缓存的页面启用。None 表示未启用，或无法保证依赖清单完整。
    resources: Option<std::collections::BTreeSet<String>>,
    pub crashed: bool,
    /// 取消探针(硬骨头 #3 静态快照车道收口;None = 不可取消,行为与
    /// 旧版完全一致)。设置后所有 CDP 长等待走 ≤100ms 泵片轮询。
    cancel_probe: Option<crate::cancel::CancelProbe>,
    /// 总 deadline(EXP-02,`--max-wait`):Some 时全部 CDP 调用的等待
    /// 上限被 min(调用方默认, 剩余预算) 收口,预算耗尽立即失败——长任务
    /// 不再静默挂满 180s/300s。与取消探针正交(取消 = 外部意志,超预算 =
    /// 参数契约)。
    overall_deadline: Option<Instant>,
}

impl PageSession {
    /// 连接到 BrowserProcess 新开的标签页。
    pub fn attach(browser: &BrowserProcess) -> Result<Self, String> {
        let ws_path = browser.new_tab("about:blank")?;
        let ws = crate::ws::WsConn::connect(
            "127.0.0.1",
            browser.port,
            &ws_path,
            limits::ATTACH_ENABLE_WAIT,
        )?;
        let mut page = PageSession {
            cdp: Cdp::new(ws),
            load_fired: false,
            last_net_activity: Instant::now(),
            resources: None,
            crashed: false,
            cancel_probe: None,
            overall_deadline: None,
        };
        // 多实例并发冷启动时系统负载高,enable 类调用显著变慢(下游实测
        // 4 实例并发时 5s 超时直接 attach 失败):放宽到 30s 并带一次重试。
        for method in ["Page.enable", "Network.enable", "Runtime.enable"] {
            match page.cdp.call(method, json!({}), limits::ATTACH_ENABLE_WAIT) {
                Ok(_) => {}
                Err(first) => match page.cdp.call(method, json!({}), limits::ATTACH_ENABLE_WAIT) {
                    Ok(_) => eprintln!("kiln: {method} 首次超时({first}),重试成功"),
                    Err(e) => return Err(format!("{method}: {e}")),
                },
            }
        }
        Ok(page)
    }

    /// 注入取消探针(硬骨头 #3):此后所有 CDP 长等待按 ≤100ms 泵片轮询,
    /// 片间查令牌;load 等待循环同样检查。取消以「导出已取消(…)」错误串
    /// 返回,与真失败三态可判(见 `crate::cancel`)。
    pub fn set_cancel_probe(&mut self, probe: crate::cancel::CancelProbe) {
        self.cancel_probe = Some(probe);
    }

    /// 设置总 deadline(EXP-02):此后所有 CDP 调用与 settle 预算被剩余
    /// 预算收口。必须在 attach 后、首个长等待前设置。
    pub fn set_overall_deadline(&mut self, deadline: Instant) {
        self.overall_deadline = Some(deadline);
    }

    /// 剩余总预算(None = 未设,不限);已耗尽 = 零时长。
    pub fn deadline_remaining(&self) -> Option<Duration> {
        self.overall_deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// 把任意等待上限钳进剩余总预算(EXP-02;networkidle 等非 CDP 等待用)。
    pub fn cap_to_deadline(&self, cap: Duration) -> Duration {
        match self.deadline_remaining() {
            Some(rem) => rem.min(cap),
            None => cap,
        }
    }

    /// 统一 CDP 调用入口:设过探针走分片可取消等待,否则原样直呼。
    /// 借助字段级借用(取消探针 ≠ cdp)免整self冲突。
    /// 设过总 deadline 时等待上限 = min(默认, 剩余预算),耗尽立即失败
    /// (EXP-02:错误串固定前缀 `--max-wait`,与取消/真失败可判)。
    fn cdp_call(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let timeout = match self.deadline_remaining() {
            Some(rem) if rem.is_zero() => {
                return Err(format!(
                    "--max-wait 总预算已耗尽,放弃等待 {method}(预算内未完成)"
                ));
            }
            Some(rem) => rem.min(timeout),
            None => timeout,
        };
        match &self.cancel_probe {
            Some(probe) => {
                let p = probe.as_ref();
                self.cdp.call_cancellable(method, params, timeout, p)
            }
            None => self.cdp.call(method, params, timeout),
        }
    }

    /// 边界取消检查(等待循环用):已取消则返回取消标记错误。
    fn check_cancel(&self, what: &str) -> Result<(), String> {
        if let Some(p) = &self.cancel_probe {
            if p() {
                return Err(crate::cancel::wait_cancelled(what));
            }
        }
        Ok(())
    }

    /// 关键截图路径一次重试(EXP-03):CDP 偶发传输失败/响应超时不应让
    /// 整个导出失败;截图是幂等读,重发一次安全(新 call 用新 id,迟到
    /// 响应永不误配)。取消错误不重试(三态);重试仍失败时错误串带两次
    /// 原因,不静默。
    fn cdp_call_retry(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        match self.cdp_call(method, params.clone(), timeout) {
            Ok(v) => Ok(v),
            Err(first) => {
                if crate::cancel::is_wait_cancelled(&first) {
                    return Err(first);
                }
                eprintln!("kiln: {method} 首次失败({first}),重试一次");
                self.cdp_call(method, params, timeout)
                    .map_err(|e| format!("{method} 重试后仍失败: {e}(首次错误: {first})"))
            }
        }
    }

    /// 导航前开始记录，独立于页面可清空、可截断的 Resource Timing 缓冲区。
    pub fn track_resources(&mut self) {
        self.resources = Some(Default::default());
    }

    pub fn resource_urls(&mut self) -> Option<&std::collections::BTreeSet<String>> {
        self.sync_events();
        if self.cdp.dropped_events() != 0 {
            return None;
        }
        self.resources.as_ref()
    }

    fn note_request(&mut self, event: &Value) {
        let Some(resources) = &mut self.resources else {
            return;
        };
        if event["type"] == "Document" {
            return; // 主文档按镜头分拆计入缓存键，不能把整页文件也算作全局依赖。
        }
        let req = &event["request"];
        let Some(url) = req["url"].as_str() else {
            self.resources = None;
            return;
        };
        if url.starts_with("data:") {
            return;
        }
        if req["method"] != "GET" || url.len() > 8192 || resources.len() >= 1024 {
            self.resources = None;
        } else {
            resources.insert(url.to_owned());
        }
    }

    /// 消费事件,维护 load / 网络活动状态。
    fn sync_events(&mut self) {
        for (method, params) in self.cdp.drain_events() {
            if method.starts_with("Network.") {
                if method == "Network.requestWillBeSent" {
                    self.note_request(&params);
                } else if method == "Network.loadingFailed" {
                    self.resources = None;
                }
                self.last_net_activity = Instant::now();
            } else if method == "Page.loadEventFired" {
                self.load_fired = true;
            } else if method == "Inspector.targetCrashed" {
                self.crashed = true;
            }
        }
    }

    /// 渲染器崩溃检测(各等待点轮询;崩溃后继续等待只会超时)。
    pub fn ensure_alive(&mut self) -> Result<(), String> {
        self.sync_events();
        if self.crashed {
            return Err("渲染器崩溃(Inspector.targetCrashed)".into());
        }
        Ok(())
    }

    /// 页面脚本执行前注入(rAF 节流)。
    pub fn add_init_script(&mut self, source: &str) -> Result<(), String> {
        self.cdp.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": source }),
            Duration::from_secs(5),
        )?;
        Ok(())
    }

    /// 视口 + 原生倍率(要素 2/3;只定宽,高用占位值防 100vh 撑爆)。
    pub fn set_device_metrics(&mut self, width: u32, height: u32, dsf: u32) -> Result<(), String> {
        self.set_scaled_viewport(width, height, dsf as f64)
    }

    /// 草稿按像素比缩小，保留原来的 CSS 视口和媒体查询。
    pub fn set_scaled_viewport(&mut self, width: u32, height: u32, dsf: f64) -> Result<(), String> {
        if !dsf.is_finite() || dsf <= 0.0 || dsf > 8.0 {
            return Err("无效设备像素比".into());
        }
        self.cdp.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": width,
                "height": height,
                "deviceScaleFactor": dsf,
                "mobile": false
            }),
            Duration::from_secs(5),
        )?;
        Ok(())
    }

    /// screen 媒体 + prefers-reduced-motion:reduce(要素 10)。
    pub fn emulate_static(&mut self) -> Result<(), String> {
        self.cdp.call(
            "Emulation.setEmulatedMedia",
            json!({
                "media": "screen",
                "features": [ { "name": "prefers-reduced-motion", "value": "reduce" } ]
            }),
            Duration::from_secs(5),
        )?;
        Ok(())
    }

    /// 仅 screen 媒体(PDF 用,保持动画状态不变)。
    pub fn emulate_media_screen(&mut self) -> Result<(), String> {
        self.cdp.call(
            "Emulation.setEmulatedMedia",
            json!({ "media": "screen" }),
            Duration::from_secs(5),
        )?;
        Ok(())
    }

    /// 导航并等待 load(要素 1 前半;30s 上限)。
    pub fn navigate(&mut self, url: &str) -> Result<(), String> {
        // 多实例并发冷启动时 CDP 响应可能远慢于单实例(下游 w4 实测
        // "Page.navigate 等待响应超时"):35s + 一次重试
        match self.cdp_call(
            "Page.navigate",
            json!({ "url": url }),
            Duration::from_secs(35),
        ) {
            Ok(_) => {}
            Err(first) => {
                if crate::cancel::is_wait_cancelled(&first) {
                    return Err(first);
                }
                eprintln!("kiln: Page.navigate 首次超时({first}),重试一次");
                self.cdp_call(
                    "Page.navigate",
                    json!({ "url": url }),
                    Duration::from_secs(35),
                )?;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.load_fired {
            self.check_cancel("Page.load 等待")?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("页面加载超时(load 事件未触发)".into());
            }
            self.cdp.pump(remaining.min(Duration::from_millis(50)))?;
            self.sync_events();
            self.ensure_alive()?;
        }
        Ok(())
    }

    /// networkidle(500ms 静默;3s 上限后放弃,与 WPI 容错一致)。
    pub fn wait_network_idle(&mut self, cap: Duration) {
        let deadline = Instant::now() + cap;
        loop {
            self.sync_events();
            if self.last_net_activity.elapsed() >= Duration::from_millis(500) {
                return;
            }
            if Instant::now() >= deadline {
                return;
            }
            let _ = self.cdp.pump(Duration::from_millis(50));
            self.sync_events();
        }
    }

    pub fn sleep(&mut self, ms: u64) {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            let _ = self.cdp.pump(Duration::from_millis(20));
            self.sync_events();
        }
    }

    /// evaluate:表达式求值(可 await Promise),返回 returnByValue 结果。
    pub fn evaluate(&mut self, expression: &str, await_promise: bool) -> Result<Value, String> {
        let res = self.cdp_call(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": await_promise,
            }),
            Duration::from_secs(30),
        )?;
        if let Some(detail) = res.get("exceptionDetails") {
            return Err(format!(
                "页面执行异常: {}",
                detail.get("text").and_then(Value::as_str).unwrap_or("?")
            ));
        }
        // cdp.call 返回 CDP result 层:内层 result.value 才是 returnByValue 的值
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// WebGPU 显式车道的能力门:请求一个硬件 adapter,未拿到时不把
    /// --webgpu 静默降级成 WebGL/软件渲染。
    pub fn webgpu_adapter_available(&mut self) -> Result<bool, String> {
        let result = self.evaluate(
            "(async () => { if (!navigator.gpu) return false; try { return !!(await navigator.gpu.requestAdapter({powerPreference:'high-performance'})); } catch (_) { return false; } })()",
            true,
        )?;
        Ok(result.as_bool().unwrap_or(false))
    }

    /// Wait for page components that explicitly require a WebGPU first frame.
    /// Ordinary pages are unaffected; Artboard's upstream shader host marks its canvases.
    pub fn wait_webgpu_content_ready(&mut self) -> Result<(), String> {
        let result = self.evaluate(WEBGPU_CONTENT_READY_JS, true)?;
        if result.get("required").and_then(Value::as_bool) != Some(true) {
            return Ok(());
        }
        if result.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        Err(result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("WebGPU page content did not become ready")
            .to_string())
    }

    // ------------------------------------------------------------ 页面查询
    pub fn content_size(&mut self) -> Result<(u32, u32), String> {
        let v = self.evaluate(CONTENT_SIZE_JS, false)?;
        let arr = v.as_array().ok_or("content_size 返回非数组")?;
        let w = arr.first().and_then(Value::as_f64).unwrap_or(1.0);
        let h = arr.get(1).and_then(Value::as_f64).unwrap_or(1.0);
        Ok((w.max(1.0) as u32, h.max(1.0) as u32))
    }

    pub fn inner_height(&mut self) -> Result<u32, String> {
        let v = self.evaluate("(() => window.innerHeight || 600)()", false)?;
        Ok(v.as_f64().unwrap_or(600.0) as u32)
    }

    pub fn scroll_y(&mut self) -> u32 {
        self.evaluate("(() => window.scrollY || 0)()", false)
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as u32
    }

    pub fn scroll_to(&mut self, y: u32) {
        let _ = self.evaluate(&format!("(() => {{ window.scrollTo(0, {y}); }})()"), false);
    }

    pub fn wait_two_raf(&mut self) {
        let _ = self.evaluate(
            "(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))))()",
            true,
        );
    }

    pub fn has_below_fold_canvas(&mut self) -> bool {
        let vh = self.inner_height().unwrap_or(600);
        self.evaluate(&format!("({BELOW_FOLD_CANVAS_JS})({vh})"), false)
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn collect_resource_warnings(&mut self) -> Vec<String> {
        match self.evaluate(&format!("({RESOURCE_WARNINGS_JS})()"), false) {
            Ok(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| format!("外部资源加载失败: {s}"))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// 顶部小条显隐(要素 4 子步骤)。
    pub fn toggle_fixed_topbar(&mut self, hide: bool) {
        // TOGGLE_FIXED_TOPBAR_JS 为 `(hide) => {...}`,此处带参直调
        let js = format!("({})({})", TOGGLE_FIXED_TOPBAR_JS, hide);
        let _ = self.evaluate(&js, false);
    }

    // ----------------------------------------------------------- 截图/打印
    /// 隔离截图必须显式清空合成器底色，单靠页面背景透明还不够。
    pub fn transparent_surface(&mut self, enabled: bool) -> Result<(), String> {
        let params = if enabled {
            json!({"color":{"r":0,"g":0,"b":0,"a":0}})
        } else {
            json!({})
        };
        self.cdp_call(
            "Emulation.setDefaultBackgroundColorOverride",
            params,
            Duration::from_secs(5),
        )?;
        Ok(())
    }

    /// Page.captureScreenshot。clip 为 CSS px(视口相对;beyond=true 时为文档坐标)。
    pub fn screenshot(
        &mut self,
        format: &str,
        quality: Option<u8>,
        clip: Option<(f64, f64, f64, f64)>,
        beyond: bool,
        omit_background: bool,
    ) -> Result<Vec<u8>, String> {
        let mut params = json!({
            "format": format,
            "captureBeyondViewport": beyond,
            "omitBackground": omit_background,
        });
        if let Some(quality) = quality {
            params["quality"] = json!(quality);
        }
        if let Some((x, y, w, h)) = clip {
            params["clip"] = json!({ "x": x, "y": y, "width": w, "height": h, "scale": 1 });
        }
        // 180s 截图等待经分片可取消通道(硬骨头 #3):≤100ms/片,片间查令牌;
        // 失败一次重试(EXP-03,关键截图路径)
        let res = self.cdp_call_retry("Page.captureScreenshot", params, limits::SCREENSHOT_WAIT)?;
        let data = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "截图响应缺少 data".to_string())?;
        b64::decode(data).map_err(|e| format!("截图数据解码失败: {e}"))
    }

    /// Page.captureScreenshot(PNG 快档:`optimizeForSpeed` 为 Chrome 125+
    /// 参数,用更轻的压缩换取更快编码 —— 4:2:0 无损焦虑的正解,文件略大)。
    pub fn screenshot_fast_png(&mut self) -> Result<Vec<u8>, String> {
        let params = json!({
            "format": "png",
            "optimizeForSpeed": true,
            "captureBeyondViewport": false,
        });
        let res = self.cdp_call_retry("Page.captureScreenshot", params, limits::SCREENSHOT_WAIT)?;
        let data = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "截图响应缺少 data".to_string())?;
        b64::decode(data).map_err(|e| format!("截图数据解码失败: {e}"))
    }

    /// 视觉稳定探针截图(PERF-04):clip.scale 让浏览器端直接产出长边
    /// ≤128px 的 JPEG —— 免全页截图传输与解码(慢机每拍 ~0.5-1s → 十几
    /// ms 级)。仅供 fast_hash 探针用;交付截图走 [`PageSession::screenshot`]。
    pub fn screenshot_probe(&mut self, w: f64, h: f64) -> Result<Vec<u8>, String> {
        let scale = (128.0 / w.max(h).max(1.0)).clamp(1.0 / 4096.0, 1.0);
        let params = json!({
            "format": "jpeg",
            "quality": 50,
            "captureBeyondViewport": true,
            "clip": { "x": 0.0, "y": 0.0, "width": w, "height": h, "scale": scale },
        });
        let res = self.cdp_call("Page.captureScreenshot", params, limits::BEGIN_FRAME_WAIT)?;
        let data = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "探针截图响应缺少 data".to_string())?;
        b64::decode(data).map_err(|e| format!("探针截图解码失败: {e}"))
    }

    /// HeadlessExperimental.beginFrame:CDP **显式驱动一帧**并顺带截图。
    ///
    /// 这是 headless 逐帧截屏的正道:空闲页面(SEEK 驱动的确定性渲染页、
    /// 无 CSS 动画/无 rAF)上,`Page.captureScreenshot` 要等合成器调度
    /// 产出下一帧 —— 实测固定 ~530ms/帧(且 --gpu 无改善,瓶颈在调度
    /// 不在光栅)。beginFrame 由我们发起 BeginFrame,产帧 + 截图一步
    /// 完成,不再依赖调度节奏。需要启动参数 `--enable-begin-frame-control`。
    pub fn begin_frame_screenshot(
        &mut self,
        format: &str,
        quality: Option<u8>,
    ) -> Result<Vec<u8>, String> {
        let mut shot = json!({ "format": format });
        if let Some(quality) = quality {
            shot["quality"] = json!(quality);
        }
        // noDisplayUpdates=true:不把该帧提交到显示表面,只产出截图。
        // 逐帧导出场景没有"观看者",跳过显示提交省一遍合成;
        // VB_BF_DISPLAY=1 可回退(若某内核 true 下内容异常)
        let no_display = !std::env::var("VB_BF_DISPLAY")
            .map(|v| v == "1")
            .unwrap_or(false);
        let params = json!({ "noDisplayUpdates": no_display, "screenshot": shot });
        // 60s beginFrame 等待同样走分片可取消通道;失败一次重试(EXP-03)
        let res = self
            .cdp_call_retry(
                "HeadlessExperimental.beginFrame",
                params,
                limits::BEGIN_FRAME_WAIT,
            )
            .map_err(|e| {
                if crate::cancel::is_wait_cancelled(&e) {
                    e
                } else {
                    format!("beginFrame 失败(需 --enable-begin-frame-control): {e}")
                }
            })?;
        let data = res
            .get("screenshotData")
            .and_then(Value::as_str)
            .ok_or_else(|| "beginFrame 响应缺少 screenshotData".to_string())?;
        b64::decode(data).map_err(|e| format!("beginFrame 截图解码失败: {e}"))
    }

    /// Page.printToPDF。
    pub fn print_to_pdf(
        &mut self,
        paper_width_in: f64,
        paper_height_in: f64,
        prefer_css_page_size: bool,
    ) -> Result<Vec<u8>, String> {
        let params = json!({
            "printBackground": true,
            "paperWidth": paper_width_in,
            "paperHeight": paper_height_in,
            "marginTop": 0.0,
            "marginBottom": 0.0,
            "marginLeft": 0.0,
            "marginRight": 0.0,
            "scale": 1.0,
            "preferCSSPageSize": prefer_css_page_size,
        });
        // 300s printToPDF 等待同样走分片可取消通道
        let res = self.cdp_call("Page.printToPDF", params, limits::PRINT_PDF_WAIT)?;
        let data = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "printToPDF 响应缺少 data".to_string())?;
        b64::decode(data).map_err(|e| format!("PDF 数据解码失败: {e}"))
    }

    pub fn close(&mut self) {
        self.cdp.close();
    }
}

#[cfg(test)]
mod webgpu_readiness_contract_tests {
    use super::WEBGPU_CONTENT_READY_JS;

    #[test]
    fn dynamic_webgpu_mount_requires_root_intent_or_short_grace() {
        assert!(WEBGPU_CONTENT_READY_JS.contains("dataset.webgpuRequired === 'true'"));
        assert!(WEBGPU_CONTENT_READY_JS.contains("Date.now() - started >= 250"));
        assert!(WEBGPU_CONTENT_READY_JS.contains("Date.now() + 10000"));
        assert!(WEBGPU_CONTENT_READY_JS.contains("mounted no required canvas"));
        assert!(WEBGPU_CONTENT_READY_JS.contains("dataset.webgpuStatus === 'ready'"));
    }
}
