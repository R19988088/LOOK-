//! SSSP（Sutu OpenRaster）调整图层的 CPU 近似渲染。
//!
//! Sutu 把曲线、色阶、色彩调整、网点等非破坏滤镜放在 `sutu_meta.json` 的
//! `adjustmentLayers` 里，`stack.xml` 只留一个没有像素的 adjustment 图层。
//! 这里按 Sutu 的 CPU 实现（`src/utils/colorAdjustments.ts`）做同样的逐像素处理，
//! 让整页预览也能看到网点、曲线等效果。

use rayon::prelude::*;
use serde_json::Value;

/// 按 Sutu 的调整链顺序应用一个 adjustment layer 的 payload。
/// `opacity` 是该图层在 OpenRaster 里的 0–1 不透明度。
pub fn apply_payload(canvas: &mut [u8], width: usize, height: usize, payload: &Value, opacity: f32) {
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return;
    }
    let before = (opacity < 0.999).then(|| canvas.to_vec());
    for mode in ["curves", "colorAdjust", "levels", "psColorBalance", "halftone"] {
        if has_effect(payload, mode) {
            match mode {
                "curves" => apply_curves(canvas, &payload["curves"]),
                "colorAdjust" => apply_color_adjust(canvas, &payload["colorAdjust"]),
                "levels" => apply_levels(canvas, &payload["levels"]),
                "psColorBalance" => apply_ps_color_balance(canvas, &payload["psColorBalance"]),
                "halftone" => apply_halftone(canvas, width, height, &payload["halftone"]),
                _ => {}
            }
        }
    }
    if let Some(before) = before {
        for (dst, src) in canvas.iter_mut().zip(before.iter()) {
            *dst = (*src as f32 + (*dst as f32 - *src as f32) * opacity).round() as u8;
        }
    }
}

fn num(value: &Value, key: &str) -> f64 {
    value.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn clamp01(value: f64) -> f64 {
    value.clamp(0.0, 1.0)
}

fn smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
    let t = clamp01((x - edge0) / (edge1 - edge0));
    t * t * (3.0 - 2.0 * t)
}

fn has_effect(payload: &Value, mode: &str) -> bool {
    if payload.get("__bypassed").and_then(Value::as_bool).unwrap_or(false) {
        return false;
    }
    match mode {
        "curves" => {
            let c = &payload["curves"];
            if num(c, "rgb") != 0.0 || num(c, "r") != 0.0 || num(c, "g") != 0.0 || num(c, "b") != 0.0 {
                return true;
            }
            let points = &c["controlPoints"];
            ["rgb", "r", "g", "b"].iter().any(|channel| !neutral_points(&points[*channel]))
        }
        "colorAdjust" => {
            let c = &payload["colorAdjust"];
            ["global", "shadows", "midtones", "highlights"].iter().any(|zone| {
                let z = &c[*zone];
                num(z, "temperature") != 0.0
                    || num(z, "tint") != 0.0
                    || num(z, "vibrance") != 0.0
                    || num(z, "saturation") != 0.0
                    || num(z, "brightness") != 0.0
            })
        }
        "levels" => {
            let Some(l) = payload.get("levels") else { return false };
            num(l, "inputBlack") != 0.0
                || num(l, "inputWhite") != 255.0
                || (num(l, "inputGamma") - 1.0).abs() > 1e-6
                || num(l, "outputBlack") != 0.0
                || num(l, "outputWhite") != 255.0
        }
        "psColorBalance" => {
            let Some(c) = payload.get("psColorBalance") else { return false };
            !c.get("preserveLuminosity").and_then(Value::as_bool).unwrap_or(true)
                || ["shadows", "midtones", "highlights"].iter().any(|zone| {
                    let z = &c[*zone];
                    num(z, "cyanRed") != 0.0 || num(z, "magentaGreen") != 0.0 || num(z, "yellowBlue") != 0.0
                })
        }
        "halftone" => {
            let Some(h) = payload.get("halftone") else { return false };
            h.get("density").and_then(Value::as_f64).unwrap_or(60.0) > 0.0
                && h.get("frequency").and_then(Value::as_f64).unwrap_or(24.0) > 0.0
        }
        _ => false,
    }
}

fn neutral_points(points: &Value) -> bool {
    let Some(points) = points.as_array() else { return true };
    if points.is_empty() {
        return true;
    }
    points.iter().all(|point| {
        let x = num(point, "x").round();
        let y = num(point, "y").round();
        (x - y).abs() < 0.5
    })
}

// ---------------------------------------------------------------------------
// 曲线
// ---------------------------------------------------------------------------

fn curve_lut(points: &Value) -> [u8; 256] {
    let mut pts: Vec<(f64, f64)> = points
        .as_array()
        .map(|points| {
            points
                .iter()
                .map(|point| {
                    (
                        num(point, "x").round().clamp(0.0, 255.0),
                        num(point, "y").round().clamp(0.0, 255.0),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    if pts.is_empty() {
        pts = vec![(0.0, 0.0), (255.0, 255.0)];
    }
    if pts[0].0 > 0.0 {
        pts.insert(0, (0.0, pts[0].1));
    } else {
        pts[0].0 = 0.0;
    }
    if pts.last().unwrap().0 < 255.0 {
        let last = *pts.last().unwrap();
        pts.push((255.0, last.1));
    } else {
        pts.last_mut().unwrap().0 = 255.0;
    }
    let mut deduped: Vec<(f64, f64)> = Vec::with_capacity(pts.len());
    for point in pts {
        if let Some(prev) = deduped.last_mut() {
            if (prev.0 - point.0).abs() < 0.5 {
                *prev = point;
                continue;
            }
        }
        deduped.push(point);
    }
    let pts = deduped;
    let mut lut = [0u8; 256];
    if pts.len() <= 2 {
        let p0 = pts[0];
        let p1 = *pts.last().unwrap();
        for (x, out) in lut.iter_mut().enumerate() {
            let t = clamp01((x as f64 - p0.0) / (p1.0 - p0.0).max(1.0));
            *out = (p0.1 + (p1.1 - p0.1) * t).round().clamp(0.0, 255.0) as u8;
        }
        return lut;
    }

    let n = pts.len();
    let mut secants = vec![0.0f64; n - 1];
    for i in 0..n - 1 {
        let dx = (pts[i + 1].0 - pts[i].0).max(1.0);
        secants[i] = (pts[i + 1].1 - pts[i].1) / dx;
    }
    let mut tangents = vec![0.0f64; n];
    tangents[0] = secants[0];
    tangents[n - 1] = secants[n - 2];
    for i in 1..n - 1 {
        let d0 = secants[i - 1];
        let d1 = secants[i];
        tangents[i] = if d0 * d1 <= 0.0 { 0.0 } else { (d0 + d1) * 0.5 };
    }
    for i in 0..n - 1 {
        let d = secants[i];
        if d.abs() < 1e-9 {
            tangents[i] = 0.0;
            tangents[i + 1] = 0.0;
            continue;
        }
        let a = tangents[i] / d;
        let b = tangents[i + 1] / d;
        let norm = a.hypot(b);
        if norm > 3.0 {
            let scale = 3.0 / norm;
            tangents[i] = scale * a * d;
            tangents[i + 1] = scale * b * d;
        }
    }
    let mut seg = 0usize;
    for (x, out) in lut.iter_mut().enumerate() {
        while seg < pts.len() - 2 && x as f64 > pts[seg + 1].0 {
            seg += 1;
        }
        let p0 = pts[seg];
        let p1 = pts[seg + 1];
        let dx = (p1.0 - p0.0).max(1.0);
        let t = clamp01((x as f64 - p0.0) / dx);
        let t2 = t * t;
        let t3 = t2 * t;
        let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
        let h10 = t3 - 2.0 * t2 + t;
        let h01 = -2.0 * t3 + 3.0 * t2;
        let h11 = t3 - t2;
        let y = h00 * p0.1 + h10 * dx * tangents[seg] + h01 * p1.1 + h11 * dx * tangents[seg + 1];
        *out = y.round().clamp(0.0, 255.0) as u8;
    }
    lut
}

fn apply_curve_amount(value: u8, amount: f64) -> u8 {
    if amount == 0.0 {
        return value;
    }
    let t = clamp01(value as f64 / 255.0);
    let normalized = (amount / 100.0).clamp(-1.0, 1.0);
    let gamma = if normalized >= 0.0 {
        1.0 - normalized * 0.75
    } else {
        1.0 + normalized.abs() * 1.5
    };
    (t.powf(gamma.clamp(0.25, 2.5)) * 255.0).round().clamp(0.0, 255.0) as u8
}

fn apply_curves(canvas: &mut [u8], curves: &Value) {
    let points = &curves["controlPoints"];
    let has_points = ["rgb", "r", "g", "b"].iter().any(|channel| !neutral_points(&points[*channel]));
    if has_points {
        let lut_rgb = curve_lut(&points["rgb"]);
        let lut_r = curve_lut(&points["r"]);
        let lut_g = curve_lut(&points["g"]);
        let lut_b = curve_lut(&points["b"]);
        for px in canvas.chunks_exact_mut(4) {
            if px[3] == 0 {
                continue;
            }
            let r = lut_rgb[px[0] as usize] as usize;
            let g = lut_rgb[px[1] as usize] as usize;
            let b = lut_rgb[px[2] as usize] as usize;
            px[0] = lut_r[r];
            px[1] = lut_g[g];
            px[2] = lut_b[b];
        }
        return;
    }
    let rgb = num(curves, "rgb");
    let r = num(curves, "r");
    let g = num(curves, "g");
    let b = num(curves, "b");
    if rgb == 0.0 && r == 0.0 && g == 0.0 && b == 0.0 {
        return;
    }
    for px in canvas.chunks_exact_mut(4) {
        if px[3] == 0 {
            continue;
        }
        px[0] = apply_curve_amount(apply_curve_amount(px[0], rgb), r);
        px[1] = apply_curve_amount(apply_curve_amount(px[1], rgb), g);
        px[2] = apply_curve_amount(apply_curve_amount(px[2], rgb), b);
    }
}

// ---------------------------------------------------------------------------
// 色彩调整（亮度 / 饱和度 / 色温 / 色调 / 自然饱和度）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Zone {
    temperature: f64,
    tint: f64,
    vibrance: f64,
    saturation: f64,
    brightness: f64,
}

fn zone(value: &Value) -> Zone {
    Zone {
        temperature: num(value, "temperature"),
        tint: num(value, "tint"),
        vibrance: num(value, "vibrance"),
        saturation: num(value, "saturation"),
        brightness: num(value, "brightness"),
    }
}

fn zone_weights(luminance: f64) -> [f64; 3] {
    let t = clamp01(luminance);
    [
        clamp01((0.5 - t) * 2.0),
        clamp01(1.0 - (t - 0.5).abs() * 2.0),
        clamp01((t - 0.5) * 2.0),
    ]
}

fn rgb_to_hue(r: f64, g: f64, b: f64) -> f64 {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    if d == 0.0 {
        return 0.0;
    }
    let h = if max == r {
        ((g - b) / d) % 6.0
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    let h = h * 60.0;
    if h < 0.0 { h + 360.0 } else { h }
}

fn apply_color_adjust(canvas: &mut [u8], config: &Value) {
    let zones = [
        zone(&config["global"]),
        zone(&config["shadows"]),
        zone(&config["midtones"]),
        zone(&config["highlights"]),
    ];
    for px in canvas.chunks_exact_mut(4) {
        if px[3] == 0 {
            continue;
        }
        let r0 = px[0] as f64 / 255.0;
        let g0 = px[1] as f64 / 255.0;
        let b0 = px[2] as f64 / 255.0;
        let lum = 0.2126 * r0 + 0.7152 * g0 + 0.0722 * b0;
        let w = zone_weights(lum);
        let temperature = zones[0].temperature + zones[1].temperature * w[0] + zones[2].temperature * w[1] + zones[3].temperature * w[2];
        let tint = zones[0].tint + zones[1].tint * w[0] + zones[2].tint * w[1] + zones[3].tint * w[2];
        let vibrance = zones[0].vibrance + zones[1].vibrance * w[0] + zones[2].vibrance * w[1] + zones[3].vibrance * w[2];
        let saturation = zones[0].saturation + zones[1].saturation * w[0] + zones[2].saturation * w[1] + zones[3].saturation * w[2];
        let brightness = zones[0].brightness + zones[1].brightness * w[0] + zones[2].brightness * w[1] + zones[3].brightness * w[2];

        let sat = (saturation / 100.0).clamp(-1.0, 1.0);
        let vib = (vibrance / 100.0).clamp(-1.0, 1.0);
        let luma = 0.2126 * r0 + 0.7152 * g0 + 0.0722 * b0;
        let mut r = r0;
        let mut g = g0;
        let mut b = b0;
        if sat != 0.0 {
            r = luma + (r - luma) * (1.0 + sat);
            g = luma + (g - luma) * (1.0 + sat);
            b = luma + (b - luma) * (1.0 + sat);
        }
        if vib != 0.0 {
            let c_max = r.max(g).max(b);
            let c_min = r.min(g).min(b);
            let delta = c_max - c_min;
            if delta >= 0.02 {
                let current_sat = delta / c_max.max(0.001);
                if vib > 0.0 {
                    let sat_mask = 1.0 - smoothstep(0.4, 0.9, current_sat);
                    let hue = rgb_to_hue(r, g, b);
                    let hue_dist = (hue - 25.0).abs().min(360.0 - (hue - 25.0).abs());
                    let is_skin = 1.0 - smoothstep(10.0, 35.0, hue_dist);
                    let skin_dampener = 1.0 + (0.6 - 1.0) * is_skin;
                    let amount = vib * sat_mask * skin_dampener * 3.0;
                    r = luma + (r - luma) * (1.0 + amount);
                    g = luma + (g - luma) * (1.0 + amount);
                    b = luma + (b - luma) * (1.0 + amount);
                } else {
                    let desat_mask = 1.0 - smoothstep(0.2, 0.8, current_sat);
                    let amount = vib * desat_mask;
                    r = luma + (r - luma) * (1.0 + amount);
                    g = luma + (g - luma) * (1.0 + amount);
                    b = luma + (b - luma) * (1.0 + amount);
                }
            }
        }
        px[0] = (r * 255.0 + brightness * 2.55 + temperature * 0.9 + tint * 0.2).round().clamp(0.0, 255.0) as u8;
        px[1] = (g * 255.0 + brightness * 2.55 + tint * 0.8).round().clamp(0.0, 255.0) as u8;
        px[2] = (b * 255.0 + brightness * 2.55 - temperature * 0.9 + tint * 0.2).round().clamp(0.0, 255.0) as u8;
    }
}

// ---------------------------------------------------------------------------
// 色阶
// ---------------------------------------------------------------------------

fn levels_channel(value: u8, config: &Value) -> u8 {
    let in_low = config.get("inputBlack").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 255.0);
    let in_high = config.get("inputWhite").and_then(Value::as_f64).unwrap_or(255.0).clamp(0.0, 255.0);
    let in_range = (in_high - in_low).max(1.0);
    let gamma = config.get("inputGamma").and_then(Value::as_f64).unwrap_or(1.0).clamp(0.1, 9.99);
    let out_low = config.get("outputBlack").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 255.0);
    let out_high = config.get("outputWhite").and_then(Value::as_f64).unwrap_or(255.0).clamp(0.0, 255.0);
    let normalized = clamp01((value as f64 - in_low) / in_range);
    let gamma_adjusted = normalized.powf(1.0 / gamma);
    (out_low + gamma_adjusted * (out_high - out_low)).round().clamp(0.0, 255.0) as u8
}

fn apply_levels(canvas: &mut [u8], config: &Value) {
    let channel = config.get("channel").and_then(Value::as_str).unwrap_or("rgb");
    let apply_r = channel == "rgb" || channel == "r";
    let apply_g = channel == "rgb" || channel == "g";
    let apply_b = channel == "rgb" || channel == "b";
    for px in canvas.chunks_exact_mut(4) {
        if px[3] == 0 {
            continue;
        }
        if apply_r {
            px[0] = levels_channel(px[0], config);
        }
        if apply_g {
            px[1] = levels_channel(px[1], config);
        }
        if apply_b {
            px[2] = levels_channel(px[2], config);
        }
    }
}

// ---------------------------------------------------------------------------
// PS 色彩平衡
// ---------------------------------------------------------------------------

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let r = r as f64 / 255.0;
    let g = g as f64 / 255.0;
    let b = b as f64 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let l = (max + min) / 2.0;
    let mut h = 0.0;
    let mut s = 0.0;
    if d != 0.0 {
        s = d / (1.0 - (2.0 * l - 1.0).abs());
        h = if max == r {
            ((g - b) / d) % 6.0
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        } * 60.0;
        if h < 0.0 {
            h += 360.0;
        }
    }
    (h, s, l)
}

fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (u8, u8, u8) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (
        ((r + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

fn apply_ps_color_balance(canvas: &mut [u8], config: &Value) {
    let zones = [
        (&config["shadows"], 0usize),
        (&config["midtones"], 1usize),
        (&config["highlights"], 2usize),
    ];
    let preserve = config.get("preserveLuminosity").and_then(Value::as_bool).unwrap_or(true);
    for px in canvas.chunks_exact_mut(4) {
        if px[3] == 0 {
            continue;
        }
        let src_r = px[0] as f64;
        let src_g = px[1] as f64;
        let src_b = px[2] as f64;
        let lum = (0.2126 * src_r + 0.7152 * src_g + 0.0722 * src_b) / 255.0;
        let w = zone_weights(lum);
        let mut cyan_red = 0.0;
        let mut magenta_green = 0.0;
        let mut yellow_blue = 0.0;
        for (z, index) in zones {
            cyan_red += num(z, "cyanRed") * w[index];
            magenta_green += num(z, "magentaGreen") * w[index];
            yellow_blue += num(z, "yellowBlue") * w[index];
        }
        let kcr = cyan_red / 100.0;
        let kmg = magenta_green / 100.0;
        let kyb = yellow_blue / 100.0;
        let dr = kcr - 0.5 * kmg - 0.5 * kyb;
        let dg = -0.5 * kcr + kmg - 0.5 * kyb;
        let db = -0.5 * kcr - 0.5 * kmg + kyb;
        let mut r = (src_r / 255.0 + dr * 0.5).clamp(0.0, 1.0);
        let mut g = (src_g / 255.0 + dg * 0.5).clamp(0.0, 1.0);
        let mut b = (src_b / 255.0 + db * 0.5).clamp(0.0, 1.0);
        if preserve {
            let out = hsl_to_rgb(
                rgb_to_hsl((r * 255.0).round() as u8, (g * 255.0).round() as u8, (b * 255.0).round() as u8).0,
                rgb_to_hsl((r * 255.0).round() as u8, (g * 255.0).round() as u8, (b * 255.0).round() as u8).1,
                rgb_to_hsl(src_r as u8, src_g as u8, src_b as u8).2,
            );
            r = out.0 as f64 / 255.0;
            g = out.1 as f64 / 255.0;
            b = out.2 as f64 / 255.0;
        }
        px[0] = (r * 255.0).round().clamp(0.0, 255.0) as u8;
        px[1] = (g * 255.0).round().clamp(0.0, 255.0) as u8;
        px[2] = (b * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

// ---------------------------------------------------------------------------
// 网点
// ---------------------------------------------------------------------------

fn hash2(x: f64, y: f64) -> f64 {
    let value = (x * 127.1 + y * 311.7).sin() * 43758.5453123;
    value - value.floor()
}

fn regular_polygon_sdf(x: f64, y: f64, sides: f64, radius: f64, rotation: f64) -> f64 {
    let a = y.atan2(x) - rotation + std::f64::consts::PI;
    let r = (std::f64::consts::PI * 2.0) / sides;
    (0.5 + a / r).floor().mul_add(r, -a).cos() * x.hypot(y) - radius
}

fn circle_sdf(x: f64, y: f64, cx: f64, cy: f64, radius: f64) -> f64 {
    (x - cx).hypot(y - cy) - radius
}

fn box_sdf(x: f64, y: f64, half_width: f64, half_height: f64) -> f64 {
    let dx = x.abs() - half_width;
    let dy = y.abs() - half_height;
    let outside = dx.max(0.0).hypot(dy.max(0.0));
    let inside = dx.max(dy).min(0.0);
    outside + inside
}

fn halftone_sdf(shape: &str, x: f64, y: f64, radius: f64) -> f64 {
    let safe = radius.max(1e-4);
    let nx = x / safe;
    let ny = y / safe;
    match shape {
        "triangle" => regular_polygon_sdf(x, y, 3.0, radius, -std::f64::consts::FRAC_PI_2),
        "diamond" => regular_polygon_sdf(x, y, 4.0, radius, std::f64::consts::FRAC_PI_4),
        "custom" => regular_polygon_sdf(x, y, 6.0, radius, 0.0),
        "star" => {
            let angle = ny.atan2(nx);
            let spikes = 0.38 + 0.62 * (angle * 2.5).cos().abs();
            (nx.hypot(ny) - spikes) * safe
        }
        "cross" => {
            let vertical = box_sdf(nx, ny, 0.24, 0.9);
            let horizontal = box_sdf(nx, ny, 0.9, 0.24);
            vertical.min(horizontal) * safe
        }
        "smile" => {
            let mut face = circle_sdf(nx, ny, 0.0, 0.0, 1.0);
            let left_eye = circle_sdf(nx, ny, -0.33, -0.2, 0.12);
            let right_eye = circle_sdf(nx, ny, 0.33, -0.2, 0.12);
            let mouth_outer = circle_sdf(nx, ny, 0.0, 0.18, 0.58);
            let mouth_inner = circle_sdf(nx, ny, 0.0, 0.02, 0.46);
            let mouth_band = mouth_outer.max(-mouth_inner);
            let mouth_arc = mouth_band.max(-(ny - 0.2));
            face = face.max(-left_eye);
            face = face.max(-right_eye);
            face = face.max(-mouth_arc);
            face * safe
        }
        "musicalNote" => {
            let head = circle_sdf(nx, ny, -0.35, 0.45, 0.34);
            let stem = box_sdf(nx - 0.15, ny - 0.1, 0.11, 0.88);
            let flag = box_sdf(nx - 0.46, ny - 0.66, 0.24, 0.11);
            head.min(stem.min(flag)) * safe
        }
        "waterDrop" => {
            let bulb = circle_sdf(nx, ny, 0.0, 0.28, 0.72);
            let tip = regular_polygon_sdf(nx, ny + 0.62, 3.0, 0.88, std::f64::consts::PI);
            bulb.min(tip) * safe
        }
        "heart" => {
            let left = circle_sdf(nx, ny, -0.32, -0.2, 0.42);
            let right = circle_sdf(nx, ny, 0.32, -0.2, 0.42);
            let tip = regular_polygon_sdf(nx, ny + 0.22, 3.0, 0.98, std::f64::consts::PI);
            left.min(right).min(tip) * safe
        }
        _ => x.hypot(y) - radius,
    }
}

fn fract(value: f64) -> f64 {
    value - value.floor()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HtShape {
    Circle,
    Other,
}

fn apply_halftone(canvas: &mut [u8], width: usize, height: usize, config: &Value) {
    let shape = config.get("shape").and_then(Value::as_str).unwrap_or("circle");
    let ht_shape = if shape == "circle" {
        HtShape::Circle
    } else {
        HtShape::Other
    };
    let color_mode = config.get("colorMode").and_then(Value::as_str).unwrap_or("bw") == "color";
    let density = config.get("density").and_then(Value::as_f64).unwrap_or(60.0).clamp(0.0, 100.0) / 100.0;
    let frequency = config.get("frequency").and_then(Value::as_f64).unwrap_or(24.0).clamp(1.0, 100.0);
    if density <= 0.0 || frequency <= 0.0 {
        return;
    }
    let cell_size = (180.0 / frequency).max(2.0);
    let brightness_shift = num(config, "brightness").clamp(-100.0, 100.0) / 100.0;
    let contrast = num(config, "contrast").clamp(-100.0, 100.0) / 100.0;
    let contrast_scale = (1.0 + contrast).max(0.0);
    let levels = &config["levels"];
    let jitter = num(config, "jitter").clamp(0.0, 100.0) / 100.0;
    let angle = config.get("angle").and_then(Value::as_f64).unwrap_or(45.0) * std::f64::consts::PI / 180.0;
    let (sin_a, cos_a) = angle.sin_cos();
    let aa = (2.0 / cell_size).max(1e-4);

    // 网点半径只取决于量化后的亮度：预计算 256 级查表，
    // 以前每个像素都要做两次 powf 和好几次 JSON 取值，整页要好几秒。
    let mut dot_lut = [0.0f64; 256];
    for (q, slot) in dot_lut.iter_mut().enumerate() {
        let lum = levels_channel(q as u8, levels) as f64 / 255.0;
        let darkness = 1.0 - lum;
        let compensated = (darkness.powf(0.8) * 1.1).clamp(0.0, 1.0);
        let dark_boost = (((darkness - 0.6) / 0.4).clamp(0.0, 1.0)).powf(1.35) * 0.5;
        *slot = (compensated + dark_boost) * density;
    }

    debug_assert_eq!(canvas.len(), width * height * 4);
    let row_len = width * 4;
    canvas.par_chunks_mut(row_len).enumerate().for_each(|(y, row)| {
        let world_y = y as f64 + 0.5;
        let mut rx = 0.5 * cos_a - world_y * sin_a;
        let mut ry = 0.5 * sin_a + world_y * cos_a;
        let mut last_cell = (i32::MIN, i32::MIN);
        let mut jitter_values = [0.0f64; 5];
        let mut sin_j = 0.0f64;
        let mut cos_j = 1.0f64;
        let mut roundness = 1.0f64;
        let mut inv_roundness = 1.0f64;
        for x in 0..width {
            let index = x * 4;
            let cur_rx = rx;
            let cur_ry = ry;
            rx += cos_a;
            ry += sin_a;
            let alpha = row[index + 3];
            if alpha == 0 {
                continue;
            }
            let cell_u = (cur_rx / cell_size).floor() as i32;
            let cell_v = (cur_ry / cell_size).floor() as i32;
            if (cell_u, cell_v) != last_cell {
                last_cell = (cell_u, cell_v);
                jitter_values = [
                    (hash2(cell_u as f64 + 1.3, cell_v as f64 + 7.1) * 2.0 - 1.0) * 0.35 * jitter,
                    (hash2(cell_u as f64 + 5.8, cell_v as f64 + 2.4) * 2.0 - 1.0) * 0.35 * jitter,
                    (hash2(cell_u as f64 + 11.7, cell_v as f64 + 3.9) * 2.0 - 1.0) * 0.4 * jitter,
                    (hash2(cell_u as f64 + 4.2, cell_v as f64 + 13.3) * 2.0 - 1.0) * 0.45 * jitter,
                    (hash2(cell_u as f64 + 8.9, cell_v as f64 + 6.6) * 2.0 - 1.0) * 0.3 * jitter,
                ];
                // 抖动角度和圆度也是按格子定的：换格时才重算，不再每像素算一次 sin_cos
                let (s, c) = jitter_values[2].sin_cos();
                sin_j = s;
                cos_j = c;
                roundness = (1.0 + jitter_values[3]).clamp(0.55, 1.75);
                inv_roundness = 1.0 / roundness;
            }
            let src_r = row[index] as f64;
            let src_g = row[index + 1] as f64;
            let src_b = row[index + 2] as f64;
            let base_lum = clamp01((0.2126 * src_r + 0.7152 * src_g + 0.0722 * src_b) / 255.0 + brightness_shift);
            let contrast_lum = clamp01((base_lum - 0.5) * contrast_scale + 0.5);
            let q = (contrast_lum * 255.0).round().clamp(0.0, 255.0) as usize;
            let dot_radius = (dot_lut[q] * (1.0 + jitter_values[4])).clamp(0.0, 1.45);

            let cx = (fract(cur_rx / cell_size + jitter_values[0]) - 0.5) * 2.0;
            let cy = (fract(cur_ry / cell_size + jitter_values[1]) - 0.5) * 2.0;
            let tx = cx * cos_j - cy * sin_j;
            let ty = cx * sin_j + cy * cos_j;
            let sx = tx * inv_roundness;
            let sy = ty * roundness;
            let dist = match ht_shape {
                HtShape::Circle => (sx * sx + sy * sy).sqrt() - dot_radius,
                HtShape::Other => halftone_sdf(shape, sx, sy, dot_radius),
            };
            let base_alpha = clamp01(0.5 - dist / aa);
            let fade_t = clamp01(dot_radius / aa);
            let subpixel_fade = fade_t * fade_t * (3.0 - 2.0 * fade_t);
            let dot_alpha = base_alpha * subpixel_fade;
            if color_mode {
                row[index] = (255.0 * (1.0 - dot_alpha) + src_r * dot_alpha).round().clamp(0.0, 255.0) as u8;
                row[index + 1] = (255.0 * (1.0 - dot_alpha) + src_g * dot_alpha).round().clamp(0.0, 255.0) as u8;
                row[index + 2] = (255.0 * (1.0 - dot_alpha) + src_b * dot_alpha).round().clamp(0.0, 255.0) as u8;
            } else {
                let gray = ((1.0 - dot_alpha) * 255.0).round().clamp(0.0, 255.0) as u8;
                row[index] = gray;
                row[index + 1] = gray;
                row[index + 2] = gray;
            }
        }
    });
}
