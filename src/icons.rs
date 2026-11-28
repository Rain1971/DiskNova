//! Iconos de línea dibujados a mano sobre una rejilla de 24 × 24: se ven nítidos a
//! cualquier tamaño y toman el color del texto.

use egui::{pos2, Color32, Painter, Pos2, Rect, Rounding, Shape, Stroke};
use std::f32::consts::{PI, TAU};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Drive,
    External,
    Usb,
    Card,
    Image,
    Volume,
    Mount,
    Eject,
    FirstAid,
    Erase,
    Trash,
    Plus,
    Resize,
    Tag,
    Info,
    Folder,
    Chart,
    Sectors,
    Gauge,
    Surface,
    Recover,
    Health,
    Refresh,
    Lock,
    Unlock,
    Check,
    Warning,
    Close,
    ChevronRight,
    ChevronDown,
    Sun,
    Moon,
    Keyboard,
    Table,
    Flag,
    Save,
    Restore,
    Clone,
    Search,
    Home,
    Up,
    Down,
    End,
    More,
    Stop,
    Palette,
    Quit,
    File,
    Eye,
    Move,
    FolderPlus,
    ArrowRight,
    ArrowLeft,
}

struct Pen<'a> {
    p: &'a Painter,
    r: Rect,
    k: f32,
    c: Color32,
    w: f32,
}

impl Pen<'_> {
    fn pt(&self, x: f32, y: f32) -> Pos2 {
        pos2(self.r.left() + x * self.k, self.r.top() + y * self.k)
    }
    fn stroke(&self) -> Stroke {
        Stroke::new(self.w, self.c)
    }
    fn line(&self, pts: &[(f32, f32)]) {
        let v: Vec<Pos2> = pts.iter().map(|&(x, y)| self.pt(x, y)).collect();
        self.p.add(Shape::line(v, self.stroke()));
    }
    fn closed(&self, pts: &[(f32, f32)]) {
        let v: Vec<Pos2> = pts.iter().map(|&(x, y)| self.pt(x, y)).collect();
        self.p.add(Shape::closed_line(v, self.stroke()));
    }
    fn rect(&self, x: f32, y: f32, w: f32, h: f32, radius: f32) {
        self.p.rect_stroke(Rect::from_min_size(self.pt(x, y), egui::vec2(w * self.k, h * self.k)), Rounding::same(radius * self.k), self.stroke());
    }
    fn rect_fill(&self, x: f32, y: f32, w: f32, h: f32, radius: f32) {
        self.p.rect_filled(Rect::from_min_size(self.pt(x, y), egui::vec2(w * self.k, h * self.k)), Rounding::same(radius * self.k), self.c);
    }
    fn circle(&self, x: f32, y: f32, radius: f32) {
        self.p.circle_stroke(self.pt(x, y), radius * self.k, self.stroke());
    }
    fn dot(&self, x: f32, y: f32, radius: f32) {
        self.p.circle_filled(self.pt(x, y), radius * self.k, self.c);
    }
    /// Arco de `from` a `to` (radianes, 0 = derecha, sentido horario en pantalla).
    fn arc(&self, x: f32, y: f32, radius: f32, from: f32, to: f32) {
        let n = (((to - from).abs() / TAU) * 40.0).ceil().max(4.0) as usize;
        let v: Vec<Pos2> = (0..=n)
            .map(|i| {
                let t = from + (to - from) * i as f32 / n as f32;
                self.pt(x + radius * t.cos(), y + radius * t.sin())
            })
            .collect();
        self.p.add(Shape::line(v, self.stroke()));
    }
}

/// Dibuja el icono dentro de `rect` (se usa el lado menor, centrado).
pub fn paint(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let side = rect.width().min(rect.height());
    let r = Rect::from_center_size(rect.center(), egui::vec2(side, side));
    let k = side / 24.0;
    let pen = Pen { p: painter, r, k, c: color, w: (1.55 * k).clamp(1.0, 3.0) };
    let g = &pen;
    match icon {
        Icon::Drive => {
            g.rect(3.0, 6.5, 18.0, 11.0, 2.6);
            g.line(&[(3.0, 13.5), (21.0, 13.5)]);
            g.dot(17.6, 15.6, 0.9);
        }
        Icon::External => {
            g.rect(5.5, 3.0, 13.0, 18.0, 2.6);
            g.line(&[(5.5, 16.0), (18.5, 16.0)]);
            g.dot(12.0, 18.5, 0.9);
        }
        Icon::Usb => {
            g.rect(7.0, 9.0, 10.0, 12.0, 2.0);
            g.line(&[(9.0, 9.0), (9.0, 3.5), (15.0, 3.5), (15.0, 9.0)]);
            g.dot(10.9, 6.2, 0.6);
            g.dot(13.1, 6.2, 0.6);
        }
        Icon::Card => {
            g.closed(&[(6.5, 3.5), (14.5, 3.5), (17.5, 6.5), (17.5, 19.0), (16.0, 20.5), (8.0, 20.5), (6.5, 19.0)]);
            g.line(&[(9.3, 6.5), (9.3, 9.5)]);
            g.line(&[(11.6, 6.5), (11.6, 9.5)]);
            g.line(&[(13.9, 7.0), (13.9, 9.5)]);
        }
        Icon::Image => {
            g.circle(12.0, 12.0, 8.5);
            g.circle(12.0, 12.0, 2.4);
            g.arc(12.0, 12.0, 5.6, -PI * 0.85, -PI * 0.55);
        }
        Icon::Volume => {
            g.rect(3.5, 5.0, 17.0, 14.0, 2.6);
            g.line(&[(10.0, 5.0), (10.0, 19.0)]);
            g.line(&[(15.5, 5.0), (15.5, 19.0)]);
        }
        Icon::Mount => {
            g.line(&[(12.0, 3.5), (12.0, 13.5)]);
            g.line(&[(8.0, 9.8), (12.0, 13.8), (16.0, 9.8)]);
            g.line(&[(4.5, 14.5), (4.5, 18.0), (6.5, 20.0), (17.5, 20.0), (19.5, 18.0), (19.5, 14.5)]);
        }
        Icon::Eject => {
            g.closed(&[(12.0, 4.5), (19.0, 13.5), (5.0, 13.5)]);
            g.line(&[(5.0, 18.5), (19.0, 18.5)]);
        }
        Icon::FirstAid => {
            g.rect(3.5, 6.5, 17.0, 13.5, 2.8);
            g.line(&[(9.0, 6.5), (9.0, 4.5), (10.0, 3.5), (14.0, 3.5), (15.0, 4.5), (15.0, 6.5)]);
            g.line(&[(12.0, 10.0), (12.0, 16.5)]);
            g.line(&[(8.75, 13.25), (15.25, 13.25)]);
        }
        Icon::Erase => {
            g.closed(&[(13.5, 4.0), (20.0, 10.5), (11.5, 19.0), (7.5, 19.0), (4.0, 15.5), (4.0, 13.5)]);
            g.line(&[(8.2, 9.3), (14.7, 15.8)]);
            g.line(&[(11.5, 19.0), (20.0, 19.0)]);
        }
        Icon::Trash => {
            g.line(&[(4.5, 6.5), (19.5, 6.5)]);
            g.line(&[(9.0, 6.5), (9.0, 4.0), (15.0, 4.0), (15.0, 6.5)]);
            g.line(&[(6.3, 6.5), (7.2, 19.0), (8.6, 20.5), (15.4, 20.5), (16.8, 19.0), (17.7, 6.5)]);
            g.line(&[(10.2, 10.0), (10.4, 17.0)]);
            g.line(&[(13.8, 10.0), (13.6, 17.0)]);
        }
        Icon::Plus => {
            g.circle(12.0, 12.0, 8.5);
            g.line(&[(12.0, 8.0), (12.0, 16.0)]);
            g.line(&[(8.0, 12.0), (16.0, 12.0)]);
        }
        Icon::Resize => {
            g.line(&[(3.5, 12.0), (20.5, 12.0)]);
            g.line(&[(7.0, 8.5), (3.5, 12.0), (7.0, 15.5)]);
            g.line(&[(17.0, 8.5), (20.5, 12.0), (17.0, 15.5)]);
            g.line(&[(12.0, 5.0), (12.0, 8.5)]);
            g.line(&[(12.0, 15.5), (12.0, 19.0)]);
        }
        Icon::Tag => {
            g.closed(&[(4.0, 5.5), (5.5, 4.0), (12.0, 4.0), (20.0, 12.0), (20.0, 13.0), (13.0, 20.0), (12.0, 20.0), (4.0, 12.0)]);
            g.dot(8.3, 8.3, 1.2);
        }
        Icon::Info => {
            g.circle(12.0, 12.0, 8.5);
            g.line(&[(12.0, 11.0), (12.0, 16.5)]);
            g.dot(12.0, 7.8, 1.0);
        }
        Icon::Folder => {
            g.closed(&[(3.5, 6.5), (5.0, 5.0), (9.5, 5.0), (11.5, 7.5), (19.0, 7.5), (20.5, 9.0), (20.5, 17.5), (19.0, 19.0), (5.0, 19.0), (3.5, 17.5)]);
        }
        Icon::Chart => {
            g.rect(3.5, 4.5, 17.0, 15.0, 2.4);
            g.line(&[(12.5, 4.5), (12.5, 19.5)]);
            g.line(&[(12.5, 11.0), (20.5, 11.0)]);
            g.line(&[(3.5, 14.0), (12.5, 14.0)]);
            g.line(&[(16.5, 11.0), (16.5, 19.5)]);
        }
        Icon::Sectors => {
            for (i, row) in [7.0f32, 12.0, 17.0].iter().enumerate() {
                for (j, col) in [5.5f32, 10.0, 14.5, 19.0].iter().enumerate() {
                    if (i + j) % 3 == 0 {
                        g.rect_fill(col - 1.5, row - 1.5, 3.0, 3.0, 0.8);
                    } else {
                        g.rect(col - 1.3, row - 1.3, 2.6, 2.6, 0.8);
                    }
                }
            }
        }
        Icon::Gauge => {
            g.arc(12.0, 14.0, 8.5, PI, TAU);
            g.line(&[(12.0, 14.0), (16.2, 8.8)]);
            g.dot(12.0, 14.0, 1.3);
            g.line(&[(4.5, 18.5), (19.5, 18.5)]);
        }
        Icon::Surface => {
            g.rect(3.5, 3.5, 17.0, 17.0, 2.6);
            for &(x, y) in &[(8.0f32, 8.0f32), (12.0, 8.0), (16.0, 8.0), (8.0, 12.0), (16.0, 12.0), (8.0, 16.0), (12.0, 16.0), (16.0, 16.0)] {
                g.dot(x, y, 0.85);
            }
            g.dot(12.0, 12.0, 1.7);
        }
        Icon::Recover => {
            g.circle(12.0, 12.0, 8.5);
            g.circle(12.0, 12.0, 3.4);
            for t in [PI * 0.25, PI * 0.75, PI * 1.25, PI * 1.75] {
                g.line(&[(12.0 + 3.4 * t.cos(), 12.0 + 3.4 * t.sin()), (12.0 + 8.5 * t.cos(), 12.0 + 8.5 * t.sin())]);
            }
        }
        Icon::Health => {
            g.line(&[(3.0, 12.5), (7.5, 12.5), (9.5, 7.0), (13.0, 18.0), (15.5, 10.5), (16.6, 12.5), (21.0, 12.5)]);
        }
        Icon::Refresh => {
            g.arc(12.0, 12.0, 7.5, -PI * 0.15, PI * 1.45);
            g.line(&[(15.2, 4.0), (19.6, 5.0), (18.6, 9.6)]);
        }
        Icon::Lock | Icon::Unlock => {
            g.rect(5.5, 10.5, 13.0, 9.5, 2.4);
            if icon == Icon::Lock {
                g.line(&[(8.5, 10.5), (8.5, 7.5)]);
                g.arc(12.0, 7.5, 3.5, PI, TAU);
                g.line(&[(15.5, 7.5), (15.5, 10.5)]);
            } else {
                g.line(&[(8.5, 10.5), (8.5, 6.5)]);
                g.arc(12.0, 6.5, 3.5, PI, PI * 1.85);
            }
            g.dot(12.0, 15.2, 1.2);
        }
        Icon::Check => {
            g.line(&[(5.0, 12.5), (10.0, 17.5), (19.0, 7.0)]);
        }
        Icon::Warning => {
            g.closed(&[(12.0, 3.5), (21.0, 19.5), (3.0, 19.5)]);
            g.line(&[(12.0, 9.5), (12.0, 14.0)]);
            g.dot(12.0, 16.7, 0.95);
        }
        Icon::Close => {
            g.line(&[(6.0, 6.0), (18.0, 18.0)]);
            g.line(&[(18.0, 6.0), (6.0, 18.0)]);
        }
        Icon::ChevronRight => g.line(&[(9.5, 6.5), (15.0, 12.0), (9.5, 17.5)]),
        Icon::ChevronDown => g.line(&[(6.5, 9.5), (12.0, 15.0), (17.5, 9.5)]),
        Icon::Sun => {
            g.circle(12.0, 12.0, 3.8);
            for i in 0..8 {
                let t = i as f32 * PI / 4.0;
                g.line(&[(12.0 + 6.3 * t.cos(), 12.0 + 6.3 * t.sin()), (12.0 + 8.6 * t.cos(), 12.0 + 8.6 * t.sin())]);
            }
        }
        Icon::Moon => {
            g.arc(12.0, 12.0, 8.0, PI * 0.30, PI * 1.72);
            g.arc(16.6, 8.4, 6.6, PI * 0.57, PI * 1.20);
        }
        Icon::Keyboard => {
            g.rect(2.5, 6.5, 19.0, 11.5, 2.4);
            for x in [6.0f32, 9.0, 12.0, 15.0, 18.0] {
                g.dot(x, 10.2, 0.75);
            }
            g.line(&[(7.5, 14.5), (16.5, 14.5)]);
        }
        Icon::Table => {
            g.rect(3.5, 4.5, 17.0, 15.0, 2.4);
            g.line(&[(3.5, 9.5), (20.5, 9.5)]);
            g.line(&[(3.5, 14.5), (20.5, 14.5)]);
            g.line(&[(9.5, 9.5), (9.5, 19.5)]);
        }
        Icon::Flag => {
            g.line(&[(6.0, 3.5), (6.0, 20.5)]);
            g.closed(&[(6.0, 4.5), (18.5, 4.5), (15.5, 8.75), (18.5, 13.0), (6.0, 13.0)]);
        }
        Icon::Save => {
            g.line(&[(12.0, 3.5), (12.0, 14.0)]);
            g.line(&[(8.0, 10.2), (12.0, 14.2), (16.0, 10.2)]);
            g.rect(4.0, 16.5, 16.0, 4.0, 1.6);
        }
        Icon::Restore => {
            g.line(&[(12.0, 14.5), (12.0, 4.0)]);
            g.line(&[(8.0, 7.8), (12.0, 3.8), (16.0, 7.8)]);
            g.rect(4.0, 16.5, 16.0, 4.0, 1.6);
        }
        Icon::Clone => {
            g.rect(8.5, 8.5, 12.0, 12.0, 2.4);
            g.line(&[(15.5, 5.5), (15.5, 5.0), (14.0, 3.5), (5.0, 3.5), (3.5, 5.0), (3.5, 14.0), (5.0, 15.5), (5.5, 15.5)]);
        }
        Icon::Search => {
            g.circle(10.5, 10.5, 6.0);
            g.line(&[(15.0, 15.0), (20.0, 20.0)]);
        }
        Icon::Home => {
            g.line(&[(3.5, 11.5), (12.0, 4.0), (20.5, 11.5)]);
            g.line(&[(6.0, 10.0), (6.0, 19.5), (18.0, 19.5), (18.0, 10.0)]);
        }
        Icon::Up => {
            g.line(&[(12.0, 19.0), (12.0, 5.5)]);
            g.line(&[(6.5, 11.0), (12.0, 5.5), (17.5, 11.0)]);
        }
        Icon::Down => {
            g.line(&[(12.0, 5.0), (12.0, 18.5)]);
            g.line(&[(6.5, 13.0), (12.0, 18.5), (17.5, 13.0)]);
        }
        Icon::End => {
            g.line(&[(12.0, 4.0), (12.0, 14.5)]);
            g.line(&[(6.5, 9.0), (12.0, 14.5), (17.5, 9.0)]);
            g.line(&[(5.5, 19.5), (18.5, 19.5)]);
        }
        Icon::More => {
            g.dot(5.5, 12.0, 1.7);
            g.dot(12.0, 12.0, 1.7);
            g.dot(18.5, 12.0, 1.7);
        }
        Icon::Stop => {
            g.circle(12.0, 12.0, 8.5);
            g.rect_fill(8.8, 8.8, 6.4, 6.4, 1.2);
        }
        Icon::Palette => {
            g.circle(12.0, 12.0, 8.5);
            g.dot(8.5, 9.5, 1.2);
            g.dot(12.5, 7.5, 1.2);
            g.dot(15.8, 10.5, 1.2);
            g.circle(13.5, 15.2, 1.8);
        }
        Icon::Quit => {
            g.arc(12.0, 12.5, 7.5, -PI * 0.30, PI * 1.30);
            g.line(&[(12.0, 3.5), (12.0, 11.5)]);
        }
        Icon::File => {
            g.closed(&[(6.5, 3.5), (13.5, 3.5), (17.5, 7.5), (17.5, 20.5), (6.5, 20.5)]);
            g.line(&[(13.5, 3.5), (13.5, 7.5), (17.5, 7.5)]);
        }
        Icon::Eye => {
            g.closed(&[(2.5, 12.0), (5.5, 8.2), (9.0, 6.2), (12.0, 5.7), (15.0, 6.2), (18.5, 8.2), (21.5, 12.0), (18.5, 15.8), (15.0, 17.8), (12.0, 18.3), (9.0, 17.8), (5.5, 15.8)]);
            g.circle(12.0, 12.0, 3.0);
        }
        Icon::Move => {
            g.line(&[(3.5, 12.0), (14.5, 12.0)]);
            g.line(&[(10.0, 7.5), (14.5, 12.0), (10.0, 16.5)]);
            g.line(&[(15.5, 4.5), (19.0, 4.5), (20.5, 6.0), (20.5, 18.0), (19.0, 19.5), (15.5, 19.5)]);
        }
        Icon::ArrowRight => {
            g.line(&[(4.5, 12.0), (19.0, 12.0)]);
            g.line(&[(13.5, 6.5), (19.0, 12.0), (13.5, 17.5)]);
        }
        Icon::ArrowLeft => {
            g.line(&[(19.5, 12.0), (5.0, 12.0)]);
            g.line(&[(10.5, 6.5), (5.0, 12.0), (10.5, 17.5)]);
        }
        Icon::FolderPlus => {
            g.closed(&[(3.5, 6.5), (5.0, 5.0), (9.5, 5.0), (11.5, 7.5), (19.0, 7.5), (20.5, 9.0), (20.5, 17.5), (19.0, 19.0), (5.0, 19.0), (3.5, 17.5)]);
            g.line(&[(12.0, 10.3), (12.0, 16.3)]);
            g.line(&[(9.0, 13.3), (15.0, 13.3)]);
        }
    }
}

/// Icono de la aplicación: un disco de cristal con un destello, sobre fondo redondeado.
/// Devuelve RGBA sin premultiplicar de `size` × `size`.
pub fn app_icon(size: u32) -> Vec<u8> {
    let n = size as usize;
    let s = size as f32;
    let mut px = vec![0u8; n * n * 4];
    let ss = 4; // supermuestreo 4 × 4
    let rr = s * 0.225; // radio de las esquinas
    for y in 0..n {
        for x in 0..n {
            let mut acc = [0f32; 4];
            for sy in 0..ss {
                for sx in 0..ss {
                    let fx = x as f32 + (sx as f32 + 0.5) / ss as f32;
                    let fy = y as f32 + (sy as f32 + 0.5) / ss as f32;
                    let c = sample(fx, fy, s, rr);
                    for i in 0..4 {
                        acc[i] += c[i];
                    }
                }
            }
            let k = 1.0 / (ss * ss) as f32;
            let al = acc[3] * k;
            let o = (y * n + x) * 4;
            if al > 0.0 {
                for i in 0..3 {
                    px[o + i] = ((acc[i] * k / al).clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            px[o + 3] = (al.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    px
}

/// Color premultiplicado de un punto del icono.
fn sample(x: f32, y: f32, s: f32, rr: f32) -> [f32; 4] {
    let m = s * 0.06;
    // Fondo: cuadrado redondeado con degradado violeta → azul noche.
    let (cx, cy) = (x.clamp(m + rr, s - m - rr), y.clamp(m + rr, s - m - rr));
    let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
    if d > rr {
        return [0.0; 4];
    }
    let t = (y / s).clamp(0.0, 1.0);
    let u = (x / s).clamp(0.0, 1.0);
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let mut c = [lerp(0.50, 0.16, t) + 0.08 * u, lerp(0.40, 0.14, t), lerp(0.93, 0.36, t) + 0.05 * u];
    // Brillo superior del cristal.
    let glow = (1.0 - ((x - s * 0.3).powi(2) + (y - s * 0.12).powi(2)).sqrt() / (s * 0.75)).clamp(0.0, 1.0);
    for v in c.iter_mut() {
        *v = (*v + 0.16 * glow * glow).min(1.0);
    }
    // Disco: plato con anillos y eje.
    let (dx, dy) = (x - s * 0.5, y - s * 0.52);
    let r = (dx * dx + dy * dy).sqrt() / s;
    let over = |c: &mut [f32; 3], col: [f32; 3], alpha: f32| {
        for i in 0..3 {
            c[i] = c[i] * (1.0 - alpha) + col[i] * alpha;
        }
    };
    if r < 0.335 {
        // Sombra suave bajo el plato.
        over(&mut c, [0.05, 0.04, 0.12], 0.25);
    }
    if r < 0.315 {
        let ang = dy.atan2(dx);
        let sheen = (0.5 + 0.5 * (ang * 2.0 + 0.9).cos()).powf(3.0);
        let base = [0.90 + 0.08 * sheen, 0.89 + 0.08 * sheen, 0.97];
        over(&mut c, base, 0.90);
        // Anillos finos.
        let ring = ((r * 60.0).sin() * 0.5 + 0.5).powf(6.0);
        over(&mut c, [0.62, 0.56, 0.86], 0.10 * ring);
        // Sector de color: el «uso» del disco.
        if r > 0.125 && ang > -PI * 0.5 && ang < PI * 0.22 {
            over(&mut c, [0.62, 0.49, 0.95], 0.78);
        }
    }
    if r < 0.105 {
        over(&mut c, [0.30, 0.25, 0.55], 0.95);
    }
    if r < 0.045 {
        over(&mut c, [0.95, 0.94, 1.0], 1.0);
    }
    // Borde claro del fondo.
    if d > rr - s * 0.012 {
        over(&mut c, [1.0, 1.0, 1.0], 0.22);
    }
    [c[0], c[1], c[2], 1.0]
}
