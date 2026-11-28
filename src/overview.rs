//! Vista «Resumen»: cabecera del elemento, mapa del disco y ficha de información.

use crate::app::{disk_icon, disk_subtitle, part_subtitle, Act, App, Target};
use crate::icons::Icon;
use crate::theme::{self, Palette};
use crate::widgets::{self as w};
use egui::{pos2, vec2, Align2, Color32, CursorIcon, Rect, Rounding, Sense, Stroke, Ui};
use nucleo::i18n::{decimal_sep, fmt_decimal};
use nucleo::{fmt_size, t, tr};
use nucleo::model::{Disk, PartKind, Partition, Segment, Table, Volume};

fn yes_no(b: bool) -> String {
    if b { t("Sí") } else { t("No") }.to_string()
}

fn bytes_exact(n: u64) -> String {
    // El separador de millares es el contrario del decimal: 1.000 en español, 1,000 en inglés.
    let sep = if decimal_sep() == ',' { '.' } else { ',' };
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(sep);
        }
        out.push(c);
    }
    tr!("{size} ({count} bytes)", size = fmt_size(n), count = out)
}

pub fn show(app: &mut App, ui: &mut Ui, acts: &mut Vec<Act>) {
    let p = app.p;
    let Some(disk) = app.disk().cloned() else { return };
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        egui::Frame::none().inner_margin(egui::Margin { left: 22.0, right: 22.0, top: 8.0, bottom: 22.0 }).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 14.0;
            let width = ui.available_width();
            ui.set_width(width);
            ui.set_max_width(width);
            header(app, ui, &disk);
            if disk.demo {
                w::banner(ui, &p, Icon::Info, p.accent, t("Disco de demostración. Sirve para probar la aplicación: ninguna operación lo modifica."));
            }
            map(app, ui, &disk, acts);
            match (app.part().map(|(_, x)| x.clone()), app.free()) {
                (Some(part), _) => partition_cards(app, ui, &disk, &part, acts),
                (None, Some((start, size, logical))) => free_card(app, ui, &disk, start, size, logical, acts),
                _ => disk_cards(app, ui, &disk),
            }
        });
    });
}

fn header(app: &App, ui: &mut Ui, disk: &Disk) {
    let p = app.p;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        let (icon, color, title, sub, vol): (Icon, Color32, String, String, Option<&Volume>) = match (app.part(), app.free()) {
            (Some((_, part)), _) => (Icon::Volume, theme::fs_color(&part.vol.fs), part.display_name(), format!("{} · {}", part_subtitle(part), part.path), Some(&part.vol)),
            (None, Some((_, size, _))) => (Icon::Plus, p.weak, t("Espacio libre").into(), tr!("{size} sin asignar en {disk}", size = fmt_size(size), disk = disk.display_name()), None),
            _ => (disk_icon(disk), p.accent, disk.display_name(), format!("{} · {}", disk_subtitle(disk), disk.path), if disk.table == Table::None { Some(&disk.vol) } else { None }),
        };
        w::badge(ui, icon, color, 56.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.add_space(5.0);
            w::strong(ui, &title, 22.0, p.text);
            w::label(ui, &sub, 13.0, p.weak);
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let system = match app.part() {
                Some((_, part)) => part.vol.system(),
                None => app.free().is_none() && disk.system(),
            };
            if system {
                w::pill(ui, t("En uso por el sistema"), p.warn).on_hover_text(t("Contiene el sistema que está en marcha: no se puede borrar ni desmontar desde aquí."));
            }
            if let Some(v) = vol {
                if v.mounted() && !system {
                    w::pill(ui, t("Montado"), p.ok);
                }
            }
            if disk.read_only {
                w::pill(ui, t("Solo lectura"), p.weak);
            }
            if disk.external() && app.part().is_none() && app.free().is_none() {
                w::pill(ui, t("Externo"), p.accent_text);
            }
        });
    });
}

/// Mapa del disco: cada partición es un tramo proporcional a su tamaño.
fn map(app: &mut App, ui: &mut Ui, disk: &Disk, acts: &mut Vec<Act>) {
    let p = app.p;
    #[derive(Clone)]
    struct Seg {
        target: Target,
        name: String,
        size: u64,
        color: Color32,
        used: Option<f32>,
        free: bool,
        tip: String,
    }
    let mut segs: Vec<Seg> = Vec::new();
    if disk.table == Table::None {
        let v = &disk.vol;
        let name = if !v.label.is_empty() {
            v.label.clone()
        } else if v.fs.is_empty() {
            t("Sin tabla de particiones").into()
        } else {
            v.fs_name()
        };
        segs.push(Seg {
            target: Target::Disk,
            name,
            size: disk.size,
            color: theme::fs_color(&v.fs),
            used: usage_fraction(v),
            free: v.fs.is_empty(),
            tip: if v.fs.is_empty() { t("El disco no tiene tabla de particiones. Usa «Borrar disco» para prepararlo.").into() } else { format!("{} · {}", fmt_size(disk.size), v.fs_name()) },
        });
    } else {
        for s in nucleo::ops::usable_segments(disk) {
            match s {
                Segment::Part(i) => {
                    let part = &disk.partitions[i];
                    let mut tip = format!("{}\n{} · {}", part.display_name(), part.name, part_subtitle(part));
                    if let Some(m) = part.vol.mountpoint() {
                        tip.push('\n');
                        tip.push_str(&tr!("Montado en {path}", path = m));
                    }
                    segs.push(Seg {
                        target: Target::Part(part.path.clone()),
                        name: part.display_name(),
                        size: part.size,
                        color: theme::fs_color(&part.vol.fs),
                        used: usage_fraction(&part.vol),
                        free: false,
                        tip,
                    });
                }
                Segment::Free { start, size, logical } => segs.push(Seg {
                    target: Target::Free(start),
                    name: t("Libre").into(),
                    size,
                    color: p.faint,
                    used: None,
                    free: true,
                    tip: format!("{}\n{}", if logical { t("Espacio libre (zona lógica)") } else { t("Espacio libre") }, fmt_size(size)),
                }),
            }
        }
    }
    if segs.is_empty() {
        return;
    }

    w::card(ui, &p, |ui| {
        ui.spacing_mut().item_spacing.y = 12.0;
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 58.0), Sense::hover());
        let gap = 4.0;
        let n = segs.len() as f32;
        let avail = rect.width() - gap * (n - 1.0);
        // Escala suavizada para que las particiones pequeñas no desaparezcan.
        let weights: Vec<f32> = segs.iter().map(|s| (s.size as f32 / disk.size.max(1) as f32).max(0.0).powf(0.55)).collect();
        let total: f32 = weights.iter().sum::<f32>().max(1e-6);
        let min_w = (avail / n).min(30.0);
        let mut widths: Vec<f32> = weights.iter().map(|x| (x / total * avail).max(min_w)).collect();
        let sum: f32 = widths.iter().sum();
        if sum > avail {
            let extra = sum - avail;
            let flex: f32 = widths.iter().map(|x| (x - min_w).max(0.0)).sum::<f32>().max(1e-6);
            for x in widths.iter_mut() {
                *x -= (*x - min_w).max(0.0) / flex * extra;
            }
        }
        let mut x = rect.left();
        for (i, (seg, width)) in segs.iter().zip(&widths).enumerate() {
            let r = Rect::from_min_size(pos2(x, rect.top()), vec2(*width, rect.height()));
            x += width + gap;
            let resp = ui.interact(r, ui.id().with(("tramo", i)), Sense::click());
            let selected = app.sel == seg.target && (seg.target != Target::Disk || disk.table == Table::None);
            let round = Rounding::same(9.0);
            let painter = ui.painter().with_clip_rect(r);
            if seg.free {
                painter.rect_filled(r, round, theme::with_alpha(p.text, if resp.hovered() { 0.07 } else { 0.035 }));
                // Rayado suave para distinguir el espacio sin asignar.
                let step = 9.0;
                let mut sx = r.left() - r.height();
                while sx < r.right() {
                    painter.line_segment([pos2(sx, r.bottom()), pos2(sx + r.height(), r.top())], Stroke::new(1.0, theme::with_alpha(p.text, 0.06)));
                    sx += step;
                }
            } else {
                painter.rect_filled(r, round, theme::with_alpha(seg.color, if resp.hovered() { 0.42 } else { 0.32 }));
                if let Some(f) = seg.used {
                    let uw = (r.width() * f.clamp(0.0, 1.0)).max(0.0);
                    if uw > 1.0 {
                        let ur = Rect::from_min_size(r.min, vec2(uw, r.height()));
                        painter.with_clip_rect(ur).rect_filled(r, round, theme::with_alpha(seg.color, 0.78));
                    }
                }
            }
            ui.painter().rect_stroke(r, round, if selected { Stroke::new(2.0, if p.dark { Color32::WHITE } else { p.accent }) } else { Stroke::new(1.0, theme::with_alpha(p.text, 0.12)) });
            if r.width() > 54.0 {
                let fg = if seg.free { p.weak } else { p.text };
                let name = w::fit(&painter, &seg.name, 12.5, r.width() - 16.0);
                painter.text(pos2(r.left() + 9.0, r.top() + 20.0), Align2::LEFT_CENTER, name, theme::regular(12.5), fg);
                let size = w::fit(&painter, &fmt_size(seg.size), 11.5, r.width() - 16.0);
                painter.text(pos2(r.left() + 9.0, r.top() + 38.0), Align2::LEFT_CENTER, size, theme::regular(11.5), theme::with_alpha(fg, 0.72));
            }
            if resp.clicked() || resp.secondary_clicked() {
                app.sel = seg.target.clone();
            }
            let resp = resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(seg.tip.clone());
            resp.context_menu(|ui| {
                ui.set_min_width(270.0);
                if seg.target == Target::Disk {
                    app.disk_menu(ui, acts);
                } else {
                    app.partition_menu(ui, acts);
                }
            });
        }
        // Leyenda.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(16.0, 6.0);
            // Cada entrada es un único elemento de tamaño conocido: así la leyenda salta
            // de línea en vez de salirse de la tarjeta.
            for seg in &segs {
                w::legend_item(ui, &p, if seg.free { p.faint } else { seg.color }, !seg.free, &seg.name, &fmt_size(seg.size), 12.0);
            }
        });
    });
}

fn usage_fraction(v: &Volume) -> Option<f32> {
    match (v.used, v.fs_size) {
        (Some(u), Some(t)) if t > 0 => Some((u as f64 / t as f64) as f32),
        _ => None,
    }
}

/// Tarjeta de capacidad de un volumen montado.
fn capacity(ui: &mut Ui, p: &Palette, v: &Volume, color: Color32) {
    let (Some(used), Some(total)) = (v.used, v.fs_size) else { return };
    let free = total.saturating_sub(used);
    let frac = if total > 0 { used as f32 / total as f32 } else { 0.0 };
    w::card(ui, p, |ui| {
        ui.spacing_mut().item_spacing.y = 10.0;
        ui.horizontal(|ui| {
            w::strong(ui, t("Capacidad"), 14.0, p.text);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                w::label(ui, &tr!("{percent} % usado", percent = fmt_decimal(f64::from(frac) * 100.0, 0)), 12.5, p.weak);
            });
        });
        let bar_color = if frac > 0.92 { p.danger } else if frac > 0.8 { p.warn } else { color };
        w::bar(ui, p, frac, bar_color, 12.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 26.0;
            for (name, value, c) in [(t("Usado"), used, bar_color), (t("Libre"), free, p.faint), (t("Total"), total, Color32::TRANSPARENT)] {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    if c != Color32::TRANSPARENT {
                        let (r, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.5, c);
                    }
                    w::label(ui, name, 12.5, p.weak);
                    w::strong(ui, &fmt_size(value), 13.0, p.text);
                });
            }
        });
    });
}

/// Reparte las filas de información en dos columnas.
fn info_card(ui: &mut Ui, p: &Palette, title: &str, rows: &[(&str, String)]) {
    let rows: Vec<&(&str, String)> = rows.iter().filter(|(_, v)| !v.is_empty()).collect();
    w::card(ui, p, |ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        w::strong(ui, title, 14.0, p.text);
        ui.add_space(4.0);
        let two = ui.available_width() > 640.0;
        if two {
            let half = rows.len().div_ceil(2);
            ui.columns(2, |cols| {
                for (c, chunk) in [&rows[..half], &rows[half..]].into_iter().enumerate() {
                    let ui = &mut cols[c];
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if c == 0 {
                        ui.set_max_width(ui.available_width() - 12.0);
                    }
                    for (k, v) in chunk {
                        w::info_row(ui, p, k, v);
                    }
                }
            });
        } else {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (k, v) in rows {
                w::info_row(ui, p, k, v);
            }
        }
    });
}

fn disk_cards(app: &App, ui: &mut Ui, d: &Disk) {
    let p = app.p;
    if d.table == Table::None {
        capacity(ui, &p, &d.vol, theme::fs_color(&d.vol.fs));
    }
    let parts = d.partitions.iter().filter(|x| x.kind != PartKind::Extended).count();
    let mut rows: Vec<(&str, String)> = vec![
        (t("Dispositivo"), d.path.clone()),
        (t("Modelo"), [d.vendor.trim(), d.model.trim()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ")),
        (t("Número de serie"), d.serial.clone()),
        (t("Firmware"), d.firmware.clone()),
        (t("Conexión"), d.bus.name().to_string()),
        (t("Tipo"), if d.bus == nucleo::model::Bus::Image { t("Imagen de disco").into() } else if d.rotational { t("Disco duro (HDD)").into() } else { t("Estado sólido (SSD)").into() }),
        (t("Capacidad"), bytes_exact(d.size)),
        (t("Tabla de particiones"), d.table.long_name().to_string()),
    ];
    if d.table != Table::None {
        rows.push((t("Particiones"), parts.to_string()));
        rows.push((t("Sin asignar"), fmt_size(d.unallocated())));
    } else if !d.vol.fs.is_empty() {
        rows.push((t("Sistema de archivos"), d.vol.fs_name()));
        rows.push((t("Nombre"), d.vol.label.clone()));
        rows.push((t("Montado en"), d.vol.mountpoints.join(", ")));
    }
    rows.push((t("Tamaño de sector"), if d.sector == d.phys_sector { tr!("{size} bytes", size = d.sector) } else { tr!("{size} bytes (físico {physical})", size = d.sector, physical = d.phys_sector) }));
    rows.push((t("Externo"), yes_no(d.external())));
    rows.push((t("Solo lectura"), yes_no(d.read_only)));
    if let Some(f) = &d.image_file {
        rows.push((t("Archivo de imagen"), f.clone()));
    }
    info_card(ui, &p, t("Información del disco"), &rows);
}

fn partition_cards(app: &App, ui: &mut Ui, d: &Disk, part: &Partition, acts: &mut Vec<Act>) {
    let p = app.p;
    capacity(ui, &p, &part.vol, theme::fs_color(&part.vol.fs));
    if part.vol.fs_size.is_none() && !part.vol.fs.is_empty() && part.vol.fs != "swap" && part.vol.holders.is_empty() && !d.demo {
        w::card(ui, &p, |ui| {
            ui.horizontal(|ui| {
                w::label(ui, t("Monta el volumen para ver cuánto espacio tiene ocupado."), 13.0, p.weak);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if w::button(ui, &p, t("Montar"), w::Kind::Plain, app.can(&Act::Mount).is_ok()).clicked() {
                        acts.push(Act::Mount);
                    }
                });
            });
        });
    }
    let sector = d.sector.max(1);
    let mut rows: Vec<(&str, String)> = vec![
        (t("Dispositivo"), part.path.clone()),
        (t("Sistema de archivos"), part.vol.fs_name()),
        (t("Nombre"), part.vol.label.clone()),
        (t("Montado en"), part.vol.mountpoints.iter().map(|m| if m == "[SWAP]" { t("Intercambio activo").to_string() } else { m.clone() }).collect::<Vec<_>>().join(", ")),
        (t("Tamaño"), bytes_exact(part.size)),
        (t("Tipo de partición"), part.type_name.clone()),
        (t("Nombre de la partición"), part.part_label.clone()),
        (t("Número"), match part.kind {
            PartKind::Logical => tr!("{number} (lógica)", number = part.number),
            PartKind::Extended => tr!("{number} (extendida)", number = part.number),
            PartKind::Primary if d.table == Table::Mbr => tr!("{number} (primaria)", number = part.number),
            _ => part.number.to_string(),
        }),
        (t("Inicio"), tr!("{size} (sector {sector})", size = fmt_size(part.start), sector = part.start / sector)),
        (t("Fin"), tr!("{size} (sector {sector})", size = fmt_size(part.end()), sector = (part.end() / sector).saturating_sub(1))),
        ("UUID", part.vol.uuid.clone()),
        (t("UUID de la partición"), part.part_uuid.clone()),
    ];
    if d.table == Table::Mbr {
        rows.push((t("Arranque"), yes_no(part.bootable)));
    }
    info_card(ui, &p, t("Información del volumen"), &rows);
    if !part.vol.holders.is_empty() {
        w::card(ui, &p, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            w::strong(ui, t("Contiene"), 14.0, p.text);
            ui.add_space(8.0);
            for h in &part.vol.holders {
                let kind = match h.kind.as_str() {
                    "crypt" => t("Volumen cifrado abierto"),
                    "lvm" => t("Volumen lógico LVM"),
                    k if k.starts_with("raid") => "RAID",
                    _ => t("Dispositivo"),
                };
                let (size, fs) = (fmt_size(h.size), nucleo::model::fs_display(&h.fs));
                let v = match h.mountpoints.first() {
                    Some(m) => tr!("{size} · {fs} · montado en {path}", size = size, fs = fs, path = m),
                    None => format!("{size} · {fs}"),
                };
                w::info_row(ui, &p, &format!("{kind} ({})", h.name), &v);
            }
        });
    }
}

fn free_card(app: &App, ui: &mut Ui, d: &Disk, start: u64, size: u64, logical: bool, acts: &mut Vec<Act>) {
    let p = app.p;
    w::card(ui, &p, |ui| {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                w::strong(ui, t("Espacio sin asignar"), 14.0, p.text);
                w::label(ui, t("Puedes crear aquí una partición nueva o ampliar la partición anterior."), 13.0, p.weak);
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let state = app.can(&Act::NewPartition);
                let r = w::button(ui, &p, t("Nueva partición…"), w::Kind::Primary, state.is_ok());
                match state {
                    Ok(()) => {
                        if r.clicked() {
                            acts.push(Act::NewPartition);
                        }
                    }
                    Err(why) => {
                        r.on_hover_text(why);
                    }
                }
            });
        });
    });
    let sector = d.sector.max(1);
    let rows: Vec<(&str, String)> = vec![
        (t("Tamaño"), bytes_exact(size)),
        (t("Inicio"), tr!("{size} (sector {sector})", size = fmt_size(start), sector = start / sector)),
        (t("Fin"), tr!("{size} (sector {sector})", size = fmt_size(start + size), sector = ((start + size) / sector).saturating_sub(1))),
        (t("Zona"), if d.table == Table::Mbr { if logical { t("Dentro de la partición extendida").into() } else { t("Primaria").to_string() } } else { String::new() }),
    ];
    info_card(ui, &p, t("Información del hueco"), &rows);
}
