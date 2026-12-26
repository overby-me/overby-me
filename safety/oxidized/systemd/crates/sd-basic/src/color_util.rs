//! `src/shared/color-util.c`.

/// Takes 0 to 1 each, returns the hue in degrees, and saturation and value in percent. The hue is NaN
/// for shades of grey.
pub fn rgb_to_hsv(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let max_color = r.max(g).max(b);
    let delta = max_color - r.min(g).min(b);
    let v = max_color * 100.0;
    if max_color <= 0.0 {
        return (f64::NAN, 0.0, v);
    }
    let s = delta / max_color * 100.0;
    if delta <= 0.0 {
        return (f64::NAN, s, v);
    }
    let h = if r >= max_color {
        60.0 * (g - b) / delta
    } else if g >= max_color {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    // Red can be reached from either side.
    (if h < 0.0 { h + 360.0 } else { h }, s, v)
}

/// Takes what [`rgb_to_hsv`] returns.
///
/// # Panics
///
/// If the hue is not from 0 to 360, or one of the others not from 0 to 100. So NaN is refused too.
pub fn hsv_to_rgb(h: f64, s: f64, v: f64) -> (u8, u8, u8) {
    assert!((0.0..=360.0).contains(&h), "hue {h} out of range");
    assert!((0.0..=100.0).contains(&s), "saturation {s} out of range");
    assert!((0.0..=100.0).contains(&v), "value {v} out of range");

    let c = (s / 100.0) * (v / 100.0);
    let m = v / 100.0 - c;

    // In each of the six sectors one color is c, one is 0, and the third goes up or down in between.
    let seg = h / 60.0;
    let k = seg as u32 % 6;
    let f = seg - seg.trunc();
    let x = c * if k % 2 == 1 { 1.0 - f } else { f };
    let (r, g, b) = match k {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let byte = |n: f64| ((n + m) * 255.0) as u8;
    (byte(r), byte(g), byte(b))
}

#[cfg(test)]
#[path = "tests/color_util.rs"]
mod tests;
