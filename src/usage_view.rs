//! Vista «Uso del espacio»: mapa de cuadros de lo que ocupa cada carpeta, con la lista
//! de carpetas, los archivos más grandes y el reparto por tipos.

use crate::app::{Act, App};
use crate::icons::Icon;
use crate::jobs::lock;
use crate::theme::{self, Palette};
use crate::widgets::{self as w};
use egui::{pos2, vec2, Align2, Color32, CursorIcon, Rect, Rounding, Sense, Stroke, Ui};
use nucleo::i18n::fmt_decimal;
use nucleo::{fmt_size, t, tr, trn};
use nucleo::usage::{self, Progress, RectF, ScanResult};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type FileList = Arc<Mutex<Option<Vec<(String, u64, i64)>>>>;

#[derive(Default)]
pub struct UsageView {
    /// Carpeta analizada (o en análisis).
    root: Option<PathBuf>,
    /// La eligió el usuario a mano: no se cambia al seleccionar otro volumen.
    custom: bool,
    progress: Option<Arc<Progress>>,
    stop: Arc<AtomicBool>,
    result: Option<Arc<ScanResult>>,
    error: Option<String>,
    cur: u32,
    tab: usize,
    files: Option<(u32, FileList)>,
}

impl UsageView {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn begin(&mut self, root: PathBuf) {
        self.start(root, false);
    }

    fn start(&mut self, root: PathBuf, custom: bool) {
        self.stop();
        self.stop = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Progress::default());
        usage::scan(root.clone(), progress.clone(), self.stop.clone());
        self.root = Some(root);
        self.custom = custom;
        self.progress = Some(progress);
        self.result = None;
        self.error = None;
        self.cur = 0;
        self.files = None;
    }

    fn poll(&mut self) {
        let Some(pr) = &self.progress else { return };
        if !pr.done.load(Ordering::Acquire) {
            return;
        }
        self.result = lock(&pr.result).clone();
        self.error = lock(&pr.error).clone();
        self.progress = None;
    }

    /// Archivos de la carpeta actual, leídos en segundo plano.
    fn files_of(&mut self, ctx: &egui::Context, dir: u32) -> Option<Vec<(String, u64, i64)>> {
        let res = self.result.clone()?;
        if self.files.as_ref().map(|f| f.0) != Some(dir) {
            let slot: FileList = Arc::new(Mutex::new(None));
            let (s2, ctx2) = (slot.clone(), ctx.clone());
            std::thread::spawn(move || {
                let list = res.files_in(dir, 300);
                *lock(&s2) = Some(list);
                ctx2.request_repaint();
            });
            self.files = Some((dir, slot));
        }
        self.files.as_ref().and_then(|f| lock(&f.1).clone())
    }
}

const HUES: [Color32; 8] = [
    Color32::from_rgb(157, 124, 242),
    Color32::from_rgb(74, 144, 255),
    Color32::from_rgb(45, 190, 190),
    Color32::from_rgb(60, 190, 120),
    Color32::from_rgb(235, 200, 80),
    Color32::from_rgb(245, 150, 60),
    Color32::from_rgb(240, 110, 160),
    Color32::from_rgb(120, 170, 220),
];

pub fn show(app: &mut App, ui: &mut Ui) {
    let p = app.p;
    app.usage.poll();
    let target = app.selected_mountpoint().map(PathBuf::from);
    // Al cambiar de volumen se descarta el análisis anterior (salvo carpeta elegida a mano).
    if !app.usage.custom && app.usage.root.is_some() && app.usage.root != target {
        app.usage.stop();
        app.usage = UsageView::default();
    }
    let mut pending: Vec<Act> = Vec::new();
    egui::Frame::none().inner_margin(egui::Margin { left: 22.0, right: 22.0, top: 8.0, bottom: 18.0 }).show(ui, |ui| {
        if let Some(pr) = app.usage.progress.clone() {
            scanning(app, ui, &pr);
        } else if let Some(res) = app.usage.result.clone() {
            browser(app, ui, &res);
        } else {
            start_screen(app, ui, &p, target, &mut pending);
        }
    });
    for a in pending {
        app.handle(ui.ctx(), a);
    }
}

fn start_screen(app: &mut App, ui: &mut Ui, p: &Palette, target: Option<PathBuf>, pending: &mut Vec<Act>) {
    ui.add_space((ui.available_height() * 0.18).max(20.0));
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        w::badge(ui, Icon::Chart, p.accent, 60.0);
        ui.add_space(4.0);
        // El motivo del fallo se queda a la vista hasta que se lance otro análisis.
        if let Some(e) = app.usage.error.clone() {
            w::wrapped(ui, &e, 13.0, p.warn);
        }
        match &target {
            Some(dir) => {
                w::strong(ui, t("¿Qué ocupa el espacio?"), 18.0, p.text);
                w::label(ui, &tr!("Analiza {path} para ver el tamaño de cada carpeta.", path = dir.display()), 13.0, p.weak);
                ui.add_space(6.0);
                if w::button(ui, p, t("Analizar"), w::Kind::Primary, true).clicked() {
                    app.usage.start(dir.clone(), false);
                }
            }
            None => {
                let disk_demo = app.disk().is_some_and(|d| d.demo);
                w::strong(ui, t("Selecciona un volumen montado"), 18.0, p.text);
                w::label(ui, t("El análisis recorre las carpetas del volumen, así que tiene que estar montado."), 13.0, p.weak);
                ui.add_space(6.0);
                if !disk_demo && app.can(&Act::Mount).is_ok() && w::button(ui, p, t("Montar"), w::Kind::Primary, true).clicked() {
                    pending.push(Act::Mount);
                }
            }
        }
        if w::button(ui, p, t("Elegir una carpeta…"), w::Kind::Plain, true).clicked() {
            if let Some(dir) = rfd::FileDialog::new().set_title(t("Carpeta que analizar")).pick_folder() {
                app.usage.start(dir, true);
            }
        }
    });
}

fn scanning(app: &mut App, ui: &mut Ui, pr: &Arc<Progress>) {
    let p = app.p;
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
    ui.add_space((ui.available_height() * 0.2).max(20.0));
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.add(egui::Spinner::new().size(30.0).color(p.accent));
        ui.add_space(4.0);
        w::strong(ui, t("Analizando…"), 18.0, p.text);
        let files = pr.files.load(Ordering::Relaxed);
        let dirs = pr.dirs.load(Ordering::Relaxed);
        let bytes = pr.bytes.load(Ordering::Relaxed);
        w::label(ui, &format!("{} · {} · {}", fmt_size(bytes), trn!(files, "{n} archivo", "{n} archivos"), trn!(dirs, "{n} carpeta", "{n} carpetas")), 13.0, p.weak);
        let cur = lock(&pr.current).clone();
        let cur = w::fit(ui.painter(), &cur, 12.0, (ui.available_width() - 80.0).max(100.0));
        w::label(ui, &cur, 12.0, p.faint);
        ui.add_space(6.0);
        if w::button(ui, &p, t("Detener"), w::Kind::Plain, true).clicked() {
            app.usage.stop();
        }
    });
}

/// Miga que resume los niveles intermedios que no caben.
pub(crate) const DOTS: &str = "…";
/// Ancho entre dos migas: la flecha (14) y una separación de 2 a cada lado.
pub(crate) const CRUMB_SEP: f32 = 18.0;

/// Cuántos niveles intermedios (a partir del segundo) hay que resumir en «…» para que
/// las migas, de anchos `widths`, quepan en `budget`. La raíz y la carpeta actual se
/// conservan siempre.
pub(crate) fn crumbs_to_skip(widths: &[f32], dots: f32, budget: f32) -> usize {
    let last = widths.len().saturating_sub(1);
    let total = |skip: usize| -> f32 {
        let shown: f32 = widths.iter().enumerate().filter(|(n, _)| *n == 0 || *n > skip).map(|(_, w)| *w).sum();
        shown + CRUMB_SEP * (last - skip) as f32 + if skip > 0 { dots + CRUMB_SEP } else { 0.0 }
    };
    let mut skip = 0;
    while skip + 1 < last && total(skip) > budget {
        skip += 1;
    }
    skip
}

fn browser(app: &mut App, ui: &mut Ui, res: &Arc<ScanResult>) {
    let p = app.p;
    if res.nodes.is_empty() {
        app.usage.result = None;
        return;
    }
    if app.usage.cur as usize >= res.nodes.len() {
        app.usage.cur = 0;
    }
    let cur = app.usage.cur;
    let node = &res.nodes[cur as usize];

    // Ruta de migas y acciones.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        let mut chain = vec![cur];
        let mut i = cur;
        while i != 0 {
            i = res.nodes[i as usize].parent;
            chain.push(i);
        }
        chain.reverse();
        // Nota de la derecha: se calcula antes para saber cuánto sitio queda a las migas.
        let (size, files) = (fmt_size(node.size), trn!(node.files, "{n} archivo", "{n} archivos"));
        let note = if res.cancelled {
            tr!("{size} · {files} · análisis parcial", size = size, files = files)
        } else if res.errors > 0 {
            tr!("{size} · {files} · {errors} sin permiso", size = size, files = files, errors = res.errors)
        } else {
            format!("{size} · {files}")
        };
        let mut names: Vec<String> = chain.iter().map(|idx| if *idx == 0 { res.path_of(0).display().to_string() } else { res.nodes[*idx as usize].display_name() }).collect();
        let width = |s: &str, size: f32| ui.painter().layout_no_wrap(s.to_owned(), theme::regular(size), p.text).size().x;
        let buttons = if cur != 0 { 4.0 } else { 3.0 };
        let budget = (ui.available_width() - width(&note, 12.5) - 8.0 - buttons * 32.0 - 16.0).max(120.0);
        let widths: Vec<f32> = names.iter().map(|n| width(n, 13.5)).collect();
        // Si no caben todas, los niveles intermedios se resumen en un «…» que lleva al
        // más cercano; si aun así no caben, se recortan la raíz y la carpeta actual.
        let skip = crumbs_to_skip(&widths, width(DOTS, 13.5), budget);
        let last = names.len() - 1;
        let fixed = CRUMB_SEP * (last - skip) as f32 + if skip > 0 { width(DOTS, 13.5) + CRUMB_SEP } else { 0.0 };
        let own = widths[0] + if last > 0 { widths[last] } else { 0.0 };
        if fixed + own > budget && skip + 1 >= last {
            let room = (budget - fixed).max(80.0);
            if last == 0 {
                names[0] = w::fit(ui.painter(), &names[0], 13.5, room);
            } else {
                // La carpeta actual tiene preferencia; la raíz se queda con el resto.
                let cur_w = widths[last].min(room * 0.6);
                names[last] = w::fit(ui.painter(), &names[last], 13.5, cur_w);
                names[0] = w::fit(ui.painter(), &names[0], 13.5, (room - cur_w).max(30.0));
            }
        }
        let arrow = |ui: &mut Ui| {
            let (cr, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
            crate::icons::paint(ui.painter(), cr.shrink(2.0), Icon::ChevronRight, p.faint);
        };
        for (n, idx) in chain.iter().enumerate() {
            if n >= 1 && n <= skip {
                if n == skip {
                    let hidden: Vec<String> = chain[1..=skip].iter().map(|i| res.nodes[*i as usize].display_name()).collect();
                    let r = ui.add(egui::Label::new(egui::RichText::new(DOTS).size(13.5).color(p.weak)).selectable(false).sense(Sense::click()));
                    if r.on_hover_text(hidden.join(" › ")).on_hover_cursor(CursorIcon::PointingHand).clicked() {
                        app.usage.cur = *idx;
                    }
                    arrow(ui);
                }
                continue;
            }
            let is_last = n == last;
            let r = ui.add(egui::Label::new(egui::RichText::new(&names[n]).size(13.5).color(if is_last { p.text } else { p.weak })).selectable(false).sense(Sense::click()));
            if !is_last {
                if r.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    app.usage.cur = *idx;
                }
                arrow(ui);
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if w::icon_button(ui, &p, Icon::Refresh, 28.0, t("Analizar de nuevo")).clicked() {
                if let Some(root) = app.usage.root.clone() {
                    let custom = app.usage.custom;
                    app.usage.start(root, custom);
                }
            }
            if w::icon_button(ui, &p, Icon::Folder, 28.0, t("Abrir esta carpeta en el explorador de archivos")).clicked() {
                let _ = nucleo::sys::open_folder(&res.path_of(cur).to_string_lossy());
            }
            if cur != 0 && w::icon_button(ui, &p, Icon::Up, 28.0, t("Subir un nivel")).clicked() {
                app.usage.cur = node.parent;
            }
            if w::icon_button(ui, &p, Icon::Close, 28.0, t("Cerrar el análisis")).clicked() {
                app.usage.stop();
                app.usage = UsageView::default();
            }
            ui.add_space(8.0);
            w::label(ui, &note, 12.5, p.weak);
        });
    });
    ui.add_space(6.0);

    let area = ui.available_rect_before_wrap();
    let split = (area.width() * 0.60).round();
    let map_rect = Rect::from_min_size(area.min, vec2(split - 8.0, area.height()));
    let list_rect = Rect::from_min_max(pos2(area.left() + split + 6.0, area.top()), area.max);
    ui.allocate_rect(area, Sense::hover());

    // Elementos del mapa: subcarpetas y, juntos, los archivos sueltos de esta carpeta.
    let mut items: Vec<(usize, f64)> = Vec::new();
    let shown: Vec<u32> = node.children.iter().copied().take(80).collect();
    for (i, c) in shown.iter().enumerate() {
        let s = res.nodes[*c as usize].size;
        if s > 0 {
            items.push((i, s as f64));
        }
    }
    let rest: u64 = node.children.iter().skip(80).map(|c| res.nodes[*c as usize].size).sum();
    const OWN: usize = usize::MAX;
    const REST: usize = usize::MAX - 1;
    if node.own_size > 0 {
        items.push((OWN, node.own_size as f64));
    }
    if rest > 0 {
        items.push((REST, rest as f64));
    }
    w::glass(ui.painter(), map_rect, 12.0, p.card, &p);
    let inner = map_rect.shrink(6.0);
    let mut enter: Option<u32> = None;
    if items.is_empty() {
        ui.painter().text(inner.center(), Align2::CENTER_CENTER, t("Carpeta vacía"), theme::regular(13.0), p.weak);
    } else {
        let cells = usage::squarify(&items, RectF::new(inner.left(), inner.top(), inner.width(), inner.height()));
        let painter = ui.painter().with_clip_rect(inner);
        for (n, (id, r)) in cells.iter().enumerate() {
            let rect = Rect::from_min_size(pos2(r.x, r.y), vec2(r.w, r.h)).shrink(1.5);
            if rect.width() < 2.0 || rect.height() < 2.0 {
                continue;
            }
            let (name, size, child) = match *id {
                OWN => (tr!("Archivos de esta carpeta"), node.own_size, None),
                REST => (tr!("Otras carpetas"), rest, None),
                i => {
                    let c = shown[i];
                    (res.nodes[c as usize].display_name(), res.nodes[c as usize].size, Some(c))
                }
            };
            let color = if child.is_some() { HUES[n % HUES.len()] } else { Color32::from_rgb(130, 132, 150) };
            let resp = ui.interact(rect, ui.id().with(("celda", cur, n)), if child.is_some() { Sense::click() } else { Sense::hover() });
            let hover = resp.hovered();
            painter.rect_filled(rect, Rounding::same(5.0), theme::with_alpha(color, if hover { 0.62 } else { 0.42 }));
            // Segundo nivel, para intuir qué hay dentro sin entrar.
            if let Some(c) = child {
                let sub = rect.shrink2(vec2(4.0, 4.0)).with_min_y(rect.top() + 38.0);
                if sub.width() > 60.0 && sub.height() > 40.0 {
                    let kids: Vec<(usize, f64)> = res.nodes[c as usize].children.iter().take(24).enumerate().map(|(i, k)| (i, res.nodes[*k as usize].size as f64)).filter(|x| x.1 > 0.0).collect();
                    let own = res.nodes[c as usize].own_size as f64;
                    let mut kids = kids;
                    if own > 0.0 {
                        kids.push((usize::MAX, own));
                    }
                    for (_, k) in usage::squarify(&kids, RectF::new(sub.left(), sub.top(), sub.width(), sub.height())) {
                        let kr = Rect::from_min_size(pos2(k.x, k.y), vec2(k.w, k.h)).shrink(1.0);
                        if kr.width() > 3.0 && kr.height() > 3.0 {
                            painter.rect_stroke(kr, Rounding::same(3.0), Stroke::new(1.0, theme::with_alpha(if p.dark { Color32::WHITE } else { Color32::BLACK }, 0.07)));
                        }
                    }
                }
            }
            if hover {
                painter.rect_stroke(rect, Rounding::same(5.0), Stroke::new(1.5, p.text));
            }
            if rect.width() > 58.0 && rect.height() > 20.0 {
                let label = w::fit(&painter, &name, 12.0, rect.width() - 12.0);
                painter.text(rect.left_top() + vec2(6.0, 11.0), Align2::LEFT_CENTER, label, theme::regular(12.0), p.text);
                if rect.height() > 40.0 && rect.width() > 70.0 {
                    painter.text(rect.left_top() + vec2(6.0, 27.0), Align2::LEFT_CENTER, fmt_size(size), theme::regular(11.0), theme::with_alpha(p.text, 0.7));
                }
            }
            let pct = if node.size > 0 { size as f64 * 100.0 / node.size as f64 } else { 0.0 };
            let resp = resp.on_hover_text(format!("{name}\n{} · {} %", fmt_size(size), fmt_decimal(pct, 1)));
            if child.is_some() && resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                enter = child;
            }
        }
    }

    // Panel derecho: carpetas, archivos grandes y tipos.
    let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(list_rect));
    let ui = &mut lui;
    let mut tab = app.usage.tab;
    let tabs = [(Icon::Folder, t("Carpetas")), (Icon::File, t("Grandes")), (Icon::Palette, t("Tipos"))];
    // En una ventana estrecha las pestañas se quedan en iconos para no salirse del panel.
    let compact = w::segmented_width(ui, &p, &tabs, false) > ui.available_width();
    w::segmented(ui, &p, &mut tab, &tabs, compact);
    app.usage.tab = tab;
    ui.add_space(4.0);
    let files = if tab == 0 { app.usage.files_of(ui.ctx(), cur) } else { None };
    egui::ScrollArea::vertical().id_salt(("uso-lista", tab)).auto_shrink([false, false]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        match tab {
            0 => {
                for c in node.children.iter().take(400) {
                    let n = &res.nodes[*c as usize];
                    if size_row(ui, &p, Icon::Folder, p.accent_text, &n.display_name(), &trn!(n.files, "{n} archivo", "{n} archivos"), n.size, node.size, true).clicked() {
                        enter = Some(*c);
                    }
                }
                match files {
                    Some(list) => {
                        for (name, size, _) in &list {
                            size_row(ui, &p, Icon::File, p.weak, name, "", *size, node.size, false);
                        }
                        if node.own_files as usize > list.len() {
                            ui.add_space(6.0);
                            let rest = node.own_files as usize - list.len();
                            w::label(ui, &trn!(rest as u64, "… y {n} archivo más pequeño", "… y {n} archivos más pequeños"), 12.0, p.faint);
                        }
                    }
                    None if node.own_files > 0 => {
                        ui.add_space(6.0);
                        ui.spinner();
                    }
                    None => {}
                }
                if node.children.is_empty() && node.own_files == 0 {
                    w::label(ui, t("Carpeta vacía"), 13.0, p.weak);
                }
            }
            1 => {
                let total = res.nodes[0].size;
                for f in res.top.iter().take(300) {
                    let dir = res.path_of(f.dir);
                    let r = size_row(ui, &p, Icon::File, p.weak, &f.display_name(), &dir.display().to_string(), f.size, total, true);
                    if r.on_hover_text(format!("{}\n{}", dir.join(&f.name).display(), t("Pulsa para abrir su carpeta"))).clicked() {
                        let _ = nucleo::sys::open_folder(&dir.to_string_lossy());
                    }
                }
                if res.top.is_empty() {
                    w::label(ui, t("No hay archivos"), 13.0, p.weak);
                }
            }
            _ => {
                let total = res.nodes[0].size;
                for (i, (ext, size, count)) in res.exts.iter().take(200).enumerate() {
                    let name = if ext == usage::NO_EXTENSION { tr!("Sin extensión") } else { format!(".{ext}") };
                    size_row(ui, &p, Icon::File, HUES[i % HUES.len()], &name, &trn!(*count, "{n} archivo", "{n} archivos"), *size, total, false);
                }
            }
        }
    });
    if let Some(c) = enter {
        app.usage.cur = c;
    }
}

/// Fila con nombre, detalle, tamaño y una barra proporcional al total.
#[allow(clippy::too_many_arguments)]
fn size_row(ui: &mut Ui, p: &Palette, icon: Icon, icon_color: Color32, name: &str, detail: &str, size: u64, total: u64, clickable: bool) -> egui::Response {
    let h = if detail.is_empty() { 30.0 } else { 40.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), if clickable { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        if clickable && resp.hovered() {
            ui.painter().rect_filled(rect, Rounding::same(7.0), theme::with_alpha(p.text, 0.06));
        }
        let frac = if total > 0 { (size as f64 / total as f64) as f32 } else { 0.0 };
        crate::icons::paint(ui.painter(), Rect::from_center_size(pos2(rect.left() + 15.0, rect.center().y), vec2(16.0, 16.0)), icon, icon_color);
        let right = rect.right() - 8.0;
        let size_text = fmt_size(size);
        ui.painter().text(pos2(right, rect.top() + if detail.is_empty() { h / 2.0 } else { 13.0 }), Align2::RIGHT_CENTER, &size_text, theme::regular(12.5), p.text);
        let tx = rect.left() + 32.0;
        let max = right - 78.0 - tx;
        let n = w::fit(ui.painter(), name, 13.0, max);
        ui.painter().text(pos2(tx, rect.top() + if detail.is_empty() { h / 2.0 } else { 13.0 }), Align2::LEFT_CENTER, n, theme::regular(13.0), p.text);
        if !detail.is_empty() {
            let d = w::fit(ui.painter(), detail, 11.5, max - 70.0);
            ui.painter().text(pos2(tx, rect.top() + 28.5), Align2::LEFT_CENTER, d, theme::regular(11.5), p.weak);
            let bar = Rect::from_min_size(pos2(right - 64.0, rect.top() + 26.0), vec2(64.0, 4.0));
            w::paint_bar(ui.painter(), bar, p, frac, icon_color);
        }
    }
    if clickable {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breadcrumbs_collapse_middle_levels_to_fit() {
        let widths = [60.0, 80.0, 70.0, 40.0, 120.0, 90.0, 50.0];
        // Caben todas.
        assert_eq!(crumbs_to_skip(&widths, 10.0, 2000.0), 0);
        // Se resumen los niveles justos, empezando por los más cercanos a la raíz.
        let skip = crumbs_to_skip(&widths, 10.0, 400.0);
        assert!(skip > 0 && skip < widths.len() - 1);
        let shown: f32 = widths[0] + widths[skip + 1..].iter().sum::<f32>() + CRUMB_SEP * (widths.len() - 1 - skip) as f32 + 10.0 + CRUMB_SEP;
        assert!(shown <= 400.0, "ocupan {shown}");
        // Como mucho quedan la raíz y la carpeta actual.
        assert_eq!(crumbs_to_skip(&widths, 10.0, 10.0), widths.len() - 2);
        assert_eq!(crumbs_to_skip(&widths[..1], 10.0, 10.0), 0);
        assert_eq!(crumbs_to_skip(&widths[..2], 10.0, 10.0), 0);
    }
}
