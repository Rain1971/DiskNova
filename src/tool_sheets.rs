//! Hojas de las herramientas de diagnóstico: estado de salud, prueba de velocidad,
//! exploración de la superficie y recuperación de archivos borrados. Todas son de solo
//! lectura sobre el disco analizado.

use crate::app::{Act, App};
use crate::icons::Icon;
use crate::jobs::{self, lock};
use crate::sheets::{head, Outcome};
use crate::theme::{self, Palette};
use crate::widgets::{self as w, Kind};
use egui::{vec2, Align, Color32, Context, Layout, Rounding, Sense, Ui};
use nucleo::fmt_size;
use nucleo::i18n::fmt_decimal;
use nucleo::model::Disk;
use nucleo::runner::OpenMode;
use nucleo::tools::{self, CarveState, Smart, SpeedState, SurfaceState};
use nucleo::{t, tr, trn};
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type Slot<T> = Arc<Mutex<Option<T>>>;

pub enum ToolSheet {
    Smart { name: String, slot: Slot<Result<Smart, String>>, data: Option<Result<Smart, String>> },
    Speed { name: String, state: Arc<Mutex<SpeedState>>, stop: Arc<AtomicBool> },
    Surface { name: String, sector: u64, state: Arc<Mutex<SurfaceState>>, stop: Arc<AtomicBool> },
    Recover(Box<Recover>),
}

pub struct Recover {
    name: String,
    /// Disco que se analiza, tal como era al abrir la hoja: la carpeta de destino se
    /// comprueba contra él, no contra lo que esté seleccionado después.
    disk: Disk,
    path: String,
    size: u64,
    kinds: Vec<bool>,
    state: Option<Arc<Mutex<CarveState>>>,
    stop: Arc<AtomicBool>,
    dev: Slot<Arc<File>>,
    /// Guardado en curso: avance y resultado.
    saving: Option<Arc<Mutex<SaveState>>>,
    error: Option<String>,
}

type SaveResult = Result<(usize, Vec<String>, PathBuf), String>;

#[derive(Default)]
struct SaveState {
    done: usize,
    total: usize,
    result: Option<SaveResult>,
}

/// Dispositivo sobre el que trabajan las herramientas: la partición elegida o el disco.
fn target(app: &App) -> Option<(String, u64, String, u64)> {
    let d = app.disk()?;
    Some(match app.part() {
        Some((_, p)) => (p.path.clone(), p.size, p.display_name(), d.sector),
        None => (d.path.clone(), d.size, d.display_name(), d.sector),
    })
}

impl ToolSheet {
    pub fn open(app: &mut App, ctx: &Context, act: &Act) -> Option<ToolSheet> {
        let disk = app.disk()?.clone();
        let (path, size, name, sector) = target(app)?;
        let helper = app.helper.clone();
        let ctx2 = ctx.clone();
        match act {
            Act::Smart => {
                let slot: Slot<Result<Smart, String>> = Arc::new(Mutex::new(None));
                let s2 = slot.clone();
                let dev = disk.path.clone();
                if !app.tools.has("smartctl") {
                    *lock(&slot) = Some(Err(tr!("Para leer el estado de salud hace falta el programa «smartctl». {hint}", hint = nucleo::sys::Tools::install_hint("smartctl"))));
                } else {
                    std::thread::spawn(move || {
                        let res = jobs::with_helper(&helper, |r| r.run("smartctl", &["-j".into(), "-a".into(), dev.clone()], None, &mut |_| {})).map(|out| tools::parse_smart(&out.stdout));
                        *lock(&s2) = Some(res);
                        ctx2.request_repaint();
                    });
                }
                Some(ToolSheet::Smart { name: disk.display_name(), slot, data: None })
            }
            Act::Speed => {
                let state = Arc::new(Mutex::new(SpeedState { phase: t("Esperando autorización…").into(), ..Default::default() }));
                let stop = Arc::new(AtomicBool::new(false));
                let (st, sp) = (state.clone(), stop.clone());
                std::thread::spawn(move || {
                    match jobs::with_helper(&helper, |r| r.open(&path, OpenMode::READ_DIRECT)) {
                        Ok(f) => {
                            let _ = tools::speed_test(f, size, st, sp).join();
                        }
                        Err(e) => {
                            let mut s = lock(&st);
                            s.error = Some(e);
                            s.done = true;
                        }
                    }
                    ctx2.request_repaint();
                });
                Some(ToolSheet::Speed { name, state, stop })
            }
            Act::Surface => {
                let state = Arc::new(Mutex::new(SurfaceState { total: size, ..Default::default() }));
                let stop = Arc::new(AtomicBool::new(false));
                let (st, sp) = (state.clone(), stop.clone());
                std::thread::spawn(move || {
                    match jobs::with_helper(&helper, |r| r.open(&path, OpenMode::READ_DIRECT)) {
                        Ok(f) => {
                            let _ = tools::surface_scan(f, size, sector, st, sp).join();
                        }
                        Err(e) => {
                            let mut s = lock(&st);
                            s.error = Some(e);
                            s.done = true;
                        }
                    }
                    ctx2.request_repaint();
                });
                Some(ToolSheet::Surface { name, sector, state, stop })
            }
            Act::Recover => Some(ToolSheet::Recover(Box::new(Recover {
                name,
                disk,
                path,
                size,
                kinds: tools::KINDS.iter().enumerate().map(|(i, _)| i < 7).collect(),
                state: None,
                stop: Arc::new(AtomicBool::new(false)),
                dev: Arc::new(Mutex::new(None)),
                saving: None,
                error: None,
            }))),
            _ => None,
        }
    }

    pub fn width(&self) -> f32 {
        match self {
            ToolSheet::Smart { .. } => 540.0,
            ToolSheet::Speed { .. } => 470.0,
            ToolSheet::Surface { .. } => 620.0,
            ToolSheet::Recover(_) => 620.0,
        }
    }

    pub fn running(&self) -> bool {
        match self {
            // Leer el estado de salud no deja nada a medias: se puede abandonar aunque
            // el disco tarde en responder.
            ToolSheet::Smart { .. } => false,
            ToolSheet::Speed { state, .. } => !lock(state).done,
            ToolSheet::Surface { state, .. } => !lock(state).done,
            ToolSheet::Recover(r) => r.state.as_ref().is_some_and(|s| !lock(s).done) || r.saving.as_ref().is_some_and(|s| lock(s).result.is_none()),
        }
    }

    /// La hoja ya trabaja por su cuenta sobre el dispositivo que abrió y no depende del
    /// disco seleccionado. Salud, velocidad y superficie arrancan al abrirse.
    pub fn started(&self) -> bool {
        !matches!(self, ToolSheet::Recover(r) if r.state.is_none())
    }

    /// Se están guardando archivos recuperados.
    pub fn saving(&self) -> bool {
        matches!(self, ToolSheet::Recover(r) if r.saving.as_ref().is_some_and(|s| lock(s).result.is_none()))
    }

    pub fn show(&mut self, app: &mut App, ui: &mut Ui) -> Outcome {
        let p = app.p;
        match self {
            ToolSheet::Smart { name, slot, data } => {
                if data.is_none() {
                    *data = lock(slot).take();
                }
                smart(ui, &p, name, data.as_ref())
            }
            ToolSheet::Speed { name, state, stop } => speed(ui, &p, name, state, stop),
            ToolSheet::Surface { name, sector, state, stop } => surface(ui, &p, name, *sector, state, stop),
            ToolSheet::Recover(r) => r.show(app, ui),
        }
    }
}

fn close_row(ui: &mut Ui, p: &Palette, running: bool, stop: &AtomicBool) -> Outcome {
    let mut out = Outcome::Keep;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if running {
            let stopping = stop.load(Ordering::Relaxed);
            if w::button(ui, p, if stopping { t("Deteniendo…") } else { t("Detener") }, Kind::Plain, !stopping).clicked() {
                stop.store(true, Ordering::Relaxed);
            }
        } else if w::button(ui, p, t("Cerrar"), Kind::Primary, true).clicked() {
            out = Outcome::Close;
        }
    });
    out
}

fn tile(ui: &mut Ui, p: &Palette, title: &str, value: &str, color: Color32) {
    // Un marco no conoce su tamaño al colocarse y no salta de línea dentro de
    // `horizontal_wrapped`: se mide antes el contenido y se reserva el hueco exacto.
    let title_w = ui.painter().layout_no_wrap(title.to_owned(), theme::regular(11.5), p.weak).size().x;
    let value_w = ui.painter().layout_no_wrap(value.to_owned(), theme::regular(17.0), color).size().x + 1.0;
    let inner = title_w.max(value_w).max(118.0);
    ui.allocate_ui(vec2(inner + 28.0, 62.0), |ui| {
        egui::Frame::none().fill(p.card).stroke(egui::Stroke::new(1.0, p.border)).rounding(Rounding::same(10.0)).inner_margin(egui::Margin::symmetric(14.0, 10.0)).show(ui, |ui| {
            ui.set_min_width(inner);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                w::label(ui, title, 11.5, p.weak);
                w::strong(ui, value, 17.0, color);
            });
        });
    });
}

fn smart(ui: &mut Ui, p: &Palette, name: &str, data: Option<&Result<Smart, String>>) -> Outcome {
    let never = AtomicBool::new(false);
    match data {
        None => {
            head(ui, p, Icon::Health, p.accent, &tr!("Estado de salud de «{name}»", name = name), t("Leyendo el autodiagnóstico del disco…"));
            ui.add(egui::Spinner::new().size(22.0).color(p.accent));
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(150));
            // Un disco dormido o un adaptador USB que no responde puede tardar mucho.
            let mut out = Outcome::Keep;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if w::button(ui, p, t("Cancelar"), Kind::Plain, true).clicked() {
                    out = Outcome::Close;
                }
            });
            out
        }
        Some(Err(e)) => {
            head(ui, p, Icon::Warning, p.warn, t("No se ha podido leer el estado de salud"), e);
            close_row(ui, p, false, &never)
        }
        Some(Ok(s)) if !s.available => {
            head(ui, p, Icon::Info, p.accent, &tr!("«{name}» no informa de su estado", name = name), &s.message);
            close_row(ui, p, false, &never)
        }
        Some(Ok(s)) => {
            let (icon, color, title) = match s.healthy {
                Some(true) => (Icon::Check, p.ok, tr!("Buen estado: «{name}»", name = name)),
                Some(false) => (Icon::Warning, p.danger, tr!("El disco avisa de un fallo: «{name}»", name = name)),
                None => (Icon::Info, p.accent, tr!("Estado de salud: «{name}»", name = name)),
            };
            head(ui, p, icon, color, &title, &s.message);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                if let Some(temp) = s.temperature {
                    tile(ui, p, t("Temperatura"), &format!("{temp} °C"), if temp >= 70 { p.danger } else if temp >= 55 { p.warn } else { p.text });
                }
                if let Some(h) = s.power_on_hours {
                    tile(ui, p, t("Encendido"), &if h >= 48 { trn!(h / 24, "{n} día", "{n} días") } else { format!("{h} h") }, p.text);
                }
                if let Some(c) = s.power_cycles {
                    tile(ui, p, t("Arranques"), &c.to_string(), p.text);
                }
                if let Some(x) = s.wear_percent {
                    tile(ui, p, t("Desgaste"), &format!("{x} %"), if x >= 90 { p.danger } else if x >= 70 { p.warn } else { p.text });
                }
                if let Some(b) = s.written_bytes {
                    tile(ui, p, t("Escrito"), &fmt_size(b), p.text);
                }
                if let Some(b) = s.read_bytes {
                    tile(ui, p, t("Leído"), &fmt_size(b), p.text);
                }
                if let Some(n) = s.reallocated {
                    tile(ui, p, t("Sectores reasignados"), &n.to_string(), if n > 0 { p.warn } else { p.text });
                }
                if let Some(n) = s.pending {
                    tile(ui, p, t("Sectores pendientes"), &n.to_string(), if n > 0 { p.warn } else { p.text });
                }
            });
            if !s.attributes.is_empty() {
                egui::CollapsingHeader::new(egui::RichText::new(t("Todos los atributos")).size(13.0).color(p.weak)).show(ui, |ui| {
                    egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for (k, v) in &s.attributes {
                            w::info_row(ui, p, k, v);
                        }
                    });
                });
            }
            close_row(ui, p, false, &never)
        }
    }
}

fn speed(ui: &mut Ui, p: &Palette, name: &str, state: &Arc<Mutex<SpeedState>>, stop: &Arc<AtomicBool>) -> Outcome {
    let st = lock(state).clone();
    if !st.done {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
    }
    if let Some(e) = &st.error {
        head(ui, p, Icon::Warning, p.warn, t("No se ha podido medir la velocidad"), e);
        return close_row(ui, p, false, stop);
    }
    head(ui, p, Icon::Gauge, p.accent, &tr!("Velocidad de lectura de «{name}»", name = name), if st.done { t("Prueba terminada. Solo se ha leído: no se ha escrito nada en el disco.") } else { &st.phase });
    if !st.done {
        w::bar(ui, p, st.progress, p.accent, 10.0);
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
        let v = |x: Option<f64>, unit: &str| x.map(|v| format!("{} {unit}", fmt_decimal(v, if v >= 100.0 { 0 } else { 1 }))).unwrap_or_else(|| "—".into());
        tile(ui, p, t("Secuencial (1 MB)"), &v(st.seq_mbs, "MB/s"), p.text);
        tile(ui, p, t("Aleatoria (4 KB)"), &v(st.rnd_mbs, "MB/s"), p.text);
        tile(ui, p, t("Operaciones"), &st.rnd_iops.map(|x| format!("{} IOPS", fmt_decimal(x, 0))).unwrap_or_else(|| "—".into()), p.text);
    });
    if st.done && st.cached {
        w::banner(ui, p, Icon::Info, p.accent, t("No se ha podido evitar la caché del sistema: las cifras pueden salir más altas que las reales."));
    }
    close_row(ui, p, !st.done, stop)
}

fn level_color(p: &Palette, level: u8) -> Color32 {
    match level {
        0 => Color32::from_rgb(70, 200, 120),
        1 => Color32::from_rgb(120, 205, 110),
        2 => Color32::from_rgb(200, 205, 90),
        3 => Color32::from_rgb(245, 170, 70),
        4 => Color32::from_rgb(240, 120, 70),
        5 => p.danger,
        _ => theme::with_alpha(p.text, 0.07),
    }
}

fn surface(ui: &mut Ui, p: &Palette, name: &str, sector: u64, state: &Arc<Mutex<SurfaceState>>, stop: &Arc<AtomicBool>) -> Outcome {
    let st = lock(state).clone();
    if !st.done {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
    }
    if let (Some(e), true) = (&st.error, st.scanned == 0) {
        head(ui, p, Icon::Warning, p.warn, t("No se ha podido explorar la superficie"), e);
        return close_row(ui, p, false, stop);
    }
    let frac = if st.total > 0 { st.scanned as f32 / st.total as f32 } else { 0.0 };
    let summary = if !st.done {
        tr!("Leyendo todo el disco para localizar zonas lentas o ilegibles. {done} de {total} · {speed} MB/s", done = fmt_size(st.scanned), total = fmt_size(st.total), speed = fmt_decimal(st.mbs, 0))
    } else if st.bad_total > 0 {
        trn!(
            st.bad_total,
            "Se ha encontrado {n} sector ilegible. Conviene copiar los datos a otro disco cuanto antes.",
            "Se han encontrado {n} sectores ilegibles. Conviene copiar los datos a otro disco cuanto antes."
        )
    } else if st.scanned < st.total {
        tr!("Exploración detenida al {percent} %. En la parte leída no hay sectores ilegibles.", percent = fmt_decimal(f64::from(frac * 100.0), 0))
    } else {
        tr!("No se ha encontrado ningún sector ilegible.")
    };
    let (icon, color) = if st.bad_total > 0 {
        (Icon::Warning, p.danger)
    } else if st.done && st.scanned >= st.total {
        (Icon::Check, p.ok)
    } else {
        (Icon::Surface, p.accent)
    };
    head(ui, p, icon, color, &tr!("Superficie de «{name}»", name = name), &summary);
    if !st.done {
        w::bar(ui, p, frac, p.accent, 8.0);
    }
    if let Some(e) = &st.error {
        w::banner(ui, p, Icon::Warning, p.warn, e);
    }
    // Mapa: cada celda es un tramo del disco, coloreada por su peor tiempo de respuesta.
    let n = st.blocks.len().max(1);
    let width = ui.available_width();
    let cols = ((width / 9.0).floor() as usize).max(8);
    let rows = n.div_ceil(cols).clamp(1, 26);
    let cell = width / cols as f32;
    let (rect, _) = ui.allocate_exact_size(vec2(width, rows as f32 * cell), Sense::hover());
    let per_cell = n.div_ceil(cols * rows).max(1);
    for r in 0..rows {
        for c in 0..cols {
            let i = (r * cols + c) * per_cell;
            if i >= st.blocks.len() {
                break;
            }
            let chunk = &st.blocks[i..(i + per_cell).min(st.blocks.len())];
            let worst = chunk.iter().copied().filter(|&l| l != tools::UNSCANNED).max().unwrap_or(tools::UNSCANNED);
            let cr = egui::Rect::from_min_size(rect.min + vec2(c as f32 * cell, r as f32 * cell), vec2(cell - 1.5, cell - 1.5));
            ui.painter().rect_filled(cr, Rounding::same(2.0), level_color(p, worst));
        }
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 4.0);
        for (i, (name, _)) in tools::LEVELS.iter().enumerate() {
            w::legend_item(ui, p, level_color(p, i as u8), true, t(name), "", 11.5);
        }
        if st.slow > 0 {
            w::label(ui, &trn!(st.slow, "· {n} bloque lento", "· {n} bloques lentos"), 11.5, p.warn);
        }
    });
    if !st.bad.is_empty() {
        let list: Vec<String> = st.bad.iter().take(12).map(|s| s.to_string()).collect();
        let extra = (st.bad_total as usize).saturating_sub(list.len());
        let text = if extra > 0 {
            tr!("Sectores ilegibles (de {size} bytes): {list} y {extra} más", size = sector, list = list.join(", "), extra = extra)
        } else {
            tr!("Sectores ilegibles (de {size} bytes): {list}", size = sector, list = list.join(", "))
        };
        w::wrapped(ui, &text, 12.0, p.weak);
    }
    close_row(ui, p, !st.done, stop)
}

impl Recover {
    fn show(&mut self, app: &mut App, ui: &mut Ui) -> Outcome {
        let p = app.p;
        // Guardando los archivos elegidos.
        if let Some(sv) = self.saving.clone() {
            let (done, total, result) = {
                let s = lock(&sv);
                (s.done, s.total, s.result.clone())
            };
            return match result {
                None => {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(150));
                    head(ui, &p, Icon::Recover, p.accent, t("Guardando los archivos recuperados"), &tr!("{done} de {total}", done = done, total = total));
                    w::bar(ui, &p, if total > 0 { done as f32 / total as f32 } else { 0.0 }, p.accent, 10.0);
                    close_row(ui, &p, true, &self.stop)
                }
                Some(res) => {
                    let dest = match &res {
                        Ok((saved, issues, dest)) => {
                            head(ui, &p, Icon::Check, p.ok, &trn!(*saved, "{n} archivo guardado", "{n} archivos guardados"), &tr!("Están en {path}.", path = dest.display()));
                            if !issues.is_empty() {
                                crate::sheets::log_box(ui, &p, issues);
                            }
                            Some(dest.clone())
                        }
                        Err(e) => {
                            head(ui, &p, Icon::Warning, p.warn, t("No se han podido guardar los archivos"), e);
                            None
                        }
                    };
                    let mut out = Outcome::Keep;
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if w::button(ui, &p, t("Cerrar"), Kind::Primary, true).clicked() {
                            out = Outcome::Close;
                        }
                        if let Some(d) = &dest {
                            if w::button(ui, &p, t("Abrir carpeta"), Kind::Plain, true).clicked() {
                                let _ = nucleo::sys::open_folder(&d.to_string_lossy());
                            }
                        }
                        if w::button(ui, &p, t("Volver a la lista"), Kind::Plain, true).clicked() {
                            self.saving = None;
                        }
                    });
                    out
                }
            };
        }

        let Some(state) = self.state.clone() else {
            // Elección de tipos.
            head(ui, &p, Icon::Recover, p.accent, &tr!("Recuperar archivos de «{name}»", name = self.name), t("Busca en todo el volumen archivos borrados reconociéndolos por su contenido. No se recuperan los nombres ni las carpetas originales, y un archivo que estuviera fragmentado puede salir incompleto."));
            w::label(ui, t("Tipos que buscar"), 12.5, p.weak);
            ui.columns(2, |cols| {
                for (i, (_, name)) in tools::KINDS.iter().enumerate() {
                    let ui = &mut cols[i % 2];
                    ui.spacing_mut().item_spacing.y = 4.0;
                    // La casilla lleva el nombre sin el paréntesis aclaratorio (que en
                    // chino y japonés puede ser de ancho completo); la ayuda, entero.
                    let full = t(name);
                    let short = full.split(" (").next().and_then(|s| s.split('（').next()).unwrap_or(full);
                    ui.checkbox(&mut self.kinds[i], egui::RichText::new(short).size(13.0)).on_hover_text(full);
                }
            });
            if let Some(e) = &self.error {
                w::banner(ui, &p, Icon::Warning, p.warn, e);
            }
            let any = self.kinds.iter().any(|k| *k);
            let (cancel, accept) = crate::sheets::buttons(ui, &p, t("Buscar"), Kind::Primary, any);
            if cancel {
                return Outcome::Close;
            }
            if accept {
                self.start(app, ui.ctx());
            }
            return Outcome::Keep;
        };

        let (scanned, total, done, error, read_errors, status, count) = {
            let s = lock(&state);
            (s.scanned, s.total, s.done, s.error.clone(), s.read_errors, s.status.clone(), s.found.len())
        };
        if !done {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            let line = trn!(count, "{done} de {total} · {n} archivo encontrado", "{done} de {total} · {n} archivos encontrados", done = fmt_size(scanned), total = fmt_size(total));
            head(ui, &p, Icon::Search, p.accent, &tr!("Buscando en «{name}»", name = self.name), if status.is_empty() { &line } else { &status });
            w::bar(ui, &p, if total > 0 { scanned as f32 / total as f32 } else { 0.0 }, p.accent, 10.0);
            if !status.is_empty() {
                w::label(ui, &line, 12.5, p.weak);
            }
            return close_row(ui, &p, true, &self.stop);
        }
        if let (Some(e), 0) = (&error, count) {
            head(ui, &p, Icon::Warning, p.warn, t("No se ha podido buscar"), e);
            return close_row(ui, &p, false, &self.stop);
        }
        let (selected, sel_bytes) = {
            let s = lock(&state);
            (s.found.iter().filter(|f| f.selected).count(), s.found.iter().filter(|f| f.selected).map(|f| f.size).sum::<u64>())
        };
        let found = if status.is_empty() { trn!(count, "{n} archivo encontrado.", "{n} archivos encontrados.") } else { status };
        let text = if read_errors > 0 {
            trn!(read_errors, "{text} {n} bloque no se ha podido leer.", "{text} {n} bloques no se han podido leer.", text = found)
        } else {
            found
        };
        head(ui, &p, Icon::Recover, if count > 0 { p.ok } else { p.accent }, &trn!(count, "{n} archivo recuperable", "{n} archivos recuperables"), &text);
        if let Some(e) = &self.error {
            w::banner(ui, &p, Icon::Warning, p.warn, e);
        }
        if count > 0 {
            // Resumen por tipo, con casilla para elegir el tipo entero.
            let mut groups: Vec<(&'static str, usize, u64, usize)> = Vec::new();
            for f in lock(&state).found.iter() {
                match groups.iter_mut().find(|g| g.0 == f.kind) {
                    Some(g) => {
                        g.1 += 1;
                        g.2 += f.size;
                        g.3 += f.selected as usize;
                    }
                    None => groups.push((f.kind, 1, f.size, f.selected as usize)),
                }
            }
            groups.sort_by(|a, b| b.2.cmp(&a.2));
            let mut toggles: Vec<(&'static str, bool)> = Vec::new();
            egui::Frame::none().fill(p.field).stroke(egui::Stroke::new(1.0, p.border)).rounding(Rounding::same(10.0)).inner_margin(egui::Margin::same(10.0)).show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(250.0).auto_shrink([false, true]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for (kind, n, bytes, sel) in &groups {
                        ui.horizontal(|ui| {
                            let mut on = *sel > 0;
                            if ui.checkbox(&mut on, "").changed() {
                                toggles.push((kind, on));
                            }
                            w::label(ui, &format!("{} (.{kind})", tools::kind_name(kind)), 13.0, p.text);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                w::label(ui, &trn!(*n, "{n} archivo · {size}", "{n} archivos · {size}", size = fmt_size(*bytes)), 12.5, p.weak);
                            });
                        });
                    }
                });
            });
            for (kind, on) in toggles {
                for f in lock(&state).found.iter_mut().filter(|f| f.kind == kind) {
                    f.selected = on;
                }
            }
            w::label(ui, &trn!(selected, "Seleccionados: {n} archivo · {size}", "Seleccionados: {n} archivos · {size}", size = fmt_size(sel_bytes)), 12.5, p.weak);
        }
        let mut out = Outcome::Keep;
        let mut save = false;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if count > 0 && w::button(ui, &p, t("Guardar en…"), Kind::Primary, selected > 0).clicked() {
                save = true;
            }
            if w::button(ui, &p, t("Cerrar"), Kind::Plain, true).clicked() {
                out = Outcome::Close;
            }
        });
        if save {
            self.save(ui.ctx(), &state);
        }
        out
    }

    fn start(&mut self, app: &App, ctx: &Context) {
        let kinds: Vec<&'static str> = tools::KINDS.iter().zip(&self.kinds).filter(|(_, on)| **on).map(|(k, _)| k.0).collect();
        let state = Arc::new(Mutex::new(CarveState { total: self.size, status: t("Esperando autorización…").into(), ..Default::default() }));
        self.stop = Arc::new(AtomicBool::new(false));
        let (st, sp, helper, path, size, slot, ctx2) = (state.clone(), self.stop.clone(), app.helper.clone(), self.path.clone(), self.size, self.dev.clone(), ctx.clone());
        std::thread::spawn(move || {
            // Dos descriptores: uno para buscar y otro, compartido, para guardar después.
            let opened = jobs::with_helper(&helper, |r| Ok((r.open(&path, OpenMode::READ_DIRECT)?, r.open(&path, OpenMode::READ)?)));
            match opened {
                Ok((scan, keep)) => {
                    *lock(&slot) = Some(Arc::new(keep));
                    lock(&st).status.clear();
                    let _ = tools::carve_scan(scan, size, kinds, st, sp).join();
                }
                Err(e) => {
                    let mut s = lock(&st);
                    s.error = Some(e);
                    s.done = true;
                }
            }
            ctx2.request_repaint();
        });
        self.state = Some(state);
        self.error = None;
    }

    fn save(&mut self, ctx: &Context, state: &Arc<Mutex<CarveState>>) {
        let Some(dest) = rfd::FileDialog::new().set_title(t("Carpeta donde guardar los archivos recuperados")).pick_folder() else { return };
        if let Err(e) = tools::check_recover_dest(&self.disk, &dest) {
            self.error = Some(e);
            return;
        }
        let Some(dev) = lock(&self.dev).clone() else {
            self.error = Some(tr!("El disco ya no está abierto. Repite la búsqueda."));
            return;
        };
        self.error = None;
        let items: Vec<tools::Found> = lock(state).found.iter().filter(|f| f.selected).cloned().collect();
        let sv = Arc::new(Mutex::new(SaveState { done: 0, total: items.len(), result: None }));
        self.stop = Arc::new(AtomicBool::new(false));
        let (sv2, stop, ctx2) = (sv.clone(), self.stop.clone(), ctx.clone());
        std::thread::spawn(move || {
            let sv3 = sv2.clone();
            let ctx3 = ctx2.clone();
            let mut on_progress = |done: usize, total: usize| {
                {
                    let mut s = lock(&sv3);
                    s.done = done;
                    s.total = total;
                }
                ctx3.request_repaint();
            };
            let res = tools::carve_save(&dev, &items, &dest, &mut on_progress, &stop);
            lock(&sv2).result = Some(res.map(|(n, issues)| (n, issues, dest)));
            ctx2.request_repaint();
        });
        self.saving = Some(sv);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_tiles_wrap_inside_the_sheet() {
        let ctx = egui::Context::default();
        let p = theme::palette(theme::Mode::Dark, 0, true);
        let mut used = egui::Rect::NOTHING;
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), vec2(540.0, 600.0))), ..Default::default() };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    for title in ["Temperatura", "Encendido", "Arranques", "Desgaste", "Escrito", "Leído", "Sectores reasignados", "Sectores pendientes"] {
                        tile(ui, &p, title, "1234", p.text);
                    }
                });
                used = ui.min_rect();
            });
        });
        assert!(used.right() <= 540.5, "las fichas llegan hasta {}", used.right());
        assert!(used.height() > 100.0, "ocupan varias filas");
    }
}
