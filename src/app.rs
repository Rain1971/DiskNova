//! Ventana principal: barra lateral con los discos, barra de herramientas, menús y la
//! vista del elemento seleccionado. Todas las acciones pasan por `Act`, de modo que el
//! menú, la barra de herramientas, el menú contextual y los atajos hacen exactamente lo mismo.

use crate::icons::{self, Icon};
use crate::jobs::{self, Job, SharedHelper};
use crate::settings::Settings;
use crate::sheets::Sheet;
use crate::theme::{self, Mode, Palette};
use crate::widgets::{self as w};
use egui::{pos2, vec2, Align, Align2, Color32, Context, CursorIcon, Key, Layout, Modifiers, Rect, Rounding, Sense, Stroke, Ui, ViewportCommand};
use nucleo::model::{Bus, Disk, PartKind, Partition, Segment, Table};
use nucleo::i18n::Lang;
use nucleo::{fmt_size, sys, t, tkey, tr};
use std::collections::HashSet;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Overview,
    Usage,
    Sectors,
    Files,
}

/// Qué está seleccionado dentro del disco actual.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Disk,
    /// Ruta de la partición («/dev/sda1»).
    Part(String),
    /// Hueco libre que empieza en ese byte.
    Free(u64),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Select(String, Target),
    Toggle(String),
    View(View),
    Refresh,
    OpenImage,
    CreateImage,
    RestoreImage,
    CloneDisk,
    Erase,
    BackupTable,
    RestoreTable,
    Eject,
    NewPartition,
    Format,
    Resize,
    Rename,
    Delete,
    Mount,
    Unmount,
    OpenFolder,
    FirstAid,
    ToggleBoot,
    Smart,
    Speed,
    Surface,
    Recover,
    SetMode(Mode),
    SetAccent(usize),
    /// Idioma de la interfaz; `None` es «automático» (el del sistema).
    SetLang(Option<Lang>),
    Shortcuts,
    About,
    Quit,
}

pub struct Toast {
    pub text: String,
    pub ok: bool,
    pub born: Instant,
}

pub struct App {
    pub p: Palette,
    pub settings: Settings,
    /// El compositor desenfoca el fondo: se puede usar cristal de verdad.
    pub glass: bool,
    pub disks: Vec<Disk>,
    pub demo: bool,
    pub loaded: bool,
    pub scan_error: Option<String>,
    pub sel_disk: String,
    pub sel: Target,
    pub collapsed: HashSet<String>,
    pub view: View,
    pub sheet: Option<Sheet>,
    /// Disco y selección para los que se abrió la hoja: si dejan de coincidir con lo
    /// que hay ahora (el disco se desconecta, cambia de nombre o de particiones), la
    /// hoja se cierra en vez de actuar sobre otro disco.
    pub sheet_origin: Option<(Disk, Target)>,
    /// Al final del fotograma anterior había en la hoja un campo en edición o un
    /// desplegable abierto: el siguiente Esc es suyo y no cierra la hoja.
    pub esc_busy: bool,
    pub job: Option<Job>,
    pub toasts: Vec<Toast>,
    pub helper: SharedHelper,
    pub tools: sys::Tools,
    pub usage: crate::usage_view::UsageView,
    pub sectors: crate::sectors::SectorView,
    pub files: crate::files_view::FilesView,
    scan_rx: Option<Receiver<Result<Vec<Disk>, String>>>,
    fingerprint: u64,
    last_check: Instant,
    last_frame: Instant,
    pending_image: Option<String>,
    /// Tras conectar una imagen, seleccionarla cuando aparezca.
    pub select_when_found: Option<String>,
    pub attach_result: Option<Arc<Mutex<Option<String>>>>,
    /// Estado inicial para pruebas y capturas (variable DISKNOVA_PRUEBA).
    script: Option<String>,
}

fn hash_text(parts: &[String]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

/// Huella barata del estado de discos y montajes: si cambia, hay que volver a leer.
fn system_fingerprint() -> u64 {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    hash_text(&[read("/proc/partitions"), read("/proc/self/mounts"), read("/proc/swaps")])
}

/// Ancho de la franja del borde que cambia el tamaño de la ventana.
const RESIZE_EDGE: f32 = 6.0;
/// Nombre del botón que reúne las herramientas que no caben en la barra.
const MORE: &str = tkey("Más");
/// Separación entre botones de la barra de herramientas.
const TOOL_GAP: f32 = 2.0;
/// Hueco mínimo entre el selector de vista y las herramientas.
const VIEWS_GAP: f32 = 16.0;
/// Pestañas del selector de vista, en el orden de Ctrl+1 a Ctrl+4.
const VIEWS: [(Icon, &str); 4] = [(Icon::Info, tkey("Resumen")), (Icon::Chart, tkey("Espacio")), (Icon::Sectors, tkey("Sectores")), (Icon::Folder, tkey("Archivos"))];

/// Reparto de la barra de herramientas para un ancho dado.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ToolbarFit {
    /// El selector de vista se dibuja solo con iconos.
    compact_views: bool,
    /// Cuántas herramientas, por orden, se ven como botón; el resto va al menú «Más».
    shown: usize,
}

/// Decide qué cabe en una fila de `row` píxeles: el selector de vista (`views` de
/// ancho con nombres, `views_compact` solo con iconos), los botones (`widths`) y, si
/// alguno se queda fuera, el botón «Más» (`more`). El selector conserva los nombres
/// mientras quepa a su lado al menos un botón además de «Más».
fn toolbar_fit(row: f32, views: f32, views_compact: f32, widths: &[f32], more: f32) -> ToolbarFit {
    let shown = |avail: f32| -> usize {
        let all: f32 = widths.iter().sum::<f32>() + TOOL_GAP * widths.len().saturating_sub(1) as f32;
        if all <= avail {
            return widths.len();
        }
        let mut used = more;
        let mut n = 0;
        for width in widths {
            if used + TOOL_GAP + width > avail {
                break;
            }
            used += TOOL_GAP + width;
            n += 1;
        }
        n
    };
    let full = shown(row - views - VIEWS_GAP);
    if full > 0 || widths.is_empty() {
        return ToolbarFit { compact_views: false, shown: full };
    }
    ToolbarFit { compact_views: true, shown: shown(row - views_compact - VIEWS_GAP) }
}

pub fn disk_icon(d: &Disk) -> Icon {
    match d.bus {
        Bus::Image => Icon::Image,
        Bus::Usb if d.rotational || d.size > 200 * nucleo::GIB => Icon::External,
        Bus::Usb => Icon::Usb,
        Bus::Mmc => Icon::Card,
        _ if d.external() => Icon::External,
        _ => Icon::Drive,
    }
}

pub fn disk_subtitle(d: &Disk) -> String {
    let mut s = format!("{} · {}", fmt_size(d.size), d.bus.name());
    if d.table != Table::None {
        s.push_str(" · ");
        s.push_str(d.table.name());
    }
    s
}

pub fn part_subtitle(p: &Partition) -> String {
    if p.kind == PartKind::Extended {
        return format!("{} · {}", fmt_size(p.size), t("Extendida"));
    }
    format!("{} · {}", fmt_size(p.size), p.vol.fs_name())
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, demo: bool, image: Option<String>) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        let settings = Settings::load();
        let glass = match std::env::var("DISKNOVA_CRISTAL").ok().as_deref() {
            Some("0") => false,
            Some("1") => true,
            _ => std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some(),
        };
        let p = theme::palette(settings.mode, settings.accent, !glass);
        theme::apply(&cc.egui_ctx, &p);
        let mut app = App {
            p,
            settings,
            glass,
            disks: Vec::new(),
            demo,
            loaded: false,
            scan_error: None,
            sel_disk: String::new(),
            sel: Target::Disk,
            collapsed: HashSet::new(),
            view: View::Overview,
            sheet: None,
            sheet_origin: None,
            esc_busy: false,
            job: None,
            toasts: Vec::new(),
            helper: Arc::new(Mutex::new(None)),
            tools: sys::Tools::detect(),
            usage: Default::default(),
            sectors: Default::default(),
            files: Default::default(),
            scan_rx: None,
            fingerprint: 0,
            last_check: Instant::now(),
            last_frame: Instant::now(),
            pending_image: image,
            select_when_found: None,
            attach_result: None,
            script: std::env::var("DISKNOVA_PRUEBA").ok(),
        };
        app.start_scan(&cc.egui_ctx);
        app
    }

    // ------------------------------------------------------------------ estado

    pub fn restyle(&mut self, ctx: &Context) {
        self.p = theme::palette(self.settings.mode, self.settings.accent, !self.glass);
        theme::apply(ctx, &self.p);
        self.settings.save();
    }

    pub fn toast(&mut self, text: impl Into<String>, ok: bool) {
        self.toasts.push(Toast { text: text.into(), ok, born: Instant::now() });
    }

    pub fn disk(&self) -> Option<&Disk> {
        self.disks.iter().find(|d| d.path == self.sel_disk)
    }

    /// Partición seleccionada, con su índice dentro del disco.
    pub fn part(&self) -> Option<(usize, &Partition)> {
        let Target::Part(path) = &self.sel else { return None };
        let d = self.disk()?;
        d.partitions.iter().enumerate().find(|(_, p)| &p.path == path)
    }

    /// Hueco libre seleccionado: (inicio, tamaño, lógico).
    pub fn free(&self) -> Option<(u64, u64, bool)> {
        let Target::Free(at) = self.sel else { return None };
        nucleo::ops::usable_segments(self.disk()?).into_iter().find_map(|s| match s {
            Segment::Free { start, size, logical } if start == at => Some((start, size, logical)),
            _ => None,
        })
    }

    /// Mayor hueco libre del disco actual (para «Nueva partición» sin hueco seleccionado).
    pub fn best_free(&self) -> Option<(u64, u64, bool)> {
        if let Some(f) = self.free() {
            return Some(f);
        }
        nucleo::ops::usable_segments(self.disk()?)
            .into_iter()
            .filter_map(|s| match s {
                Segment::Free { start, size, logical } => Some((start, size, logical)),
                _ => None,
            })
            .max_by_key(|f| f.1)
    }

    pub fn busy(&self) -> bool {
        self.job.is_some() || self.files.busy()
    }

    /// Hay algo escribiendo que no debe cortarse a medias: un trabajo, una copia de
    /// imagen, el guardado de archivos recuperados o una copia de archivos.
    fn writing(&self) -> bool {
        self.job.is_some()
            || self.files.writing()
            || match &self.sheet {
                Some(Sheet::Image(s)) => s.running(),
                Some(Sheet::Tool(tool)) => tool.saving(),
                _ => false,
            }
    }

    /// El visor de sectores no retiene el dispositivo fuera de su vista, ni mientras hay
    /// una operación en marcha o la hoja de imágenes abierta.
    fn release_sectors_if_unused(&mut self) {
        if !self.sectors.holds_device() {
            return;
        }
        let image = matches!(self.sheet, Some(Sheet::Image(_)));
        if self.view != View::Sectors || self.job.is_some() || image {
            self.sectors.release();
        }
    }

    pub fn start_scan(&mut self, ctx: &Context) {
        if self.demo {
            self.disks = sys::demo_disks();
            self.loaded = true;
            self.fix_selection();
            return;
        }
        if self.scan_rx.is_some() {
            // La lectura en curso puede haber consultado el sistema antes del cambio que
            // motiva esta petición: se olvida la huella para que, al terminar, se lea otra vez.
            self.fingerprint = 0;
            return;
        }
        // La huella se toma solo cuando de verdad se lanza la lectura.
        self.fingerprint = system_fingerprint();
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(sys::scan());
            ctx.request_repaint();
        });
        self.scan_rx = Some(rx);
    }

    fn poll_scan(&mut self) {
        let Some(rx) = &self.scan_rx else { return };
        match rx.try_recv() {
            Ok(Ok(disks)) => {
                self.disks = disks;
                self.scan_error = None;
                self.loaded = true;
                self.scan_rx = None;
                self.fix_selection();
            }
            Ok(Err(e)) => {
                self.scan_error = Some(e);
                self.loaded = true;
                self.scan_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(_) => self.scan_rx = None,
        }
    }

    fn fix_selection(&mut self) {
        if let Some(want) = self.select_when_found.clone() {
            if self.disks.iter().any(|d| d.path == want) {
                self.sel_disk = want;
                self.sel = Target::Disk;
                self.select_when_found = None;
            }
        }
        if self.disk().is_none() {
            self.sel_disk = self.disks.first().map(|d| d.path.clone()).unwrap_or_default();
            self.sel = Target::Disk;
        }
        let valid = match &self.sel {
            Target::Disk => true,
            Target::Part(_) => self.part().is_some(),
            Target::Free(_) => self.free().is_some(),
        };
        if !valid {
            self.sel = Target::Disk;
        }
    }

    // ------------------------------------------------------------------ disponibilidad

    /// ¿Se puede hacer ahora esta acción? Si no, el motivo (se muestra al pasar el ratón).
    pub fn can(&self, act: &Act) -> Result<(), String> {
        let no = |s: &str| Err(s.to_string());
        let disk = self.disk();
        let part = self.part().map(|(_, p)| p);
        let needs_disk = !matches!(act, Act::Select(..) | Act::Toggle(_) | Act::View(_) | Act::Refresh | Act::OpenImage | Act::SetMode(_) | Act::SetAccent(_) | Act::SetLang(_) | Act::Shortcuts | Act::About | Act::Quit);
        if !needs_disk {
            return Ok(());
        }
        let Some(d) = disk else { return no(t("Selecciona primero un disco.")) };
        if self.busy() {
            return no(t("Hay una operación en curso."));
        }
        // «Clonar» no está aquí: el disco seleccionado es el origen y solo se lee.
        let changes = matches!(act, Act::RestoreImage | Act::Erase | Act::RestoreTable | Act::NewPartition | Act::Format | Act::Resize | Act::Rename | Act::Delete | Act::ToggleBoot);
        if changes && d.demo {
            return no(t("Es un disco de demostración: no se puede modificar."));
        }
        if changes && d.read_only {
            return no(t("El disco es de solo lectura."));
        }
        let reads_device = matches!(act, Act::CreateImage | Act::CloneDisk | Act::Smart | Act::Speed | Act::Surface | Act::Recover | Act::BackupTable | Act::FirstAid | Act::Mount | Act::Unmount | Act::Eject | Act::OpenFolder);
        if reads_device && d.demo {
            return no(t("No disponible en un disco de demostración."));
        }
        // Volumen sobre el que actúan las acciones de «partición»: la partición elegida o,
        // si el disco no tiene tabla y está formateado entero, el propio disco.
        let whole = d.table == Table::None && !d.vol.fs.is_empty();
        let vol = part.map(|p| &p.vol).or(if whole && self.sel == Target::Disk { Some(&d.vol) } else { None });
        match act {
            Act::Erase | Act::RestoreImage | Act::RestoreTable => {
                if d.system() {
                    return no(match act {
                        Act::Erase => t("Este disco contiene el sistema en uso: no se puede borrar desde aquí."),
                        Act::RestoreImage => t("Este disco contiene el sistema en uso: no se puede sobrescribir con una imagen."),
                        _ => t("Este disco contiene el sistema en uso: no se puede cambiar su tabla de particiones."),
                    });
                }
                Ok(())
            }
            Act::CloneDisk => {
                if self.disks.len() < 2 {
                    return no(t("Hace falta otro disco como destino."));
                }
                Ok(())
            }
            Act::BackupTable => {
                if d.table == Table::None {
                    return no(t("El disco no tiene tabla de particiones."));
                }
                Ok(())
            }
            Act::Eject => {
                if d.bus == Bus::Image || d.external() {
                    if d.system() {
                        return no(t("El disco está en uso por el sistema."));
                    }
                    Ok(())
                } else {
                    no(t("Solo se pueden expulsar discos externos e imágenes."))
                }
            }
            Act::NewPartition => {
                if d.table == Table::None {
                    return no(t("El disco no tiene tabla de particiones. Usa «Borrar disco» para prepararlo."));
                }
                match self.best_free() {
                    None => no(t("No queda espacio libre en el disco.")),
                    Some((_, _, logical)) => {
                        if d.table == Table::Mbr && !logical && d.mbr_primary_slots() == 0 {
                            return no(t("Un disco MBR admite como máximo 4 particiones primarias."));
                        }
                        Ok(())
                    }
                }
            }
            Act::Format | Act::Rename | Act::FirstAid | Act::Mount | Act::Unmount | Act::OpenFolder | Act::Resize | Act::Delete | Act::ToggleBoot => {
                let Some(v) = vol else {
                    return no(if matches!(self.sel, Target::Free(_)) { t("Selecciona una partición, no un hueco libre.") } else { t("Selecciona una partición.") });
                };
                if let Some(p) = part {
                    if p.kind == PartKind::Extended && !matches!(act, Act::Delete) {
                        return no(t("La partición extendida solo contiene a las lógicas."));
                    }
                    if p.read_only && matches!(act, Act::Format | Act::Rename | Act::Resize | Act::Delete | Act::ToggleBoot) {
                        return no(t("La partición es de solo lectura."));
                    }
                }
                match act {
                    Act::Format | Act::Delete => {
                        if *act == Act::Delete && part.is_none() {
                            return no(t("El disco no tiene particiones: usa «Borrar disco»."));
                        }
                        if v.system() {
                            return no(t("Está en uso por el sistema."));
                        }
                        if !v.holders.is_empty() {
                            return no(t("Contiene un volumen cifrado o LVM abierto. Ciérralo antes: desmóntalo o bloquéalo desde el explorador de archivos."));
                        }
                        Ok(())
                    }
                    Act::Resize => {
                        let Some((i, _)) = self.part() else { return no(t("Solo se redimensionan particiones.")) };
                        nucleo::ops::resize_limits(d, i).map(|_| ())
                    }
                    Act::Rename => match nucleo::ops::Fs::from_id(&v.fs) {
                        None => no(t("Este tipo de volumen no admite nombre.")),
                        // Sin formato solo existe el nombre de la partición, y solo en GPT.
                        Some(nucleo::ops::Fs::Unformatted) if !(d.table == Table::Gpt && part.is_some()) => no(t("No tiene formato: formatéalo antes de ponerle nombre.")),
                        Some(_) => Ok(()),
                    },
                    // Lo que el motor no deja ni comprobar (intercambio, cifrado, LVM…)
                    // se dice aquí, en vez de abrir una hoja cuyos botones fallan siempre.
                    Act::FirstAid => nucleo::ops::validate(d, &nucleo::ops::Op::Check { number: part.map(|x| x.number), repair: false }),
                    Act::Mount => {
                        if v.mounted() {
                            return no(t("Ya está montado."));
                        }
                        if d.demo {
                            return no(t("No disponible en un disco de demostración."));
                        }
                        if matches!(v.fs.as_str(), "crypto_LUKS" | "BitLocker") {
                            return no(if v.holders.is_empty() {
                                t("Está cifrado. Desbloquéalo desde el explorador de archivos: esta aplicación no abre volúmenes cifrados.")
                            } else {
                                t("Está cifrado y ya desbloqueado: su contenido se monta desde el explorador de archivos.")
                            });
                        }
                        if v.fs.is_empty() || matches!(v.fs.as_str(), "swap" | "LVM2_member" | "linux_raid_member") {
                            return no(t("No contiene un sistema de archivos que se pueda montar."));
                        }
                        Ok(())
                    }
                    Act::Unmount => {
                        if v.mountpoint().is_none() {
                            return no(t("No está montado."));
                        }
                        if v.system() {
                            return no(t("Está en uso por el sistema."));
                        }
                        Ok(())
                    }
                    Act::OpenFolder => {
                        if v.mountpoint().is_none() {
                            return no(t("Móntalo primero."));
                        }
                        Ok(())
                    }
                    Act::ToggleBoot => {
                        if d.table != Table::Mbr || part.is_none() {
                            return no(t("La marca de arranque solo existe en discos MBR."));
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    /// Volumen montado sobre el que trabaja «Uso del espacio».
    pub fn selected_mountpoint(&self) -> Option<String> {
        if let Some((_, p)) = self.part() {
            return p.vol.mountpoint().map(str::to_string).or_else(|| p.vol.holders.iter().find_map(|h| h.mountpoints.iter().find(|m| m.starts_with('/')).cloned()));
        }
        let d = self.disk()?;
        d.vol.mountpoint().map(str::to_string)
    }

    // ------------------------------------------------------------------ acciones

    pub fn handle(&mut self, ctx: &Context, act: Act) {
        if let Err(why) = self.can(&act) {
            self.toast(why, false);
            return;
        }
        match act {
            Act::Select(disk, target) => {
                self.sel_disk = disk;
                self.sel = target;
            }
            Act::Toggle(disk) => {
                if !self.collapsed.remove(&disk) {
                    self.collapsed.insert(disk);
                }
            }
            Act::View(v) => self.view = v,
            Act::Refresh => {
                self.tools = sys::Tools::detect();
                self.start_scan(ctx);
            }
            Act::SetMode(m) => {
                self.settings.mode = m;
                self.restyle(ctx);
            }
            Act::SetAccent(i) => {
                self.settings.accent = i;
                self.restyle(ctx);
            }
            Act::SetLang(choice) => {
                self.settings.lang = choice;
                nucleo::i18n::set_lang(self.settings.language());
                // Las fuentes de respaldo dependen del idioma (variante japonesa, coreana…).
                theme::install_fonts(ctx);
                self.settings.save();
                // Los nombres que se leen con los discos (tipos de partición…) están en
                // el idioma anterior: se vuelven a leer.
                self.tools = sys::Tools::detect();
                self.start_scan(ctx);
            }
            Act::Quit => ctx.send_viewport_cmd(ViewportCommand::Close),
            Act::Mount | Act::Unmount | Act::Eject | Act::OpenFolder | Act::ToggleBoot => self.quick_action(ctx, act),
            other => self.open_sheet(ctx, other),
        }
    }

    /// Acciones inmediatas, sin hoja de confirmación.
    fn quick_action(&mut self, ctx: &Context, act: Act) {
        let Some(d) = self.disk().cloned() else { return };
        let (dev, mountpoint) = match self.part() {
            Some((_, p)) => (p.path.clone(), p.vol.mountpoint().map(str::to_string)),
            None => (d.path.clone(), d.vol.mountpoint().map(str::to_string)),
        };
        match act {
            Act::Mount => {
                self.job = Some(jobs::plain(t("Montando…"), ctx, move || sys::mount_or_read_only(&dev).map(|(m, note)| match note {
                    Some(n) => tr!("{note} Carpeta: {path}", note = n, path = m),
                    None => tr!("Montado en {path}", path = m),
                })));
            }
            Act::Unmount => {
                self.job = Some(jobs::plain(t("Desmontando…"), ctx, move || sys::unmount(&dev).map(|_| t("Desmontado").to_string())));
            }
            Act::OpenFolder => {
                if let Some(m) = mountpoint {
                    if let Err(e) = sys::open_folder(&m) {
                        self.toast(e, false);
                    }
                }
            }
            Act::Eject => {
                let image = d.bus == Bus::Image;
                let name = d.display_name();
                self.job = Some(jobs::plain(if image { t("Desconectando la imagen…") } else { t("Expulsando…") }, ctx, move || {
                    for p in d.partitions.iter().filter(|p| p.vol.mounted()) {
                        sys::unmount(&p.path)?;
                    }
                    if d.vol.mounted() {
                        sys::unmount(&d.path)?;
                    }
                    if image {
                        sys::detach_image(&d.path)?;
                        Ok(tr!("Imagen «{name}» desconectada", name = name))
                    } else {
                        sys::power_off(&d.path)?;
                        Ok(tr!("Ya puedes desconectar «{name}»", name = name))
                    }
                }));
            }
            Act::ToggleBoot => {
                if let Some((_, p)) = self.part() {
                    let op = nucleo::ops::Op::SetBootable { number: p.number, on: !p.bootable };
                    let mut job = jobs::operation(&self.helper, ctx, d.clone(), op);
                    job.quiet = true;
                    self.job = Some(job);
                }
            }
            _ => {}
        }
    }

    /// Conecta un archivo de imagen como disco.
    pub fn attach_image(&mut self, ctx: &Context, file: String) {
        if let Some(d) = self.disks.iter().find(|d| d.image_file.as_deref() == Some(file.as_str())) {
            self.sel_disk = d.path.clone();
            self.sel = Target::Disk;
            self.toast(t("Esa imagen ya está abierta."), true);
            return;
        }
        let found = Arc::new(Mutex::new(None::<String>));
        let found2 = found.clone();
        let mut job = jobs::plain(t("Abriendo la imagen…"), ctx, move || {
            let dev = sys::attach_image(&file, false)?;
            *jobs::lock(&found2) = Some(dev);
            Ok(t("Imagen abierta").to_string())
        });
        job.quiet = true;
        self.job = Some(job);
        self.attach_result = Some(found);
    }
}

impl App {
    /// Coloca la aplicación en un estado concreto: «disco=1;parte=2;vista=uso;hoja=borrar».
    fn run_script(&mut self, ctx: &Context) {
        let Some(script) = self.script.take() else { return };
        for step in script.split(';') {
            let (k, v) = step.split_once('=').unwrap_or((step, ""));
            let n: usize = v.parse().unwrap_or(0);
            match k.trim() {
                "disco" => {
                    if let Some(d) = self.disks.get(n) {
                        self.sel_disk = d.path.clone();
                        self.sel = Target::Disk;
                    }
                }
                "parte" => {
                    if let Some(path) = self.disk().and_then(|d| d.partitions.get(n)).map(|x| x.path.clone()) {
                        self.sel = Target::Part(path);
                    }
                }
                "libre" => {
                    let free = self.disk().and_then(|d| nucleo::ops::usable_segments(d).into_iter().find_map(|s| if let Segment::Free { start, .. } = s { Some(start) } else { None }));
                    if let Some(start) = free {
                        self.sel = Target::Free(start);
                    }
                }
                "analizar" => {
                    if let Some(m) = self.selected_mountpoint() {
                        self.usage.begin(m.into());
                    }
                }
                "idioma" => self.handle(ctx, Act::SetLang(Lang::from_code(v))),
                "claro" => self.handle(ctx, Act::SetMode(Mode::Light)),
                "oscuro" => self.handle(ctx, Act::SetMode(Mode::Dark)),
                "vista" => self.view = match v {
                    "uso" => View::Usage,
                    "sectores" => View::Sectors,
                    "archivos" => View::Files,
                    _ => View::Overview,
                },
                // Pasos de la vista Archivos: los ejecuta ella cuando sus carpetas están leídas.
                "izq" | "der" | "panel" | "sel" | "ocultos" | "lugares" | "accion" => self.files.push_script(k.trim(), v),
                "hoja" => {
                    let act = match v {
                        "borrar" => Act::Erase,
                        "nueva" => Act::NewPartition,
                        "formatear" => Act::Format,
                        "redimensionar" => Act::Resize,
                        "eliminar" => Act::Delete,
                        "nombre" => Act::Rename,
                        "auxilios" => Act::FirstAid,
                        "imagen" => Act::CreateImage,
                        "restaurar" => Act::RestoreImage,
                        "clonar" => Act::CloneDisk,
                        "recuperar" => Act::Recover,
                        "atajos" => Act::Shortcuts,
                        _ => Act::About,
                    };
                    self.open_sheet(ctx, act);
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------- dibujo

impl App {
    fn shortcuts(&mut self, ctx: &Context, acts: &mut Vec<Act>) {
        if self.sheet.is_some() || self.busy() || ctx.wants_keyboard_input() {
            return;
        }
        // En la vista Archivos, sus atajos van primero y actúan sobre los archivos. Los de
        // discos y particiones (formatear, redimensionar, montar, expulsar…) no actúan
        // ahí: solo siguen valiendo los generales de la ventana.
        let in_files = self.view == View::Files && self.scan_error.is_none();
        if in_files {
            crate::files_view::shortcuts(self, ctx);
        }
        let combos: [(Modifiers, Key, Act); 17] = [
            (Modifiers::NONE, Key::F5, Act::Refresh),
            (Modifiers::COMMAND, Key::R, Act::Refresh),
            (Modifiers::COMMAND, Key::O, Act::OpenImage),
            (Modifiers::COMMAND, Key::Q, Act::Quit),
            (Modifiers::COMMAND, Key::N, Act::NewPartition),
            (Modifiers::COMMAND, Key::E, Act::Eject),
            (Modifiers::COMMAND, Key::I, Act::CreateImage),
            (Modifiers::COMMAND, Key::Num1, Act::View(View::Overview)),
            (Modifiers::COMMAND, Key::Num2, Act::View(View::Usage)),
            (Modifiers::COMMAND, Key::Num3, Act::View(View::Sectors)),
            (Modifiers::COMMAND, Key::Num4, Act::View(View::Files)),
            (Modifiers::NONE, Key::F2, Act::Rename),
            (Modifiers::NONE, Key::Delete, Act::Delete),
            (Modifiers::COMMAND, Key::F, Act::Format),
            (Modifiers::COMMAND, Key::D, Act::Resize),
            (Modifiers::COMMAND, Key::K, Act::FirstAid),
            (Modifiers::NONE, Key::F1, Act::Shortcuts),
        ];
        for (m, k, a) in combos {
            let general = matches!(a, Act::Refresh | Act::OpenImage | Act::Quit | Act::View(_) | Act::Shortcuts);
            if (general || !in_files) && ctx.input_mut(|i| i.consume_key(m, k)) {
                acts.push(a);
            }
        }
        if !in_files && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::M)) {
            let mounted = self.part().map(|(_, p)| p.vol.mounted()).or(self.disk().map(|d| d.vol.mounted())).unwrap_or(false);
            acts.push(if mounted { Act::Unmount } else { Act::Mount });
        }
        // Flechas: recorrer la barra lateral.
        let down = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown));
        let up = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp));
        if down || up {
            let mut rows: Vec<(String, Target)> = Vec::new();
            for d in &self.disks {
                rows.push((d.path.clone(), Target::Disk));
                if !self.collapsed.contains(&d.path) {
                    for p in d.partitions.iter().filter(|p| p.kind != PartKind::Extended) {
                        rows.push((d.path.clone(), Target::Part(p.path.clone())));
                    }
                }
            }
            let cur = rows.iter().position(|(d, target)| *d == self.sel_disk && *target == self.sel).unwrap_or(0);
            let next = if down { (cur + 1).min(rows.len().saturating_sub(1)) } else { cur.saturating_sub(1) };
            if let Some((d, target)) = rows.get(next) {
                acts.push(Act::Select(d.clone(), target.clone()));
            }
        }
    }

    /// Elemento de menú ligado a una acción: se desactiva solo y explica por qué.
    pub fn item(&self, ui: &mut Ui, acts: &mut Vec<Act>, icon: Icon, text: &str, shortcut: &str, act: Act) {
        let state = self.can(&act);
        let enabled = state.is_ok();
        let before = ui.cursor().min;
        if w::menu_item(ui, &self.p, icon, text, shortcut, enabled) {
            acts.push(act);
        }
        if let Err(why) = state {
            let rect = Rect::from_min_max(before, pos2(ui.max_rect().right(), ui.cursor().min.y));
            ui.interact(rect, ui.id().with(("motivo", text)), Sense::hover()).on_hover_text(why);
        }
    }

    /// Nombre de «Crear imagen» según lo que se va a copiar: con una partición
    /// seleccionada la imagen es de esa partición, no del disco entero.
    pub fn image_action_name(&self) -> &'static str {
        if self.part().is_some() {
            t("Crear imagen de la partición")
        } else {
            t("Crear imagen del disco")
        }
    }

    /// El mismo nombre como elemento de menú: lleva «…» porque abre una hoja.
    fn image_menu_name(&self) -> &'static str {
        if self.part().is_some() {
            t("Crear imagen de la partición…")
        } else {
            t("Crear imagen del disco…")
        }
    }

    pub fn disk_menu(&self, ui: &mut Ui, acts: &mut Vec<Act>) {
        let p = self.p;
        let image = self.disk().is_some_and(|d| d.bus == Bus::Image);
        self.item(ui, acts, Icon::Erase, t("Borrar disco…"), "", Act::Erase);
        w::menu_separator(ui, &p);
        self.item(ui, acts, Icon::Save, self.image_menu_name(), "Ctrl+I", Act::CreateImage);
        self.item(ui, acts, Icon::Restore, t("Restaurar imagen en el disco…"), "", Act::RestoreImage);
        self.item(ui, acts, Icon::Clone, t("Clonar en otro disco…"), "", Act::CloneDisk);
        w::menu_separator(ui, &p);
        self.item(ui, acts, Icon::Table, t("Guardar tabla de particiones…"), "", Act::BackupTable);
        self.item(ui, acts, Icon::Table, t("Restaurar tabla de particiones…"), "", Act::RestoreTable);
        w::menu_separator(ui, &p);
        self.item(ui, acts, Icon::Eject, if image { t("Desconectar imagen") } else { t("Expulsar") }, "Ctrl+E", Act::Eject);
    }

    pub fn partition_menu(&self, ui: &mut Ui, acts: &mut Vec<Act>) {
        let p = self.p;
        let mounted = self.part().map(|(_, x)| x.vol.mounted()).or(self.disk().map(|d| d.vol.mounted())).unwrap_or(false);
        let boot = self.part().is_some_and(|(_, x)| x.bootable);
        self.item(ui, acts, Icon::Plus, t("Nueva partición…"), "Ctrl+N", Act::NewPartition);
        w::menu_separator(ui, &p);
        self.item(ui, acts, Icon::Erase, t("Formatear…"), "Ctrl+F", Act::Format);
        self.item(ui, acts, Icon::Resize, t("Redimensionar…"), "Ctrl+D", Act::Resize);
        self.item(ui, acts, Icon::Tag, t("Cambiar nombre…"), "F2", Act::Rename);
        self.item(ui, acts, Icon::Trash, t("Eliminar…"), t("Supr"), Act::Delete);
        w::menu_separator(ui, &p);
        if mounted {
            self.item(ui, acts, Icon::Eject, t("Desmontar"), "Ctrl+M", Act::Unmount);
        } else {
            self.item(ui, acts, Icon::Mount, t("Montar"), "Ctrl+M", Act::Mount);
        }
        self.item(ui, acts, Icon::Folder, t("Abrir carpeta"), "", Act::OpenFolder);
        w::menu_separator(ui, &p);
        self.item(ui, acts, Icon::FirstAid, t("Primeros auxilios…"), "Ctrl+K", Act::FirstAid);
        if self.disk().is_some_and(|d| d.table == Table::Mbr) {
            self.item(ui, acts, Icon::Flag, if boot { t("Quitar marca de arranque") } else { t("Marcar como arranque") }, "", Act::ToggleBoot);
        }
    }

    fn menus(&mut self, ui: &mut Ui, acts: &mut Vec<Act>) {
        let p = self.p;
        ui.spacing_mut().button_padding = vec2(9.0, 4.0);
        ui.spacing_mut().item_spacing = vec2(1.0, 2.0);
        ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::NONE;
        ui.visuals_mut().widgets.hovered.bg_stroke = Stroke::NONE;
        ui.visuals_mut().widgets.active.bg_stroke = Stroke::NONE;
        ui.visuals_mut().widgets.open.bg_stroke = Stroke::NONE;
        let title = |text: &str| egui::RichText::new(text).size(13.5).color(p.text);
        ui.menu_button(title(t("Archivo")), |ui| {
            ui.set_min_width(270.0);
            self.item(ui, acts, Icon::Image, t("Abrir imagen de disco…"), "Ctrl+O", Act::OpenImage);
            w::menu_separator(ui, &p);
            self.item(ui, acts, Icon::Refresh, t("Actualizar"), "F5", Act::Refresh);
            w::menu_separator(ui, &p);
            self.item(ui, acts, Icon::Quit, t("Salir"), "Ctrl+Q", Act::Quit);
        });
        ui.menu_button(title(t("Disco")), |ui| {
            ui.set_min_width(300.0);
            self.disk_menu(ui, acts);
        });
        ui.menu_button(title(t("Partición")), |ui| {
            ui.set_min_width(280.0);
            self.partition_menu(ui, acts);
        });
        ui.menu_button(title(t("Herramientas")), |ui| {
            ui.set_min_width(290.0);
            self.item(ui, acts, Icon::Health, t("Estado de salud (SMART)"), "", Act::Smart);
            self.item(ui, acts, Icon::Gauge, t("Prueba de velocidad"), "", Act::Speed);
            self.item(ui, acts, Icon::Surface, t("Explorar la superficie"), "", Act::Surface);
            w::menu_separator(ui, &p);
            self.item(ui, acts, Icon::Recover, t("Recuperar archivos borrados…"), "", Act::Recover);
        });
        ui.menu_button(title(t("Ver")), |ui| {
            ui.set_min_width(250.0);
            self.item(ui, acts, Icon::Info, t("Resumen"), "Ctrl+1", Act::View(View::Overview));
            self.item(ui, acts, Icon::Chart, t("Uso del espacio"), "Ctrl+2", Act::View(View::Usage));
            self.item(ui, acts, Icon::Sectors, t("Sectores"), "Ctrl+3", Act::View(View::Sectors));
            self.item(ui, acts, Icon::Folder, t("Archivos"), "Ctrl+4", Act::View(View::Files));
            w::menu_separator(ui, &p);
            if self.settings.mode == Mode::Dark {
                self.item(ui, acts, Icon::Sun, t("Tema claro"), "", Act::SetMode(Mode::Light));
            } else {
                self.item(ui, acts, Icon::Moon, t("Tema oscuro"), "", Act::SetMode(Mode::Dark));
            }
            w::menu_separator(ui, &p);
            w::menu_header(ui, &p, t("Color de acento"));
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.spacing_mut().item_spacing.x = 7.0;
                for (i, (name, color)) in theme::ACCENTS.iter().enumerate() {
                    let (r, resp) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::click());
                    ui.painter().circle_filled(r.center(), 8.5, *color);
                    if self.settings.accent == i {
                        ui.painter().circle_stroke(r.center(), 10.5, Stroke::new(1.5, p.text));
                    }
                    if resp.on_hover_text(t(name)).on_hover_cursor(CursorIcon::PointingHand).clicked() {
                        acts.push(Act::SetAccent(i));
                    }
                }
            });
            ui.add_space(4.0);
            w::menu_separator(ui, &p);
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.add_space(9.0);
                ui.menu_button(egui::RichText::new(t("Idioma")).size(13.5).color(p.text), |ui| {
                    ui.set_min_width(200.0);
                    if w::menu_check(ui, &p, self.settings.lang.is_none(), t("Automático")) {
                        acts.push(Act::SetLang(None));
                    }
                    w::menu_separator(ui, &p);
                    // Cada idioma, con su nombre en ese idioma: así lo reconoce quien lo busca.
                    for lang in Lang::ALL {
                        if w::menu_check(ui, &p, self.settings.lang == Some(lang), lang.native_name()) {
                            acts.push(Act::SetLang(Some(lang)));
                        }
                    }
                });
            });
            ui.add_space(4.0);
        });
        ui.menu_button(title(t("Ayuda")), |ui| {
            ui.set_min_width(250.0);
            self.item(ui, acts, Icon::Keyboard, t("Atajos de teclado"), "F1", Act::Shortcuts);
            w::menu_separator(ui, &p);
            self.item(ui, acts, Icon::Info, &tr!("Acerca de {name}", name = crate::APP_NAME), "", Act::About);
        });
    }

    /// Zona vacía de la barra: arrastra la ventana y la maximiza con doble clic.
    fn drag_zone(&self, ui: &mut Ui, rect: Rect, id: &str) {
        let resp = ui.interact(rect, ui.id().with(id), Sense::click_and_drag());
        if resp.double_clicked() {
            let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
            ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!max));
        } else if resp.drag_started_by(egui::PointerButton::Primary) {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }

    fn sidebar(&mut self, ui: &mut Ui, acts: &mut Vec<Act>) {
        let p = self.p;
        let full = ui.max_rect();
        // Cabecera: botones de ventana y zona de arrastre.
        let head = Rect::from_min_size(full.min, vec2(full.width(), 44.0));
        self.drag_zone(ui, head, "arrastre-lateral");
        let mut lights = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_size(head.min + vec2(14.0, 12.0), vec2(70.0, 20.0))));
        let focused = ui.ctx().input(|i| i.viewport().focused.unwrap_or(true));
        let (close, min, max) = w::traffic_lights(&mut lights, &p, focused);
        if close {
            acts.push(Act::Quit);
        }
        if min {
            ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        if max {
            let m = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
            ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!m));
        }
        let refresh = Rect::from_center_size(pos2(head.right() - 22.0, head.center().y), vec2(26.0, 26.0));
        let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(refresh));
        if w::icon_button(&mut rui, &p, Icon::Refresh, 26.0, t("Actualizar (F5)")).clicked() {
            acts.push(Act::Refresh);
        }

        // Pie: estado de la autorización.
        let foot = Rect::from_min_max(pos2(full.left(), full.bottom() - 40.0), full.max);
        let unlocked = jobs::unlocked(&self.helper, ui.ctx());
        {
            let c = if unlocked { p.accent_text } else { p.faint };
            ui.painter().line_segment([foot.left_top() + vec2(12.0, 0.0), foot.right_top() - vec2(12.0, 0.0)], Stroke::new(1.0, p.border));
            icons::paint(ui.painter(), Rect::from_center_size(pos2(foot.left() + 24.0, foot.center().y), vec2(16.0, 16.0)), if unlocked { Icon::Unlock } else { Icon::Lock }, c);
            let text = if self.demo {
                t("Modo demostración")
            } else if unlocked {
                t("Acceso a los discos autorizado")
            } else {
                t("Leer o cambiar pide contraseña")
            };
            ui.painter().text(pos2(foot.left() + 40.0, foot.center().y), Align2::LEFT_CENTER, text, theme::regular(11.5), p.weak);
        }

        let body = Rect::from_min_max(pos2(full.left() + 8.0, head.bottom()), pos2(full.right() - 8.0, foot.top() - 4.0));
        let mut bui = ui.new_child(egui::UiBuilder::new().max_rect(body));
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(&mut bui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            if !self.loaded {
                ui.add_space(20.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    w::label(ui, t("Leyendo los discos…"), 12.5, p.weak);
                });
                return;
            }
            let groups: [(&str, fn(&Disk) -> bool); 3] = [
                (t("Internos"), |d| d.bus != Bus::Image && !d.external()),
                (t("Externos"), |d| d.bus != Bus::Image && d.external()),
                (t("Imágenes de disco"), |d| d.bus == Bus::Image),
            ];
            for (name, pred) in groups {
                let list: Vec<Disk> = self.disks.iter().filter(|d| pred(d)).cloned().collect();
                if list.is_empty() {
                    continue;
                }
                ui.add_space(8.0);
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::hover());
                ui.painter().text(pos2(r.left() + 8.0, r.center().y), Align2::LEFT_CENTER, name, theme::regular(11.5), p.faint);
                for d in &list {
                    self.disk_rows(ui, d, acts);
                }
            }
            if self.disks.is_empty() {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    w::label(ui, t("No se ha encontrado ningún disco"), 12.5, p.weak);
                });
            }
        });
    }

    fn disk_rows(&mut self, ui: &mut Ui, d: &Disk, acts: &mut Vec<Act>) {
        let p = self.p;
        let open = !self.collapsed.contains(&d.path);
        let has_children = d.partitions.iter().any(|x| x.kind != PartKind::Extended);
        let selected = self.sel_disk == d.path && self.sel == Target::Disk;
        let ejectable = d.bus == Bus::Image || d.external();
        let trailing = if ejectable && !d.system() { Some((Icon::Eject, if d.bus == Bus::Image { t("Desconectar imagen") } else { t("Expulsar") })) } else { None };
        let row_top = ui.cursor().min;
        let out = w::sidebar_row(ui, &p, selected, 16.0, crate::app::disk_icon(d), if selected { p.text } else { p.weak }, &d.display_name(), &fmt_size(d.size), trailing);
        // Flecha para plegar.
        if has_children {
            let cr = Rect::from_center_size(pos2(row_top.x + 12.0, out.response.rect.center().y), vec2(18.0, 22.0));
            let r = ui.interact(cr, ui.id().with(("plegar", &d.path)), Sense::click());
            icons::paint(ui.painter(), cr.shrink2(vec2(3.5, 5.5)), if open { Icon::ChevronDown } else { Icon::ChevronRight }, if r.hovered() { p.text } else { p.faint });
            if r.clicked() {
                acts.push(Act::Toggle(d.path.clone()));
            }
        }
        if out.trailing_clicked {
            acts.push(Act::Select(d.path.clone(), Target::Disk));
            acts.push(Act::Eject);
        } else if out.response.clicked() {
            acts.push(Act::Select(d.path.clone(), Target::Disk));
        }
        if out.response.secondary_clicked() {
            self.sel_disk = d.path.clone();
            self.sel = Target::Disk;
        }
        out.response.context_menu(|ui| {
            ui.set_min_width(290.0);
            self.disk_menu(ui, acts);
        });
        if !open {
            return;
        }
        for part in d.partitions.iter().filter(|x| x.kind != PartKind::Extended) {
            let selected = self.sel_disk == d.path && self.sel == Target::Part(part.path.clone());
            let out = w::sidebar_row(ui, &p, selected, 34.0, Icon::Volume, theme::fs_color(&part.vol.fs), &part.display_name(), "", None);
            if part.vol.mounted() {
                let c = out.response.rect.right_center() - vec2(14.0, 0.0);
                ui.painter().circle_filled(c, 3.0, theme::with_alpha(p.ok, 0.9));
            }
            if out.response.clicked() {
                acts.push(Act::Select(d.path.clone(), Target::Part(part.path.clone())));
            }
            if out.response.secondary_clicked() {
                self.sel_disk = d.path.clone();
                self.sel = Target::Part(part.path.clone());
            }
            let mut tip = format!("{} · {}", part.name, part_subtitle(part));
            if let Some(m) = part.vol.mountpoint() {
                tip.push('\n');
                tip.push_str(&tr!("Montado en {path}", path = m));
            }
            out.response.on_hover_text(tip).context_menu(|ui| {
                ui.set_min_width(270.0);
                self.partition_menu(ui, acts);
            });
        }
    }

    fn top_bar(&mut self, ui: &mut Ui, acts: &mut Vec<Act>) {
        let p = self.p;
        let full = ui.max_rect();
        self.drag_zone(ui, full, "arrastre-barra");
        // Fila de menús.
        let menu_rect = Rect::from_min_size(full.min + vec2(10.0, 7.0), vec2(full.width() - 20.0, 28.0));
        let mut mui = ui.new_child(egui::UiBuilder::new().max_rect(menu_rect).layout(Layout::left_to_right(Align::Center)));
        egui::menu::bar(&mut mui, |ui| self.menus(ui, acts));

        // Selector de vista a la izquierda y herramientas a la derecha. Cada parte tiene
        // su propio hueco: lo que no cabe pasa al menú «Más», nunca se solapan.
        let row = Rect::from_min_max(pos2(full.left() + 22.0, full.top() + 40.0), pos2(full.right() - 14.0, full.bottom() - 6.0));
        let on_part = self.part().is_some() || self.disk().is_some_and(|d| d.table == Table::None && !d.vol.fs.is_empty());
        let mounted = self.part().map(|(_, x)| x.vol.mounted()).or(self.disk().map(|d| d.vol.mounted())).unwrap_or(false);
        let image = self.disk().is_some_and(|d| d.bus == Bus::Image);
        let external = image || self.disk().is_some_and(|d| d.external());
        // Icono, nombre del botón, nombre en el menú (con «…» si abre una hoja), atajo y
        // acción. Los nombres son los mismos que en los menús.
        let mut tools: Vec<(Icon, &str, &str, &str, Act)> = Vec::new();
        tools.push((Icon::Plus, t("Nueva partición"), t("Nueva partición…"), "Ctrl+N", Act::NewPartition));
        if self.part().is_some() {
            tools.push((Icon::Erase, t("Formatear"), t("Formatear…"), "Ctrl+F", Act::Format));
        } else {
            tools.push((Icon::Erase, t("Borrar disco"), t("Borrar disco…"), "", Act::Erase));
        }
        tools.push((Icon::Resize, t("Redimensionar"), t("Redimensionar…"), "Ctrl+D", Act::Resize));
        tools.push((Icon::Trash, t("Eliminar"), t("Eliminar…"), t("Supr"), Act::Delete));
        if on_part || !external {
            tools.push(if mounted { (Icon::Eject, t("Desmontar"), t("Desmontar"), "Ctrl+M", Act::Unmount) } else { (Icon::Mount, t("Montar"), t("Montar"), "Ctrl+M", Act::Mount) });
        } else {
            let name = if image { t("Desconectar imagen") } else { t("Expulsar") };
            tools.push((Icon::Eject, name, name, "Ctrl+E", Act::Eject));
        }
        tools.push((Icon::FirstAid, t("Primeros auxilios"), t("Primeros auxilios…"), "Ctrl+K", Act::FirstAid));
        tools.push((Icon::Save, t("Crear imagen"), self.image_menu_name(), "Ctrl+I", Act::CreateImage));

        let views = VIEWS.map(|(icon, name)| (icon, t(name)));
        let widths: Vec<f32> = tools.iter().map(|tool| w::tool_button_width(ui, &p, tool.1)).collect();
        let fit = toolbar_fit(row.width(), w::segmented_width(ui, &p, &views, false), w::segmented_width(ui, &p, &views, true), &widths, w::tool_button_width(ui, &p, t(MORE)));
        let seg_w = w::segmented_width(ui, &p, &views, fit.compact_views);

        let tools_rect = Rect::from_min_max(pos2((row.left() + seg_w + VIEWS_GAP).min(row.right()), row.top()), row.max);
        let mut tui = ui.new_child(egui::UiBuilder::new().max_rect(tools_rect).layout(Layout::right_to_left(Align::Center)));
        tui.spacing_mut().item_spacing.x = TOOL_GAP;
        let hidden = tools.split_off(fit.shown);
        if !hidden.is_empty() {
            let resp = w::tool_button(&mut tui, &p, Icon::More, t(MORE), true).on_hover_text(t("Más acciones"));
            let id = ui.id().with("mas-acciones");
            if resp.clicked() {
                ui.memory_mut(|m| m.toggle_popup(id));
            }
            egui::popup_below_widget(ui, id, &resp, egui::PopupCloseBehavior::CloseOnClick, |ui| {
                ui.set_min_width(270.0);
                for (icon, _, name, shortcut, act) in hidden {
                    self.item(ui, acts, icon, name, shortcut, act);
                }
            });
        }
        for (icon, text, _, _, act) in tools.into_iter().rev() {
            let state = self.can(&act);
            let resp = w::tool_button(&mut tui, &p, icon, text, state.is_ok());
            match state {
                Ok(()) => {
                    if resp.clicked() {
                        acts.push(act);
                    } else if act == Act::CreateImage {
                        // El botón es corto: el nombre completo dice de qué es la imagen.
                        resp.on_hover_text(self.image_action_name());
                    }
                }
                Err(why) => {
                    resp.on_hover_text(why);
                }
            }
        }
        let seg = Rect::from_min_size(pos2(row.left(), row.center().y - 16.0), vec2(seg_w, 32.0));
        let mut sui = ui.new_child(egui::UiBuilder::new().max_rect(seg));
        let mut i = match self.view {
            View::Overview => 0,
            View::Usage => 1,
            View::Sectors => 2,
            View::Files => 3,
        };
        if w::segmented(&mut sui, &p, &mut i, &views, fit.compact_views) {
            acts.push(Act::View([View::Overview, View::Usage, View::Sectors, View::Files][i]));
        }
        ui.painter().line_segment([pos2(full.left(), full.bottom() - 0.5), pos2(full.right(), full.bottom() - 0.5)], Stroke::new(1.0, p.border));
    }

    fn content(&mut self, ui: &mut Ui, acts: &mut Vec<Act>) {
        let p = self.p;
        if let Some(e) = self.scan_error.clone() {
            ui.add_space(60.0);
            ui.vertical_centered(|ui| {
                w::badge(ui, Icon::Warning, p.warn, 56.0);
                ui.add_space(8.0);
                w::strong(ui, t("No se han podido leer los discos"), 17.0, p.text);
                w::wrapped(ui, &e, 13.0, p.weak);
                ui.add_space(8.0);
                if w::button(ui, &p, t("Reintentar"), w::Kind::Primary, true).clicked() {
                    acts.push(Act::Refresh);
                }
            });
            return;
        }
        // La vista Archivos no depende de ningún disco: también sirve sin ninguno.
        if self.view == View::Files {
            ui.add_space(10.0);
            crate::files_view::show(self, ui, acts);
            return;
        }
        if self.disk().is_none() {
            ui.add_space(80.0);
            ui.vertical_centered(|ui| {
                if self.loaded {
                    w::badge(ui, Icon::Drive, p.accent, 56.0);
                    ui.add_space(8.0);
                    w::strong(ui, t("No hay ningún disco seleccionado"), 17.0, p.text);
                    w::label(ui, t("Conecta un disco o abre una imagen con Archivo → Abrir imagen de disco."), 13.0, p.weak);
                } else {
                    ui.spinner();
                }
            });
            return;
        }
        ui.add_space(10.0);
        match self.view {
            View::Overview => crate::overview::show(self, ui, acts),
            View::Usage => crate::usage_view::show(self, ui),
            View::Sectors => crate::sectors::show(self, ui),
            View::Files => crate::files_view::show(self, ui, acts),
        }
    }

    fn toasts(&mut self, ctx: &Context) {
        let p = self.p;
        self.toasts.retain(|toast| toast.born.elapsed().as_secs_f32() < 5.0);
        if self.toasts.is_empty() {
            return;
        }
        let screen = ctx.screen_rect();
        let mut y = screen.bottom() - 26.0;
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("avisos")));
        for toast in self.toasts.iter().rev().take(3) {
            let age = toast.born.elapsed().as_secs_f32();
            let alpha = (age / 0.2).min(1.0) * ((5.0 - age) / 0.5).clamp(0.0, 1.0);
            let galley = painter.layout(toast.text.clone(), theme::regular(13.0), p.text, (screen.width() - 160.0).max(200.0));
            let size = galley.size() + vec2(52.0, 18.0);
            let rect = Rect::from_center_size(pos2(screen.center().x, y - size.y / 2.0), size);
            let color = if toast.ok { p.ok } else { p.warn };
            painter.rect_filled(rect.translate(vec2(0.0, 4.0)).expand(2.0), Rounding::same(13.0), Color32::from_black_alpha((50.0 * alpha) as u8));
            painter.rect_filled(rect, Rounding::same(12.0), theme::with_alpha(p.popover, 0.98 * alpha));
            painter.rect_stroke(rect, Rounding::same(12.0), Stroke::new(1.0, theme::with_alpha(color, 0.5 * alpha)));
            icons::paint(&painter, Rect::from_center_size(pos2(rect.left() + 20.0, rect.center().y), vec2(16.0, 16.0)), if toast.ok { Icon::Check } else { Icon::Warning }, theme::with_alpha(color, alpha));
            painter.galley_with_override_text_color(pos2(rect.left() + 38.0, rect.center().y - galley.size().y / 2.0), galley, theme::with_alpha(p.text, alpha));
            y -= size.y + 8.0;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(60));
    }

    /// ¿Hay una hoja (o el progreso de un trabajo) tapando la ventana? Misma condición
    /// con la que `show_sheet` dibuja el velo.
    fn sheet_visible(&self) -> bool {
        match &self.job {
            Some(job) => !job.quiet || job.started.elapsed().as_millis() >= crate::sheets::QUIET_JOB_MS,
            None => self.sheet.is_some() || self.files.task_visible(),
        }
    }

    /// La aplicación pone sus propios bordes para cambiar el tamaño de la ventana.
    fn resizable_edges(&self, ctx: &Context) -> bool {
        !self.glass && !ctx.input(|i| i.viewport().maximized.unwrap_or(false))
    }

    /// Bordes para cambiar el tamaño cuando el gestor de ventanas no pone los suyos.
    fn resize_edges(&self, ctx: &Context) {
        use egui::viewport::ResizeDirection as D;
        if !self.resizable_edges(ctx) {
            return;
        }
        let Some(pos) = ctx.pointer_hover_pos() else { return };
        let r = ctx.screen_rect();
        let m = RESIZE_EDGE;
        let (l, rr, t, b) = (pos.x < r.left() + m, pos.x > r.right() - m, pos.y < r.top() + m, pos.y > r.bottom() - m);
        let dir = match (l, rr, t, b) {
            (true, _, true, _) => Some((D::NorthWest, CursorIcon::ResizeNorthWest)),
            (_, true, true, _) => Some((D::NorthEast, CursorIcon::ResizeNorthEast)),
            (true, _, _, true) => Some((D::SouthWest, CursorIcon::ResizeSouthWest)),
            (_, true, _, true) => Some((D::SouthEast, CursorIcon::ResizeSouthEast)),
            (true, ..) => Some((D::West, CursorIcon::ResizeWest)),
            (_, true, ..) => Some((D::East, CursorIcon::ResizeEast)),
            (_, _, true, _) => Some((D::North, CursorIcon::ResizeNorth)),
            (_, _, _, true) => Some((D::South, CursorIcon::ResizeSouth)),
            _ => None,
        };
        if let Some((d, cursor)) = dir {
            ctx.set_cursor_icon(cursor);
            if ctx.input(|i| i.pointer.primary_pressed()) {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(d));
            }
        }
    }
}

impl eframe::App for App {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        // Límite de ritmo (unos 120 fotogramas por segundo): sin sincronía vertical, una
        // animación dibujaría tan rápido como pudiera el equipo.
        const FRAME: std::time::Duration = std::time::Duration::from_millis(8);
        let since = self.last_frame.elapsed();
        if since < FRAME {
            std::thread::sleep(FRAME - since);
        }
        self.last_frame = Instant::now();
        self.tick(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.settings.save();
        self.usage.stop();
    }
}

impl App {
    /// Un fotograma completo: estado, ventana, hojas y acciones.
    fn tick(&mut self, ctx: &Context) {
        // Cierre pedido por el gestor de ventanas o por «Salir» (que también pasa por
        // aquí): no se sale con una operación que escribe a medias.
        if ctx.input(|i| i.viewport().close_requested()) && self.writing() {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.toast(t("Hay una operación en curso: espera a que termine, o detenla, antes de cerrar."), false);
            ctx.request_repaint();
        }
        self.poll_scan();
        self.release_sectors_if_unused();

        // Cambios en el sistema (un USB que se conecta, algo que se monta): releer.
        if self.last_check.elapsed().as_millis() > 1500 && !self.demo {
            self.last_check = Instant::now();
            if self.scan_rx.is_none() && self.job.is_none() && system_fingerprint() != self.fingerprint {
                self.start_scan(ctx);
            }
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(1600));

        if let Some(file) = self.pending_image.take() {
            if self.loaded {
                self.attach_image(ctx, file);
            } else {
                self.pending_image = Some(file);
            }
        }
        self.poll_job(ctx);
        self.poll_files(ctx);
        if self.loaded && self.script.is_some() {
            self.run_script(ctx);
        }

        let p = self.p;
        let screen = ctx.screen_rect();
        let bg = ctx.layer_painter(egui::LayerId::background());
        bg.rect_filled(screen, Rounding::ZERO, p.window);
        if !self.glass {
            bg.rect_stroke(screen.shrink(0.5), Rounding::ZERO, Stroke::new(1.0, p.border_strong));
        }

        let mut acts: Vec<Act> = Vec::new();
        self.shortcuts(ctx, &mut acts);

        let width = self.settings.sidebar_width;
        // Con una hoja delante, la ventana de debajo no recibe clics ni foco de teclado:
        // el velo solo tapa el ratón, y Tab llegaría a los botones de detrás. La hoja se
        // dibuja antes que los paneles para que sus controles sean los primeros del
        // recorrido del tabulador: los de detrás, desactivados, no retienen el foco.
        let modal = self.sheet_visible();
        self.show_sheet(ctx);
        egui::SidePanel::left("lateral").exact_width(width).resizable(false).frame(egui::Frame::none().fill(p.sidebar)).show(ctx, |ui| {
            if modal {
                // Al desactivar, egui funde los colores hacia este: uno opaco del tono de la
                // ventana atenúa el contenido en lugar de hacerlo desaparecer.
                ui.visuals_mut().widgets.noninteractive.weak_bg_fill = p.dim;
                ui.disable();
            }
            self.sidebar(ui, &mut acts);
            let r = ui.max_rect();
            ui.painter().line_segment([r.right_top(), r.right_bottom()], Stroke::new(1.0, p.border));
        });
        egui::TopBottomPanel::top("barra").exact_height(96.0).frame(egui::Frame::none()).show(ctx, |ui| {
            if modal {
                // Al desactivar, egui funde los colores hacia este: uno opaco del tono de la
                // ventana atenúa el contenido en lugar de hacerlo desaparecer.
                ui.visuals_mut().widgets.noninteractive.weak_bg_fill = p.dim;
                ui.disable();
            }
            self.top_bar(ui, &mut acts)
        });
        // Sin cristal, los últimos píxeles del borde derecho cambian el tamaño de la
        // ventana: el contenido (y su barra de desplazamiento) se queda fuera de esa franja.
        let edge = if self.resizable_edges(ctx) { RESIZE_EDGE } else { 0.0 };
        egui::CentralPanel::default().frame(egui::Frame::none().inner_margin(egui::Margin { right: edge, ..Default::default() })).show(ctx, |ui| {
            if modal {
                // Al desactivar, egui funde los colores hacia este: uno opaco del tono de la
                // ventana atenúa el contenido en lugar de hacerlo desaparecer.
                ui.visuals_mut().widgets.noninteractive.weak_bg_fill = p.dim;
                ui.disable();
            }
            self.content(ui, &mut acts)
        });

        self.toasts(ctx);
        self.resize_edges(ctx);
        self.files.end_frame(ctx);

        for a in acts {
            self.handle(ctx, a);
        }
        // En el mismo fotograma en que se lanza un trabajo o se abre la hoja de imágenes.
        self.release_sectors_if_unused();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, RawInput};

    const ROW_H: f32 = 96.0;

    fn demo_app(ctx: &Context) -> App {
        theme::install_fonts(ctx);
        let settings = Settings::default();
        let p = theme::palette(settings.mode, settings.accent, true);
        theme::apply(ctx, &p);
        let mut app = App {
            p,
            settings,
            glass: false,
            disks: Vec::new(),
            demo: true,
            loaded: false,
            scan_error: None,
            sel_disk: String::new(),
            sel: Target::Disk,
            collapsed: HashSet::new(),
            view: View::Overview,
            sheet: None,
            sheet_origin: None,
            esc_busy: false,
            job: None,
            toasts: Vec::new(),
            helper: Arc::new(Mutex::new(None)),
            tools: sys::Tools::detect(),
            usage: Default::default(),
            sectors: Default::default(),
            files: Default::default(),
            scan_rx: None,
            fingerprint: 0,
            last_check: Instant::now(),
            last_frame: Instant::now(),
            pending_image: None,
            select_when_found: None,
            attach_result: None,
            script: None,
        };
        app.start_scan(ctx);
        app
    }

    /// Ventana de mentira: ejecuta fotogramas con los eventos que se le pasen.
    struct Bench {
        ctx: Context,
        app: App,
        size: egui::Vec2,
        time: f64,
        closed: bool,
    }

    impl Bench {
        fn new(width: f32, height: f32) -> Bench {
            let ctx = Context::default();
            let app = demo_app(&ctx);
            let mut b = Bench { ctx, app, size: vec2(width, height), time: 0.0, closed: false };
            b.run(Vec::new());
            b.run(Vec::new());
            b
        }

        fn run(&mut self, events: Vec<Event>) {
            self.time += 1.0 / 60.0;
            let input = RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), self.size)), time: Some(self.time), focused: true, events, ..Default::default() };
            let app = &mut self.app;
            let out = self.ctx.run(input, |ctx| app.tick(ctx));
            self.closed |= out.viewport_output.values().any(|v| v.commands.iter().any(|c| matches!(c, ViewportCommand::Close)));
        }

        fn key(&mut self, key: Key) {
            self.run(vec![Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }]);
            self.run(vec![Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::NONE }]);
        }

        fn click(&mut self, pos: egui::Pos2) {
            self.run(vec![Event::PointerMoved(pos)]);
            self.run(vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }]);
            self.run(vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }]);
            self.run(Vec::new());
        }

        /// Mide con las fuentes reales, dentro de un fotograma.
        fn measure<T>(&mut self, f: impl FnOnce(&Ui, &Palette) -> T) -> T {
            let p = self.app.p;
            let mut out = None;
            let mut f = Some(f);
            self.time += 1.0 / 60.0;
            let input = RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), self.size)), time: Some(self.time), ..Default::default() };
            let _ = self.ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    if let Some(f) = f.take() {
                        out = Some(f(ui, &p));
                    }
                });
            });
            out.expect("se ha medido")
        }

        fn select_first_partition(&mut self) {
            let (disk, part) = self.app.disks.iter().find_map(|d| d.partitions.first().map(|x| (d.path.clone(), x.path.clone()))).expect("hay particiones de demostración");
            self.app.sel_disk = disk;
            self.app.sel = Target::Part(part);
            self.run(Vec::new());
        }

        /// Capa del elemento que tiene el foco de teclado.
        fn focus_order(&self) -> Option<egui::Order> {
            let id = self.ctx.memory(|m| m.focused())?;
            self.ctx.read_response(id).map(|r| r.layer_id.order)
        }
    }

    #[test]
    fn toolbar_fit_never_overflows() {
        let widths = [108.0, 76.0, 95.0, 58.0, 78.0, 105.0, 85.0];
        let (views, compact, more) = (360.0, 120.0, 58.0);
        for row in (150..1400).step_by(7) {
            let row = row as f32;
            let fit = toolbar_fit(row, views, compact, &widths, more);
            let seg = if fit.compact_views { compact } else { views };
            let mut used: f32 = widths[..fit.shown].iter().sum::<f32>() + TOOL_GAP * fit.shown.saturating_sub(1) as f32;
            if fit.shown < widths.len() {
                used += more + if fit.shown > 0 { TOOL_GAP } else { 0.0 };
            }
            // Solo puede no caber cuando ni «Más» entra junto al selector compacto.
            if row >= compact + VIEWS_GAP + more {
                assert!(seg + VIEWS_GAP + used <= row + 0.01, "ancho {row}: {fit:?} ocupa {}", seg + VIEWS_GAP + used);
            }
        }
        assert_eq!(toolbar_fit(2000.0, views, compact, &widths, more), ToolbarFit { compact_views: false, shown: 7 });
        assert_eq!(toolbar_fit(644.0, views, compact, &widths, more), ToolbarFit { compact_views: false, shown: 2 });
        assert_eq!(toolbar_fit(400.0, views, compact, &widths, more), ToolbarFit { compact_views: true, shown: 2 });
    }

    /// En el ancho mínimo de la ventana el selector de vista recibe sus clics y las
    /// herramientas que no caben están en «Más».
    #[test]
    fn toolbar_does_not_cover_view_selector_at_minimum_width() {
        for with_part in [false, true] {
            let mut b = Bench::new(940.0, 600.0);
            if with_part {
                b.select_first_partition();
            }
            let views = VIEWS;
            let (seg_w, last_w) = b.measure(|ui, p| (w::segmented_width(ui, p, &views, false), w::segmented_width(ui, p, &views[2..3], false) - 6.0));
            let left = b.app.settings.sidebar_width + 22.0;
            let row_y = 40.0 + (ROW_H - 6.0 - 40.0) / 2.0;
            assert!(left + seg_w + VIEWS_GAP + 58.0 < 940.0 - 14.0, "el selector deja sitio a «Más»");
            let files_w = b.measure(|ui, p| w::segmented_width(ui, p, &views[3..], false) - 6.0);
            // Clic en el centro de «Sectores» y de «Archivos», el último segmento.
            b.click(pos2(left + seg_w - 3.0 - files_w - last_w / 2.0, row_y));
            assert_eq!(b.app.view, View::Sectors, "con partición: {with_part}");
            b.click(pos2(left + seg_w - 3.0 - files_w / 2.0, row_y));
            assert_eq!(b.app.view, View::Files, "con partición: {with_part}");
            assert!(b.app.sheet.is_none());
            // «Más» está en el extremo derecho y abre su menú.
            b.click(pos2(940.0 - 14.0 - 29.0, row_y));
            assert!(b.ctx.memory(|m| m.any_popup_open()), "se abre «Más»");
        }
    }

    /// Con el tamaño inicial de la ventana caben las cuatro pestañas con su nombre y
    /// todas las herramientas, sin botón «Más».
    #[test]
    fn default_width_shows_views_and_every_tool() {
        let mut b = Bench::new(1180.0, 760.0);
        let row = 1180.0 - b.app.settings.sidebar_width - 22.0 - 14.0;
        for tools in [["Nueva partición", "Formatear", "Redimensionar", "Eliminar", "Desmontar", "Primeros auxilios", "Crear imagen"], ["Nueva partición", "Borrar disco", "Redimensionar", "Eliminar", "Montar", "Primeros auxilios", "Crear imagen"]] {
            let (views, compact, widths, more) = b.measure(|ui, p| (w::segmented_width(ui, p, &VIEWS, false), w::segmented_width(ui, p, &VIEWS, true), tools.map(|n| w::tool_button_width(ui, p, n)), w::tool_button_width(ui, p, MORE)));
            assert_eq!(toolbar_fit(row, views, compact, &widths, more), ToolbarFit { compact_views: false, shown: 7 }, "{tools:?}");
        }
    }

    /// Lo mismo en todos los idiomas: con las traducciones de cada catálogo, a 1180 px
    /// caben las cuatro pestañas con su nombre y todas las herramientas. Si una traducción
    /// nueva de un botón no cabe, hay que acortarla en su `.po`. La única excepción es
    /// «Desconectar imagen», el nombre más largo: con una imagen seleccionada la última
    /// herramienta puede pasar a «Más».
    #[test]
    fn default_width_shows_every_tool_in_every_language() {
        use nucleo::i18n::translate;
        let mut b = Bench::new(1180.0, 760.0);
        let row = 1180.0 - b.app.settings.sidebar_width - 22.0 - 14.0;
        let mut wrong = Vec::new();
        for lang in Lang::ALL {
            let views = VIEWS.map(|(icon, name)| (icon, translate(lang, name)));
            for second in ["Formatear", "Borrar disco"] {
                for fifth in ["Montar", "Desmontar", "Expulsar"] {
                    let tools = ["Nueva partición", second, "Redimensionar", "Eliminar", fifth, "Primeros auxilios", "Crear imagen"].map(|name| translate(lang, name));
                    let (full, compact, widths, more) = b.measure(|ui, p| (w::segmented_width(ui, p, &views, false), w::segmented_width(ui, p, &views, true), tools.map(|n| w::tool_button_width(ui, p, n)), w::tool_button_width(ui, p, translate(lang, MORE))));
                    let fit = toolbar_fit(row, full, compact, &widths, more);
                    if fit != (ToolbarFit { compact_views: false, shown: 7 }) {
                        let used = full + VIEWS_GAP + widths.iter().sum::<f32>() + TOOL_GAP * 6.0;
                        wrong.push(format!("{}: {tools:?} ocupa {used:.0} de {row:.0} px ({fit:?})", lang.code()));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "barras que no caben:\n{}", wrong.join("\n"));
    }

    /// Con una hoja abierta, el tabulador no sale de ella ni llega a los botones de la
    /// ventana (antes Tab, Tab, Espacio cerraba la aplicación).
    #[test]
    fn keyboard_focus_stays_inside_open_sheet() {
        let mut b = Bench::new(940.0, 600.0);
        let before = (b.app.sel_disk.clone(), b.app.sel.clone(), b.app.view);
        b.app.handle(&b.ctx.clone(), Act::About);
        b.run(Vec::new());
        assert!(b.app.sheet.is_some());
        let mut reached_sheet = false;
        for _ in 0..40 {
            b.key(Key::Tab);
            if let Some(order) = b.focus_order() {
                assert_eq!(order, egui::Order::Foreground, "el foco está en la hoja");
                reached_sheet = true;
            }
            // Espacio no activa nada de la ventana de debajo.
            if b.focus_order().is_none() {
                b.key(Key::Space);
            }
        }
        assert!(reached_sheet, "el tabulador sí recorre los controles de la hoja");
        // Sin hoja, el mismo recorrido sí pasa por la ventana.
        let mut plain = Bench::new(940.0, 600.0);
        let mut reached_window = false;
        for _ in 0..40 {
            plain.key(Key::Tab);
            reached_window |= plain.focus_order().is_some_and(|o| o != egui::Order::Foreground);
        }
        assert!(reached_window, "la prueba recorre de verdad los controles");
        assert!(!b.closed);
        assert_eq!((b.app.sel_disk.clone(), b.app.sel.clone(), b.app.view), before);
    }

    /// Esc con un campo en edición solo suelta el campo; el siguiente cierra la hoja.
    #[test]
    fn escape_belongs_first_to_the_focused_field() {
        let mut b = Bench::new(940.0, 600.0);
        let disk = b.app.disk().cloned().expect("hay disco de demostración");
        b.app.sheet = Some(Sheet::Erase { table: Table::Gpt, fs: nucleo::ops::Fs::Ext4, label: String::new() });
        b.app.sheet_origin = Some((disk, b.app.sel.clone()));
        b.run(Vec::new());
        // El primer control de la hoja es el campo «Nombre»: se llega con el tabulador
        // y lo que se escribe va a parar a él.
        let typed = |b: &Bench| matches!(&b.app.sheet, Some(Sheet::Erase { label, .. }) if label == "x");
        for _ in 0..4 {
            b.key(Key::Tab);
            b.run(vec![Event::Text("x".into())]);
            if typed(&b) {
                break;
            }
        }
        assert!(typed(&b), "el campo de texto tiene el foco");
        b.key(Key::Escape);
        assert!(typed(&b), "el primer Esc no cierra la hoja ni pierde lo escrito");
        b.key(Key::Escape);
        assert!(b.app.sheet.is_none(), "el segundo Esc la cierra");
    }

    /// Carpeta temporal propia de una prueba, con dos subcarpetas para los paneles.
    fn scratch(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("disknova-vista-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (left, right) = (root.join("origen"), root.join("destino"));
        std::fs::create_dir_all(left.join("carpeta")).expect("carpeta temporal");
        std::fs::create_dir_all(&right).expect("carpeta temporal");
        std::fs::write(left.join("carpeta/dentro.txt"), b"dentro").expect("archivo temporal");
        std::fs::write(left.join("uno.txt"), b"uno").expect("archivo temporal");
        std::fs::write(left.join("dos.txt"), b"dos").expect("archivo temporal");
        (root, left, right)
    }

    /// Banco con la vista Archivos abierta sobre dos carpetas temporales.
    fn files_bench(left: &std::path::Path, right: &std::path::Path) -> Bench {
        let mut b = Bench::new(1180.0, 760.0);
        b.select_first_partition();
        b.app.view = View::Files;
        b.app.files.open_for_test(&b.ctx.clone(), left, right);
        settle(&mut b);
        b
    }

    /// Ejecuta fotogramas hasta que no quedan lecturas ni tareas de archivos pendientes.
    fn settle(b: &mut Bench) {
        for _ in 0..2000 {
            b.run(Vec::new());
            if b.app.files.idle() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        b.run(Vec::new());
        assert!(b.app.files.idle(), "la vista Archivos termina lo que tenía pendiente");
    }

    /// En la vista Archivos, Supr, F2 y Ctrl+N actúan sobre archivos y nunca abren las
    /// hojas de particiones; Tab cambia de panel sin dejar el foco en ningún botón.
    #[test]
    fn files_view_keys_never_reach_partitions() {
        let (root, left, right) = scratch("teclas");
        let mut b = files_bench(&left, &right);
        assert_eq!(b.app.files.names(0), ["carpeta", "dos.txt", "uno.txt"]);
        // Una partición sin montar que, fuera de esta vista, Supr sí ofrecería eliminar.
        for d in &mut b.app.disks {
            d.demo = false;
        }
        let d = b.app.disks.iter_mut().find(|d| !d.system() && !d.read_only && d.partitions.iter().any(|x| x.kind != PartKind::Extended)).expect("hay un disco de demostración que no es el del sistema");
        let x = d.partitions.iter_mut().find(|x| x.kind != PartKind::Extended).expect("tiene particiones");
        x.vol.mountpoints.clear();
        x.vol.holders.clear();
        x.read_only = false;
        let (disk, part) = (d.path.clone(), x.path.clone());
        b.app.sel_disk = disk;
        b.app.sel = Target::Part(part);
        settle(&mut b);
        assert!(b.app.can(&Act::Delete).is_ok(), "hay una partición que se podría eliminar");
        // Sin nada seleccionado, Supr y F2 no abren ninguna hoja.
        b.key(Key::Delete);
        b.key(Key::F2);
        assert!(b.app.sheet.is_none());
        // Con un archivo seleccionado, abren las hojas de la vista.
        b.key(Key::ArrowDown);
        b.key(Key::ArrowDown);
        assert_eq!(b.app.files.selected_count(), 1);
        for key in [Key::Delete, Key::F2] {
            b.key(key);
            assert!(matches!(b.app.sheet, Some(Sheet::Files(_))), "{key:?} abre una hoja de archivos");
            // Intro no confirma la eliminación; Esc cierra (dos veces si hay un campo en edición).
            if key == Key::Delete {
                b.key(Key::Enter);
                assert!(matches!(b.app.sheet, Some(Sheet::Files(_))));
            }
            b.key(Key::Escape);
            b.key(Key::Escape);
            assert!(b.app.sheet.is_none());
        }
        let ctrl_n = |pressed| Event::Key { key: Key::N, physical_key: None, pressed, repeat: false, modifiers: Modifiers::COMMAND };
        b.run(vec![ctrl_n(true)]);
        b.run(vec![ctrl_n(false)]);
        assert!(matches!(b.app.sheet, Some(Sheet::Files(_))), "Ctrl+N pide el nombre de una carpeta");
        b.key(Key::Escape);
        b.key(Key::Escape);
        assert!(b.app.sheet.is_none());
        // Los atajos de discos y particiones no actúan en esta vista: ni abren su hoja ni
        // montan, desmontan o expulsan nada.
        assert!(b.app.can(&Act::Format).is_ok() && b.app.can(&Act::Mount).is_ok(), "fuera de esta vista sí actuarían");
        for key in [Key::F, Key::D, Key::K, Key::I, Key::E, Key::M] {
            let ctrl = |pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::COMMAND };
            b.run(vec![ctrl(true)]);
            b.run(vec![ctrl(false)]);
            assert!(b.app.sheet.is_none(), "Ctrl+{key:?} no abre ninguna hoja en Archivos");
            assert!(b.app.job.is_none(), "Ctrl+{key:?} no lanza ninguna tarea en Archivos");
        }
        assert!(left.join("dos.txt").exists() && left.join("uno.txt").exists(), "no se ha tocado nada");
        // Tab cambia de panel y no deja el foco en ningún control de la ventana.
        assert_eq!(b.app.files.active_pane(), 0);
        b.key(Key::Tab);
        assert_eq!(b.app.files.active_pane(), 1);
        assert!(b.ctx.memory(|m| m.focused()).is_none());
        // Retroceso sube un nivel en el panel activo.
        b.key(Key::Backspace);
        settle(&mut b);
        assert!(b.app.files.names(1).contains(&"destino".to_string()));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Copiar lleva lo seleccionado al otro panel; repetirlo pregunta qué hacer con los
    /// que ya existen; mover los quita del origen; eliminar pide confirmación.
    #[test]
    fn files_view_copies_moves_and_deletes_between_panes() {
        use crate::files_view::FileAct;
        let (root, left, right) = scratch("copia");
        let mut b = files_bench(&left, &right);
        let ctx = b.ctx.clone();
        assert!(b.app.can_file(FileAct::Copy).is_err(), "sin selección no hay nada que copiar");
        b.app.files.select_all_for_test();
        b.app.try_file(&ctx, FileAct::Copy);
        assert!(b.app.busy() && b.app.can(&Act::Format).is_err(), "con la copia en marcha no se tocan los discos");
        settle(&mut b);
        assert!(b.app.sheet.is_none(), "una copia limpia no deja ninguna hoja");
        assert_eq!(b.app.files.names(1), ["carpeta", "dos.txt", "uno.txt"]);
        assert_eq!(std::fs::read(right.join("carpeta/dentro.txt")).expect("copiado"), b"dentro");
        assert!(left.join("uno.txt").exists(), "copiar no quita el origen");
        // Otra vez lo mismo: ya existen, así que se pregunta.
        b.app.try_file(&ctx, FileAct::Copy);
        settle(&mut b);
        assert!(matches!(b.app.sheet, Some(Sheet::Files(_))), "hoja de conflictos");
        b.key(Key::Enter);
        assert!(matches!(b.app.sheet, Some(Sheet::Files(_))), "Intro no elige por el usuario");
        b.key(Key::Escape);
        assert!(b.app.sheet.is_none());
        assert_eq!(b.app.files.names(1).len(), 3, "cancelar no copia nada");
        // Eliminar en el panel derecho: hoja de confirmación y, al cerrarla, nada borrado.
        b.key(Key::Tab);
        b.app.files.select_all_for_test();
        b.app.try_file(&ctx, FileAct::Delete);
        assert!(matches!(b.app.sheet, Some(Sheet::Files(_))));
        b.key(Key::Escape);
        assert!(right.join("uno.txt").exists());
        // Mover de la derecha a una carpeta vacía de la izquierda.
        let empty = root.join("vacia");
        std::fs::create_dir_all(&empty).expect("carpeta temporal");
        b.app.files.open_for_test(&ctx, &empty, &right);
        settle(&mut b);
        b.key(Key::Tab);
        assert_eq!(b.app.files.active_pane(), 1);
        b.app.files.select_all_for_test();
        b.app.try_file(&ctx, FileAct::Move);
        settle(&mut b);
        assert!(b.app.sheet.is_none());
        assert_eq!(b.app.files.names(0), ["carpeta", "dos.txt", "uno.txt"]);
        assert!(b.app.files.names(1).is_empty(), "mover vacía el origen");
        assert!(empty.join("carpeta/dentro.txt").exists() && !right.join("uno.txt").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn availability_matches_what_the_action_does() {
        let b = Bench::new(940.0, 600.0);
        let mut app = b.app;
        // Clonar solo lee el disco seleccionado: que sea de solo lectura no lo impide.
        app.demo = false;
        for d in &mut app.disks {
            d.demo = false;
            d.read_only = true;
        }
        assert!(app.can(&Act::CloneDisk).is_ok());
        assert!(app.can(&Act::Erase).is_err());
    }
}
