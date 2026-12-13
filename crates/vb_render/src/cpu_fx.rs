//! `cpu` 渲染器的现代 CSS 视觉工艺实现：
//! - `backdrop-filter`（毛玻璃：采样底层画布 → 模糊/调色 → 按元素形状蒙版回写）
//! - `box-shadow`（外投影与内阴影 `inset`）
//! - `conic-gradient`（角向渐变光栅化）
//! - `mask-image` / `mask-composite`（线性/重复/径向渐变蒙版与 4 种合成算子）
//! - CSS 3D 透视变换（离屏渲染 + 逆投影双线性采样）
//! - 扩展 `filter`（`contrast` / `grayscale` / `drop-shadow`）
//! - `background-clip: text`（以文字字形蒙版裁剪渐变填充）

use crate::encode::{DrawItem, FillDef, FilterDef, GradientStop};
use crate::modern_fx::{BlendMode, BoxShadow, MaskComposite, MaskDef, MaskLayer, Transform3d};
use tiny_skia::{
    Color, ColorU8, FillRule, Paint, Path as SkPath, Pixmap, PixmapPaint, PremultipliedColorU8,
    Transform,
};

fn sample_stops(stops: &[GradientStop], t: f32) -> [f32; 4] {
    if stops.is_empty() {
        return [0.0, 0.0, 0.0, 0.0];
    }
    let t = t.clamp(0.0, 1.0);
    if t <= stops[0].pos {
        return stops[0].color;
    }
    for pair in stops.windows(2) {
        if t <= pair[1].pos {
            let span = (pair[1].pos - pair[0].pos).max(1e-6);
            let k = ((t - pair[0].pos) / span).clamp(0.0, 1.0);
            let a = pair[0].color;
            let b = pair[1].color;
            return [
                a[0] + (b[0] - a[0]) * k,
                a[1] + (b[1] - a[1]) * k,
                a[2] + (b[2] - a[2]) * k,
                a[3] + (b[3] - a[3]) * k,
            ];
        }
    }
    stops.last().map(|s| s.color).unwrap_or([0.0; 4])
}

fn rgba_to_premul(c: [f32; 4], opacity: f32) -> PremultipliedColorU8 {
    let r = (c[0].clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (c[1].clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (c[2].clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = ((c[3] * opacity).clamp(0.0, 1.0) * 255.0).round() as u8;
    ColorU8::from_rgba(r, g, b, a).premultiply()
}

/// 对 RGBA8 图像执行 blur / brightness / saturate / contrast / grayscale 滤波。
pub fn filter_rgba_image(crop: image::RgbaImage, scale: f32, f: &FilterDef) -> image::RgbaImage {
    let mut worked = image::DynamicImage::ImageRgba8(crop);
    if f.blur > 0.0 {
        worked = worked.blur(((f.blur * scale as f64) as f32).max(0.5));
    }
    let need_sat = (f.saturate - 1.0).abs() > 1e-3;
    let need_bri = (f.brightness - 1.0).abs() > 1e-3;
    let need_con = (f.contrast - 1.0).abs() > 1e-3;
    let need_gray = f.grayscale > 1e-3;
    if need_sat || need_bri || need_con || need_gray {
        let sat = f.saturate as f32;
        let bri = f.brightness as f32;
        let con = f.contrast as f32;
        let gray = f.grayscale as f32;
        if let Some(img) = worked.as_mut_rgba8() {
            for p in img.pixels_mut() {
                let mut rgb = [p[0] as f32, p[1] as f32, p[2] as f32];
                if need_gray {
                    let l = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
                    for ch in &mut rgb {
                        *ch = *ch * (1.0 - gray) + l * gray;
                    }
                }
                if need_sat {
                    let l = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
                    for ch in &mut rgb {
                        *ch = l + (*ch - l) * sat;
                    }
                }
                if need_bri {
                    for ch in &mut rgb {
                        *ch *= bri;
                    }
                }
                if need_con {
                    for ch in &mut rgb {
                        *ch = (*ch - 127.5) * con + 127.5;
                    }
                }
                p[0] = rgb[0].clamp(0.0, 255.0) as u8;
                p[1] = rgb[1].clamp(0.0, 255.0) as u8;
                p[2] = rgb[2].clamp(0.0, 255.0) as u8;
            }
        }
    }
    worked.to_rgba8()
}

/// `backdrop-filter`: 采样元素背后已绘制的画布区域 → 模糊/调色 → 仅按元素形状蒙版回写。
pub fn apply_backdrop_filter(
    pixmap: &mut Pixmap,
    shape: &SkPath,
    rect: [f64; 4],
    scale: f32,
    tf: Transform,
    f: &FilterDef,
) {
    if f.is_identity() {
        return;
    }
    let [x, y, w, h] = rect;
    let margin = (f.blur * scale as f64 * 2.0).ceil() as i32 + 2;
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    if pw < 2 || ph < 2 {
        return;
    }
    let x0 = ((x * scale as f64).floor() as i32 - margin).clamp(0, pw - 1);
    let y0 = ((y * scale as f64).floor() as i32 - margin).clamp(0, ph - 1);
    let x1 = (((x + w) * scale as f64).ceil() as i32 + margin).clamp(x0 + 1, pw);
    let y1 = (((y + h) * scale as f64).ceil() as i32 + margin).clamp(y0 + 1, ph);
    let rw = (x1 - x0) as u32;
    let rh = (y1 - y0) as u32;
    if rw == 0 || rh == 0 {
        return;
    }

    let mut crop = image::RgbaImage::new(rw, rh);
    for dy in 0..rh {
        for dx in 0..rw {
            if let Some(px) = pixmap.pixel((x0 + dx as i32) as u32, (y0 + dy as i32) as u32) {
                let c = px.demultiply();
                crop.put_pixel(
                    dx,
                    dy,
                    image::Rgba([c.red(), c.green(), c.blue(), c.alpha()]),
                );
            }
        }
    }
    let filtered = filter_rgba_image(crop, scale, f);

    let Some(mut mask) = Pixmap::new(rw, rh) else {
        return;
    };
    let white = Paint {
        anti_alias: true,
        shader: tiny_skia::Shader::SolidColor(Color::WHITE),
        ..Paint::default()
    };
    let local_tf = tf.post_concat(Transform::from_translate(-(x0 as f32), -(y0 as f32)));
    mask.fill_path(shape, &white, FillRule::Winding, local_tf, None);

    let Some(mut out_pm) = Pixmap::new(rw, rh) else {
        return;
    };
    let mask_px = mask.pixels();
    let dst = out_pm.pixels_mut();
    for dy in 0..rh {
        for dx in 0..rw {
            let idx = (dy * rw + dx) as usize;
            let ma = mask_px[idx].alpha();
            if ma == 0 {
                continue;
            }
            let p = filtered.get_pixel(dx, dy);
            let a = ((p[3] as u16 * ma as u16 + 127) / 255) as u8;
            dst[idx] = ColorU8::from_rgba(p[0], p[1], p[2], a).premultiply();
        }
    }
    pixmap.draw_pixmap(
        x0,
        y0,
        out_pm.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

/// 绘制外侧 `box-shadow`（在元素填充之前）。
pub fn draw_outer_box_shadows(
    pixmap: &mut Pixmap,
    item: &DrawItem,
    scale: f32,
    tf: Transform,
    shadows: &[BoxShadow],
    shape_fn: impl Fn(&DrawItem, f64, f64, f64, f64) -> Option<SkPath>,
) {
    let [x, y, w, h] = item.rect;
    for s in shadows.iter().rev().filter(|s| !s.inset) {
        let sx = x + s.x - s.spread;
        let sy = y + s.y - s.spread;
        let sw = (w + s.spread * 2.0).max(1.0);
        let sh = (h + s.spread * 2.0).max(1.0);
        let Some(path) = shape_fn(item, sx, sy, sw, sh) else {
            continue;
        };
        let blur_px = (s.blur * scale as f64) as f32;
        if blur_px <= 0.25 {
            let mut paint = Paint::default();
            paint.set_color(
                Color::from_rgba(
                    s.color[0].clamp(0.0, 1.0),
                    s.color[1].clamp(0.0, 1.0),
                    s.color[2].clamp(0.0, 1.0),
                    (s.color[3] * item.opacity).clamp(0.0, 1.0),
                )
                .unwrap_or(Color::TRANSPARENT),
            );
            paint.anti_alias = true;
            pixmap.fill_path(&path, &paint, FillRule::Winding, tf, None);
            continue;
        }
        let pad = (blur_px * 2.5).ceil() as i32 + 2;
        let x0 = ((sx * scale as f64).floor() as i32 - pad).max(0);
        let y0 = ((sy * scale as f64).floor() as i32 - pad).max(0);
        let x1 = (((sx + sw) * scale as f64).ceil() as i32 + pad).min(pixmap.width() as i32);
        let y1 = (((sy + sh) * scale as f64).ceil() as i32 + pad).min(pixmap.height() as i32);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let rw = (x1 - x0) as u32;
        let rh = (y1 - y0) as u32;
        let Some(mut sub) = Pixmap::new(rw, rh) else {
            continue;
        };
        let mut paint = Paint::default();
        paint.set_color(Color::WHITE);
        paint.anti_alias = true;
        let local_tf = tf.post_concat(Transform::from_translate(-(x0 as f32), -(y0 as f32)));
        sub.fill_path(&path, &paint, FillRule::Winding, local_tf, None);

        let mut alpha_img = image::GrayImage::new(rw, rh);
        for (dst, px) in alpha_img.as_mut().iter_mut().zip(sub.pixels()) {
            *dst = px.alpha();
        }
        let blurred = image::imageops::blur(&alpha_img, (blur_px * 0.5).max(0.5));
        let r = (s.color[0].clamp(0.0, 1.0) * 255.0).round() as u8;
        let g = (s.color[1].clamp(0.0, 1.0) * 255.0).round() as u8;
        let b = (s.color[2].clamp(0.0, 1.0) * 255.0).round() as u8;
        let base_a = (s.color[3] * item.opacity).clamp(0.0, 1.0);
        for (dst, &a) in sub.pixels_mut().iter_mut().zip(blurred.as_raw()) {
            let ea = (a as f32 * base_a).round().clamp(0.0, 255.0) as u8;
            *dst = ColorU8::from_rgba(r, g, b, ea).premultiply();
        }
        pixmap.draw_pixmap(
            x0,
            y0,
            sub.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }
}

/// 绘制内侧 `box-shadow: inset ...`（在元素填充之后、裁剪于元素轮廓之内）。
pub fn draw_inset_box_shadows(
    pixmap: &mut Pixmap,
    item: &DrawItem,
    shape: &SkPath,
    scale: f32,
    tf: Transform,
    shadows: &[BoxShadow],
    shape_fn: impl Fn(&DrawItem, f64, f64, f64, f64) -> Option<SkPath>,
) {
    let [x, y, w, h] = item.rect;
    for s in shadows.iter().rev().filter(|s| s.inset) {
        let x0 = ((x * scale as f64).floor() as i32 - 2).max(0);
        let y0 = ((y * scale as f64).floor() as i32 - 2).max(0);
        let x1 = (((x + w) * scale as f64).ceil() as i32 + 2).min(pixmap.width() as i32);
        let y1 = (((y + h) * scale as f64).ceil() as i32 + 2).min(pixmap.height() as i32);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let rw = (x1 - x0) as u32;
        let rh = (y1 - y0) as u32;
        let Some(mut clip_pm) = Pixmap::new(rw, rh) else {
            continue;
        };
        let Some(mut hole_pm) = Pixmap::new(rw, rh) else {
            continue;
        };
        let local_tf = tf.post_concat(Transform::from_translate(-(x0 as f32), -(y0 as f32)));
        let white = Paint {
            anti_alias: true,
            shader: tiny_skia::Shader::SolidColor(Color::WHITE),
            ..Paint::default()
        };
        clip_pm.fill_path(shape, &white, FillRule::Winding, local_tf, None);

        let ix = x + s.x + s.spread;
        let iy = y + s.y + s.spread;
        let iw = (w - s.spread * 2.0).max(0.0);
        let ih = (h - s.spread * 2.0).max(0.0);
        if iw > 0.0 && ih > 0.0 {
            if let Some(inner_path) = shape_fn(item, ix, iy, iw, ih) {
                hole_pm.fill_path(&inner_path, &white, FillRule::Winding, local_tf, None);
            }
        }
        let mut ring = image::GrayImage::new(rw, rh);
        for (dst, px) in ring.as_mut().iter_mut().zip(hole_pm.pixels()) {
            *dst = 255u8.saturating_sub(px.alpha());
        }
        let blur_px = (s.blur * scale as f64) as f32;
        let blurred = if blur_px > 0.25 {
            image::imageops::blur(&ring, (blur_px * 0.5).max(0.5))
        } else {
            ring
        };
        let r = (s.color[0].clamp(0.0, 1.0) * 255.0).round() as u8;
        let g = (s.color[1].clamp(0.0, 1.0) * 255.0).round() as u8;
        let b = (s.color[2].clamp(0.0, 1.0) * 255.0).round() as u8;
        let base_a = (s.color[3] * item.opacity).clamp(0.0, 1.0);
        let Some(mut out_pm) = Pixmap::new(rw, rh) else {
            continue;
        };
        for ((dst, &ba), cpx) in out_pm
            .pixels_mut()
            .iter_mut()
            .zip(blurred.as_raw())
            .zip(clip_pm.pixels())
        {
            let ca = cpx.alpha();
            if ca == 0 || ba == 0 {
                continue;
            }
            let a = (ba as f32 * (ca as f32 / 255.0) * base_a)
                .round()
                .clamp(0.0, 255.0) as u8;
            *dst = ColorU8::from_rgba(r, g, b, a).premultiply();
        }
        pixmap.draw_pixmap(
            x0,
            y0,
            out_pm.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }
}

/// 光栅化 `conic-gradient` 并按 `shape` 轮廓蒙版合成到画布。
#[allow(clippy::too_many_arguments)]
pub fn fill_conic_gradient(
    pixmap: &mut Pixmap,
    shape: &SkPath,
    rect: [f64; 4],
    from_deg: f64,
    cx: f32,
    cy: f32,
    stops: &[GradientStop],
    opacity: f32,
    scale: f32,
    tf: Transform,
) {
    let [x, y, w, h] = rect;
    let x0 = ((x * scale as f64).floor() as i32 - 2).max(0);
    let y0 = ((y * scale as f64).floor() as i32 - 2).max(0);
    let x1 = (((x + w) * scale as f64).ceil() as i32 + 2).min(pixmap.width() as i32);
    let y1 = (((y + h) * scale as f64).ceil() as i32 + 2).min(pixmap.height() as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let rw = (x1 - x0) as u32;
    let rh = (y1 - y0) as u32;
    let Some(mut mask) = Pixmap::new(rw, rh) else {
        return;
    };
    let white = Paint {
        anti_alias: true,
        shader: tiny_skia::Shader::SolidColor(Color::WHITE),
        ..Paint::default()
    };
    let local_tf = tf.post_concat(Transform::from_translate(-(x0 as f32), -(y0 as f32)));
    mask.fill_path(shape, &white, FillRule::Winding, local_tf, None);

    let Some(mut out_pm) = Pixmap::new(rw, rh) else {
        return;
    };
    let center_x = (x + w * cx as f64) * scale as f64;
    let center_y = (y + h * cy as f64) * scale as f64;
    let mask_px = mask.pixels();
    let dst = out_pm.pixels_mut();
    for dy in 0..rh {
        for dx in 0..rw {
            let idx = (dy * rw + dx) as usize;
            let ma = mask_px[idx].alpha();
            if ma == 0 {
                continue;
            }
            let px = x0 as f64 + dx as f64 + 0.5 - center_x;
            let py = y0 as f64 + dy as f64 + 0.5 - center_y;
            // CSS 0deg = 向上，顺时针增加
            let deg = (px.atan2(-py).to_degrees() - from_deg).rem_euclid(360.0);
            let t = (deg / 360.0) as f32;
            let col = sample_stops(stops, t);
            dst[idx] = rgba_to_premul(col, opacity * (ma as f32 / 255.0));
        }
    }
    pixmap.draw_pixmap(
        x0,
        y0,
        out_pm.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

fn eval_mask_layer_alpha(layer: &MaskLayer, lx: f64, ly: f64, w: f64, h: f64) -> f32 {
    match layer {
        MaskLayer::LinearGradient {
            angle_css,
            stops,
            repeating,
            period_px,
        } => {
            let rad = angle_css.to_radians();
            let dx = rad.sin();
            let dy = -rad.cos();
            let half = 0.5 * (w * dx.abs() + h * dy.abs()).max(1.0);
            let proj = (lx - w * 0.5) * dx + (ly - h * 0.5) * dy + half;
            let len = (2.0 * half).max(1.0);
            let t = if *repeating {
                let period = period_px.unwrap_or(len).max(1e-3);
                (proj.rem_euclid(period) / period) as f32
            } else {
                (proj / len).clamp(0.0, 1.0) as f32
            };
            sample_stops(stops, t)[3]
        }
        MaskLayer::RadialGradient {
            cx,
            cy,
            stops,
            repeating,
            period_px,
        } => {
            let gx = lx - w * *cx as f64;
            let gy = ly - h * *cy as f64;
            let dist = (gx * gx + gy * gy).sqrt();
            let radius = ((w * w + h * h).sqrt() * 0.5).max(1.0);
            let t = if *repeating {
                let period = period_px.unwrap_or(radius).max(1e-3);
                (dist.rem_euclid(period) / period) as f32
            } else {
                (dist / radius).clamp(0.0, 1.0) as f32
            };
            sample_stops(stops, t)[3]
        }
    }
}

/// 将 `MaskDef`（含多图层与 `mask-composite`）乘到离屏渲染的元素 `sub` 上。
pub fn apply_mask_to_pixmap(
    sub: &mut Pixmap,
    bx: i32,
    by: i32,
    rect: [f64; 4],
    scale: f32,
    mask: &MaskDef,
) {
    let [x, y, w, h] = rect;
    let rw = sub.width();
    let rh = sub.height();
    let inv_s = 1.0 / scale.max(1e-3) as f64;
    let pixels = sub.pixels_mut();
    for dy in 0..rh {
        let ly = (by as f64 + dy as f64 + 0.5) * inv_s - y;
        for dx in 0..rw {
            let idx = (dy * rw + dx) as usize;
            let px = pixels[idx];
            if px.alpha() == 0 {
                continue;
            }
            let lx = (bx as f64 + dx as f64 + 0.5) * inv_s - x;
            let mut acc = 0.0f32;
            for (li, layer) in mask.layers.iter().enumerate() {
                let a = eval_mask_layer_alpha(layer, lx, ly, w, h).clamp(0.0, 1.0);
                if li == 0 {
                    acc = a;
                } else {
                    acc = match mask.composite {
                        MaskComposite::Add => (acc + a - acc * a).clamp(0.0, 1.0),
                        MaskComposite::Subtract => (acc * (1.0 - a)).clamp(0.0, 1.0),
                        MaskComposite::Intersect => (acc * a).clamp(0.0, 1.0),
                        MaskComposite::Exclude => (acc + a - 2.0 * acc * a).clamp(0.0, 1.0),
                    };
                }
            }
            let ma = (acc * 255.0).round().clamp(0.0, 255.0) as u16;
            if ma == 0 {
                pixels[idx] = PremultipliedColorU8::TRANSPARENT;
            } else if ma < 255 {
                let r = ((px.red() as u16 * ma + 127) / 255) as u8;
                let g = ((px.green() as u16 * ma + 127) / 255) as u8;
                let b = ((px.blue() as u16 * ma + 127) / 255) as u8;
                let a = ((px.alpha() as u16 * ma + 127) / 255) as u8;
                pixels[idx] = PremultipliedColorU8::from_rgba(r, g, b, a)
                    .unwrap_or(PremultipliedColorU8::TRANSPARENT);
            }
        }
    }
}

/// 对离屏渲染的元素 `sub`（局部坐标 0..w, 0..h）按 3×3 投影单应矩阵做双线性逆映射合成到画布。
pub fn blit_transform_3d(
    pixmap: &mut Pixmap,
    sub: &Pixmap,
    w: f64,
    h: f64,
    scale: f32,
    tf3d: &Transform3d,
    blend: BlendMode,
) {
    let Some(inv) = tf3d.inverse() else {
        return;
    };
    let corners = [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (cx, cy) in corners {
        if let Some((px, py)) = tf3d.project(cx, cy) {
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
    }
    if !min_x.is_finite() || !max_x.is_finite() {
        return;
    }
    let sc = scale as f64;
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let x0 = ((min_x * sc).floor() as i32 - 1).clamp(0, pw);
    let y0 = ((min_y * sc).floor() as i32 - 1).clamp(0, ph);
    let x1 = ((max_x * sc).ceil() as i32 + 1).clamp(0, pw);
    let y1 = ((max_y * sc).ceil() as i32 + 1).clamp(0, ph);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let rw = (x1 - x0) as u32;
    let rh = (y1 - y0) as u32;
    let Some(mut warped) = Pixmap::new(rw, rh) else {
        return;
    };
    let sw = sub.width() as i32;
    let sh = sub.height() as i32;
    let src_px = sub.pixels();
    let dst_px = warped.pixels_mut();
    let inv_sc = 1.0 / sc.max(1e-6);

    for dy in 0..rh {
        let cy = (y0 as f64 + dy as f64 + 0.5) * inv_sc;
        for dx in 0..rw {
            let cx = (x0 as f64 + dx as f64 + 0.5) * inv_sc;
            let Some((lx, ly)) = inv.project(cx, cy) else {
                continue;
            };
            let sx = lx * sc - 0.5;
            let sy = ly * sc - 0.5;
            if sx < -0.5 || sy < -0.5 || sx > sw as f64 - 0.5 || sy > sh as f64 - 0.5 {
                continue;
            }
            let ix0 = sx.floor() as i32;
            let iy0 = sy.floor() as i32;
            let fx = (sx - ix0 as f64) as f32;
            let fy = (sy - iy0 as f64) as f32;
            let sample = |ix: i32, iy: i32| -> [f32; 4] {
                if ix < 0 || iy < 0 || ix >= sw || iy >= sh {
                    return [0.0; 4];
                }
                let p = src_px[(iy * sw + ix) as usize];
                [
                    p.red() as f32,
                    p.green() as f32,
                    p.blue() as f32,
                    p.alpha() as f32,
                ]
            };
            let p00 = sample(ix0, iy0);
            let p10 = sample(ix0 + 1, iy0);
            let p01 = sample(ix0, iy0 + 1);
            let p11 = sample(ix0 + 1, iy0 + 1);
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;
            let a = (p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11)
                .round()
                .clamp(0.0, 255.0) as u8;
            if a == 0 {
                continue;
            }
            let r = (p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11)
                .round()
                .clamp(0.0, a as f32) as u8;
            let g = (p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11)
                .round()
                .clamp(0.0, a as f32) as u8;
            let b = (p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11)
                .round()
                .clamp(0.0, a as f32) as u8;
            dst_px[(dy * rw + dx) as usize] = PremultipliedColorU8::from_rgba(r, g, b, a)
                .unwrap_or(PremultipliedColorU8::TRANSPARENT);
        }
    }
    let paint = PixmapPaint {
        blend_mode: blend.to_skia(),
        ..PixmapPaint::default()
    };
    pixmap.draw_pixmap(x0, y0, warped.as_ref(), &paint, Transform::identity(), None);
}

/// 绘制 `filter: drop-shadow(...)`：将已离屏渲染的元素 alpha 通道模糊着色后按偏移垫在底层。
pub fn composite_with_drop_shadow(
    pixmap: &mut Pixmap,
    sub: &Pixmap,
    bx: i32,
    by: i32,
    scale: f32,
    f: &FilterDef,
) {
    if let Some(ds) = &f.drop_shadow {
        let rw = sub.width();
        let rh = sub.height();
        let mut alpha_img = image::GrayImage::new(rw, rh);
        for (dst, px) in alpha_img.as_mut().iter_mut().zip(sub.pixels()) {
            *dst = px.alpha();
        }
        let blur_px = (ds.blur * scale as f64) as f32;
        let blurred = if blur_px > 0.25 {
            image::imageops::blur(&alpha_img, (blur_px * 0.5).max(0.5))
        } else {
            alpha_img
        };
        if let Some(mut shadow_pm) = Pixmap::new(rw, rh) {
            let r = (ds.color[0].clamp(0.0, 1.0) * 255.0).round() as u8;
            let g = (ds.color[1].clamp(0.0, 1.0) * 255.0).round() as u8;
            let b = (ds.color[2].clamp(0.0, 1.0) * 255.0).round() as u8;
            let sa = ds.color[3].clamp(0.0, 1.0);
            for (dst, &a) in shadow_pm.pixels_mut().iter_mut().zip(blurred.as_raw()) {
                let ea = (a as f32 * sa).round().clamp(0.0, 255.0) as u8;
                *dst = ColorU8::from_rgba(r, g, b, ea).premultiply();
            }
            let ox = bx + (ds.x * scale as f64).round() as i32;
            let oy = by + (ds.y * scale as f64).round() as i32;
            pixmap.draw_pixmap(
                ox,
                oy,
                shadow_pm.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        }
    }
    pixmap.draw_pixmap(
        bx,
        by,
        sub.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

/// 将 `background-clip: text` 的文字字形蒙版 `glyph_mask` 用 `fill` 渐变着色并合成到画布。
#[allow(clippy::too_many_arguments)]
pub fn composite_text_clipped_fill(
    pixmap: &mut Pixmap,
    glyph_mask: &Pixmap,
    bx: i32,
    by: i32,
    rect: [f64; 4],
    fill: &FillDef,
    opacity: f32,
    scale: f32,
    tf: Transform,
) {
    let rw = glyph_mask.width();
    let rh = glyph_mask.height();
    let Some(mut fill_pm) = Pixmap::new(rw, rh) else {
        return;
    };
    let [x, y, w, h] = rect;
    let box_path = tiny_skia::PathBuilder::from_rect(
        tiny_skia::Rect::from_xywh(x as f32, y as f32, w as f32, h as f32)
            .unwrap_or_else(|| tiny_skia::Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap()),
    );
    let local_tf = tf.post_concat(Transform::from_translate(-(bx as f32), -(by as f32)));
    match fill {
        FillDef::Solid(c) => {
            let mut p = Paint::default();
            p.set_color(
                Color::from_rgba(c[0], c[1], c[2], (c[3] * opacity).clamp(0.0, 1.0))
                    .unwrap_or(Color::TRANSPARENT),
            );
            fill_pm.fill_path(&box_path, &p, FillRule::Winding, local_tf, None);
        }
        FillDef::LinearGradient { angle_css, stops } => {
            let rad = angle_css.to_radians();
            let dx = rad.sin();
            let dy = -rad.cos();
            let half = 0.5 * (w * dx.abs() + h * dy.abs());
            let start = tiny_skia::Point::from_xy(
                (x + w * 0.5 - dx * half) as f32,
                (y + h * 0.5 - dy * half) as f32,
            );
            let end = tiny_skia::Point::from_xy(
                (x + w * 0.5 + dx * half) as f32,
                (y + h * 0.5 + dy * half) as f32,
            );
            let sk_stops: Vec<tiny_skia::GradientStop> = stops
                .iter()
                .map(|s| {
                    tiny_skia::GradientStop::new(
                        s.pos.clamp(0.0, 1.0),
                        Color::from_rgba(
                            s.color[0].clamp(0.0, 1.0),
                            s.color[1].clamp(0.0, 1.0),
                            s.color[2].clamp(0.0, 1.0),
                            (s.color[3] * opacity).clamp(0.0, 1.0),
                        )
                        .unwrap_or(Color::TRANSPARENT),
                    )
                })
                .collect();
            if let Some(shader) = tiny_skia::LinearGradient::new(
                start,
                end,
                sk_stops,
                tiny_skia::SpreadMode::Pad,
                Transform::identity(),
            ) {
                let p = Paint {
                    shader,
                    anti_alias: true,
                    ..Paint::default()
                };
                fill_pm.fill_path(&box_path, &p, FillRule::Winding, local_tf, None);
            }
        }
        FillDef::RadialGradient { cx, cy, stops } => {
            let center =
                tiny_skia::Point::from_xy((x + w * *cx as f64) as f32, (y + h * *cy as f64) as f32);
            let radius = (w * w + h * h).sqrt() as f32 / 2.0;
            let sk_stops: Vec<tiny_skia::GradientStop> = stops
                .iter()
                .map(|s| {
                    tiny_skia::GradientStop::new(
                        s.pos.clamp(0.0, 1.0),
                        Color::from_rgba(
                            s.color[0].clamp(0.0, 1.0),
                            s.color[1].clamp(0.0, 1.0),
                            s.color[2].clamp(0.0, 1.0),
                            (s.color[3] * opacity).clamp(0.0, 1.0),
                        )
                        .unwrap_or(Color::TRANSPARENT),
                    )
                })
                .collect();
            if let Some(shader) = tiny_skia::RadialGradient::new(
                center,
                0.0,
                center,
                radius,
                sk_stops,
                tiny_skia::SpreadMode::Pad,
                Transform::identity(),
            ) {
                let p = Paint {
                    shader,
                    anti_alias: true,
                    ..Paint::default()
                };
                fill_pm.fill_path(&box_path, &p, FillRule::Winding, local_tf, None);
            }
        }
        FillDef::ConicGradient {
            from_deg,
            cx,
            cy,
            stops,
        } => {
            fill_conic_gradient(
                &mut fill_pm,
                &box_path,
                rect,
                *from_deg,
                *cx,
                *cy,
                stops,
                opacity,
                scale,
                local_tf,
            );
        }
    }
    let mpx = glyph_mask.pixels();
    for (dst, mp) in fill_pm.pixels_mut().iter_mut().zip(mpx) {
        let ma = mp.alpha() as u16;
        if ma == 0 {
            *dst = PremultipliedColorU8::TRANSPARENT;
        } else if ma < 255 {
            let r = ((dst.red() as u16 * ma + 127) / 255) as u8;
            let g = ((dst.green() as u16 * ma + 127) / 255) as u8;
            let b = ((dst.blue() as u16 * ma + 127) / 255) as u8;
            let a = ((dst.alpha() as u16 * ma + 127) / 255) as u8;
            *dst = PremultipliedColorU8::from_rgba(r, g, b, a)
                .unwrap_or(PremultipliedColorU8::TRANSPARENT);
        }
    }
    pixmap.draw_pixmap(
        bx,
        by,
        fill_pm.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}
