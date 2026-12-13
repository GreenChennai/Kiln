//! 颜色:解析与最短 hex 规范化(设计文档 04 篇 §5.2:小写 hex,`#ffffff` → `#fff`)。

/// sRGB 颜色(8bit 各通道)。sRGB 即网页唯一色彩空间(设计文档 03 篇 §5.4)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const TRANSPARENT: Rgba = Rgba {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };
    pub const WHITE: Rgba = Rgba {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };
    pub const BLACK: Rgba = Rgba {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };

    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// 最短 hex:`#fff` / `#aabbcc` / `#aabbccdd`(alpha < 255 才带)。
    pub fn to_shortest_hex(self) -> String {
        let hex = |v: u8| format!("{v:02x}");
        let (r, g, b, a) = (hex(self.r), hex(self.g), hex(self.b), hex(self.a));
        let compress = |pair: &str| {
            let b = pair.as_bytes();
            if b[0] == b[1] {
                format!("{}", b[0] as char)
            } else {
                pair.to_string()
            }
        };
        if self.a == 255 {
            let (r, g, b) = (compress(&r), compress(&g), compress(&b));
            if r.len() == 1 && g.len() == 1 && b.len() == 1 {
                format!("#{r}{g}{b}")
            } else {
                format!("#{}{}{}", hex(self.r), hex(self.g), hex(self.b))
            }
        } else {
            format!("#{r}{g}{b}{a}")
        }
    }

    pub fn to_rgb_f32(self) -> [f32; 4] {
        [
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            self.a as f32 / 255.0,
        ]
    }
}

/// 解析颜色:hex(`#rgb #rgba #rrggbb #rrggbbaa`)、`rgb()/rgba()`、`hsl()/hsla()`、
/// `oklch()/oklab()`、相对颜色 `oklch(from ...)`、`color-mix()` 与常用命名色。
pub fn parse_color(s: &str) -> Option<Rgba> {
    let t = s.trim();
    if let Some(hexpart) = t.strip_prefix('#') {
        return parse_hex(hexpart);
    }
    let lower = t.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("rgba(") {
        let v = parse_func_args(rest)?;
        return Some(Rgba::new(v[0], v[1], v[2], v[3]));
    }
    if let Some(rest) = lower.strip_prefix("rgb(") {
        // CSS Color 4:rgb() 可以带 alpha(`rgb(255 0 0 / 50%)`)
        let v = parse_func_args(rest)?;
        return Some(Rgba::new(v[0], v[1], v[2], v[3]));
    }
    if let Some(rest) = lower.strip_prefix("hsla(") {
        let (h, sl, li, a) = parse_hsl_args(rest)?;
        return Some(hsl_to_rgb(h, sl, li, a));
    }
    if let Some(rest) = lower.strip_prefix("hsl(") {
        let (h, sl, li, a) = parse_hsl_args(rest)?;
        return Some(hsl_to_rgb(h, sl, li, a));
    }
    if let Some(rest) = lower.strip_prefix("oklch(") {
        return parse_oklch(rest);
    }
    if let Some(rest) = lower.strip_prefix("oklab(") {
        return parse_oklab(rest);
    }
    if let Some(rest) = lower.strip_prefix("color-mix(") {
        return parse_color_mix(rest);
    }
    named(&lower)
}

fn parse_hex(h: &str) -> Option<Rgba> {
    if !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match h.len() {
        3 => {
            let v: Vec<u8> = (0..3)
                .map(|i| u8::from_str_radix(&h[i..i + 1], 16).map(|x| x * 17))
                .collect::<Result<_, _>>()
                .ok()?;
            Some(Rgba::new(v[0], v[1], v[2], 255))
        }
        4 => {
            let v: Vec<u8> = (0..4)
                .map(|i| u8::from_str_radix(&h[i..i + 1], 16).map(|x| x * 17))
                .collect::<Result<_, _>>()
                .ok()?;
            Some(Rgba::new(v[0], v[1], v[2], v[3]))
        }
        6 => Some(Rgba::new(
            u8::from_str_radix(&h[0..2], 16).ok()?,
            u8::from_str_radix(&h[2..4], 16).ok()?,
            u8::from_str_radix(&h[4..6], 16).ok()?,
            255,
        )),
        8 => Some(Rgba::new(
            u8::from_str_radix(&h[0..2], 16).ok()?,
            u8::from_str_radix(&h[2..4], 16).ok()?,
            u8::from_str_radix(&h[4..6], 16).ok()?,
            u8::from_str_radix(&h[6..8], 16).ok()?,
        )),
        _ => None,
    }
}

/// 解析 `r,g b[/ a]` 参数到 `)`;支持 0-255 与百分比,以及
/// CSS Color 4 现代空格语法(`rgb(255 0 0 / 50%)`,此前整条解析失败
/// 导致填充静默丢失)。
fn parse_func_args(rest: &str) -> Option<[u8; 4]> {
    let inner = rest.strip_suffix(')')?;
    // 现代语法:斜杠前 3 通道,后 alpha
    if inner.contains('/') {
        let (rgb_part, a_part) = inner.split_once('/')?;
        let chans: Vec<&str> = rgb_part.split_whitespace().collect();
        if chans.len() != 3 {
            return None;
        }
        let a = parse_alpha(a_part.trim())?;
        return Some([
            chan_u8(chans[0])?,
            chan_u8(chans[1])?,
            chan_u8(chans[2])?,
            a,
        ]);
    }
    // 空格语法无 alpha:`rgb(255 0 0)`(含逗号时不是空格语法)
    let spaced: Vec<&str> = inner.split_whitespace().collect();
    if !inner.contains(',') && spaced.len() == 3 {
        return Some([
            chan_u8(spaced[0])?,
            chan_u8(spaced[1])?,
            chan_u8(spaced[2])?,
            255,
        ]);
    }
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    let ch = |s: &str| -> Option<u8> {
        if let Some(p) = s.strip_suffix('%') {
            let f: f64 = p.trim().parse().ok()?;
            Some((f * 255.0 / 100.0).round().clamp(0.0, 255.0) as u8)
        } else {
            let f: f64 = s.parse().ok()?;
            Some(f.round().clamp(0.0, 255.0) as u8)
        }
    };
    let a = if parts.len() == 4 {
        parse_alpha(parts[3])?
    } else {
        255
    };
    Some([ch(parts[0])?, ch(parts[1])?, ch(parts[2])?, a])
}

/// alpha:0-1 浮点或百分比。
fn parse_alpha(s: &str) -> Option<u8> {
    if let Some(p) = s.strip_suffix('%') {
        let f: f64 = p.trim().parse().ok()?;
        Some(((f / 100.0) * 255.0).round().clamp(0.0, 255.0) as u8)
    } else {
        let f: f64 = s.parse().ok()?;
        Some((f * 255.0).round().clamp(0.0, 255.0) as u8)
    }
}

/// 通道:0-255 数字或百分比。
fn chan_u8(s: &str) -> Option<u8> {
    if let Some(p) = s.strip_suffix('%') {
        let f: f64 = p.trim().parse().ok()?;
        Some((f * 255.0 / 100.0).round().clamp(0.0, 255.0) as u8)
    } else {
        let f: f64 = s.parse().ok()?;
        Some(f.round().clamp(0.0, 255.0) as u8)
    }
}

/// 解析 hsl/hsla 参数:`120, 50%, 50%[, a]` 或 `120deg 50% 50% / a`。
/// 返回 (hue 度数, s%, l%, alpha u8)。
fn parse_hsl_args(rest: &str) -> Option<(f64, f64, f64, u8)> {
    let inner = rest.strip_suffix(')')?;
    let (body, a_part) = if inner.contains('/') {
        let (b, a) = inner.split_once('/')?;
        (b, Some(a.trim()))
    } else if inner.contains(',') {
        // 逗号语法:h,s%,l%[,a]
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 3 && parts.len() != 4 {
            return None;
        }
        let a = if parts.len() == 4 {
            parse_alpha(parts[3])?
        } else {
            255
        };
        return Some((
            parse_hue(parts[0])?,
            parse_pct(parts[1])?,
            parse_pct(parts[2])?,
            a,
        ));
    } else {
        (inner, None)
    };
    let comps: Vec<&str> = body.split_whitespace().collect();
    if comps.len() != 3 {
        return None;
    }
    let a = match a_part {
        Some(x) => parse_alpha(x)?,
        None => 255,
    };
    Some((
        parse_hue(comps[0])?,
        parse_pct(comps[1])?,
        parse_pct(comps[2])?,
        a,
    ))
}

/// 色相:`120` / `120deg` / `0.5turn` / `1.2rad` / `200grad`。
fn parse_hue(s: &str) -> Option<f64> {
    let t = s.trim();
    if let Some(v) = t.strip_suffix("deg") {
        return v.trim().parse().ok();
    }
    if let Some(v) = t.strip_suffix("turn") {
        let f: f64 = v.trim().parse().ok()?;
        return Some(f * 360.0);
    }
    if let Some(v) = t.strip_suffix("grad") {
        let f: f64 = v.trim().parse().ok()?;
        return Some(f * 360.0 / 400.0);
    }
    if let Some(v) = t.strip_suffix("rad") {
        let f: f64 = v.trim().parse().ok()?;
        return Some(f * 180.0 / std::f64::consts::PI);
    }
    t.parse().ok()
}

/// s/l:百分比或 0-1 数字。
fn parse_pct(s: &str) -> Option<f64> {
    let t = s.trim();
    if let Some(p) = t.strip_suffix('%') {
        return p.trim().parse().ok();
    }
    let f: f64 = t.parse().ok()?;
    Some(f * 100.0)
}

/// HSL → sRGB(标准算法;sRGB 即网页唯一色彩空间)。
fn hsl_to_rgb(h_deg: f64, s_pct: f64, l_pct: f64, a: u8) -> Rgba {
    let h = h_deg.rem_euclid(360.0) / 360.0;
    let s = (s_pct / 100.0).clamp(0.0, 1.0);
    let l = (l_pct / 100.0).clamp(0.0, 1.0);
    if s == 0.0 {
        let v = (l * 255.0).round() as u8;
        return Rgba::new(v, v, v, a);
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let hue = |mut t: f64| -> f64 {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            return p + (q - p) * 6.0 * t;
        }
        if t < 0.5 {
            return q;
        }
        if t < 2.0 / 3.0 {
            return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
        }
        p
    };
    Rgba::new(
        (hue(h + 1.0 / 3.0) * 255.0).round() as u8,
        (hue(h) * 255.0).round() as u8,
        (hue(h - 1.0 / 3.0) * 255.0).round() as u8,
        a,
    )
}

fn named(lower: &str) -> Option<Rgba> {
    let c = match lower {
        "black" => Rgba::new(0, 0, 0, 255),
        "white" => Rgba::new(255, 255, 255, 255),
        "red" => Rgba::new(255, 0, 0, 255),
        "green" => Rgba::new(0, 128, 0, 255),
        "lime" => Rgba::new(0, 255, 0, 255),
        "blue" => Rgba::new(0, 0, 255, 255),
        "yellow" => Rgba::new(255, 255, 0, 255),
        "orange" => Rgba::new(255, 165, 0, 255),
        "purple" => Rgba::new(128, 0, 128, 255),
        "gray" | "grey" => Rgba::new(128, 128, 128, 255),
        "silver" => Rgba::new(192, 192, 192, 255),
        "maroon" => Rgba::new(128, 0, 0, 255),
        "navy" => Rgba::new(0, 0, 128, 255),
        "teal" => Rgba::new(0, 128, 128, 255),
        "olive" => Rgba::new(128, 128, 0, 255),
        "fuchsia" | "magenta" => Rgba::new(255, 0, 255, 255),
        "aqua" | "cyan" => Rgba::new(0, 255, 255, 255),
        "pink" => Rgba::new(255, 192, 203, 255),
        "brown" => Rgba::new(165, 42, 42, 255),
        "transparent" => Rgba::TRANSPARENT,
        _ => return None,
    };
    Some(c)
}

fn srgb_to_linear(u: f64) -> f64 {
    if u <= 0.04045 {
        u / 12.92
    } else {
        ((u + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(u: f64) -> f64 {
    if u <= 0.003_130_8 {
        12.92 * u
    } else {
        1.055 * u.powf(1.0 / 2.4) - 0.055
    }
}

/// sRGB `[r,g,b,a]` (0..=1) → OKLab `[L, a, b, alpha]`.
pub fn rgba_to_oklab(c: [f32; 4]) -> [f64; 4] {
    let r = srgb_to_linear(c[0] as f64);
    let g = srgb_to_linear(c[1] as f64);
    let b = srgb_to_linear(c[2] as f64);
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    [
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
        c[3] as f64,
    ]
}

/// sRGB `[r,g,b,a]` (0..=1) → OKLCH `[L, C, H_deg, alpha]`.
pub fn rgba_to_oklch(c: [f32; 4]) -> [f64; 4] {
    let [l, a, b, alpha] = rgba_to_oklab(c);
    let chroma = (a * a + b * b).sqrt();
    let hue = if chroma < 1e-6 {
        f64::NAN
    } else {
        b.atan2(a).to_degrees().rem_euclid(360.0)
    };
    [l, chroma, hue, alpha]
}

fn oklab_to_linear_srgb(l: f64, a: f64, b: f64) -> [f64; 3] {
    let l_ = l + 0.3963377774 * a + 0.2158037573 * b;
    let m_ = l - 0.1055613458 * a - 0.0638541728 * b;
    let s_ = l - 0.0894841775 * a - 1.2914855480 * b;
    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;
    [
        4.0767416621 * l3 - 3.3077115913 * m3 + 0.2309699292 * s3,
        -1.2684380046 * l3 + 2.6097574011 * m3 - 0.3413193965 * s3,
        -0.0041960863 * l3 - 0.7034186147 * m3 + 1.7076147010 * s3,
    ]
}

fn in_srgb_gamut(rgb: [f64; 3]) -> bool {
    rgb.iter().all(|&v| (-1e-4..=1.0 + 1e-4).contains(&v))
}

/// OKLab → sRGB `[r,g,b,a]` (0..=1)，超色域时沿等明度降彩度映射，避免硬裁剪偏色。
pub fn oklab_to_rgba_f32(l: f64, a: f64, b: f64, alpha: f64) -> [f32; 4] {
    let l = l.clamp(0.0, 1.0);
    let mut rgb = oklab_to_linear_srgb(l, a, b);
    if !in_srgb_gamut(rgb) {
        let mut lo = 0.0;
        let mut hi = 1.0;
        for _ in 0..16 {
            let mid = 0.5 * (lo + hi);
            let test = oklab_to_linear_srgb(l, a * mid, b * mid);
            if in_srgb_gamut(test) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        rgb = oklab_to_linear_srgb(l, a * lo, b * lo);
    }
    [
        linear_to_srgb(rgb[0].clamp(0.0, 1.0)).clamp(0.0, 1.0) as f32,
        linear_to_srgb(rgb[1].clamp(0.0, 1.0)).clamp(0.0, 1.0) as f32,
        linear_to_srgb(rgb[2].clamp(0.0, 1.0)).clamp(0.0, 1.0) as f32,
        alpha.clamp(0.0, 1.0) as f32,
    ]
}

/// OKLCH → sRGB `[r,g,b,a]` (0..=1)。
pub fn oklch_to_rgba_f32(l: f64, c: f64, h_deg: f64, alpha: f64) -> [f32; 4] {
    let c = c.max(0.0);
    let rad = if h_deg.is_nan() {
        0.0
    } else {
        h_deg.to_radians()
    };
    oklab_to_rgba_f32(l, c * rad.cos(), c * rad.sin(), alpha)
}

fn f32_to_rgba(c: [f32; 4]) -> Rgba {
    Rgba::new(
        (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[3].clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

/// 在 OKLCH 空间中按最短色相弧插值两色（含无彩色色相继承与预乘 alpha）。
pub fn interpolate_oklch(c1: [f32; 4], c2: [f32; 4], t: f64) -> [f32; 4] {
    let t = t.clamp(0.0, 1.0);
    let [l1, ch1, mut h1, a1] = rgba_to_oklch(c1);
    let [l2, ch2, mut h2, a2] = rgba_to_oklch(c2);
    if h1.is_nan() {
        h1 = if h2.is_nan() { 0.0 } else { h2 };
    }
    if h2.is_nan() {
        h2 = h1;
    }
    let mut dh = (h2 - h1).rem_euclid(360.0);
    if dh > 180.0 {
        dh -= 360.0;
    }
    let alpha = a1 + (a2 - a1) * t;
    let w1 = (1.0 - t) * a1;
    let w2 = t * a2;
    let denom = w1 + w2;
    let (l, ch, h) = if denom > 1e-6 {
        let frac = w2 / denom;
        (
            l1 + (l2 - l1) * frac,
            ch1 + (ch2 - ch1) * frac,
            (h1 + dh * frac).rem_euclid(360.0),
        )
    } else {
        (
            l1 + (l2 - l1) * t,
            ch1 + (ch2 - ch1) * t,
            (h1 + dh * t).rem_euclid(360.0),
        )
    };
    oklch_to_rgba_f32(l, ch, h, alpha)
}

/// 在顶层按分隔符拆分 CSS 函数实参（括号感知）。
fn split_top(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            c if c == sep && depth == 0 => {
                out.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// 顶层空白切分（保留嵌套函数如 `calc(l + 0.1)` 为单个 token）。
fn split_ws_top(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start: Option<usize> = None;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => {
                if start.is_none() {
                    start = Some(i);
                }
                depth += 1;
            }
            ')' => depth = depth.saturating_sub(1),
            c if c.is_whitespace() && depth == 0 => {
                if let Some(st) = start.take() {
                    out.push(&s[st..i]);
                }
            }
            _ => {
                if start.is_none() {
                    start = Some(i);
                }
            }
        }
    }
    if let Some(st) = start {
        out.push(&s[st..]);
    }
    out
}

/// 轻量表达式求值器：支持相对颜色通道变量（l/c/h/alpha）与 `calc(...)` 四则运算。
fn eval_channel_expr(tok: &str, vars: &[(&str, f64)], pct_scale: f64) -> Option<f64> {
    let t = tok.trim();
    if t.eq_ignore_ascii_case("none") {
        return Some(0.0);
    }
    for &(name, val) in vars {
        if t.eq_ignore_ascii_case(name) {
            return Some(val);
        }
    }
    if let Some(inner) = t.strip_prefix("calc(").and_then(|s| s.strip_suffix(')')) {
        return eval_arith(inner, vars, pct_scale);
    }
    if let Some(p) = t.strip_suffix('%') {
        return p.trim().parse::<f64>().ok().map(|v| v / 100.0 * pct_scale);
    }
    if let Some(d) = parse_hue(t) {
        return Some(d);
    }
    t.parse::<f64>().ok()
}

fn eval_arith(expr: &str, vars: &[(&str, f64)], pct_scale: f64) -> Option<f64> {
    let e = expr.trim();
    if e.is_empty() {
        return None;
    }
    // 找最右侧顶层 '+' 或 '-'（跳过一元符号）
    let bytes = e.as_bytes();
    let mut depth = 0usize;
    let mut split_add = None;
    let mut split_mul = None;
    let mut prev_op = true;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                depth += 1;
                prev_op = true;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                prev_op = false;
            }
            b'+' | b'-' if depth == 0 && !prev_op => {
                split_add = Some((i, bytes[i]));
                prev_op = true;
            }
            b'*' | b'/' if depth == 0 && !prev_op => {
                split_mul = Some((i, bytes[i]));
                prev_op = true;
            }
            b' ' | b'\t' | b'\n' | b'\r' => {}
            _ => prev_op = false,
        }
        i += 1;
    }
    if let Some((pos, op)) = split_add {
        let lhs = eval_arith(&e[..pos], vars, pct_scale)?;
        let rhs = eval_arith(&e[pos + 1..], vars, pct_scale)?;
        return Some(if op == b'+' { lhs + rhs } else { lhs - rhs });
    }
    if let Some((pos, op)) = split_mul {
        let lhs = eval_arith(&e[..pos], vars, pct_scale)?;
        let rhs = eval_arith(&e[pos + 1..], vars, pct_scale)?;
        return if op == b'*' {
            Some(lhs * rhs)
        } else if rhs.abs() > 1e-12 {
            Some(lhs / rhs)
        } else {
            None
        };
    }
    if let Some(inner) = e.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        return eval_arith(inner, vars, pct_scale);
    }
    if let Some(rest) = e.strip_prefix('-') {
        return eval_arith(rest, vars, pct_scale).map(|v| -v);
    }
    eval_channel_expr(e, vars, pct_scale)
}

fn parse_oklch(rest: &str) -> Option<Rgba> {
    let inner = rest.strip_suffix(')')?.trim();
    let (main, alpha_tok) = match split_top(inner, '/').as_slice() {
        [m] => (m.trim(), None),
        [m, a] => (m.trim(), Some(a.trim())),
        _ => return None,
    };
    let toks = split_ws_top(main);
    if toks.first().is_some_and(|t| t.eq_ignore_ascii_case("from")) {
        if toks.len() != 5 {
            return None;
        }
        let base = parse_color(toks[1])?;
        let [bl, bc, bh, ba] = rgba_to_oklch(base.to_rgb_f32());
        let bh = if bh.is_nan() { 0.0 } else { bh };
        let vars = [("l", bl), ("c", bc), ("h", bh), ("alpha", ba)];
        let l = eval_channel_expr(toks[2], &vars, 1.0)?;
        let c = eval_channel_expr(toks[3], &vars, 0.4)?;
        let h = eval_channel_expr(toks[4], &vars, 360.0)?;
        let a = match alpha_tok {
            Some(at) => eval_channel_expr(at, &vars, 1.0)?,
            None => ba,
        };
        return Some(f32_to_rgba(oklch_to_rgba_f32(l, c, h, a)));
    }
    if toks.len() != 3 {
        return None;
    }
    let l = eval_channel_expr(toks[0], &[], 1.0)?;
    let c = eval_channel_expr(toks[1], &[], 0.4)?;
    let h = if toks[2].eq_ignore_ascii_case("none") {
        f64::NAN
    } else {
        parse_hue(toks[2])?
    };
    let a = match alpha_tok {
        Some(at) => parse_alpha(at)? as f64 / 255.0,
        None => 1.0,
    };
    Some(f32_to_rgba(oklch_to_rgba_f32(l, c, h, a)))
}

fn parse_oklab(rest: &str) -> Option<Rgba> {
    let inner = rest.strip_suffix(')')?.trim();
    let (main, alpha_tok) = match split_top(inner, '/').as_slice() {
        [m] => (m.trim(), None),
        [m, a] => (m.trim(), Some(a.trim())),
        _ => return None,
    };
    let toks = split_ws_top(main);
    if toks.first().is_some_and(|t| t.eq_ignore_ascii_case("from")) {
        if toks.len() != 5 {
            return None;
        }
        let base = parse_color(toks[1])?;
        let [bl, ba_ch, bb_ch, ba] = rgba_to_oklab(base.to_rgb_f32());
        let vars = [("l", bl), ("a", ba_ch), ("b", bb_ch), ("alpha", ba)];
        let l = eval_channel_expr(toks[2], &vars, 1.0)?;
        let a_ch = eval_channel_expr(toks[3], &vars, 0.4)?;
        let b_ch = eval_channel_expr(toks[4], &vars, 0.4)?;
        let alpha = match alpha_tok {
            Some(at) => eval_channel_expr(at, &vars, 1.0)?,
            None => ba,
        };
        return Some(f32_to_rgba(oklab_to_rgba_f32(l, a_ch, b_ch, alpha)));
    }
    if toks.len() != 3 {
        return None;
    }
    let l = eval_channel_expr(toks[0], &[], 1.0)?;
    let a_ch = eval_channel_expr(toks[1], &[], 0.4)?;
    let b_ch = eval_channel_expr(toks[2], &[], 0.4)?;
    let alpha = match alpha_tok {
        Some(at) => parse_alpha(at)? as f64 / 255.0,
        None => 1.0,
    };
    Some(f32_to_rgba(oklab_to_rgba_f32(l, a_ch, b_ch, alpha)))
}

fn parse_mix_item(part: &str) -> Option<(Rgba, Option<f64>)> {
    let toks = split_ws_top(part.trim());
    if toks.is_empty() {
        return None;
    }
    if toks.len() == 1 {
        return Some((parse_color(toks[0])?, None));
    }
    if let Some(p) = toks.last().and_then(|s| s.strip_suffix('%')) {
        let pct: f64 = p.trim().parse().ok()?;
        let color_str = toks[..toks.len() - 1].join(" ");
        return Some((parse_color(&color_str)?, Some(pct)));
    }
    if let Some(p) = toks.first().and_then(|s| s.strip_suffix('%')) {
        let pct: f64 = p.trim().parse().ok()?;
        let color_str = toks[1..].join(" ");
        return Some((parse_color(&color_str)?, Some(pct)));
    }
    Some((parse_color(part.trim())?, None))
}

fn parse_color_mix(rest: &str) -> Option<Rgba> {
    let inner = rest.strip_suffix(')')?.trim();
    let parts = split_top(inner, ',');
    if parts.len() != 3 {
        return None;
    }
    let space = parts[0].trim();
    if !space.starts_with("in ") {
        return None;
    }
    let (c1, p1_opt) = parse_mix_item(parts[1])?;
    let (c2, p2_opt) = parse_mix_item(parts[2])?;
    let (mut p1, mut p2) = match (p1_opt, p2_opt) {
        (None, None) => (50.0, 50.0),
        (Some(a), None) => (a, 100.0 - a),
        (None, Some(b)) => (100.0 - b, b),
        (Some(a), Some(b)) => (a, b),
    };
    let sum = p1 + p2;
    if sum <= 0.0 {
        return None;
    }
    let alpha_mult = if sum < 100.0 { sum / 100.0 } else { 1.0 };
    p1 /= sum;
    p2 /= sum;
    let f1 = c1.to_rgb_f32();
    let f2 = c2.to_rgb_f32();
    let mut mixed = if space.contains("oklch") {
        interpolate_oklch(f1, f2, p2)
    } else if space.contains("oklab") {
        let [l1, a1, b1, al1] = rgba_to_oklab(f1);
        let [l2, a2, b2, al2] = rgba_to_oklab(f2);
        let alpha = al1 * p1 + al2 * p2;
        let denom = al1 * p1 + al2 * p2;
        let (l, a, b) = if denom > 1e-6 {
            let f = (al2 * p2) / denom;
            (l1 + (l2 - l1) * f, a1 + (a2 - a1) * f, b1 + (b2 - b1) * f)
        } else {
            (l1 * p1 + l2 * p2, a1 * p1 + a2 * p2, b1 * p1 + b2 * p2)
        };
        oklab_to_rgba_f32(l, a, b, alpha)
    } else {
        // srgb / srgb-linear 默认按预乘 sRGB 混合
        let a = f1[3] as f64 * p1 + f2[3] as f64 * p2;
        if a > 1e-6 {
            let r = (f1[0] as f64 * f1[3] as f64 * p1 + f2[0] as f64 * f2[3] as f64 * p2) / a;
            let g = (f1[1] as f64 * f1[3] as f64 * p1 + f2[1] as f64 * f2[3] as f64 * p2) / a;
            let b = (f1[2] as f64 * f1[3] as f64 * p1 + f2[2] as f64 * f2[3] as f64 * p2) / a;
            [r as f32, g as f32, b as f32, a as f32]
        } else {
            [0.0, 0.0, 0.0, 0.0]
        }
    };
    mixed[3] = (mixed[3] as f64 * alpha_mult).clamp(0.0, 1.0) as f32;
    Some(f32_to_rgba(mixed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortest_hex() {
        assert_eq!(parse_color("#ffffff").unwrap().to_shortest_hex(), "#fff");
        assert_eq!(parse_color("#FFFFFF").unwrap().to_shortest_hex(), "#fff");
        assert_eq!(parse_color("#f00").unwrap().to_shortest_hex(), "#f00");
        assert_eq!(parse_color("#ff5a1f").unwrap().to_shortest_hex(), "#ff5a1f");
        assert_eq!(
            parse_color("rgba(0, 168, 112, 0.5)")
                .unwrap()
                .to_shortest_hex(),
            "#00a87080"
        );
        assert_eq!(
            parse_color("rgb(100%, 0%, 0%)").unwrap().to_shortest_hex(),
            "#f00"
        );
        assert_eq!(parse_color("orange").unwrap().to_shortest_hex(), "#ffa500");
    }

    #[test]
    fn roundtrip_parse() {
        let c = parse_color("#2b1a12").unwrap();
        assert_eq!((c.r, c.g, c.b, c.a), (0x2b, 0x1a, 0x12, 255));
        assert!(parse_color("not-a-color").is_none());
        assert!(parse_color("#12345").is_none());
    }
}

#[cfg(test)]
mod b2_tests {
    use super::*;

    /// B2:CSS Color 4 现代空格/斜杠语法。
    #[test]
    fn modern_space_syntax() {
        assert_eq!(
            parse_color("rgb(255 0 0)").unwrap().to_shortest_hex(),
            "#f00"
        );
        assert_eq!(
            parse_color("rgb(255 0 0 / 50%)").unwrap().to_shortest_hex(),
            "#ff000080"
        );
        assert_eq!(
            parse_color("rgba(0 168 112 / 0.5)")
                .unwrap()
                .to_shortest_hex(),
            "#00a87080"
        );
        // 逗号语法不回退
        assert_eq!(
            parse_color("rgba(0, 168, 112, 0.5)")
                .unwrap()
                .to_shortest_hex(),
            "#00a87080"
        );
    }

    /// B2:hsl()/hsla() 全形式。
    #[test]
    fn hsl_syntax() {
        // hsl(120, 50%, 50%) = rgb(64,191,64)
        assert_eq!(
            parse_color("hsl(120, 50%, 50%)").unwrap().to_shortest_hex(),
            "#40bf40"
        );
        // 0.5turn = 180° = 青色
        assert_eq!(
            parse_color("hsl(0.5turn 100% 50%)")
                .unwrap()
                .to_shortest_hex(),
            "#0ff"
        );
        assert_eq!(
            parse_color("hsla(30, 100%, 50%, 0.5)")
                .unwrap()
                .to_shortest_hex(),
            "#ff800080"
        );
        // 灰色系:s=0
        assert_eq!(
            parse_color("hsl(200 0% 50%)").unwrap().to_shortest_hex(),
            "#808080"
        );
    }
}
