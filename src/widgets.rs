//! Piezas de interfaz reutilizables con el aspecto de cristal.

use crate::icons::{self, Icon};
use crate::theme::{self, Palette};
use egui::{pos2, vec2, Align2, Color32, CursorIcon, Margin, Pos2, Rect, Response, Rounding, Sense, Stroke, Ui, Vec2};

/// Texto en seminegrita: la misma tipografía pintada dos veces con un píxel de desfase.
pub fn paint_strong(painter: &egui::Painter, pos: Pos2, anchor: Align2, text: &str, size: f32, color: Color32) -> Rect {
    let galley = painter.layout_no_wrap(text.to_owned(), theme::regular(size), color);
    let rect = anchor.anchor_size(pos, galley.size());
    let px = 1.0 / painter.ctx().pixels_per_point();
    painter.galley(rect.min, galley.clone(), color);
    painter.galley(rect.min + vec2(px, 0.0), galley, color);
    rect
}

/// Recorta el texto con «…» para que quepa en `max` píxeles.
pub fn fit(painter: &egui::Painter, text: &str, size: f32, max: f32) -> String {
    let width = |s: &str| painter.layout_no_wrap(s.to_owned(), theme::regular(size), Color32::WHITE).size().x;
    if max <= 0.0 || width(text) <= max {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let s: String = chars[..mid].iter().collect::<String>() + "…";
        if width(&s) <= max {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo].iter().collect::<String>().trim_end().to_string() + "…"
}

pub fn label(ui: &mut Ui, text: &str, size: f32, color: Color32) -> Response {
    ui.add(egui::Label::new(egui::RichText::new(text).size(size).color(color)).selectable(false))
}

pub fn wrapped(ui: &mut Ui, text: &str, size: f32, color: Color32) -> Response {
    ui.add(egui::Label::new(egui::RichText::new(text).size(size).color(color)).wrap().selectable(false))
}

pub fn strong(ui: &mut Ui, text: &str, size: f32, color: Color32) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), theme::regular(size), color);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(1.0, 0.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let px = 1.0 / ui.ctx().pixels_per_point();
        ui.painter().galley(rect.min, galley.clone(), color);
        ui.painter().galley(rect.min + vec2(px, 0.0), galley, color);
    }
    resp
}

/// Superficie de cristal: relleno tenue, borde fino y brillo en el borde superior.
pub fn glass(painter: &egui::Painter, rect: Rect, radius: f32, fill: Color32, p: &Palette) {
    painter.rect_filled(rect, Rounding::same(radius), fill);
    painter.rect_stroke(rect, Rounding::same(radius), Stroke::new(1.0, p.border));
}

pub fn card<R>(ui: &mut Ui, p: &Palette, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::none()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .rounding(Rounding::same(12.0))
        .inner_margin(Margin::same(16.0))
        .show(ui, add)
        .inner
}

/// Entrada de una leyenda: cuadrado de color (o hueco, si `filled` es falso), nombre y
/// un detalle más tenue. Es un único elemento de tamaño conocido, así que salta de línea
/// dentro de `horizontal_wrapped`; el nombre se recorta si no cabe en la fila.
pub fn legend_item(ui: &mut Ui, p: &Palette, color: Color32, filled: bool, name: &str, detail: &str, size: f32) -> Response {
    let detail_g = ui.painter().layout_no_wrap(detail.to_owned(), theme::regular(size), p.weak);
    let detail_w = if detail.is_empty() { 0.0 } else { detail_g.size().x + 6.0 };
    let max_name = (ui.max_rect().width() - 16.0 - detail_w).max(40.0);
    let name_g = ui.painter().layout_no_wrap(fit(ui.painter(), name, size, max_name), theme::regular(size), p.text);
    let (r, resp) = ui.allocate_exact_size(vec2(16.0 + name_g.size().x + detail_w, size + 4.0), Sense::hover());
    if ui.is_rect_visible(r) {
        let sq = Rect::from_min_size(pos2(r.left(), r.center().y - 5.0), vec2(10.0, 10.0));
        if filled {
            ui.painter().rect_filled(sq, Rounding::same(3.0), color);
        } else {
            ui.painter().rect_stroke(sq, Rounding::same(3.0), Stroke::new(1.0, color));
        }
        let x = sq.right() + 6.0;
        let name_w = name_g.size().x;
        ui.painter().galley(pos2(x, r.center().y - name_g.size().y / 2.0), name_g, p.text);
        if !detail.is_empty() {
            ui.painter().galley(pos2(x + name_w + 6.0, r.center().y - detail_g.size().y / 2.0), detail_g, p.weak);
        }
    }
    resp
}

/// Ancho que ocupa un botón de la barra de herramientas con ese nombre.
pub fn tool_button_width(ui: &Ui, p: &Palette, text: &str) -> f32 {
    (ui.painter().layout_no_wrap(text.to_owned(), theme::regular(11.5), p.text).size().x + 8.0).max(54.0)
}

/// Botón de la barra de herramientas: icono arriba y nombre debajo.
pub fn tool_button(ui: &mut Ui, p: &Palette, icon: Icon, text: &str, enabled: bool) -> Response {
    let w = tool_button_width(ui, p, text);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 50.0), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool(resp.id, enabled && resp.hovered());
        if enabled && (t > 0.0 || resp.is_pointer_button_down_on()) {
            let fill = if resp.is_pointer_button_down_on() { p.selected } else { theme::with_alpha(p.text, 0.08 * t) };
            ui.painter().rect_filled(rect, Rounding::same(9.0), fill);
        }
        let color = if enabled { p.text } else { p.faint };
        icons::paint(ui.painter(), Rect::from_center_size(pos2(rect.center().x, rect.top() + 17.0), Vec2::splat(21.0)), icon, color);
        ui.painter().text(pos2(rect.center().x, rect.bottom() - 13.0), Align2::CENTER_CENTER, text, theme::regular(11.5), if enabled { p.weak } else { p.faint });
    }
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Botón redondo solo con icono.
pub fn icon_button(ui: &mut Ui, p: &Palette, icon: Icon, size: f32, tip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool(resp.id, resp.hovered());
        if t > 0.0 {
            ui.painter().rect_filled(rect, Rounding::same(size * 0.3), theme::with_alpha(p.text, 0.10 * t));
        }
        icons::paint(ui.painter(), rect.shrink(size * 0.22), icon, if resp.hovered() { p.text } else { p.weak });
    }
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if tip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tip)
    }
}

/// Ancho de un botón de acción: icono y nombre o, en compacto, solo el icono.
pub fn action_button_width(ui: &Ui, p: &Palette, text: &str, compact: bool) -> f32 {
    if compact {
        34.0
    } else {
        ui.painter().layout_no_wrap(text.to_owned(), theme::regular(13.0), p.text).size().x + 42.0
    }
}

/// Botón de acción de una vista: icono y nombre en una píldora baja. El icono va
/// delante del nombre o, si `trailing`, detrás (una flecha que indica hacia dónde). En
/// compacto solo se dibuja `compact_icon`; el nombre lo da quien llama al pasar el ratón.
#[allow(clippy::too_many_arguments)]
pub fn action_button(ui: &mut Ui, p: &Palette, icon: Icon, trailing: bool, text: &str, enabled: bool, compact: bool, compact_icon: Icon) -> Response {
    let width = action_button_width(ui, p, text, compact);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 30.0), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let mut fill = p.field;
        if enabled && resp.is_pointer_button_down_on() {
            fill = p.selected;
        } else if enabled && resp.hovered() {
            fill = p.card_hover;
        }
        ui.painter().rect_filled(rect, Rounding::same(8.0), fill);
        ui.painter().rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0, p.border));
        let fg = if enabled { p.text } else { p.faint };
        let icon_fg = if enabled { p.weak } else { p.faint };
        if compact {
            icons::paint(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(15.0)), compact_icon, fg);
        } else if trailing {
            ui.painter().text(pos2(rect.left() + 12.0, rect.center().y), Align2::LEFT_CENTER, text, theme::regular(13.0), fg);
            icons::paint(ui.painter(), Rect::from_center_size(pos2(rect.right() - 18.0, rect.center().y), Vec2::splat(15.0)), icon, icon_fg);
        } else {
            icons::paint(ui.painter(), Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(15.0)), icon, icon_fg);
            ui.painter().text(pos2(rect.left() + 31.0, rect.center().y), Align2::LEFT_CENTER, text, theme::regular(13.0), fg);
        }
    }
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

pub struct RowOut {
    pub response: Response,
    pub trailing_clicked: bool,
}

/// Fila de la barra lateral: icono, título y subtítulo, con un botón opcional a la derecha.
#[allow(clippy::too_many_arguments)]
pub fn sidebar_row(ui: &mut Ui, p: &Palette, selected: bool, indent: f32, icon: Icon, icon_color: Color32, title: &str, sub: &str, trailing: Option<(Icon, &str)>) -> RowOut {
    let h = if sub.is_empty() { 30.0 } else { 40.0 };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    let mut trailing_clicked = false;
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool(response.id, response.hovered());
        if selected {
            ui.painter().rect_filled(rect, Rounding::same(8.0), p.selected);
            ui.painter().line_segment([rect.left_top() + vec2(8.0, 0.5), rect.right_top() + vec2(-8.0, 0.5)], Stroke::new(1.0, p.highlight));
        } else if t > 0.0 {
            ui.painter().rect_filled(rect, Rounding::same(8.0), theme::with_alpha(p.text, 0.06 * t));
        }
        let x = rect.left() + 8.0 + indent;
        let isz = if sub.is_empty() { 16.0 } else { 20.0 };
        icons::paint(ui.painter(), Rect::from_center_size(pos2(x + isz / 2.0, rect.center().y), Vec2::splat(isz)), icon, icon_color);
        let tx = x + isz + 9.0;
        let mut right = rect.right() - 8.0;
        if let Some((ticon, tip)) = trailing {
            let tr = Rect::from_center_size(pos2(rect.right() - 17.0, rect.center().y), Vec2::splat(22.0));
            let r = ui.interact(tr, response.id.with("fin"), Sense::click());
            if r.hovered() {
                ui.painter().rect_filled(tr, Rounding::same(6.0), theme::with_alpha(p.text, 0.12));
            }
            icons::paint(ui.painter(), tr.shrink(4.5), ticon, if r.hovered() { p.text } else { p.weak });
            trailing_clicked = r.on_hover_text(tip).clicked();
            right = tr.left() - 4.0;
        }
        let max = right - tx;
        if sub.is_empty() {
            let s = fit(ui.painter(), title, 13.5, max);
            ui.painter().text(pos2(tx, rect.center().y), Align2::LEFT_CENTER, s, theme::regular(13.5), p.text);
        } else {
            let s = fit(ui.painter(), title, 13.5, max);
            ui.painter().text(pos2(tx, rect.top() + 13.0), Align2::LEFT_CENTER, s, theme::regular(13.5), p.text);
            let s = fit(ui.painter(), sub, 11.5, max);
            ui.painter().text(pos2(tx, rect.top() + 28.5), Align2::LEFT_CENTER, s, theme::regular(11.5), p.weak);
        }
    }
    RowOut { response, trailing_clicked }
}

/// Ancho de cada segmento: con el nombre o, en compacto, solo con el icono.
fn segment_widths(ui: &Ui, p: &Palette, items: &[(Icon, &str)], compact: bool) -> Vec<f32> {
    items.iter().map(|(_, t)| if compact { 38.0 } else { ui.painter().layout_no_wrap(t.to_string(), theme::regular(13.0), p.text).size().x + 24.0 }).collect()
}

/// Ancho total del control segmentado.
pub fn segmented_width(ui: &Ui, p: &Palette, items: &[(Icon, &str)], compact: bool) -> f32 {
    segment_widths(ui, p, items, compact).iter().sum::<f32>() + 6.0
}

/// Control segmentado (pestañas en píldora). Devuelve true si cambia la selección.
/// Cada segmento lleva su nombre; en compacto solo se dibujan los iconos y el nombre
/// aparece al pasar el ratón.
pub fn segmented(ui: &mut Ui, p: &Palette, current: &mut usize, items: &[(Icon, &str)], compact: bool) -> bool {
    let font = theme::regular(13.0);
    let widths = segment_widths(ui, p, items, compact);
    let total: f32 = widths.iter().sum::<f32>() + 6.0;
    let (rect, _) = ui.allocate_exact_size(vec2(total, 32.0), Sense::hover());
    let mut changed = false;
    ui.painter().rect_filled(rect, Rounding::same(10.0), p.field);
    ui.painter().rect_stroke(rect, Rounding::same(10.0), Stroke::new(1.0, p.border));
    let mut x = rect.left() + 3.0;
    for (i, ((icon, text), w)) in items.iter().zip(&widths).enumerate() {
        let r = Rect::from_min_size(pos2(x, rect.top() + 3.0), vec2(*w, 26.0));
        let resp = ui.interact(r, ui.id().with(("seg", i)), Sense::click());
        let on = *current == i;
        if on {
            ui.painter().rect_filled(r, Rounding::same(7.5), p.selected);
            ui.painter().rect_stroke(r, Rounding::same(7.5), Stroke::new(1.0, p.border));
        } else if resp.hovered() {
            ui.painter().rect_filled(r, Rounding::same(7.5), theme::with_alpha(p.text, 0.05));
        }
        let color = if on { p.text } else { p.weak };
        let resp = if compact {
            icons::paint(ui.painter(), Rect::from_center_size(r.center(), Vec2::splat(15.0)), *icon, color);
            resp.on_hover_text(*text)
        } else {
            ui.painter().text(r.center(), Align2::CENTER_CENTER, *text, font.clone(), color);
            resp
        };
        if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() && !on {
            *current = i;
            changed = true;
        }
        x += w;
    }
    changed
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Plain,
    Primary,
    Danger,
}

pub fn button(ui: &mut Ui, p: &Palette, text: &str, kind: Kind, enabled: bool) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), theme::regular(13.5), p.text);
    let size = vec2((galley.size().x + 30.0).max(86.0), 30.0);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let hover = enabled && resp.hovered();
        let down = enabled && resp.is_pointer_button_down_on();
        let (mut fill, mut fg, border) = match kind {
            Kind::Plain => (p.field, p.text, p.border_strong),
            Kind::Primary => (p.accent, p.on_accent, Color32::TRANSPARENT),
            Kind::Danger => (p.danger, Color32::WHITE, Color32::TRANSPARENT),
        };
        if hover {
            fill = match kind {
                Kind::Plain => p.card_hover,
                _ => theme::mix(fill, Color32::WHITE, 0.12),
            };
        }
        if down {
            fill = theme::mix(fill, Color32::BLACK, 0.12);
        }
        if !enabled {
            fill = theme::with_alpha(p.text, 0.05);
            fg = p.faint;
        }
        ui.painter().rect_filled(rect, Rounding::same(8.0), fill);
        if border != Color32::TRANSPARENT {
            ui.painter().rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0, if enabled { border } else { p.border }));
        } else if enabled {
            ui.painter().line_segment([rect.left_top() + vec2(7.0, 0.5), rect.right_top() + vec2(-7.0, 0.5)], Stroke::new(1.0, Color32::from_white_alpha(46)));
        }
        if kind == Kind::Plain {
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, theme::regular(13.5), fg);
        } else {
            paint_strong(ui.painter(), rect.center(), Align2::CENTER_CENTER, text, 13.5, fg);
        }
    }
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Etiqueta pequeña en píldora.
pub fn pill(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), theme::regular(11.5), color);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(16.0, 7.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect_filled(rect, Rounding::same(rect.height() / 2.0), theme::with_alpha(color, 0.16));
        ui.painter().galley(rect.center() - galley.size() / 2.0, galley, color);
    }
    resp
}

/// Barra de capacidad o de progreso (0–1).
pub fn bar(ui: &mut Ui, p: &Palette, fraction: f32, color: Color32, height: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    paint_bar(ui.painter(), rect, p, fraction, color);
    resp
}

pub fn paint_bar(painter: &egui::Painter, rect: Rect, p: &Palette, fraction: f32, color: Color32) {
    let r = Rounding::same(rect.height() / 2.0);
    painter.rect_filled(rect, r, p.track);
    let f = fraction.clamp(0.0, 1.0);
    if f > 0.0 {
        let w = (rect.width() * f).max(rect.height());
        painter.rect_filled(Rect::from_min_size(rect.min, vec2(w, rect.height())), r, color);
    }
}

/// Fila «clave — valor» de las fichas de información.
pub fn info_row(ui: &mut Ui, p: &Palette, key: &str, value: &str) {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 27.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let kx = rect.left();
    let vx = rect.left() + (rect.width() * 0.44).clamp(120.0, 210.0);
    ui.painter().text(pos2(kx, rect.center().y), Align2::LEFT_CENTER, key, theme::regular(13.0), p.weak);
    let s = fit(ui.painter(), value, 13.0, rect.right() - vx);
    let cut = s != value;
    ui.painter().text(pos2(vx, rect.center().y), Align2::LEFT_CENTER, s, theme::regular(13.0), p.text);
    ui.painter().line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(1.0, theme::with_alpha(p.text, 0.055)));
    if cut {
        resp.on_hover_text(value);
    }
}

/// Elemento de menú con icono y atajo. Devuelve true al pulsarlo (y cierra el menú).
pub fn menu_item(ui: &mut Ui, p: &Palette, icon: Icon, text: &str, shortcut: &str, enabled: bool) -> bool {
    let w = ui.available_width().max(230.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let hover = enabled && resp.hovered();
        if hover {
            ui.painter().rect_filled(rect, Rounding::same(7.0), p.accent);
        }
        let fg = if !enabled {
            p.faint
        } else if hover {
            p.on_accent
        } else {
            p.text
        };
        icons::paint(ui.painter(), Rect::from_center_size(pos2(rect.left() + 17.0, rect.center().y), Vec2::splat(16.0)), icon, if hover || !enabled { fg } else { p.weak });
        ui.painter().text(pos2(rect.left() + 34.0, rect.center().y), Align2::LEFT_CENTER, text, theme::regular(13.5), fg);
        if !shortcut.is_empty() {
            let c = if hover { theme::with_alpha(p.on_accent, 0.8) } else { p.faint };
            ui.painter().text(pos2(rect.right() - 10.0, rect.center().y), Align2::RIGHT_CENTER, shortcut, theme::regular(12.0), c);
        }
    }
    if enabled && resp.clicked() {
        ui.close_menu();
        true
    } else {
        false
    }
}

/// Elemento de menú de una lista de opciones: lleva una marca si es la elegida.
/// Devuelve true al pulsarlo (y cierra el menú).
pub fn menu_check(ui: &mut Ui, p: &Palette, checked: bool, text: &str) -> bool {
    let w = ui.available_width().max(180.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hover = resp.hovered();
        if hover {
            ui.painter().rect_filled(rect, Rounding::same(7.0), p.accent);
        }
        let fg = if hover { p.on_accent } else { p.text };
        if checked {
            icons::paint(ui.painter(), Rect::from_center_size(pos2(rect.left() + 17.0, rect.center().y), Vec2::splat(16.0)), Icon::Check, if hover { fg } else { p.accent_text });
        }
        ui.painter().text(pos2(rect.left() + 34.0, rect.center().y), Align2::LEFT_CENTER, text, theme::regular(13.5), fg);
    }
    if resp.clicked() {
        ui.close_menu();
        true
    } else {
        false
    }
}

pub fn menu_separator(ui: &mut Ui, p: &Palette) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 9.0), Sense::hover());
    ui.painter().line_segment([pos2(rect.left() + 8.0, rect.center().y), pos2(rect.right() - 8.0, rect.center().y)], Stroke::new(1.0, p.border));
}

pub fn menu_header(ui: &mut Ui, p: &Palette, text: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    ui.painter().text(pos2(rect.left() + 10.0, rect.center().y + 1.0), Align2::LEFT_CENTER, text, theme::regular(11.5), p.faint);
}

/// Aviso con icono dentro de una banda de color suave.
pub fn banner(ui: &mut Ui, p: &Palette, icon: Icon, color: Color32, text: &str) {
    egui::Frame::none()
        .fill(theme::with_alpha(color, 0.12))
        .stroke(Stroke::new(1.0, theme::with_alpha(color, 0.30)))
        .rounding(Rounding::same(10.0))
        .inner_margin(Margin::symmetric(12.0, 9.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                icons::paint(ui.painter(), r, icon, color);
                ui.add(egui::Label::new(egui::RichText::new(text).size(13.0).color(p.text)).wrap().selectable(false));
            });
        });
}

/// Los tres botones de ventana. Devuelve (cerrar, minimizar, maximizar).
pub fn traffic_lights(ui: &mut Ui, p: &Palette, focused: bool) -> (bool, bool, bool) {
    let (rect, group) = ui.allocate_exact_size(vec2(58.0, 20.0), Sense::hover());
    let colors = [Color32::from_rgb(255, 95, 87), Color32::from_rgb(254, 188, 46), Color32::from_rgb(40, 200, 64)];
    let glyphs = [Icon::Close, Icon::ChevronDown, Icon::Plus];
    let mut out = [false; 3];
    let over = ui.rect_contains_pointer(rect.expand(4.0));
    let _ = group;
    for i in 0..3 {
        let c = pos2(rect.left() + 8.0 + i as f32 * 20.0, rect.center().y);
        let r = Rect::from_center_size(c, Vec2::splat(15.0));
        let resp = ui.interact(r, ui.id().with(("semaforo", i)), Sense::click());
        let fill = if focused || over { colors[i] } else { theme::with_alpha(p.text, 0.18) };
        ui.painter().circle_filled(c, 6.2, fill);
        ui.painter().circle_stroke(c, 6.2, Stroke::new(0.5, Color32::from_black_alpha(40)));
        if over {
            let g = Color32::from_black_alpha(150);
            match glyphs[i] {
                Icon::Close => {
                    ui.painter().line_segment([c + vec2(-2.4, -2.4), c + vec2(2.4, 2.4)], Stroke::new(1.3, g));
                    ui.painter().line_segment([c + vec2(2.4, -2.4), c + vec2(-2.4, 2.4)], Stroke::new(1.3, g));
                }
                Icon::ChevronDown => {
                    ui.painter().line_segment([c + vec2(-3.0, 0.0), c + vec2(3.0, 0.0)], Stroke::new(1.3, g));
                }
                _ => {
                    ui.painter().line_segment([c + vec2(-2.8, 0.0), c + vec2(2.8, 0.0)], Stroke::new(1.3, g));
                    ui.painter().line_segment([c + vec2(0.0, -2.8), c + vec2(0.0, 2.8)], Stroke::new(1.3, g));
                }
            }
        }
        out[i] = resp.clicked();
    }
    (out[0], out[1], out[2])
}

/// Icono grande dentro de un cuadro redondeado de color (cabecera de la vista y hojas).
pub fn badge(ui: &mut Ui, icon: Icon, color: Color32, size: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if ui.is_rect_visible(rect) {
        let r = Rounding::same(size * 0.26);
        ui.painter().rect_filled(rect, r, theme::with_alpha(color, 0.22));
        ui.painter().rect_stroke(rect, r, Stroke::new(1.0, theme::with_alpha(color, 0.42)));
        icons::paint(ui.painter(), rect.shrink(size * 0.22), icon, theme::mix(color, Color32::WHITE, 0.35));
    }
    resp
}

/// Campo de texto con el estilo de la aplicación.
pub fn text_field(ui: &mut Ui, text: &mut String, hint: &str, width: f32) -> Response {
    ui.add(egui::TextEdit::singleline(text).hint_text(hint).desired_width(width).margin(Margin::symmetric(9.0, 6.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ejecuta `add` dentro de un panel de `width` píxeles y devuelve hasta dónde llega
    /// el contenido por la derecha y por abajo.
    pub fn laid_out(width: f32, add: impl FnOnce(&mut Ui, &Palette)) -> Rect {
        let ctx = egui::Context::default();
        let p = theme::palette(theme::Mode::Dark, 0, true);
        let mut add = Some(add);
        let mut used = Rect::NOTHING;
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(width, 600.0))), ..Default::default() };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                if let Some(add) = add.take() {
                    add(ui, &p);
                    used = ui.min_rect();
                }
            });
        });
        used
    }

    #[test]
    fn legend_wraps_instead_of_overflowing() {
        let used = laid_out(500.0, |ui, p| {
            ui.horizontal_wrapped(|ui| {
                for i in 0..10 {
                    legend_item(ui, p, Color32::RED, i % 2 == 0, "Partición de datos", "120,5 GB", 12.0);
                }
                // Un nombre larguísimo se recorta en vez de ensanchar la fila.
                legend_item(ui, p, Color32::RED, true, &"nombre ".repeat(60), "1 GB", 12.0);
            });
        });
        assert!(used.right() <= 500.5, "la leyenda llega hasta {}", used.right());
        assert!(used.height() > 30.0, "ocupa varias filas");
    }
}
