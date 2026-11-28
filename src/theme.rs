//! Aspecto de cristal: fondos translúcidos (el compositor desenfoca lo que hay detrás),
//! bordes finos claros, esquinas redondeadas y un color de acento.

use egui::{Color32, FontData, FontDefinitions, FontFamily, FontId, Margin, Rounding, Shadow, Stroke, TextStyle};
use nucleo::i18n::Lang;
use nucleo::tkey;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// Colores de acento. El nombre va en español y se traduce al mostrarlo.
pub const ACCENTS: [(&str, Color32); 6] = [
    (tkey("Violeta"), Color32::from_rgb(157, 124, 242)),
    (tkey("Azul"), Color32::from_rgb(74, 144, 255)),
    (tkey("Turquesa"), Color32::from_rgb(45, 190, 190)),
    (tkey("Verde"), Color32::from_rgb(60, 190, 120)),
    (tkey("Naranja"), Color32::from_rgb(245, 150, 60)),
    (tkey("Rosa"), Color32::from_rgb(240, 110, 160)),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Dark,
    Light,
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// Fondo de la ventana (translúcido).
    pub window: Color32,
    /// Barra lateral, más transparente que la ventana.
    pub sidebar: Color32,
    /// Hojas, menús y avisos: casi opacos para que se lean bien.
    pub popover: Color32,
    /// Tarjetas sobre el cristal.
    pub card: Color32,
    pub card_hover: Color32,
    /// Fila seleccionada.
    pub selected: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    /// Brillo del borde superior de las superficies de cristal.
    pub highlight: Color32,
    pub text: Color32,
    pub weak: Color32,
    pub faint: Color32,
    pub accent: Color32,
    pub accent_text: Color32,
    pub on_accent: Color32,
    pub danger: Color32,
    pub ok: Color32,
    pub warn: Color32,
    /// Fondo de campos de texto y controles.
    pub field: Color32,
    /// Carril de las barras de capacidad y progreso.
    pub track: Color32,
    /// Velo que oscurece la ventana detrás de una hoja.
    pub veil: Color32,
    /// Color hacia el que se funde la ventana cuando hay una hoja delante.
    pub dim: Color32,
}

fn a(r: u8, g: u8, b: u8, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(r, g, b, (alpha * 255.0).round() as u8)
}

pub fn mix(x: Color32, y: Color32, t: f32) -> Color32 {
    let l = |p: u8, q: u8| (p as f32 + (q as f32 - p as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(l(x.r(), y.r()), l(x.g(), y.g()), l(x.b(), y.b()), l(x.a(), y.a()))
}

pub fn with_alpha(c: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (alpha * 255.0).round() as u8)
}

pub fn palette(mode: Mode, accent: usize, opaque: bool) -> Palette {
    let accent = ACCENTS[accent % ACCENTS.len()].1;
    // Sin desenfoque del compositor el cristal no se lee bien: se usa un fondo casi opaco.
    let k = |alpha: f32| if opaque { 0.97 } else { alpha };
    match mode {
        Mode::Dark => Palette {
            dark: true,
            window: a(26, 25, 36, k(0.76)),
            sidebar: a(60, 54, 88, if opaque { 0.35 } else { 0.22 }),
            popover: a(36, 34, 50, 0.96),
            card: a(255, 255, 255, 0.055),
            card_hover: a(255, 255, 255, 0.09),
            selected: a(255, 255, 255, 0.13),
            border: a(255, 255, 255, 0.10),
            border_strong: a(255, 255, 255, 0.18),
            highlight: a(255, 255, 255, 0.10),
            text: Color32::from_rgb(245, 244, 250),
            weak: a(245, 244, 250, 0.62),
            faint: a(245, 244, 250, 0.34),
            accent,
            accent_text: mix(accent, Color32::WHITE, 0.45),
            on_accent: Color32::WHITE,
            danger: Color32::from_rgb(255, 105, 97),
            ok: Color32::from_rgb(80, 215, 130),
            warn: Color32::from_rgb(255, 190, 80),
            field: a(255, 255, 255, 0.07),
            track: a(0, 0, 0, 0.30),
            veil: a(8, 7, 14, 0.30),
            dim: Color32::from_rgb(30, 28, 42),
        },
        Mode::Light => Palette {
            dark: false,
            window: a(244, 243, 250, k(0.80)),
            sidebar: a(225, 222, 240, if opaque { 0.6 } else { 0.42 }),
            popover: a(250, 249, 253, 0.97),
            card: a(255, 255, 255, 0.55),
            card_hover: a(255, 255, 255, 0.78),
            selected: a(20, 16, 50, 0.10),
            border: a(20, 16, 50, 0.10),
            border_strong: a(20, 16, 50, 0.20),
            highlight: a(255, 255, 255, 0.70),
            text: Color32::from_rgb(30, 28, 42),
            weak: a(30, 28, 42, 0.64),
            faint: a(30, 28, 42, 0.40),
            accent,
            accent_text: mix(accent, Color32::BLACK, 0.25),
            on_accent: Color32::WHITE,
            danger: Color32::from_rgb(215, 50, 45),
            ok: Color32::from_rgb(30, 150, 80),
            warn: Color32::from_rgb(200, 125, 10),
            field: a(20, 16, 50, 0.06),
            track: a(20, 16, 50, 0.12),
            veil: a(40, 36, 60, 0.18),
            dim: Color32::from_rgb(236, 234, 244),
        },
    }
}

/// Color de cada sistema de archivos en el mapa del disco.
pub fn fs_color(fs: &str) -> Color32 {
    match fs {
        "ext4" | "ext3" | "ext2" => Color32::from_rgb(157, 124, 242),
        "ntfs" | "ntfs3" => Color32::from_rgb(74, 144, 255),
        "vfat" | "fat16" | "fat12" => Color32::from_rgb(60, 190, 120),
        "exfat" => Color32::from_rgb(45, 190, 190),
        "btrfs" => Color32::from_rgb(245, 150, 60),
        "xfs" => Color32::from_rgb(240, 110, 160),
        "swap" => Color32::from_rgb(235, 200, 80),
        "crypto_LUKS" | "BitLocker" => Color32::from_rgb(230, 95, 95),
        "LVM2_member" | "linux_raid_member" => Color32::from_rgb(170, 140, 110),
        "" => Color32::from_rgb(130, 132, 150),
        _ => Color32::from_rgb(120, 170, 220),
    }
}

pub const RADIUS: f32 = 14.0;

pub fn regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}
pub fn mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

/// Fuentes del sistema con caracteres chinos, japoneses y coreanos, por orden de
/// preferencia. Las de la familia Noto son colecciones con una cara por región.
const CJK_FONTS: [(&str, bool); 14] = [
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", true),
    ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", true),
    ("/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc", true),
    ("/usr/share/fonts/google-noto-sans-cjk-fonts/NotoSansCJK-Regular.ttc", true),
    ("/usr/share/fonts/opentype/noto-cjk/NotoSansCJK-Regular.ttc", true),
    ("/usr/share/fonts/truetype/NotoSansCJK-Regular.ttc", true),
    ("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc", false),
    ("/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc", false),
    ("/usr/share/fonts/wqy-microhei/wqy-microhei.ttc", false),
    ("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc", false),
    ("/usr/share/fonts/wenquanyi/wqy-zenhei/wqy-zenhei.ttc", false),
    ("/usr/share/fonts/wqy-zenhei/wqy-zenhei.ttc", false),
    ("/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf", false),
    ("/usr/share/fonts/droid/DroidSansFallbackFull.ttf", false),
];

/// Fuentes de símbolos que trae la biblioteca, las últimas de cada familia.
const SYMBOL_FONTS: [&str; 2] = ["NotoEmoji-Regular", "emoji-icon-font"];

/// Caras de una colección Noto Sans CJK, por orden de preferencia para `lang`: 0 es la
/// japonesa, 1 la coreana y 2 la de chino simplificado. Todas tienen todos los
/// caracteres; cambia la variante regional de los que comparten código, así que manda
/// la primera y las otras quedan de reserva.
pub fn cjk_faces(lang: Lang) -> [u32; 3] {
    match lang {
        Lang::Ja => [0, 2, 1],
        Lang::Ko => [1, 2, 0],
        _ => [2, 0, 1],
    }
}

static CJK_FONT: OnceLock<Option<(&'static [u8], bool)>> = OnceLock::new();

/// Fuente CJK del sistema, si hay alguna, y si es una colección Noto. Se lee una sola
/// vez (son unos 20 MB) y vale para todas las veces que se reinstalen las fuentes.
fn cjk_font() -> Option<(&'static [u8], bool)> {
    *CJK_FONT.get_or_init(|| {
        CJK_FONTS.iter().find_map(|(file, collection)| {
            let bytes = std::fs::read(file).ok()?;
            Some((&*Box::leak(bytes.into_boxed_slice()), *collection))
        })
    })
}

/// Usa la tipografía del sistema si está instalada; si no, la que trae la biblioteca.
/// Detrás van, de respaldo, las fuentes CJK, con la variante regional del idioma actual
/// por delante: hay que volver a llamarla cuando cambia el idioma.
///
/// Leer la fuente CJK cuesta unos 8 ms con el archivo en memoria y unos 35 ms recién
/// arrancado el equipo (SSD); en un disco de platos sería bastante más. Por eso solo se
/// espera a ella si el idioma la necesita: en los demás se lee en segundo plano y se
/// añade en cuanto está, para que los nombres de archivo en esos idiomas se vean.
pub fn install_fonts(ctx: &egui::Context) {
    static BACKGROUND: AtomicBool = AtomicBool::new(false);
    let cjk = if nucleo::i18n::lang().cjk() { cjk_font() } else { CJK_FONT.get().copied().flatten() };
    if CJK_FONT.get().is_none() && !BACKGROUND.swap(true, Ordering::Relaxed) {
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if cjk_font().is_some() {
                install_fonts(&ctx);
                ctx.request_repaint();
            }
        });
    }
    let mut fonts = FontDefinitions::default();
    let ui = [
        "/usr/share/fonts/truetype/ubuntu/UbuntuSans[wdth,wght].ttf",
        "/usr/share/fonts/truetype/ubuntu/Ubuntu[wdth,wght].ttf",
        "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
    ];
    let mono = [
        "/usr/share/fonts/truetype/ubuntu/UbuntuSansMono[wght].ttf",
        "/usr/share/fonts/truetype/ubuntu/UbuntuMono[wght].ttf",
        "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ];
    for (key, family, list) in [("ui", FontFamily::Proportional, &ui[..]), ("ui-mono", FontFamily::Monospace, &mono[..])] {
        if let Some(bytes) = list.iter().find_map(|f| std::fs::read(f).ok()) {
            fonts.font_data.insert(key.into(), FontData::from_owned(bytes));
            fonts.families.entry(family).or_default().insert(0, key.into());
        }
    }
    if let Some((bytes, collection)) = cjk {
        let faces = cjk_faces(nucleo::i18n::lang());
        for index in if collection { &faces[..] } else { &[0][..] } {
            let key = format!("cjk-{index}");
            let mut data = FontData::from_static(bytes);
            data.index = *index;
            fonts.font_data.insert(key.clone(), data);
            // Detrás de las fuentes de texto (solo se usan para lo que ellas no tienen) y
            // delante de las de símbolos, que dibujan en negrita los paréntesis y otros
            // signos de ancho completo («（デモ）»).
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                let list = fonts.families.entry(family).or_default();
                let at = list.iter().position(|name| SYMBOL_FONTS.contains(&name.as_str())).unwrap_or(list.len());
                list.insert(at, key.clone());
            }
        }
    }
    ctx.set_fonts(fonts);
}

pub fn apply(ctx: &egui::Context, p: &Palette) {
    let mut style = (*ctx.style()).clone();
    style.text_styles = [
        (TextStyle::Heading, regular(20.0)),
        (TextStyle::Body, regular(14.0)),
        (TextStyle::Button, regular(14.0)),
        (TextStyle::Small, regular(12.0)),
        (TextStyle::Monospace, mono(13.0)),
    ]
    .into();
    let s = &mut style.spacing;
    s.item_spacing = egui::vec2(8.0, 8.0);
    s.button_padding = egui::vec2(12.0, 6.0);
    s.menu_margin = Margin::same(6.0);
    s.window_margin = Margin::same(0.0);
    s.interact_size.y = 30.0;
    s.scroll.bar_width = 8.0;
    s.scroll.floating = true;
    s.combo_width = 160.0;
    s.slider_width = 220.0;
    s.icon_width = 18.0;
    s.tooltip_width = 340.0;

    let v = &mut style.visuals;
    *v = if p.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.override_text_color = Some(p.text);
    v.panel_fill = Color32::TRANSPARENT;
    v.window_fill = p.popover;
    v.window_stroke = Stroke::new(1.0, p.border_strong);
    v.window_rounding = Rounding::same(RADIUS);
    v.menu_rounding = Rounding::same(11.0);
    v.window_shadow = Shadow { offset: egui::vec2(0.0, 14.0), blur: 40.0, spread: 0.0, color: Color32::from_black_alpha(if p.dark { 120 } else { 60 }) };
    v.popup_shadow = Shadow { offset: egui::vec2(0.0, 8.0), blur: 26.0, spread: 0.0, color: Color32::from_black_alpha(if p.dark { 110 } else { 50 }) };
    v.extreme_bg_color = p.field;
    v.faint_bg_color = p.card;
    v.code_bg_color = p.field;
    v.hyperlink_color = p.accent_text;
    v.selection.bg_fill = with_alpha(p.accent, 0.45);
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.warn_fg_color = p.warn;
    v.error_fg_color = p.danger;
    v.slider_trailing_fill = true;
    v.handle_shape = egui::style::HandleShape::Circle;
    v.striped = false;
    v.indent_has_left_vline = false;

    let r = Rounding::same(8.0);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = Color32::TRANSPARENT;
    w.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    w.noninteractive.rounding = r;
    w.inactive.bg_fill = p.field;
    w.inactive.weak_bg_fill = p.field;
    w.inactive.bg_stroke = Stroke::new(1.0, p.border);
    w.inactive.fg_stroke = Stroke::new(1.0, p.text);
    w.inactive.rounding = r;
    w.inactive.expansion = 0.0;
    w.hovered.bg_fill = p.card_hover;
    w.hovered.weak_bg_fill = p.card_hover;
    w.hovered.bg_stroke = Stroke::new(1.0, p.border_strong);
    w.hovered.fg_stroke = Stroke::new(1.0, p.text);
    w.hovered.rounding = r;
    w.hovered.expansion = 0.0;
    w.active.bg_fill = p.selected;
    w.active.weak_bg_fill = p.selected;
    w.active.bg_stroke = Stroke::new(1.0, p.accent);
    w.active.fg_stroke = Stroke::new(1.0, p.text);
    w.active.rounding = r;
    w.active.expansion = 0.0;
    w.open.bg_fill = p.selected;
    w.open.weak_bg_fill = p.selected;
    w.open.bg_stroke = Stroke::new(1.0, p.border_strong);
    w.open.fg_stroke = Stroke::new(1.0, p.text);
    w.open.rounding = r;
    ctx.set_style(style);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_faces_follow_the_language() {
        assert_eq!(cjk_faces(Lang::Ja)[0], 0);
        assert_eq!(cjk_faces(Lang::Ko)[0], 1);
        for l in [Lang::Es, Lang::En, Lang::Fr, Lang::De, Lang::Zh] {
            assert_eq!(cjk_faces(l)[0], 2);
        }
        for l in Lang::ALL {
            let mut all = cjk_faces(l);
            all.sort_unstable();
            assert_eq!(all, [0, 1, 2]);
        }
    }

    /// Con una fuente CJK instalada, los nombres de los idiomas se pueden dibujar, y
    /// reinstalar las fuentes es inmediato.
    #[test]
    fn cjk_text_can_be_drawn() {
        if cjk_font().is_none() {
            return;
        }
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            for font in [regular(14.0), mono(13.0)] {
                for l in Lang::ALL {
                    for c in l.native_name().chars() {
                        assert!(ctx.fonts(|f| f.has_glyph(&font, c)), "falta «{c}» de {}", l.native_name());
                    }
                }
            }
        });
        // Reinstalar (al cambiar de idioma) no vuelve a leer el archivo.
        let again = std::time::Instant::now();
        install_fonts(&ctx);
        assert!(again.elapsed() < std::time::Duration::from_millis(200));
    }
}
