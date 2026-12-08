//! Builds the yuv420p pictures ffmpeg encodes: the game from its palette, and the egui overlay
//! drawn on top by a small CPU rasterizer.
use egui::epaint::{Color32, Mesh, Rect, TextureId, Vertex};
use std::collections::HashMap;

pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 720;
pub const YUV_SIZE: usize = WIDTH * HEIGHT * 3 / 2;

/// BT.709 limited range, without the offsets of 16 and 128: Y, Cb and Cr of a gamma-encoded
/// colour with channels from 0 to 1. Linear, so it can be applied to premultiplied colours.
fn yuv(r: f32, g: f32, b: f32) -> [f32; 3] {
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [
        219.0 * luma,
        224.0 * (b - luma) / 1.8556,
        224.0 * (r - luma) / 1.5748,
    ]
}

/// Y, Cb and Cr for each palette colour. Converting here instead of in ffmpeg is a table lookup
/// per pixel, and the pipe carries half the bytes of RGB.
pub struct YuvTable {
    y: [u8; 256],
    cb: [u16; 256],
    cr: [u16; 256],
}

impl YuvTable {
    pub fn new(palette: &[u8]) -> YuvTable {
        let mut t = YuvTable {
            y: [0; 256],
            cb: [0; 256],
            cr: [0; 256],
        };
        for i in 0..256 {
            let [r, g, b] = [0, 1, 2].map(|c| palette[4 * i + c] as f32 / 255.0);
            let [y, cb, cr] = yuv(r, g, b);
            t.y[i] = (16.0 + y).round() as u8;
            t.cb[i] = (128.0 + cb).round() as u16;
            t.cr[i] = (128.0 + cr).round() as u16;
        }
        t
    }

    /// Writes a yuv420p picture: the Y plane, then Cb and Cr at half size, each the mean of a
    /// 2×2 block.
    pub fn convert(&self, indexed: &[u8], out: &mut [u8]) {
        let (y_plane, chroma) = out.split_at_mut(WIDTH * HEIGHT);
        let (cb_plane, cr_plane) = chroma.split_at_mut(WIDTH * HEIGHT / 4);
        for (y, &c) in y_plane.iter_mut().zip(indexed) {
            *y = self.y[c as usize];
        }
        for row in 0..HEIGHT / 2 {
            let top = &indexed[2 * row * WIDTH..][..WIDTH];
            let bottom = &indexed[(2 * row + 1) * WIDTH..][..WIDTH];
            let cb_row = &mut cb_plane[row * WIDTH / 2..][..WIDTH / 2];
            let cr_row = &mut cr_plane[row * WIDTH / 2..][..WIDTH / 2];
            for x in 0..WIDTH / 2 {
                let block = [top[2 * x], top[2 * x + 1], bottom[2 * x], bottom[2 * x + 1]];
                let cb: u16 = block.iter().map(|&c| self.cb[c as usize]).sum();
                let cr: u16 = block.iter().map(|&c| self.cr[c as usize]).sum();
                cb_row[x] = ((cb + 2) / 4) as u8;
                cr_row[x] = ((cr + 2) / 4) as u8;
            }
        }
    }
}

/// A texture egui created or changed: all of it, or a patch at `pos`.
pub struct TextureChange {
    pub id: TextureId,
    pub pos: Option<[usize; 2]>,
    pub size: [usize; 2],
    pub pixels: Vec<Color32>,
    pub nearest: bool,
}

/// What egui wants drawn for one video frame.
#[derive(Default)]
pub struct OverlayFrame {
    pub textures: Vec<TextureChange>,
    pub meshes: Vec<(Rect, Mesh)>,
    /// Textures to forget after drawing.
    pub freed: Vec<TextureId>,
}

struct Texture {
    size: [usize; 2],
    pixels: Vec<Color32>,
    nearest: bool,
}

impl Texture {
    /// Premultiplied colour at texture coordinates (u, v), each from 0 to 1.
    fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        let [w, h] = self.size;
        let texel = |x: isize, y: isize| {
            let x = x.clamp(0, w as isize - 1) as usize;
            let y = y.clamp(0, h as isize - 1) as usize;
            let c = self.pixels[y * w + x];
            [c.r(), c.g(), c.b(), c.a()].map(|v| v as f32 / 255.0)
        };
        let (x, y) = (u * w as f32, v * h as f32);
        if self.nearest {
            return texel(x.floor() as isize, y.floor() as isize);
        }
        let (x, y) = (x - 0.5, y - 0.5);
        let (x0, y0) = (x.floor(), y.floor());
        let (fx, fy) = (x - x0, y - y0);
        let (x0, y0) = (x0 as isize, y0 as isize);
        let [a, b, c, d] = [
            texel(x0, y0),
            texel(x0 + 1, y0),
            texel(x0, y0 + 1),
            texel(x0 + 1, y0 + 1),
        ];
        std::array::from_fn(|i| {
            let top = a[i] + (b[i] - a[i]) * fx;
            let bottom = c[i] + (d[i] - c[i]) * fx;
            top + (bottom - top) * fy
        })
    }
}

/// Twice the signed area of the triangle (a, b, p); positive when p is left of a→b on screen.
fn edge(a: egui::Pos2, b: egui::Pos2, p: egui::Pos2) -> f32 {
    (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x)
}

/// Whether a pixel centre exactly on edge a→b belongs to this triangle: only for top and left
/// edges, so that two triangles sharing an edge never both draw its pixels.
fn owns_edge(a: egui::Pos2, b: egui::Pos2) -> bool {
    (a.y == b.y && b.x < a.x) || b.y > a.y
}

/// Draws egui's meshes into a premultiplied RGBA layer, then blends the layer onto a yuv420p
/// picture.
pub struct Painter {
    textures: HashMap<TextureId, Texture>,
    layer: Vec<[f32; 4]>,
    /// The 2×2 blocks of the layer drawn on, as chroma sample indices, each once.
    touched: Vec<usize>,
    is_touched: Vec<bool>,
}

impl Default for Painter {
    fn default() -> Painter {
        Painter {
            textures: HashMap::new(),
            layer: vec![[0.0; 4]; WIDTH * HEIGHT],
            touched: Vec::new(),
            is_touched: vec![false; WIDTH * HEIGHT / 4],
        }
    }
}

impl Painter {
    pub fn paint(&mut self, frame: OverlayFrame, yuv: &mut [u8]) {
        for change in frame.textures {
            self.set_texture(change);
        }
        for (clip, mesh) in &frame.meshes {
            self.draw_mesh(*clip, mesh);
        }
        self.composite(yuv);
        for id in frame.freed {
            self.textures.remove(&id);
        }
    }

    fn set_texture(&mut self, c: TextureChange) {
        match c.pos {
            None => {
                self.textures.insert(
                    c.id,
                    Texture {
                        size: c.size,
                        pixels: c.pixels,
                        nearest: c.nearest,
                    },
                );
            }
            Some([x, y]) => {
                let Some(t) = self.textures.get_mut(&c.id) else {
                    return;
                };
                for row in 0..c.size[1] {
                    let from = &c.pixels[row * c.size[0]..][..c.size[0]];
                    t.pixels[(y + row) * t.size[0] + x..][..c.size[0]].copy_from_slice(from);
                }
            }
        }
    }

    fn draw_mesh(&mut self, clip: Rect, mesh: &Mesh) {
        let Some(texture) = self.textures.remove(&mesh.texture_id) else {
            return;
        };
        for t in mesh.indices.chunks_exact(3) {
            let v = [t[0], t[1], t[2]].map(|i| &mesh.vertices[i as usize]);
            self.draw_triangle(v, &texture, clip);
        }
        self.textures.insert(mesh.texture_id, texture);
    }

    fn draw_triangle(&mut self, v: [&Vertex; 3], texture: &Texture, clip: Rect) {
        let [mut a, mut b, c] = v;
        let mut area = edge(a.pos, b.pos, c.pos);
        if area == 0.0 {
            return;
        }
        if area < 0.0 {
            std::mem::swap(&mut a, &mut b);
            area = -area;
        }
        let x0 = a.pos.x.min(b.pos.x).min(c.pos.x).max(clip.min.x).max(0.0).floor() as usize;
        let y0 = a.pos.y.min(b.pos.y).min(c.pos.y).max(clip.min.y).max(0.0).floor() as usize;
        let x1 = (a.pos.x.max(b.pos.x).max(c.pos.x).min(clip.max.x).ceil().max(0.0) as usize)
            .min(WIDTH);
        let y1 = (a.pos.y.max(b.pos.y).max(c.pos.y).min(clip.max.y).ceil().max(0.0) as usize)
            .min(HEIGHT);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let colour = |v: &Vertex| {
            let c = v.color;
            [c.r(), c.g(), c.b(), c.a()].map(|x| x as f32 / 255.0)
        };
        let (ca, cb, cc) = (colour(a), colour(b), colour(c));
        let inside = |e: f32, from: egui::Pos2, to: egui::Pos2| e > 0.0 || (e == 0.0 && owns_edge(from, to));
        // egui draws plain shapes with one texture coordinate for all corners: sample it once.
        let solid = (a.uv == b.uv && b.uv == c.uv).then(|| texture.sample(a.uv.x, a.uv.y));
        for y in y0..y1 {
            // Only the row's span of the triangle: a fan of thin triangles would otherwise test
            // its whole bounding box many times over.
            let py = y as f32 + 0.5;
            let (mut lo, mut hi) = (f32::MAX, f32::MIN);
            for (p, q) in [(a.pos, b.pos), (b.pos, c.pos), (c.pos, a.pos)] {
                if p.y == py && q.y == py {
                    lo = lo.min(p.x).min(q.x);
                    hi = hi.max(p.x).max(q.x);
                } else if (p.y <= py && py <= q.y) || (q.y <= py && py <= p.y) {
                    let x = p.x + (py - p.y) * (q.x - p.x) / (q.y - p.y);
                    lo = lo.min(x);
                    hi = hi.max(x);
                }
            }
            if lo > hi {
                continue;
            }
            let from = ((lo - 1.0).floor().max(0.0) as usize).max(x0);
            let to = ((hi + 1.0).ceil().max(0.0) as usize).min(x1);
            for x in from..to {
                let p = egui::pos2(x as f32 + 0.5, py);
                let (ea, eb, ec) = (edge(b.pos, c.pos, p), edge(c.pos, a.pos, p), edge(a.pos, b.pos, p));
                if !(inside(ea, b.pos, c.pos) && inside(eb, c.pos, a.pos) && inside(ec, a.pos, b.pos)) {
                    continue;
                }
                let (wa, wb, wc) = (ea / area, eb / area, ec / area);
                let t = solid.unwrap_or_else(|| {
                    let u = wa * a.uv.x + wb * b.uv.x + wc * c.uv.x;
                    let v = wa * a.uv.y + wb * b.uv.y + wc * c.uv.y;
                    texture.sample(u, v)
                });
                let src: [f32; 4] =
                    std::array::from_fn(|i| (wa * ca[i] + wb * cb[i] + wc * cc[i]) * t[i]);
                let block = y / 2 * WIDTH / 2 + x / 2;
                if !self.is_touched[block] {
                    self.is_touched[block] = true;
                    self.touched.push(block);
                }
                let dst = &mut self.layer[y * WIDTH + x];
                for i in 0..4 {
                    dst[i] = src[i] + dst[i] * (1.0 - src[3]);
                }
            }
        }
    }

    /// Blends the layer onto the picture and clears it. Because the colour conversion is linear,
    /// blending in YUV gives the same result as blending in RGB.
    fn composite(&mut self, out: &mut [u8]) {
        let (y_plane, chroma) = out.split_at_mut(WIDTH * HEIGHT);
        let (cb_plane, cr_plane) = chroma.split_at_mut(WIDTH * HEIGHT / 4);
        for i in self.touched.drain(..) {
            self.is_touched[i] = false;
            let (bx, by) = (i % (WIDTH / 2) * 2, i / (WIDTH / 2) * 2);
            let mut sum = [0.0f32; 3];
            for (x, y) in [(bx, by), (bx + 1, by), (bx, by + 1), (bx + 1, by + 1)] {
                let l = std::mem::take(&mut self.layer[y * WIDTH + x]);
                let [ys, cb, cr] = yuv(l[0], l[1], l[2]);
                let luma = &mut y_plane[y * WIDTH + x];
                *luma = (16.0 + ys + (1.0 - l[3]) * (*luma as f32 - 16.0)).round() as u8;
                sum[0] += cb;
                sum[1] += cr;
                sum[2] += l[3];
            }
            let keep = 1.0 - sum[2] / 4.0;
            cb_plane[i] = (128.0 + sum[0] / 4.0 + keep * (cb_plane[i] as f32 - 128.0)).round() as u8;
            cr_plane[i] = (128.0 + sum[1] / 4.0 + keep * (cr_plane[i] as f32 - 128.0)).round() as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE_TEXTURE: TextureId = TextureId::Managed(0);

    fn painter() -> Painter {
        let mut p = Painter::default();
        p.set_texture(TextureChange {
            id: WHITE_TEXTURE,
            pos: None,
            size: [1, 1],
            pixels: vec![Color32::WHITE],
            nearest: true,
        });
        p
    }

    fn vertex(x: f32, y: f32, u: f32, v: f32, color: Color32) -> Vertex {
        Vertex {
            pos: egui::pos2(x, y),
            uv: egui::pos2(u, v),
            color,
        }
    }

    /// A rectangle as two triangles, as egui draws them.
    fn quad(texture: TextureId, from: (f32, f32), to: (f32, f32), color: Color32) -> Mesh {
        let mut m = Mesh::with_texture(texture);
        m.vertices = vec![
            vertex(from.0, from.1, 0.0, 0.0, color),
            vertex(to.0, from.1, 1.0, 0.0, color),
            vertex(to.0, to.1, 1.0, 1.0, color),
            vertex(from.0, to.1, 0.0, 1.0, color),
        ];
        m.indices = vec![0, 1, 2, 0, 2, 3];
        m
    }

    fn black_picture() -> Vec<u8> {
        let mut out = vec![128u8; YUV_SIZE];
        out[..WIDTH * HEIGHT].fill(16);
        out
    }

    fn screen() -> Rect {
        Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(WIDTH as f32, HEIGHT as f32))
    }

    #[test]
    fn a_white_triangle_covers_its_pixels_and_no_others() {
        let mut p = painter();
        let mut m = Mesh::with_texture(WHITE_TEXTURE);
        m.vertices = vec![
            vertex(10.0, 10.0, 0.0, 0.0, Color32::WHITE),
            vertex(20.0, 10.0, 0.0, 0.0, Color32::WHITE),
            vertex(10.0, 20.0, 0.0, 0.0, Color32::WHITE),
        ];
        m.indices = vec![0, 1, 2];
        let mut out = black_picture();
        p.paint(
            OverlayFrame {
                meshes: vec![(screen(), m)],
                ..Default::default()
            },
            &mut out,
        );
        assert_eq!(out[12 * WIDTH + 12], 235);
        assert_eq!(out[18 * WIDTH + 18], 16);
        assert_eq!(out[9 * WIDTH + 12], 16);
    }

    /// Both triangles of a half-transparent rectangle meet on its diagonal; no pixel may be
    /// drawn twice, or the diagonal shows as a brighter line.
    #[test]
    fn a_shared_edge_is_drawn_once() {
        let mut p = painter();
        let half = Color32::from_white_alpha(128);
        p.draw_mesh(screen(), &quad(WHITE_TEXTURE, (0.0, 0.0), (8.0, 8.0), half));
        for y in 0..8 {
            for x in 0..8 {
                assert!((p.layer[y * WIDTH + x][3] - 128.0 / 255.0).abs() < 1e-5, "({x}, {y})");
            }
        }
        assert_eq!(p.layer[8 * WIDTH + 8][3], 0.0);
    }

    #[test]
    fn a_nearest_texture_keeps_its_texels() {
        let mut p = painter();
        let id = TextureId::Managed(1);
        p.set_texture(TextureChange {
            id,
            pos: None,
            size: [2, 1],
            pixels: vec![Color32::RED, Color32::BLUE],
            nearest: true,
        });
        p.draw_mesh(screen(), &quad(id, (0.0, 0.0), (4.0, 2.0), Color32::WHITE));
        assert_eq!(p.layer[0], [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(p.layer[WIDTH + 3], [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn the_clip_rectangle_limits_drawing() {
        let mut p = painter();
        let clip = Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(4.0, 4.0));
        p.draw_mesh(clip, &quad(WHITE_TEXTURE, (0.0, 0.0), (8.0, 8.0), Color32::WHITE));
        assert_eq!(p.layer[3 * WIDTH + 3][3], 1.0);
        assert_eq!(p.layer[3 * WIDTH + 4][3], 0.0);
        assert_eq!(p.layer[4 * WIDTH + 3][3], 0.0);
    }

    /// Blending in YUV must give what converting the blended RGB colour gives.
    #[test]
    fn blending_in_yuv_matches_blending_in_rgb() {
        let mut palette = vec![0u8; 1024];
        palette[4..7].copy_from_slice(&[40, 160, 90]);
        let table = YuvTable::new(&palette);
        let mut out = vec![0u8; YUV_SIZE];
        table.convert(&vec![1u8; WIDTH * HEIGHT], &mut out);

        let mut p = painter();
        let red = Color32::from_rgba_unmultiplied(220, 30, 10, 100);
        p.draw_mesh(screen(), &quad(WHITE_TEXTURE, (0.0, 0.0), (2.0, 2.0), red));
        p.composite(&mut out);

        let alpha = 100.0 / 255.0;
        let premultiplied = [red.r(), red.g(), red.b()].map(|c| c as f32 / 255.0);
        let below = [40.0, 160.0, 90.0].map(|c: f32| c / 255.0);
        let blended: [f32; 3] = std::array::from_fn(|i| premultiplied[i] + (1.0 - alpha) * below[i]);
        let [y, cb, cr] = yuv(blended[0], blended[1], blended[2]);
        let expected = [16.0 + y, 128.0 + cb, 128.0 + cr];
        let got = [out[0], out[WIDTH * HEIGHT], out[WIDTH * HEIGHT * 5 / 4]];
        for i in 0..3 {
            assert!((got[i] as f32 - expected[i]).abs() <= 1.0, "{got:?} vs {expected:?}");
        }
    }
}
