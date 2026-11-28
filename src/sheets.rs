//! Hojas (diálogos) de la aplicación: una por acción, todas con la misma estructura:
//! icono y título, explicación breve, campos, y los botones abajo a la derecha.

use crate::app::{Act, App, Target};
use crate::icons::Icon;
use crate::jobs::{self, lock};
use crate::theme::{self, Palette};
use crate::tool_sheets::ToolSheet;
use crate::widgets::{self as w, Kind};
use egui::{vec2, Align, Color32, Context, Key, Layout, Rounding, Sense, Stroke, Ui};
use nucleo::fmt_size;
use nucleo::model::{Disk, Table};
use nucleo::ops::{self, Fs, Op};
use nucleo::{t, tkey, tr, trn, GIB, MIB};
use std::path::PathBuf;

pub enum Sheet {
    Erase { table: Table, fs: Fs, label: String },
    NewPart { start: u64, max: u64, size: u64, fs: Fs, label: String },
    Format { number: Option<u32>, name: String, fs: Fs, label: String },
    Resize { number: u32, name: String, old: u64, min: u64, max: u64, size: u64, used: Option<u64> },
    Rename { number: Option<u32>, fs: Fs, label: String },
    Delete { number: u32, name: String },
    FirstAid { number: Option<u32>, name: String, mounted: bool },
    RestoreTable { file: PathBuf },
    Message { ok: bool, title: String, body: String, details: Vec<String>, show_details: bool },
    Image(Box<crate::image_sheet::ImageSheet>),
    Tool(Box<ToolSheet>),
    Files(Box<crate::files_view::FilesSheet>),
    Shortcuts,
    About,
}

/// Qué hacer al terminar de dibujar una hoja.
pub enum Outcome {
    Keep,
    Close,
    /// Cerrar y ejecutar la operación sobre el disco actual.
    Run(Op),
}

/// Tiempo, en milisegundos, que un trabajo rápido (montar, expulsar) puede durar sin
/// que se muestre su hoja de progreso.
pub const QUIET_JOB_MS: u128 = 700;

/// ¿Sigue siendo `b` el mismo disco, con las mismas particiones, que `a`? No mira los
/// montajes: montar o desmontar algo no cambia a qué disco se refiere una hoja.
pub fn same_target(a: &Disk, b: &Disk) -> bool {
    a.path == b.path
        && a.size == b.size
        && a.serial == b.serial
        && a.model == b.model
        && a.table == b.table
        && a.partitions.len() == b.partitions.len()
        && a.partitions.iter().zip(&b.partitions).all(|(x, y)| x.number == y.number && x.path == y.path && x.start == y.start && x.size == y.size)
}

pub fn default_fs(disk: &Disk) -> Fs {
    let prefer = if disk.external() { [Fs::ExFat, Fs::Fat32, Fs::Ext4] } else { [Fs::Ext4, Fs::ExFat, Fs::Fat32] };
    prefer.into_iter().find(|f| f.available()).unwrap_or(Fs::Unformatted)
}

impl App {
    /// Abre la hoja que corresponde a una acción (ya comprobada con `can`).
    pub fn open_sheet(&mut self, ctx: &Context, act: Act) {
        let Some(d) = self.disk().cloned() else {
            match act {
                Act::Shortcuts => self.sheet = Some(Sheet::Shortcuts),
                Act::About => self.sheet = Some(Sheet::About),
                Act::OpenImage => self.pick_image(ctx),
                _ => {}
            }
            return;
        };
        let part = self.part().map(|(i, p)| (i, p.clone()));
        // Volumen objetivo: la partición o el disco entero sin tabla.
        let (number, vol, name) = match &part {
            Some((_, p)) => (Some(p.number), p.vol.clone(), p.display_name()),
            None => (None, d.vol.clone(), d.display_name()),
        };
        // «Sin formato» no cuenta como formato actual: «Formatear» propone uno de verdad.
        let cur_fs = Fs::from_id(&vol.fs).filter(|f| *f != Fs::Unformatted && f.available());
        self.sheet = match act {
            Act::Shortcuts => Some(Sheet::Shortcuts),
            Act::About => Some(Sheet::About),
            Act::OpenImage => {
                self.pick_image(ctx);
                None
            }
            Act::Erase => Some(Sheet::Erase { table: if d.table == Table::Mbr { Table::Mbr } else { Table::Gpt }, fs: default_fs(&d), label: String::new() }),
            Act::NewPartition => self.best_free().map(|(start, size, _)| Sheet::NewPart { start, max: size, size, fs: default_fs(&d), label: String::new() }),
            Act::Format => Some(Sheet::Format { number, name, fs: cur_fs.unwrap_or_else(|| default_fs(&d)), label: vol.label.clone() }),
            // Sin formato (solo llega aquí en GPT) el nombre es el de la partición.
            Act::Rename => Fs::from_id(&vol.fs).map(|fs| Sheet::Rename {
                number,
                fs,
                label: if fs == Fs::Unformatted { part.as_ref().map(|(_, x)| x.part_label.clone()).unwrap_or_default() } else { vol.label.clone() },
            }),
            Act::Delete => part.as_ref().map(|(_, p)| Sheet::Delete { number: p.number, name }),
            Act::Resize => part.as_ref().and_then(|(i, p)| match ops::resize_limits(&d, *i) {
                Ok((min, max)) => Some(Sheet::Resize { number: p.number, name: name.clone(), old: p.size, min, max, size: p.size, used: p.vol.used }),
                Err(e) => {
                    self.toast(e, false);
                    None
                }
            }),
            Act::FirstAid => Some(Sheet::FirstAid { number, name, mounted: vol.mounted() }),
            Act::BackupTable => {
                self.backup_table(ctx, &d);
                None
            }
            Act::RestoreTable => rfd::FileDialog::new().set_title(t("Copia de la tabla de particiones")).add_filter(t("Tabla de particiones"), &["tabla", "sfdisk", "txt"]).add_filter(t("Todos los archivos"), &["*"]).pick_file().map(|file| Sheet::RestoreTable { file }),
            Act::CreateImage | Act::RestoreImage | Act::CloneDisk => crate::image_sheet::ImageSheet::open(self, &act).map(|s| Sheet::Image(Box::new(s))),
            Act::Smart | Act::Speed | Act::Surface | Act::Recover => ToolSheet::open(self, ctx, &act).map(|s| Sheet::Tool(Box::new(s))),
            _ => None,
        };
        self.sheet_origin = self.sheet.as_ref().map(|_| (d, self.sel.clone()));
    }

    fn pick_image(&mut self, ctx: &Context) {
        let file = rfd::FileDialog::new()
            .set_title(t("Abrir imagen de disco"))
            .add_filter(t("Imágenes de disco"), &["img", "iso", "raw", "bin", "dd", "image"])
            .add_filter(t("Todos los archivos"), &["*"])
            .pick_file();
        if let Some(f) = file {
            self.attach_image(ctx, f.to_string_lossy().into_owned());
        }
    }

    fn backup_table(&mut self, ctx: &Context, d: &Disk) {
        let suggested = format!("tabla-{}.tabla", d.name);
        let Some(file) = rfd::FileDialog::new().set_title(t("Guardar la tabla de particiones")).set_file_name(suggested).save_file() else { return };
        let mut job = jobs::operation(&self.helper, ctx, d.clone(), Op::BackupTable { file: file.clone() });
        job.rescan = false;
        job.quiet = true;
        job.title = t("Guardando la tabla de particiones…").into();
        self.job = Some(job);
    }

    /// Recoge el resultado del trabajo en curso cuando termina.
    pub fn poll_job(&mut self, ctx: &Context) {
        let Some(job) = &self.job else { return };
        let Some(result) = lock(&job.state).result.clone() else {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
            return;
        };
        let job = self.job.take().expect("hay trabajo");
        let log = lock(&job.state).log.clone();
        if job.rescan {
            self.start_scan(ctx);
        }
        if let Some(found) = self.attach_result.take() {
            if let Some(dev) = lock(&found).clone() {
                self.select_when_found = Some(dev);
            }
        }
        match result {
            Ok(text) => {
                if job.quiet {
                    self.toast(if text.is_empty() { t("Hecho").to_string() } else { text }, true);
                } else {
                    self.sheet = Some(Sheet::Message { ok: true, title: t("Operación terminada").into(), body: if text.is_empty() { job.title.clone() } else { text }, details: log, show_details: false });
                }
            }
            Err(e) => {
                self.sheet = Some(Sheet::Message { ok: false, title: t("No se ha podido completar").into(), body: e, details: log, show_details: false });
            }
        }
    }

    pub fn show_sheet(&mut self, ctx: &Context) {
        let p = self.p;
        // Un trabajo en marcha tiene prioridad: muestra su progreso.
        if self.job.is_some() {
            self.esc_busy = false;
            self.job_sheet(ctx);
            return;
        }
        // Lo mismo una copia, un traslado o una eliminación de archivos.
        if self.files.task_visible() {
            self.esc_busy = false;
            self.files_task_sheet(ctx);
            return;
        }
        let Some(mut sheet) = self.sheet.take() else {
            self.esc_busy = false;
            return;
        };
        // Las hojas informativas no dependen de ningún disco, y las que ya están
        // trabajando lo hacen sobre el dispositivo que abrieron.
        let unbound = matches!(sheet, Sheet::Shortcuts | Sheet::About | Sheet::Message { .. } | Sheet::Files(_));
        let started = match &sheet {
            Sheet::Image(s) => s.started(),
            Sheet::Tool(t) => t.started(),
            _ => false,
        };
        if !unbound && !started {
            // La hoja vale solo para el disco y la selección con los que se abrió. Si la
            // lista ha cambiado por debajo, se cierra sin ejecutar nada.
            let same = matches!((&self.sheet_origin, self.disk()), (Some((d0, sel0)), Some(d)) if *sel0 == self.sel && same_target(d0, d));
            if !same {
                self.sheet_origin = None;
                self.esc_busy = false;
                self.toast(t("El disco ha cambiado o se ha desconectado: la acción se ha cancelado."), false);
                return;
            }
        }
        let disk = self.disk().cloned().unwrap_or_default();
        let width = match &sheet {
            // Ancha: en los idiomas de frases largas (francés, alemán) cada atajo cabe
            // en una línea y la lista entra entera en la ventana inicial.
            Sheet::Shortcuts => 700.0,
            Sheet::Tool(t) => t.width(),
            Sheet::Image(_) => 520.0,
            _ => 470.0,
        };
        let closable = match &sheet {
            Sheet::Image(s) => !s.running(),
            Sheet::Tool(t) => !t.running(),
            _ => true,
        };
        let mut outcome = Outcome::Keep;
        // Esc pertenece primero al control que lo esté usando: un desplegable abierto o
        // un campo en edición. El foco hay que mirarlo en el fotograma anterior, porque
        // al llegar Esc ya se ha soltado.
        let esc_taken = self.esc_busy || ctx.memory(|m| m.any_popup_open());
        frame(ctx, &p, width, |ui| {
            outcome = match &mut sheet {
                Sheet::Erase { table, fs, label } => erase(ui, &p, &disk, table, fs, label),
                Sheet::NewPart { start, max, size, fs, label } => new_part(ui, &p, &disk, *start, *max, size, fs, label),
                Sheet::Format { number, name, fs, label } => format(ui, &p, &disk, *number, name, fs, label),
                Sheet::Resize { number, name, old, min, max, size, used } => resize(ui, &p, &disk, *number, name, *old, *min, *max, size, *used),
                Sheet::Rename { number, fs, label } => rename(ui, &p, &disk, *number, *fs, label),
                Sheet::Delete { number, name } => delete(ui, &p, &disk, *number, name),
                Sheet::FirstAid { number, name, mounted } => first_aid(ui, &p, &disk, *number, name, *mounted),
                Sheet::RestoreTable { file } => restore_table(ui, &p, &disk, file),
                Sheet::Message { ok, title, body, details, show_details } => message(ui, &p, *ok, title, body, details, show_details),
                Sheet::Image(s) => s.show(self, ui),
                Sheet::Tool(t) => t.show(self, ui),
                Sheet::Files(f) => f.show(self, ui),
                Sheet::Shortcuts => shortcuts(ui, &p),
                Sheet::About => about(ui, &p),
            };
        });
        // Se consume siempre, para que no llegue a nadie más; solo cierra la hoja si
        // ningún control interior la estaba usando.
        let esc = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        if closable && esc && !esc_taken && matches!(outcome, Outcome::Keep) {
            outcome = Outcome::Close;
        }
        self.esc_busy = matches!(outcome, Outcome::Keep) && (ctx.wants_keyboard_input() || ctx.memory(|m| m.any_popup_open()));
        match outcome {
            Outcome::Keep => self.sheet = Some(sheet),
            Outcome::Close => {
                if let Sheet::Image(s) = &sheet {
                    if s.changed_disks() {
                        self.start_scan(ctx);
                    }
                }
            }
            Outcome::Run(op) => {
                if let Err(e) = ops::validate(&disk, &op) {
                    self.sheet = Some(Sheet::Message { ok: false, title: t("No se puede hacer").into(), body: e, details: Vec::new(), show_details: false });
                } else {
                    let quiet = matches!(op, Op::SetLabel { .. });
                    if matches!(op, Op::Delete { .. }) {
                        self.sel = Target::Disk;
                    }
                    let mut job = jobs::operation(&self.helper, ctx, disk, op);
                    job.quiet = quiet;
                    self.job = Some(job);
                }
            }
        }
    }

    fn job_sheet(&mut self, ctx: &Context) {
        let p = self.p;
        let Some(job) = &mut self.job else { return };
        // Los trabajos rápidos (montar, expulsar) no muestran hoja salvo que tarden.
        if job.quiet && job.started.elapsed().as_millis() < QUIET_JOB_MS {
            return;
        }
        let (step, log) = {
            let st = lock(&job.state);
            (st.step.clone(), st.log.clone())
        };
        let title = job.title.clone();
        let secs = job.started.elapsed().as_secs();
        let mut show_log = job.show_log;
        frame(ctx, &p, 470.0, |ui| {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(26.0).color(p.accent));
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    w::strong(ui, &title, 15.5, p.text);
                    w::wrapped(ui, &step, 13.0, p.weak);
                });
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                w::label(ui, &format!("{}:{:02}", secs / 60, secs % 60), 12.0, p.faint);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !log.is_empty() && ui.add(egui::Label::new(egui::RichText::new(if show_log { t("Ocultar detalles") } else { t("Mostrar detalles") }).size(12.5).color(p.accent_text)).selectable(false).sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        show_log = !show_log;
                    }
                });
            });
            if show_log {
                log_box(ui, &p, &log);
            }
            w::label(ui, t("No desconectes el disco ni cierres la aplicación."), 12.0, p.faint);
        });
        if let Some(job) = &mut self.job {
            job.show_log = show_log;
        }
    }
}

// ---------------------------------------------------------------------- piezas

/// Marco de una hoja: velo sobre la ventana y panel centrado.
pub fn frame(ctx: &Context, p: &Palette, width: f32, add: impl FnOnce(&mut Ui)) {
    let screen = ctx.screen_rect();
    egui::Window::new("hoja")
        .title_bar(false)
        .resizable(false)
        .collapsible(false)
        .movable(false)
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, -10.0])
        .fixed_size([width, 0.0])
        .frame(egui::Frame::none().fill(p.popover).stroke(Stroke::new(1.0, p.border_strong)).rounding(Rounding::same(theme::RADIUS)).inner_margin(egui::Margin::same(22.0)).shadow(egui::Shadow { offset: vec2(0.0, 18.0), blur: 50.0, spread: 0.0, color: Color32::from_black_alpha(if p.dark { 130 } else { 70 }) }))
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 12.0;
            add(ui);
        });
    // El velo se crea después de la hoja: así, en el recorrido del tabulador, los
    // controles de la hoja van antes que él y que la ventana de debajo. Se pinta en una
    // capa inferior, de modo que el orden de creación no cambia lo que se ve.
    let veil = egui::Area::new(egui::Id::new("velo")).order(egui::Order::Middle).fixed_pos(screen.min).show(ctx, |ui| {
        ui.painter().rect_filled(screen, Rounding::ZERO, p.veil);
        // Absorbe los clics para que no lleguen a la ventana de debajo, sin ser una
        // parada del tabulador.
        ui.interact(screen, ui.id().with("tapa"), Sense { click: true, drag: true, focusable: false });
    });
    // El propio velo tampoco se queda con el foco de teclado.
    ctx.memory_mut(|m| m.surrender_focus(veil.response.id));
}

pub fn head(ui: &mut Ui, p: &Palette, icon: Icon, color: Color32, title: &str, text: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        w::badge(ui, icon, color, 44.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            w::strong(ui, title, 16.0, p.text);
            if !text.is_empty() {
                w::wrapped(ui, text, 13.0, p.weak);
            }
        });
    });
}

/// Fila de formulario: etiqueta a la izquierda y control a la derecha.
pub fn field(ui: &mut Ui, p: &Palette, name: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(118.0, 30.0), Sense::hover());
        ui.painter().text(r.right_center() - vec2(6.0, 0.0), egui::Align2::RIGHT_CENTER, name, theme::regular(13.0), p.weak);
        add(ui);
    });
}

/// Botones del pie: devuelve (cancelar, aceptar). Intro acepta si está habilitado.
pub fn buttons(ui: &mut Ui, p: &Palette, accept: &str, kind: Kind, enabled: bool) -> (bool, bool) {
    let mut out = (false, false);
    ui.add_space(4.0);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        out.1 = w::button(ui, p, accept, kind, enabled).clicked();
        out.0 = w::button(ui, p, t("Cancelar"), Kind::Plain, true).clicked();
    });
    // Intro solo confirma acciones no destructivas: las de borrar exigen el clic.
    if enabled && kind != Kind::Danger && !ui.ctx().wants_keyboard_input() && ui.input(|i| i.key_pressed(Key::Enter)) {
        out.1 = true;
    }
    out
}

pub fn log_box(ui: &mut Ui, p: &Palette, log: &[String]) {
    egui::Frame::none().fill(p.field).stroke(Stroke::new(1.0, p.border)).rounding(Rounding::same(8.0)).inner_margin(egui::Margin::same(10.0)).show(ui, |ui| {
        egui::ScrollArea::vertical().max_height(190.0).auto_shrink([false, true]).stick_to_bottom(true).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for l in log {
                ui.add(egui::Label::new(egui::RichText::new(l).font(theme::mono(12.0)).color(p.weak)).wrap());
            }
        });
    });
}

fn fs_combo(ui: &mut Ui, id: &str, fs: &mut Fs, allow_none: bool) {
    egui::ComboBox::from_id_salt(id).width(250.0).selected_text(fs.name()).show_ui(ui, |ui| {
        for f in Fs::ALL {
            if f == Fs::Unformatted && !allow_none {
                continue;
            }
            let ok = f.available();
            let r = ui.add_enabled(ok, egui::SelectableLabel::new(*fs == f, f.name()));
            if r.clicked() {
                *fs = f;
            }
            if !ok {
                if let Some(prog) = f.mkfs_program() {
                    r.on_disabled_hover_text(nucleo::sys::Tools::install_hint(prog));
                }
            }
        }
    });
}

fn fs_note(fs: Fs) -> &'static str {
    match fs {
        Fs::Ext4 => t("El formato habitual de Linux. No se lee desde Windows ni macOS."),
        Fs::Fat32 => t("Compatible con casi todo. Los archivos no pueden pasar de 4 GB."),
        Fs::ExFat => t("Para memorias y discos externos: funciona en Linux, Windows y macOS."),
        Fs::Ntfs => t("El formato de Windows. Linux lo lee y escribe."),
        Fs::Btrfs => t("Formato moderno de Linux con instantáneas y compresión."),
        Fs::Xfs => t("Formato de Linux pensado para archivos muy grandes."),
        Fs::Swap => t("Memoria de intercambio para Linux."),
        Fs::Unformatted => t("Se crea la partición vacía, sin formato."),
    }
}

/// Campo «Nombre». Sin formato no hay etiqueta que poner, salvo que `part_name` indique
/// que lo que se edita es el nombre de la partición en la tabla GPT.
fn label_field(ui: &mut Ui, p: &Palette, fs: Fs, label: &mut String, part_name: bool) -> Result<String, String> {
    let max = fs.max_label();
    let locked = fs == Fs::Unformatted && !part_name;
    field(ui, p, t("Nombre"), |ui| {
        ui.add_enabled_ui(!locked, |ui| {
            w::text_field(ui, label, t("Sin nombre"), 250.0);
        });
    });
    if locked {
        return Ok(String::new());
    }
    let res = ops::clean_label(fs, label);
    if let Err(e) = &res {
        field(ui, p, "", |ui| {
            w::label(ui, e, 12.0, p.warn);
        });
    } else if label.chars().count() > max {
        field(ui, p, "", |ui| {
            w::label(ui, &trn!(max, "Máximo {n} carácter", "Máximo {n} caracteres"), 12.0, p.warn);
        });
    }
    res
}

/// Deslizador de tamaño en pasos de 1 MiB, con campo numérico en GB o MB.
fn size_control(ui: &mut Ui, p: &Palette, size: &mut u64, min: u64, max: u64) {
    let (lo, hi) = (min.div_ceil(MIB).max(1), (max / MIB).max(1));
    let mut mib = (*size / MIB).clamp(lo.min(hi), hi);
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().slider_width = 196.0;
            ui.add(egui::Slider::new(&mut mib, lo.min(hi)..=hi).show_value(false).logarithmic(false));
            if hi >= 2048 {
                let mut gb = mib as f64 / 1024.0;
                // El separador decimal del idioma, como en el resto de la interfaz; al
                // escribir valen tanto la coma como el punto.
                let field = egui::DragValue::new(&mut gb)
                    .speed(0.05)
                    .range(lo as f64 / 1024.0..=hi as f64 / 1024.0)
                    .suffix(" GB")
                    .custom_formatter(|v, _| nucleo::i18n::fmt_decimal(v, 2))
                    .custom_parser(parse_decimal);
                if ui.add(field).changed() {
                    mib = (gb * 1024.0).round() as u64;
                }
            } else {
                ui.add(egui::DragValue::new(&mut mib).speed(1.0).range(lo.min(hi)..=hi).suffix(" MB"));
            }
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            w::label(ui, &tr!("Mínimo {size}", size = fmt_size(lo * MIB)), 11.5, p.faint);
            w::label(ui, &tr!("Máximo {size}", size = fmt_size(hi * MIB)), 11.5, p.faint);
        });
    });
    *size = mib.clamp(lo.min(hi), hi) * MIB;
}

/// Lee un número escrito con coma o con punto decimal.
fn parse_decimal(text: &str) -> Option<f64> {
    text.trim().replace(',', ".").parse::<f64>().ok().filter(|v| v.is_finite())
}

// ---------------------------------------------------------------------- hojas

fn erase(ui: &mut Ui, p: &Palette, d: &Disk, table: &mut Table, fs: &mut Fs, label: &mut String) -> Outcome {
    head(ui, p, Icon::Erase, p.danger, &tr!("¿Borrar «{name}»?", name = d.display_name()), &tr!("Se eliminarán todas las particiones y todos los datos del disco ({size}). Esta acción no se puede deshacer.", size = fmt_size(d.size)));
    let clean = label_field(ui, p, *fs, label, false);
    field(ui, p, t("Formato"), |ui| fs_combo(ui, "fs-borrar", fs, true));
    field(ui, p, "", |ui| {
        // Al borrar, «Sin formato» no crea ninguna partición: queda solo la tabla vacía.
        let note = if *fs == Fs::Unformatted { t("El disco queda vacío: solo con la tabla de particiones, sin ninguna partición.") } else { fs_note(*fs) };
        w::wrapped(ui, note, 12.0, p.faint);
    });
    field(ui, p, t("Esquema"), |ui| {
        egui::ComboBox::from_id_salt("tabla").width(250.0).selected_text(table.long_name()).show_ui(ui, |ui| {
            ui.selectable_value(table, Table::Gpt, Table::Gpt.long_name());
            ui.selectable_value(table, Table::Mbr, Table::Mbr.long_name());
        });
    });
    field(ui, p, "", |ui| {
        w::wrapped(ui, if *table == Table::Gpt { t("GPT es el esquema actual: recomendado salvo para equipos muy antiguos.") } else { t("MBR solo hace falta para equipos antiguos; admite hasta 2 TB.") }, 12.0, p.faint);
    });
    let op = clean.ok().map(|label| Op::EraseDisk { table: *table, fs: *fs, label });
    let problem = op.as_ref().and_then(|o| ops::validate(d, o).err());
    if let Some(e) = &problem {
        w::banner(ui, p, Icon::Warning, p.warn, e);
    }
    let (cancel, accept) = buttons(ui, p, t("Borrar"), Kind::Danger, op.is_some() && problem.is_none());
    match (cancel, accept, op) {
        (true, ..) => Outcome::Close,
        (_, true, Some(op)) => Outcome::Run(op),
        _ => Outcome::Keep,
    }
}

fn new_part(ui: &mut Ui, p: &Palette, d: &Disk, start: u64, max: u64, size: &mut u64, fs: &mut Fs, label: &mut String) -> Outcome {
    // Intro dentro de un campo solo valida el campo: no confirma la hoja. Hay que mirarlo
    // antes de dibujar los campos, porque sueltan el foco al recibir la tecla.
    let typing = ui.ctx().wants_keyboard_input();
    head(ui, p, Icon::Plus, p.accent, t("Nueva partición"), &tr!("Se creará en el espacio libre de «{name}» ({size} disponibles).", name = d.display_name(), size = fmt_size(max)));
    let clean = label_field(ui, p, *fs, label, false);
    field(ui, p, t("Formato"), |ui| fs_combo(ui, "fs-nueva", fs, true));
    field(ui, p, "", |ui| {
        w::wrapped(ui, fs_note(*fs), 12.0, p.faint);
    });
    let hi = fs.max_size().map_or(max, |m| m.min(max));
    field(ui, p, t("Tamaño"), |ui| size_control(ui, p, size, fs.min_size().min(hi), hi));
    let op = clean.ok().map(|label| Op::Create { start, size: *size, fs: *fs, label });
    let problem = op.as_ref().and_then(|o| ops::validate(d, o).err());
    if let Some(e) = &problem {
        w::banner(ui, p, Icon::Warning, p.warn, e);
    }
    let (cancel, accept) = buttons(ui, p, t("Crear"), Kind::Primary, op.is_some() && problem.is_none());
    let accept = accept && !(typing && ui.input(|i| i.key_pressed(Key::Enter)));
    match (cancel, accept, op) {
        (true, ..) => Outcome::Close,
        (_, true, Some(op)) => Outcome::Run(op),
        _ => Outcome::Keep,
    }
}

fn format(ui: &mut Ui, p: &Palette, d: &Disk, number: Option<u32>, name: &str, fs: &mut Fs, label: &mut String) -> Outcome {
    head(ui, p, Icon::Erase, p.danger, &tr!("¿Formatear «{name}»?", name = name), t("Se borrará todo su contenido. Las demás particiones del disco no se tocan. Esta acción no se puede deshacer."));
    let clean = label_field(ui, p, *fs, label, false);
    field(ui, p, t("Formato"), |ui| fs_combo(ui, "fs-formato", fs, false));
    field(ui, p, "", |ui| {
        w::wrapped(ui, fs_note(*fs), 12.0, p.faint);
    });
    let op = clean.ok().map(|label| Op::Format { number, fs: *fs, label });
    // «Sin formato» no se puede elegir aquí: solo aparece si no hay instalado ningún
    // programa de formato, y con él no se formatearía nada.
    let problem = if *fs == Fs::Unformatted {
        Some(tr!("No hay ningún formato disponible: faltan los programas que los crean. Pasa el ratón por cada formato de la lista para ver cuál instalar."))
    } else {
        op.as_ref().and_then(|o| ops::validate(d, o).err())
    };
    if let Some(e) = &problem {
        w::banner(ui, p, Icon::Warning, p.warn, e);
    }
    let (cancel, accept) = buttons(ui, p, t("Formatear"), Kind::Danger, op.is_some() && problem.is_none());
    match (cancel, accept, op) {
        (true, ..) => Outcome::Close,
        (_, true, Some(op)) => Outcome::Run(op),
        _ => Outcome::Keep,
    }
}

#[allow(clippy::too_many_arguments)]
fn resize(ui: &mut Ui, p: &Palette, d: &Disk, number: u32, name: &str, old: u64, min: u64, max: u64, size: &mut u64, used: Option<u64>) -> Outcome {
    // Intro dentro del campo del tamaño solo valida el número: no lanza la operación.
    let typing = ui.ctx().wants_keyboard_input();
    head(ui, p, Icon::Resize, p.accent, &tr!("Redimensionar «{name}»", name = name), t("Cambia el tamaño conservando los datos. Conviene tener una copia de seguridad antes de reducir una partición."));
    // Barra: tamaño nuevo frente al máximo posible, con lo ocupado marcado.
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
    ui.painter().rect_filled(rect, Rounding::same(8.0), p.field);
    let frac = |v: u64| (v as f64 / max.max(1) as f64).clamp(0.0, 1.0) as f32;
    let new_rect = egui::Rect::from_min_size(rect.min, vec2(rect.width() * frac(*size), rect.height()));
    ui.painter().rect_filled(new_rect, Rounding::same(8.0), theme::with_alpha(p.accent, 0.45));
    if let Some(u) = used {
        let ur = egui::Rect::from_min_size(rect.min, vec2(rect.width() * frac(u.min(*size)), rect.height()));
        ui.painter().rect_filled(ur, Rounding::same(8.0), theme::with_alpha(p.accent, 0.9));
    }
    ui.painter().rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0, p.border));
    ui.painter().text(rect.left_center() + vec2(10.0, 0.0), egui::Align2::LEFT_CENTER, fmt_size(*size), theme::regular(12.5), p.text);
    if max > *size {
        ui.painter().text(rect.right_center() - vec2(10.0, 0.0), egui::Align2::RIGHT_CENTER, tr!("{size} libres", size = fmt_size(max - *size)), theme::regular(12.0), p.weak);
    }
    field(ui, p, t("Tamaño nuevo"), |ui| size_control(ui, p, size, min, max));
    field(ui, p, t("Tamaño actual"), |ui| {
        // Una sola frase con sus marcadores: el orden de las palabras cambia con el idioma.
        let text = match used {
            Some(u) => tr!("{size} · {used} ocupados", size = fmt_size(old), used = fmt_size(u)),
            None => fmt_size(old),
        };
        w::label(ui, &text, 13.0, p.text);
    });
    let changed = (*size).abs_diff(old) >= MIB;
    let op = Op::Resize { number, new_size: *size };
    let problem = if changed { ops::validate(d, &op).err() } else { None };
    if let Some(e) = &problem {
        w::banner(ui, p, Icon::Warning, p.warn, e);
    } else if *size < old {
        w::banner(ui, p, Icon::Info, p.accent, t("Reducir mueve datos y puede tardar. No interrumpas la operación."));
    }
    let (cancel, accept) = buttons(ui, p, t("Redimensionar"), Kind::Primary, changed && problem.is_none());
    let accept = accept && !(typing && ui.input(|i| i.key_pressed(Key::Enter)));
    if cancel {
        Outcome::Close
    } else if accept {
        Outcome::Run(op)
    } else {
        Outcome::Keep
    }
}

fn rename(ui: &mut Ui, p: &Palette, d: &Disk, number: Option<u32>, fs: Fs, label: &mut String) -> Outcome {
    let text = if fs == Fs::Unformatted {
        t("Esta partición no tiene formato: el nombre se guarda en la tabla de particiones del disco.")
    } else {
        t("El nombre es la etiqueta con la que aparece el volumen en el explorador de archivos.")
    };
    head(ui, p, Icon::Tag, p.accent, t("Cambiar nombre"), text);
    let clean = label_field(ui, p, fs, label, true);
    // El texto ya lo valida el campo; aquí, los impedimentos del volumen.
    let problem = clean.as_ref().ok().and_then(|l| ops::validate(d, &Op::SetLabel { number, label: l.clone() }).err());
    if let Some(e) = &problem {
        w::banner(ui, p, Icon::Warning, p.warn, e);
    }
    let (cancel, accept) = buttons(ui, p, t("Guardar"), Kind::Primary, clean.is_ok() && problem.is_none());
    match (cancel, accept, clean) {
        (true, ..) => Outcome::Close,
        (_, true, Ok(label)) => Outcome::Run(Op::SetLabel { number, label }),
        _ => Outcome::Keep,
    }
}

fn delete(ui: &mut Ui, p: &Palette, d: &Disk, number: u32, name: &str) -> Outcome {
    let op = Op::Delete { number };
    head(ui, p, Icon::Trash, p.danger, &tr!("¿Eliminar «{name}»?", name = name), &op.warning(d));
    let problem = ops::validate(d, &op).err();
    if let Some(e) = &problem {
        w::banner(ui, p, Icon::Warning, p.warn, e);
    }
    let (cancel, accept) = buttons(ui, p, t("Eliminar"), Kind::Danger, problem.is_none());
    if cancel {
        Outcome::Close
    } else if accept {
        Outcome::Run(op)
    } else {
        Outcome::Keep
    }
}

fn first_aid(ui: &mut Ui, p: &Palette, d: &Disk, number: Option<u32>, name: &str, mounted: bool) -> Outcome {
    head(ui, p, Icon::FirstAid, p.ok, &tr!("Primeros auxilios para «{name}»", name = name), t("Comprueba si el sistema de archivos tiene errores. La comprobación no modifica nada; la reparación corrige los errores que encuentre."));
    // Cada botón se habilita solo si el motor admite esa operación; si no, se dice por qué.
    let check = ops::validate(d, &Op::Check { number, repair: false }).err();
    let repair = ops::validate(d, &Op::Check { number, repair: true }).err();
    if let Some(e) = check.as_ref().or(repair.as_ref()) {
        w::banner(ui, p, Icon::Info, p.accent, e);
    } else if mounted {
        w::banner(ui, p, Icon::Info, p.accent, t("Para reparar hay que desmontar el volumen; se hará automáticamente."));
    }
    let mut out = Outcome::Keep;
    ui.add_space(4.0);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if w::button(ui, p, t("Comprobar"), Kind::Primary, check.is_none()).clicked() {
            out = Outcome::Run(Op::Check { number, repair: false });
        }
        if w::button(ui, p, t("Reparar"), Kind::Plain, repair.is_none()).clicked() {
            out = Outcome::Run(Op::Check { number, repair: true });
        }
        if w::button(ui, p, t("Cancelar"), Kind::Plain, true).clicked() {
            out = Outcome::Close;
        }
    });
    out
}

fn restore_table(ui: &mut Ui, p: &Palette, d: &Disk, file: &PathBuf) -> Outcome {
    let op = Op::RestoreTable { file: file.clone() };
    head(ui, p, Icon::Table, p.danger, t("¿Restaurar la tabla de particiones?"), &tr!("Se sustituirá la tabla de «{name}» por la guardada en {file}. Los datos no se mueven: si las particiones ya no están donde dice la copia, dejarán de ser accesibles.", name = d.display_name(), file = file.display()));
    let problem = ops::validate(d, &op).err();
    if let Some(e) = &problem {
        w::banner(ui, p, Icon::Warning, p.warn, e);
    }
    let (cancel, accept) = buttons(ui, p, t("Restaurar"), Kind::Danger, problem.is_none());
    if cancel {
        Outcome::Close
    } else if accept {
        Outcome::Run(op)
    } else {
        Outcome::Keep
    }
}

fn message(ui: &mut Ui, p: &Palette, ok: bool, title: &str, body: &str, details: &[String], show: &mut bool) -> Outcome {
    head(ui, p, if ok { Icon::Check } else { Icon::Warning }, if ok { p.ok } else { p.warn }, title, body);
    if *show {
        log_box(ui, p, details);
    }
    let mut out = Outcome::Keep;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if w::button(ui, p, t("Aceptar"), Kind::Primary, true).clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
            out = Outcome::Close;
        }
        if !details.is_empty() && w::button(ui, p, if *show { t("Ocultar detalles") } else { t("Mostrar detalles") }, Kind::Plain, true).clicked() {
            *show = !*show;
        }
    });
    out
}

fn shortcuts(ui: &mut Ui, p: &Palette) -> Outcome {
    head(ui, p, Icon::Keyboard, p.accent, t("Atajos de teclado"), t("En la pestaña Archivos, los atajos de discos y particiones no actúan."));
    // La tabla guarda los textos en español; se traducen al dibujarlos. Los nombres de
    // tecla que cambian con el idioma del teclado («Supr», «Intro»…) también.
    let rows: [(&'static str, &'static str); 20] = [
        ("F5 · Ctrl+R", tkey("Actualizar la lista de discos")),
        ("Ctrl+O", tkey("Abrir una imagen de disco")),
        ("Ctrl+I", tkey("Crear imagen del disco o de la partición seleccionada")),
        ("Ctrl+E", tkey("Expulsar el disco o desconectar la imagen")),
        ("Ctrl+N", tkey("Nueva partición (en Archivos, nueva carpeta)")),
        ("Ctrl+F", tkey("Formatear")),
        ("Ctrl+D", tkey("Redimensionar")),
        ("F2", tkey("Cambiar nombre")),
        (tkey("Supr"), tkey("Eliminar la partición (en Archivos, lo seleccionado)")),
        ("Ctrl+M", tkey("Montar o desmontar")),
        ("Ctrl+K", tkey("Primeros auxilios")),
        ("Ctrl+1 · 2 · 3 · 4", tkey("Resumen, Uso del espacio, Sectores y Archivos")),
        (tkey("Arriba · Abajo"), tkey("Recorrer discos y particiones (en Archivos, la lista)")),
        ("Tab", tkey("En Archivos, pasar al otro panel")),
        (tkey("Intro · Retroceso"), tkey("En Archivos, entrar en la carpeta o subir un nivel")),
        ("Ctrl+A", tkey("En Archivos, seleccionar todo")),
        (tkey("Re Pág · Av Pág"), tkey("Sector anterior o siguiente")),
        ("Esc", tkey("Cerrar la hoja abierta")),
        ("F1", tkey("Ver esta lista de atajos")),
        ("Ctrl+Q", tkey("Salir")),
    ];
    // En una ventana baja la lista no cabe entera: se desplaza dentro de la hoja.
    let room = (ui.ctx().screen_rect().height() - 190.0).max(160.0);
    egui::ScrollArea::vertical().max_height(room).min_scrolled_height(room).auto_shrink([false, true]).show(ui, |ui| {
        ui.columns(2, |cols| {
            for (i, (keys, what)) in rows.iter().enumerate() {
                let ui = &mut cols[i % 2];
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    w::pill(ui, t(keys), p.accent_text);
                });
                w::label(ui, t(what), 12.5, p.weak);
                ui.add_space(6.0);
            }
        });
    });
    let mut out = Outcome::Keep;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if w::button(ui, p, t("Cerrar"), Kind::Primary, true).clicked() {
            out = Outcome::Close;
        }
    });
    out
}

fn about(ui: &mut Ui, p: &Palette) -> Outcome {
    let mut out = Outcome::Keep;
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        let tex = ui.ctx().memory_mut(|m| m.data.get_temp::<egui::TextureHandle>(egui::Id::new("icono-app")));
        let tex = tex.unwrap_or_else(|| {
            let img = egui::ColorImage::from_rgba_unmultiplied([192, 192], &crate::icons::app_icon(192));
            let texture = ui.ctx().load_texture("icono-app", img, egui::TextureOptions::LINEAR);
            ui.ctx().memory_mut(|m| m.data.insert_temp(egui::Id::new("icono-app"), texture.clone()));
            texture
        });
        ui.add(egui::Image::new(&tex).fit_to_exact_size(vec2(96.0, 96.0)));
        w::strong(ui, crate::APP_NAME, 22.0, p.text);
        w::label(ui, &tr!("Versión {version}", version = crate::APP_VERSION), 13.0, p.weak);
        ui.add_space(4.0);
        w::wrapped(ui, t("Utilidad de discos para Linux: particiones, formato, imágenes de disco, diagnóstico y recuperación de archivos."), 13.0, p.text);
        ui.add_space(4.0);
        w::label(ui, t("Creado por Rafael Salas"), 13.0, p.text);
        w::label(ui, t("Software libre bajo licencia MIT"), 12.5, p.weak);
        w::label(ui, t("No se conecta a Internet ni envía ningún dato."), 12.5, p.weak);
        ui.add_space(8.0);
        if w::button(ui, p, t("Cerrar"), Kind::Primary, true).clicked() {
            out = Outcome::Close;
        }
    });
    let _ = GIB;
    out
}
