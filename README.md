<p align="center">
  <img src="assets/readme/kiln-architecture.png" alt="Kiln v0.17 · 11-Crate 独立 HTML/CSS 平面与动态渲染导出引擎架构" width="100%">
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-ACL--1.0-f59e0b" alt="License: ACL-1.0"></a>
  <img src="https://img.shields.io/badge/version-0.17.0-0ea5e9" alt="version 0.17.0">
  <img src="https://img.shields.io/badge/rust-1.88%2B-1f2328" alt="Rust 1.88+">
  <img src="https://img.shields.io/badge/formats-9%20export%20%7C%203%20import-10b981" alt="9 export | 3 import">
</p>

<p align="center"><b>简体中文</b> · <a href="README.en.md">English</a></p>

# Kiln

独立的 Rust HTML/CSS 平面与动态渲染导出引擎。同一份标准 HTML/CSS 工程直出 **PNG / JPG / GIF / MP4 / SVG / PDF / EPS / AI / PPTX** 九种格式，并支持逆向导入 **SVG / PDF / AI** 还原为可编辑 HTML。

Kiln 从 [VellumBench](https://github.com/GreenChennai/VellumBench) 独立拆仓，作为共同底层引擎服务两大下游：
- **[artboard](https://github.com/GreenChennai/artboard)**（CLI 下游）：AI Agent 平面设计与代码动态视频/动态图制作技能。
- **[VellumBench](https://github.com/GreenChennai/VellumBench)**（Rust Workspace 下游）：桌面 HTML/CSS 矢量设计编辑器。

---

## 核心能力与 v0.17 亮点

- **v0.17.0 原子交付与严格契约升级**：统一全链路可取消原子写盘（`write_atomic_cancellable`，提交前取消返回 `rc=130` 且原文件逐字节不变）；CLI 参数解析错误统一输出结构化 JSON（`{"ok":false,"error":...}`）；PDF/AI 新增 `--vector strict` 严格矢量模式；补齐 `transparent_ignored` 降级告警、`--max-wait 0` 无限制契约对齐，以及浏览器截图/DOM 快照/SVG 与现代滤镜稳定性修复。

- **双车道渲染（浏览器高保真道 + 纯 Rust 现代 CSS 自研道）**：
  - `--engine auto`（默认）在系统 Edge/Chrome/`chrome-headless-shell` 在位时走浏览器高保真道；无浏览器或显式 `--engine native` 走纯 Rust 引擎（CPU + Vello）。
  - **v0.16 自研光栅道全面补齐现代 CSS**：原生支持 `oklch()` / `oklab()` / `oklch(from …)` / `color-mix()`、`linear-gradient(in oklch …)`、`conic-gradient()`、`clip-path`（`inset`/`circle`/`ellipse`/`polygon`/`path()`/`shape()`）、渐变与重复渐变 `mask-image` / `mask-composite`、`backdrop-filter` / `filter`（含 `drop-shadow`）、`box-shadow`（外投影 + `inset`）、`-webkit-text-stroke` + `paint-order`、`background-clip: text`、`mix-blend-mode`、`corner-shape: squircle`、`text-box` 以及 CSS 3D `perspective` + `rotateX/Y/Z` + `translateZ`。
  - 无法原生承接的边界特性（如 `mask: url(#id)` 或原生矢量路线丢弃）均上抛强类型 `warnings` 并置 `degraded: true`，零静默丢弃。
- **默认 `dom-v2` 可编辑 PDF / AI**：`--vector auto` 导出 PDF/AI 默认走 `dom-v2`（11 页混合海报与双面画板对拍 `min SSIM 0.978`、中位 MAE `0.63`），保留 CIDFontType2 中文真文本与 OCG 图层，复杂滤镜/蒙版按需透明栅格化；`--vector dom` 保留为显式旧路线。
- **确定性动效与镜头缓存管线**：支持 `__ab.seek`、`render(t)` 与 CSS/WAAPI 确定性时钟，内置单时间轴镜头缓存、静帧复用、单层文字横带裁切、`--profile draft|final`、`--cpu-budget`、`--workers 1..4`、硬件编码器选择（`x264`/`nvenc`/`amf`/`qsv`）与 stdin `q` 优雅取消。
- **可观测与原子交付**：404 缺失资源/字体回退/未收敛动画均诚实上报 `degraded: true`；动画 JSON 始终输出解析后真实宽高；产物均经同卷临时文件原子落盘，失败或取消保留原文件。

---

## 格式支持矩阵

| 方向 | 格式 | 关键特性 |
|---|---|---|
| **静态位图** | `PNG` / `JPG` | 1x–8x 倍率、透明通道、双车道（浏览器 / 纯 Rust 自研）、`--webgpu` 显式 GPU 路径 |
| **动态视频** | `GIF` / `MP4` | 确定性 seek 采样（`loop`/`hold`）、两 pass FFmpeg 调色板、镜头缓存、WebCodecs / 截图双路 |
| **可编辑矢量** | `SVG` / `PDF` / `AI` / `EPS` / `PPTX` | PDF/AI 默认 `dom-v2`（CID 中文真文本 + OCG 图层 + 多画板）；SVG/PPTX 真文本节点 |
| **逆向导入** | `import`（`SVG` / `PDF` / `AI`） | SVG 纯 Rust（`usvg`）零外依赖导入；PDF/AI 经 `pdfium` 还原规范化 HTML/CSS |
| **位图工具箱** | `img` | `crop` / `trim-border` / `stitch` / `blur` / `pad` / `info` 纯像素无损工序 |

---

## 目录结构（11-Crate Workspace）

```text
Kiln/
├── Cargo.toml                  # 11-crate Rust workspace 根配置（v0.17.0）
├── crates/
│   ├── vb_common/              # OKLab/OKLCH 色彩、单位变换、原子写盘与路径安全
│   ├── vb_css/                 # 现代 CSS L1 白名单、规范化排序与值解析
│   ├── vb_html/                # HTML5 解析与 canonical 序列化
│   ├── vb_textmeasure/         # 字体注册表、CJK 禁则断行与真字形量测
│   ├── vb_doc/                 # HTML/CSS 双向场景图（L0 无损 / L1 字节幂等）
│   ├── vb_animation/           # @keyframes / calc() / 变量时间轴求值
│   ├── vb_layout/              # Taffy 文档流 / Flex / 绝对定位几何求值
│   ├── vb_render/              # 纯 Rust 渲染核心（CPU + Vello + modern_fx / cpu_fx）
│   ├── vb_export/              # SVG 导出与三端一致性基准
│   ├── vb_browser/             # 原生 CDP / WebSocket 浏览器驱动、WebGPU 与静态服务
│   └── vb_kiln/                # 九格式写入器、dom-v2、anim_pool、import 与 kiln-cli
├── assets/fonts/               # 内置测试与基础字体资产
├── examples/                   # 示例 HTML 工程（landing / poster / resume）
└── tools/                      # kiln016.py / kiln016_lanes.py / kiln016_motion.py 验收套件
```

---

## 构建与快速开始

```bash
# 构建单文件 CLI
cargo build --release -p vb_kiln --bin kiln-cli

# 环境自检
target/release/kiln-cli selfcheck

# 静态导出（自动双车道 / 纯 Rust 自研道）
target/release/kiln-cli export --source examples/poster --output poster.png --scale 2
target/release/kiln-cli export --source examples/poster --output poster-native.png --engine native

# 可编辑 PDF / AI（默认 dom-v2）
target/release/kiln-cli export --source examples/poster --output poster.ai

# 确定性视频（支持 draft 预览与 CPU 预算）
target/release/kiln-cli export --source scene.html --output preview.mp4 --fps 25 --duration 6 --profile draft --cpu-budget 70

# 逆向导入 SVG 为 HTML 项目
target/release/kiln-cli import --source poster.svg --output imported-project
```

### 测试与验收

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -j 2
```

---

## 致谢

- 上下游生态：[GreenChennai/artboard](https://github.com/GreenChennai/artboard) · [GreenChennai/VellumBench](https://github.com/GreenChennai/VellumBench)
- 核心开源依赖与工具：[Taffy](https://github.com/DioxusLabs/taffy) · [Vello](https://github.com/linebender/vello) · [tiny-skia](https://github.com/linebender/tiny-skia) · [usvg / resvg](https://github.com/linebender/resvg) · [kurbo](https://github.com/linebender/kurbo) · [skrifa / read-fonts / write-fonts](https://github.com/googlefonts/fontations) · [rustybuzz](https://github.com/harfbuzz/rustybuzz) · [pdf-writer](https://github.com/typst/pdf-writer) · [svg2pdf](https://github.com/typst/svg2pdf) · [pdfium-render](https://github.com/ajrcarey/pdfium-render) · [html5ever](https://github.com/servo/html5ever) · [cssparser](https://github.com/servo/rust-cssparser) · [image-rs](https://github.com/image-rs/image) · [FFmpeg](https://ffmpeg.org/)

---

## License

采用 **ACL-1.0（Artboard 社区开源协议）**，详见 [LICENSE](LICENSE)。使用 Kiln 渲染导出的图片、矢量与视频成品归使用者所有，可自由商用，无开源义务。
