//! Vista «Sectores»: visor hexadecimal del disco o de la partición, sector a sector.
//! Solo lee; nunca escribe.

use crate::app::App;
use crate::icons::Icon;
use crate::jobs::{self, lock};
use crate::theme;
use crate::widgets::{self as w};
use egui::{vec2, Align2, Sense, Ui};
use nucleo::runner::OpenMode;
use nucleo::{t, tr};
use std::fs::File;
use std::sync::{Arc, Mutex};

type Opening = Arc<Mutex<Option<Result<File, String>>>>;
type Reading = Arc<Mutex<Option<Result<Vec<u8>, String>>>>;

#[derive(Default)]
pub struct SectorView {
    /// Dispositivo abierto y su ruta.
    dev: Option<(String, Arc<File>)>,
    opening: Option<(String, Opening)>,
    /// Lectura en curso: (ruta, sector) y dónde deja el resultado.
    reading: Option<((String, u64), Reading)>,
    /// Ruta a la que se refiere el número de sector.
    shown: String,
    sector: u64,
    loaded: Option<(String, u64)>,
    data: Vec<u8>,
    error: Option<String>,
    goto: String,
}

impl SectorView {
    /// Cierra el dispositivo y olvida cualquier apertura o lectura pendiente. Una
    /// partición abierta, aunque sea solo para leer, impide al sistema quitarla o
    /// moverla cuando se vuelve a leer la tabla de particiones.
    pub fn release(&mut self) {
        // Si la apertura sigue en curso, el archivo se cierra cuando su hilo termine:
        // aquí ya nadie lo va a recoger.
        self.opening = None;
        self.reading = None;
        self.dev = None;
        self.loaded = None;
        self.data.clear();
    }

    pub fn holds_device(&self) -> bool {
        self.dev.is_some() || self.opening.is_some()
    }
}

pub fn show(app: &mut App, ui: &mut Ui) {
    let p = app.p;
    let Some(disk) = app.disk().cloned() else { return };
    let (path, size, name) = match app.part() {
        Some((_, part)) => (part.path.clone(), part.size, part.display_name()),
        None => (disk.path.clone(), disk.size, disk.display_name()),
    };
    let sector_size = disk.sector.max(512);
    let total = (size / sector_size).max(1);

    // ¿Ha terminado la apertura en segundo plano?
    if let Some((opath, slot)) = app.sectors.opening.clone() {
        if let Some(res) = lock(&slot).take() {
            app.sectors.opening = None;
            match res {
                Ok(f) => {
                    app.sectors.dev = Some((opath, Arc::new(f)));
                    app.sectors.reading = None;
                    app.sectors.loaded = None;
                    app.sectors.error = None;
                }
                Err(e) => app.sectors.error = Some(e),
            }
        }
    }
    // Al cambiar de elemento se cierra el dispositivo anterior.
    if app.sectors.dev.as_ref().is_some_and(|d| d.0 != path) {
        app.sectors.dev = None;
        app.sectors.reading = None;
        app.sectors.loaded = None;
        app.sectors.data.clear();
    }
    if app.sectors.shown != path {
        app.sectors.shown = path.clone();
        app.sectors.sector = 0;
    }

    egui::Frame::none().inner_margin(egui::Margin { left: 22.0, right: 22.0, top: 8.0, bottom: 18.0 }).show(ui, |ui| {
        if app.sectors.dev.is_none() {
            ui.add_space((ui.available_height() * 0.18).max(20.0));
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                w::badge(ui, Icon::Sectors, p.accent, 60.0);
                ui.add_space(4.0);
                w::strong(ui, t("Visor de sectores"), 18.0, p.text);
                w::label(ui, &tr!("Muestra el contenido en bruto de «{name}», byte a byte. Solo lectura.", name = name), 13.0, p.weak);
                if let Some(e) = &app.sectors.error {
                    w::label(ui, e, 13.0, p.warn);
                }
                ui.add_space(6.0);
                if app.sectors.opening.is_some() {
                    ui.add(egui::Spinner::new().size(22.0).color(p.accent));
                    w::label(ui, t("Esperando autorización…"), 12.5, p.weak);
                } else if disk.demo {
                    w::label(ui, t("No disponible en un disco de demostración."), 12.5, p.faint);
                } else if w::button(ui, &p, t("Leer sectores"), w::Kind::Primary, !app.busy()).clicked() {
                    let slot: Opening = Arc::new(Mutex::new(None));
                    let (s2, helper, path2, ctx) = (slot.clone(), app.helper.clone(), path.clone(), ui.ctx().clone());
                    std::thread::spawn(move || {
                        let res = jobs::with_helper(&helper, |r| r.open(&path2, OpenMode::READ));
                        *lock(&s2) = Some(res);
                        ctx.request_repaint();
                    });
                    app.sectors.opening = Some((path.clone(), slot));
                    app.sectors.error = None;
                }
            });
            return;
        }

        let s = &mut app.sectors;
        s.sector = s.sector.min(total - 1);
        let want = (path.clone(), s.sector);
        // ¿Ha terminado la lectura en segundo plano?
        if let Some((key, slot)) = s.reading.clone() {
            let finished = lock(&slot).take();
            if let Some(res) = finished {
                s.reading = None;
                // Si el usuario ya se ha movido a otro sector, el resultado se descarta.
                if key == want {
                    match res {
                        Ok(d) => {
                            s.data = d;
                            s.error = None;
                        }
                        Err(e) => {
                            s.data.clear();
                            s.error = Some(e);
                        }
                    }
                    s.loaded = Some(key);
                }
            }
        }
        // La lectura va en otro hilo: en un disco dañado puede tardar mucho y la ventana
        // no debe quedarse congelada. Solo una a la vez, para no acumular hilos colgados.
        if s.loaded.as_ref() != Some(&want) && s.reading.is_none() {
            if let Some((_, f)) = &s.dev {
                let slot: Reading = Arc::new(Mutex::new(None));
                let (f, slot2, ctx) = (f.clone(), slot.clone(), ui.ctx().clone());
                let (offset, len) = (s.sector * sector_size, sector_size as usize);
                std::thread::spawn(move || {
                    let res = nucleo::tools::read_at(&f, offset, len);
                    // El dispositivo se suelta antes de avisar: si mientras tanto se ha
                    // cerrado el visor, esta era la última copia abierta.
                    drop(f);
                    *lock(&slot2) = Some(res);
                    ctx.request_repaint();
                });
                s.reading = Some((want.clone(), slot));
            }
        }

        // Navegación.
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let step = |ui: &mut Ui, icon: Icon, tip: &str| w::icon_button(ui, &p, icon, 30.0, tip).clicked();
            if step(ui, Icon::Home, t("Primer sector")) {
                s.sector = 0;
            }
            if step(ui, Icon::Up, t("Sector anterior (Re Pág)")) {
                s.sector = s.sector.saturating_sub(1);
            }
            if step(ui, Icon::Down, t("Sector siguiente (Av Pág)")) {
                s.sector = (s.sector + 1).min(total - 1);
            }
            if step(ui, Icon::End, t("Último sector")) {
                s.sector = total - 1;
            }
            ui.add_space(6.0);
            w::strong(ui, &tr!("Sector {number}", number = s.sector), 14.0, p.text);
            w::label(ui, &tr!("de {total} · {size} bytes · desplazamiento {offset}", total = total, size = sector_size, offset = nucleo::fmt_size(s.sector * sector_size)), 12.5, p.weak);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let go = w::button(ui, &p, t("Ir"), w::Kind::Plain, true).clicked();
                let r = w::text_field(ui, &mut s.goto, t("Nº de sector"), 130.0);
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if go || enter {
                    let typed = s.goto.trim().replace(['.', ' '], "");
                    let parsed = if let Some(h) = typed.strip_prefix("0x") { u64::from_str_radix(h, 16).ok() } else { typed.parse::<u64>().ok() };
                    match parsed {
                        Some(n) if n < total => s.sector = n,
                        Some(_) => s.error = Some(tr!("El último sector es el {number}.", number = total - 1)),
                        None => s.error = Some(tr!("Escribe un número de sector (decimal, o hexadecimal con 0x).")),
                    }
                }
            });
        });
        if !ui.ctx().wants_keyboard_input() {
            if ui.input(|i| i.key_pressed(egui::Key::PageDown)) {
                s.sector = (s.sector + 1).min(total - 1);
            }
            if ui.input(|i| i.key_pressed(egui::Key::PageUp)) {
                s.sector = s.sector.saturating_sub(1);
            }
        }
        ui.add_space(4.0);
        if let Some(e) = &s.error {
            w::banner(ui, &p, Icon::Warning, p.warn, e);
        }

        // Tras la navegación de este fotograma puede haber cambiado el sector pedido.
        let pending = s.loaded.as_ref() != Some(&(path.clone(), s.sector));
        if pending && s.reading.is_none() {
            ui.ctx().request_repaint();
        }

        // Volcado: desplazamiento, 16 bytes en hexadecimal y su texto.
        w::card(ui, &p, |ui| {
            if pending {
                // No se enseñan los bytes del sector anterior bajo el número nuevo.
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(16.0).color(p.accent));
                    w::label(ui, t("Leyendo…"), 12.5, p.weak);
                });
                return;
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let font = theme::mono(13.0);
                let cw = ui.painter().layout_no_wrap("0".into(), font.clone(), p.text).size().x;
                let rows = s.data.len().div_ceil(16);
                let row_h = 20.0;
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), rows as f32 * row_h + 4.0), Sense::hover());
                let painter = ui.painter().with_clip_rect(rect);
                let base = s.sector * sector_size;
                for row in 0..rows {
                    let y = rect.top() + row as f32 * row_h + row_h / 2.0;
                    if !ui.is_rect_visible(egui::Rect::from_min_size(egui::pos2(rect.left(), y - row_h / 2.0), vec2(rect.width(), row_h))) {
                        continue;
                    }
                    let chunk = &s.data[row * 16..(row * 16 + 16).min(s.data.len())];
                    painter.text(egui::pos2(rect.left(), y), Align2::LEFT_CENTER, format!("{:010X}", base + row as u64 * 16), font.clone(), p.faint);
                    let hx = rect.left() + cw * 12.5;
                    for (i, b) in chunk.iter().enumerate() {
                        let x = hx + (i as f32 * 3.0 + if i >= 8 { 1.5 } else { 0.0 }) * cw;
                        let color = if *b == 0 { p.faint } else { p.text };
                        painter.text(egui::pos2(x, y), Align2::LEFT_CENTER, format!("{b:02X}"), font.clone(), color);
                    }
                    let ax = hx + (16.0 * 3.0 + 3.5) * cw;
                    let text: String = chunk.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '·' }).collect();
                    painter.text(egui::pos2(ax, y), Align2::LEFT_CENTER, text, font.clone(), p.accent_text);
                }
            });
        });
    });
}
