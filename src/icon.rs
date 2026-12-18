//! The LogonLoom icon, drawn from a few primitives (design: Gemini 4 Neon) so every size is crisp:
//! window, sidebar and, through `--make-icon`, assets/logonloom.ico (embedded by build.rs).

use std::io;
use std::path::Path;

#[derive(Clone, Copy)]
enum Shape {
    /// x, y, w, h, radius
    Rect(f32, f32, f32, f32, f32),
    /// cx, cy, r
    Circle(f32, f32, f32),
    /// x1, y1, x2, y2, width (round caps)
    Line(f32, f32, f32, f32, f32),
}

struct Prim(Shape, u32, u32, char, f32);

use Shape::*;

const FULL: &[Prim] = &[
    Prim(Rect(3.0, 3.0, 58.0, 58.0, 14.0), 0xD494C2, 0x7E3B6B, 'd', 1.0),
    Prim(Rect(5.5, 5.5, 53.0, 53.0, 11.5), 0x5C2C4E, 0x371B2F, 'd', 1.0),
    Prim(Rect(7.0, 7.0, 50.0, 50.0, 10.0), 0x161618, 0x161618, 'v', 1.0),
    Prim(Line(18.0, 32.0, 46.0, 32.0, 6.0), 0xF4E4EE, 0xEACBDD, 'v', 1.0),
    Prim(Line(32.0, 29.0, 32.0, 35.0, 10.0), 0x161618, 0x161618, 'v', 1.0),
    Prim(Line(32.0, 14.0, 32.0, 50.0, 6.0), 0xD494C2, 0x7E3B6B, 'v', 1.0),
    Prim(Line(29.0, 20.0, 35.0, 20.0, 10.0), 0x161618, 0x161618, 'v', 1.0),
    Prim(Line(15.0, 20.0, 39.0, 20.0, 6.0), 0xF2F2F5, 0xF4E4EE, 'v', 1.0),
    Prim(Line(29.0, 44.0, 35.0, 44.0, 10.0), 0x161618, 0x161618, 'v', 1.0),
    Prim(Line(25.0, 44.0, 49.0, 44.0, 6.0), 0xF2F2F5, 0xF4E4EE, 'v', 1.0),
    Prim(Circle(48.5, 20.0, 6.0), 0x34D399, 0x34D399, 'v', 0.22),
    Prim(Circle(48.5, 20.0, 3.5), 0x6EE7B7, 0x34D399, 'd', 1.0),
];

/// 16-24 px: fewer, thicker strokes.
const SMALL: &[Prim] = &[
    Prim(Rect(3.0, 3.0, 58.0, 58.0, 14.0), 0xD494C2, 0x7E3B6B, 'd', 1.0),
    Prim(Rect(7.0, 7.0, 50.0, 50.0, 10.0), 0x161618, 0x161618, 'v', 1.0),
    Prim(Line(18.5, 42.0, 49.0, 42.0, 7.0), 0xF4E4EE, 0xF4E4EE, 'v', 1.0),
    Prim(Line(32.0, 39.0, 32.0, 45.0, 12.0), 0x161618, 0x161618, 'v', 1.0),
    Prim(Line(32.0, 15.0, 32.0, 49.0, 7.0), 0xD494C2, 0x7E3B6B, 'v', 1.0),
    Prim(Line(29.0, 22.0, 35.0, 22.0, 12.0), 0x161618, 0x161618, 'v', 1.0),
    Prim(Line(15.0, 22.0, 38.0, 22.0, 7.0), 0xF2F2F5, 0xF2F2F5, 'v', 1.0),
    Prim(Circle(48.5, 22.0, 4.0), 0x34D399, 0x34D399, 'v', 1.0),
];

impl Shape {
    /// Signed distance (negative inside).
    fn dist(&self, x: f32, y: f32) -> f32 {
        match *self {
            Rect(rx, ry, w, h, r) => {
                let qx = (x - rx - w / 2.0).abs() - w / 2.0 + r;
                let qy = (y - ry - h / 2.0).abs() - h / 2.0 + r;
                qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
            }
            Circle(cx, cy, r) => (x - cx).hypot(y - cy) - r,
            Line(x1, y1, x2, y2, w) => {
                let (dx, dy) = (x2 - x1, y2 - y1);
                let k = (((x - x1) * dx + (y - y1) * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
                (x - x1 - k * dx).hypot(y - y1 - k * dy) - w / 2.0
            }
        }
    }
    fn bounds(&self) -> (f32, f32, f32, f32) {
        match *self {
            Rect(x, y, w, h, _) => (x, y, w, h),
            Circle(cx, cy, r) => (cx - r, cy - r, 2.0 * r, 2.0 * r),
            Line(x1, y1, x2, y2, w) => (x1.min(x2) - w / 2.0, y1.min(y2) - w / 2.0, (x2 - x1).abs() + w, (y2 - y1).abs() + w),
        }
    }
}

/// Straight-alpha RGBA, `size` x `size`. `small` picks the simplified drawing for 16–24 px.
pub fn render(size: usize, small: bool) -> Vec<u8> {
    let prims = if small { SMALL } else { FULL };
    let px = 64.0 / size as f32;
    let mut out = Vec::with_capacity(size * size * 4);
    for j in 0..size {
        for i in 0..size {
            let (x, y) = ((i as f32 + 0.5) * px, (j as f32 + 0.5) * px);
            // Premultiplied accumulation, "over" compositing.
            let (mut c, mut a) = ([0f32; 3], 0f32);
            for Prim(s, c1, c2, dir, o) in prims {
                let cov = (0.5 - s.dist(x, y) / px).clamp(0.0, 1.0) * o;
                if cov <= 0.0 {
                    continue;
                }
                let (bx, by, bw, bh) = s.bounds();
                let (u, v) = ((x - bx) / bw, (y - by) / bh);
                let k = (if *dir == 'd' { (u + v) / 2.0 } else { v }).clamp(0.0, 1.0);
                for (n, ch) in c.iter_mut().enumerate() {
                    let g = |h: u32| ((h >> (16 - 8 * n)) & 255) as f32;
                    *ch = (g(*c1) * (1.0 - k) + g(*c2) * k) * cov + *ch * (1.0 - cov);
                }
                a = cov + a * (1.0 - cov);
            }
            for ch in c {
                out.push(if a > 0.0 { (ch / a).round().clamp(0.0, 255.0) as u8 } else { 0 });
            }
            out.push((a * 255.0).round() as u8);
        }
    }
    out
}

/// 32-bit bitmaps for every size up to 64, PNG for 256.
pub fn write_ico(path: &Path) -> io::Result<()> {
    let mut images: Vec<(usize, Vec<u8>)> = vec![];
    for size in [16usize, 20, 24, 32, 40, 48, 64, 256] {
        let rgba = render(size, size <= 24);
        if size == 256 {
            let tmp = std::env::temp_dir().join(format!("ll-icon-{}.png", std::process::id()));
            crate::shot::write_png(&tmp, size, size, &rgba)?;
            images.push((size, std::fs::read(&tmp)?));
            let _ = std::fs::remove_file(&tmp);
            continue;
        }
        let mut b: Vec<u8> = vec![];
        for v in [40u32, size as u32, 2 * size as u32, 1 | (32 << 16), 0, 0, 0, 0, 0, 0] {
            b.extend(v.to_le_bytes());
        }
        for row in rgba.chunks(size * 4).rev() {
            for p in row.chunks(4) {
                b.extend([p[2], p[1], p[0], p[3]]);
            }
        }
        // AND mask: unused with alpha, but must be there (rows padded to 32 bits).
        b.resize(b.len() + size.div_ceil(32) * 4 * size, 0);
        images.push((size, b));
    }
    let mut out: Vec<u8> = vec![0, 0, 1, 0, images.len() as u8, 0];
    let mut off = 6 + 16 * images.len();
    for (s, b) in &images {
        let d = if *s == 256 { 0 } else { *s as u8 };
        out.extend([d, d, 0, 0, 1, 0, 32, 0]);
        out.extend((b.len() as u32).to_le_bytes());
        out.extend((off as u32).to_le_bytes());
        off += b.len();
    }
    for (_, b) in images {
        out.extend(b);
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, out)
}
