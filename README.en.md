<p align="center">
  <img src="assets/readme/kiln-architecture.png" alt="Kiln v0.17 · Standalone 11-Crate HTML/CSS Rendering & Export Engine" width="100%">
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-ACL--1.0-f59e0b" alt="License: ACL-1.0"></a>
  <img src="https://img.shields.io/badge/version-0.17.0-0ea5e9" alt="version 0.17.0">
  <img src="https://img.shields.io/badge/rust-1.88%2B-1f2328" alt="Rust 1.88+">
  <img src="https://img.shields.io/badge/formats-9%20export%20%7C%203%20import-10b981" alt="9 export | 3 import">
</p>

<p align="center"><a href="README.md">简体中文</a> · <b>English</b></p>

# Kiln

A standalone Rust HTML/CSS graphic and motion rendering/export engine. From a single standard HTML/CSS source project, Kiln deterministically exports **PNG / JPG / GIF / MP4 / SVG / PDF / EPS / AI / PPTX**, and reverse-imports **SVG / PDF / AI** back into editable HTML.

Extracted from [VellumBench](https://github.com/GreenChennai/VellumBench) into its own repository, Kiln powers two downstream consumers:
- **[artboard](https://github.com/GreenChennai/artboard)** (CLI downstream): AI agent graphic design and code-driven motion video/GIF skill.
- **[VellumBench](https://github.com/GreenChennai/VellumBench)** (Rust workspace downstream): desktop HTML/CSS vector editor.

---

## Highlights in v0.17

- **v0.17.0 Atomic Cancellable Delivery & Strict CLI Contracts**: Unified cancellable atomic output commits (`write_atomic_cancellable`, exiting `rc=130` on pre-commit cancel while preserving prior targets byte-for-byte), structured JSON stderr for CLI parse errors, new `--vector strict` PDF/AI export mode, `transparent_ignored` degradation reporting, `--max-wait 0` contract alignment, and browser capture / DOM snapshot / SVG / modern-FX reliability fixes.

- **Dual-Lane Rendering (Browser High-Fidelity + Pure-Rust Modern CSS Native)**:
  - `--engine auto` (default) drives system Edge/Chrome/`chrome-headless-shell` via zero-dependency Rust CDP; when headless browser is absent or `--engine native` is requested, Kiln renders via its pure-Rust engine (CPU + Vello).
  - **v0.16 Native Modern CSS Coverage**: `oklch()` / `oklab()` / `oklch(from …)` / `color-mix()`, `linear-gradient(in oklch …)`, `conic-gradient()`, `clip-path` (`inset`/`circle`/`ellipse`/`polygon`/`path()`/`shape()`), gradient & repeating-gradient `mask-image` / `mask-composite`, `backdrop-filter` / `filter` (including `drop-shadow`), outer + `inset` `box-shadow`, `-webkit-text-stroke` + `paint-order`, `background-clip: text`, `mix-blend-mode`, `corner-shape: squircle`, `text-box`, and CSS 3D `perspective` + `rotateX/Y/Z` + `translateZ`.
  - Unsupported edge cases (e.g., `mask: url(#id)` or legacy vector drops) emit typed `warnings` and set `degraded: true`—never silent loss.
- **`dom-v2` Default Editable PDF / AI**: `--vector auto` routes PDF/AI to `dom-v2` by default (11-page acceptance benchmark: `min SSIM 0.978`, median MAE `0.63`), preserving editable CIDFontType2 CJK text and OCG layers while selectively rasterizing complex filters/masks (`--vector dom` remains explicit opt-in).
- **Deterministic Motion & Shot-Cached Video Pipeline**: Supports `__ab.seek`, `render(t)`, and CSS/WAAPI clocks, single-timeline shot caching, still-frame deduplication, strip capture, `--profile draft|final`, `--cpu-budget`, `--workers 1..4`, hardware encoders (`x264`/`nvenc`/`amf`/`qsv`), and graceful stdin `q` cancellation.
- **Observability & Atomic Output**: Missing 404 assets, font fallbacks, and non-converged states honestly set `degraded: true`; animation JSON reports resolved viewport dimensions; outputs commit atomically via same-volume temp files.

---

## Format Matrix

| Category | Formats | Key Capabilities |
|---|---|---|
| **Raster** | `PNG` / `JPG` | 1x–8x scale, alpha support, dual-lane (browser / pure-Rust native), explicit `--webgpu` GPU lane |
| **Motion** | `GIF` / `MP4` | Deterministic seek (`loop`/`hold`), 2-pass FFmpeg palette, shot cache, WebCodecs / screenshot lanes |
| **Vector** | `SVG` / `PDF` / `AI` / `EPS` / `PPTX` | Default `dom-v2` PDF/AI (editable CID CJK text, OCG layers, multi-artboard); real text in SVG/PPTX |
| **Import** | `import` (`SVG` / `PDF` / `AI`) | Zero-dependency Rust SVG import (`usvg`); PDF/AI import via `pdfium` to canonical HTML/CSS |
| **Image Ops** | `img` | Pixel-exact `crop`, `trim-border`, `stitch`, `blur`, `pad`, `info` |

---

## Workspace Layout (11 Crates)

```text
Kiln/
├── Cargo.toml                  # 11-crate Rust workspace manifest (v0.17.0)
├── crates/
│   ├── vb_common/              # OKLab/OKLCH color, units, transforms, atomic I/O & path safety
│   ├── vb_css/                 # Modern CSS L1 whitelist, canonical sorting & value parsing
│   ├── vb_html/                # HTML5 parser & canonical serializer
│   ├── vb_textmeasure/         # Font registry, CJK line-breaking & glyph measurement
│   ├── vb_doc/                 # Bidirectional HTML/CSS scene graph (L0 lossless / L1 idempotent)
│   ├── vb_animation/           # @keyframes / calc() / CSS var deterministic timeline evaluation
│   ├── vb_layout/              # Taffy flow / flex / absolute layout geometry solver
│   ├── vb_render/              # Pure-Rust renderer (CPU + Vello + modern_fx / cpu_fx)
│   ├── vb_export/              # SVG serializer & CPU/SVG parity benchmark
│   ├── vb_browser/             # Native Rust CDP / WebSocket driver, WebGPU & static server
│   └── vb_kiln/                # 9-format writers, dom-v2, anim_pool, import & kiln-cli
├── assets/fonts/               # Embedded test & baseline fonts
├── examples/                   # Sample HTML projects (landing / poster / resume)
└── tools/                      # kiln016.py / kiln016_lanes.py / kiln016_motion.py acceptance suites
```

---

## Build & Quick Start

```bash
# Build single-binary CLI
cargo build --release -p vb_kiln --bin kiln-cli

# Environment selfcheck
target/release/kiln-cli selfcheck

# Static export (auto dual-lane / pure-Rust native lane)
target/release/kiln-cli export --source examples/poster --output poster.png --scale 2
target/release/kiln-cli export --source examples/poster --output poster-native.png --engine native

# Editable PDF / AI (defaults to dom-v2)
target/release/kiln-cli export --source examples/poster --output poster.ai

# Deterministic video with draft profile & CPU budget
target/release/kiln-cli export --source scene.html --output preview.mp4 --fps 25 --duration 6 --profile draft --cpu-budget 70

# Reverse-import SVG to editable HTML project
target/release/kiln-cli import --source poster.svg --output imported-project
```

### Verification

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -j 2
```

---

## Acknowledgements

- Downstream ecosystem: [GreenChennai/artboard](https://github.com/GreenChennai/artboard) · [GreenChennai/VellumBench](https://github.com/GreenChennai/VellumBench)
- Core open-source dependencies & tools: [Taffy](https://github.com/DioxusLabs/taffy) · [Vello](https://github.com/linebender/vello) · [tiny-skia](https://github.com/linebender/tiny-skia) · [usvg / resvg](https://github.com/linebender/resvg) · [kurbo](https://github.com/linebender/kurbo) · [skrifa / read-fonts / write-fonts](https://github.com/googlefonts/fontations) · [rustybuzz](https://github.com/harfbuzz/rustybuzz) · [pdf-writer](https://github.com/typst/pdf-writer) · [svg2pdf](https://github.com/typst/svg2pdf) · [pdfium-render](https://github.com/ajrcarey/pdfium-render) · [html5ever](https://github.com/servo/html5ever) · [cssparser](https://github.com/servo/rust-cssparser) · [image-rs](https://github.com/image-rs/image) · [FFmpeg](https://ffmpeg.org/)

---

## License

Licensed under **ACL-1.0 (Artboard Community License 1.0)** — see [LICENSE](LICENSE). Rendered images, vectors, and videos produced by Kiln belong to the user and may be used commercially without open-source obligations.
