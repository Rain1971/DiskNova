//! Hoja de imágenes de disco: guardar un disco en un archivo, restaurar un archivo en un
//! disco y clonar un disco en otro. Muestra el progreso y permite detener la copia.

use crate::app::{Act, App};
use crate::icons::Icon;
use crate::jobs::{self, lock};
use crate::sheets::{buttons, field, head, same_target, Outcome};
use crate::widgets::{self as w, Kind};
use egui::{Align, Layout, Ui};
use nucleo::fmt_size;
use nucleo::i18n;
use nucleo::imaging::{self, ImgState, Phase, Shared};
use nucleo::model::Disk;
use nucleo::ops::{self, Event};
use nucleo::runner::{OpenMode, Runner};
use nucleo::{t, tr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Create,
    Restore,
    Clone,
}

pub struct ImageSheet {
    mode: Mode,
    /// Origen de «Crear»: ruta del dispositivo, tamaño y nombre para mostrar.
    source: (String, u64, String),
    file: Option<PathBuf>,
    /// Disco de destino de «Clonar», tal como era al elegirlo.
    target: Option<Disk>,
    verify: bool,
    state: Option<Shared>,
    stop: Arc<AtomicBool>,
    error: Option<String>,
}

fn secs_text(s: u64) -> String {
    if s >= 3600 {
        format!("{} h {} min", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{} min {} s", s / 60, s % 60)
    } else {
        format!("{s} s")
    }
}

/// Un cifrado abierto o un grupo LVM activo sobre el disco impiden sobrescribirlo, y
/// desmontar no los cierra: se rechaza antes de tocar nada.
fn check_no_holders(disk: &Disk) -> Result<(), String> {
    if !disk.vol.holders.is_empty() || disk.partitions.iter().any(|p| !p.vol.holders.is_empty()) {
        return Err(tr!("«{name}» contiene un volumen cifrado o un grupo LVM abierto. Ciérralo o desactívalo antes de sobrescribir el disco.", name = disk.display_name()));
    }
    Ok(())
}

/// Desmonta todo lo que haya montado en el disco de destino antes de sobrescribirlo y
/// va contando en la hoja lo que hace. Devuelve si ha desmontado algo.
fn unmount_all(runner: &mut dyn Runner, disk: &Disk, state: &Shared) -> Result<bool, String> {
    ops::unmount_all(runner, disk, &mut |event| {
        if let Event::Step(text) = event {
            lock(state).status = text.to_string();
        }
    })
}

/// Añade a un error el aviso de que ya se había desmontado algo del disco.
fn with_note(e: String, unmounted: bool) -> String {
    if unmounted {
        tr!("{error}\nLos volúmenes de este disco que estaban montados se han quedado desmontados.", error = e)
    } else {
        e
    }
}

fn reread(runner: &mut dyn Runner, disk: &str) {
    let arg = vec![disk.to_string()];
    let ok = runner.run("partprobe", &arg, None, &mut |_| {}).map(|o| o.ok()).unwrap_or(false);
    if !ok {
        let _ = runner.run("blockdev", &["--rereadpt".to_string(), disk.to_string()], None, &mut |_| {});
    }
    let _ = runner.run("udevadm", &["settle".to_string()], None, &mut |_| {});
}

fn fail(state: &Shared, msg: String) {
    let mut st = lock(state);
    st.error = Some(msg);
    st.done = true;
}

impl ImageSheet {
    pub fn open(app: &App, act: &Act) -> Option<ImageSheet> {
        let d = app.disk()?;
        let mode = match act {
            Act::CreateImage => Mode::Create,
            Act::RestoreImage => Mode::Restore,
            _ => Mode::Clone,
        };
        let source = match (mode, app.part()) {
            (Mode::Create, Some((_, p))) => (p.path.clone(), p.size, p.display_name()),
            _ => (d.path.clone(), d.size, d.display_name()),
        };
        Some(ImageSheet { mode, source, file: None, target: None, verify: true, state: None, stop: Arc::new(AtomicBool::new(false)), error: None })
    }

    /// La copia ya se ha lanzado: trabaja sobre los dispositivos que abrió y no depende
    /// del disco seleccionado.
    pub fn started(&self) -> bool {
        self.state.is_some()
    }

    pub fn running(&self) -> bool {
        self.state.as_ref().is_some_and(|s| !lock(s).done)
    }

    /// La operación ha podido cambiar el contenido de algún disco.
    pub fn changed_disks(&self) -> bool {
        self.mode != Mode::Create && self.state.is_some()
    }

    fn start(&mut self, app: &App, ctx: &egui::Context, disk: &Disk) {
        self.error = None;
        let state = ImgState::shared();
        lock(&state).status = t("Esperando autorización…").into();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        let (helper, ctx2, st) = (app.helper.clone(), ctx.clone(), state.clone());
        let verify = self.verify;
        match self.mode {
            Mode::Create => {
                let Some(dest) = self.file.clone() else { return };
                let (src, size, _) = self.source.clone();
                if let Err(e) = imaging::check_create_size(disk, size, &dest) {
                    self.error = Some(e);
                    return;
                }
                std::thread::spawn(move || {
                    match jobs::with_helper(&helper, |r| r.open(&src, OpenMode::READ_DIRECT)) {
                        Ok(f) => {
                            let _ = imaging::create_image(f, size, dest, st, stop).join();
                        }
                        Err(e) => fail(&st, e),
                    }
                    ctx2.request_repaint();
                });
            }
            Mode::Restore => {
                let Some(image) = self.file.clone() else { return };
                if let Err(e) = imaging::check_restore(&image, disk).and_then(|_| check_no_holders(disk)) {
                    self.error = Some(e);
                    return;
                }
                let d = disk.clone();
                std::thread::spawn(move || {
                    let opened = jobs::with_helper(&helper, |r| {
                        let unmounted = unmount_all(r, &d, &st)?;
                        r.open(&d.path, OpenMode::WRITE_DIRECT_EXCL).map_err(|e| with_note(e, unmounted))
                    });
                    match opened {
                        Ok(f) => {
                            let _ = imaging::restore_image(image, f, d.size, d.sector, verify, st, stop).join();
                            let _ = jobs::with_helper(&helper, |r| {
                                reread(r, &d.path);
                                Ok(())
                            });
                        }
                        Err(e) => fail(&st, e),
                    }
                    ctx2.request_repaint();
                });
            }
            Mode::Clone => {
                let Some(chosen) = self.target.clone() else { return };
                // El destino es el disco que se destruye: tiene que seguir siendo el que
                // se eligió, no otro que haya heredado su ruta. Se usa su estado actual
                // (lo montado puede haber cambiado desde entonces).
                let Some(dst) = app.disks.iter().find(|x| same_target(x, &chosen)).cloned() else {
                    self.target = None;
                    self.error = Some(tr!("El disco de destino ha cambiado o se ha desconectado. Vuelve a elegirlo."));
                    return;
                };
                if let Err(e) = imaging::check_clone(disk, &dst).and_then(|_| check_no_holders(&dst)) {
                    self.error = Some(e);
                    return;
                }
                let src = disk.clone();
                std::thread::spawn(move || {
                    let opened = jobs::with_helper(&helper, |r| {
                        let unmounted = unmount_all(r, &dst, &st)?;
                        let s = r.open(&src.path, OpenMode::READ_DIRECT).map_err(|e| with_note(e, unmounted))?;
                        let d = r.open(&dst.path, OpenMode::WRITE_DIRECT_EXCL).map_err(|e| with_note(e, unmounted))?;
                        Ok((s, d))
                    });
                    match opened {
                        Ok((s, d)) => {
                            let _ = imaging::clone_disk(s, src.size, d, dst.size, dst.sector, verify, st, stop).join();
                            let _ = jobs::with_helper(&helper, |r| {
                                reread(r, &dst.path);
                                Ok(())
                            });
                        }
                        Err(e) => fail(&st, e),
                    }
                    ctx2.request_repaint();
                });
            }
        }
        self.state = Some(state);
    }

    pub fn show(&mut self, app: &mut App, ui: &mut Ui) -> Outcome {
        let p = app.p;
        // El progreso va antes de exigir disco: una copia en marcha no se cierra porque
        // la lista de discos cambie.
        if let Some(state) = self.state.clone() {
            return self.progress(ui, &p, &state);
        }
        let Some(disk) = app.disk().cloned() else { return Outcome::Close };
        // Impedimento que se comprueba en cada fotograma, con el estado actual del disco.
        let mut problem: Option<String> = None;
        match self.mode {
            Mode::Create => {
                // La imagen de una partición no lleva tabla de particiones: no se promete
                // restaurarla en un disco, que es lo único que hace «Restaurar imagen».
                let text = if self.source.0 != disk.path {
                    tr!("Guarda en un archivo una copia exacta de esta partición ({size}). Contiene solo la partición, no el disco entero ni su tabla de particiones.", size = fmt_size(self.source.1))
                } else {
                    tr!("Guarda en un archivo una copia exacta del disco entero ({size}). Sirve como copia de seguridad o para restaurarla después en otro disco.", size = fmt_size(self.source.1))
                };
                head(ui, &p, Icon::Save, p.accent, &tr!("Crear una imagen de «{name}»", name = self.source.2), &text);
                field(ui, &p, t("Guardar en"), |ui| {
                    let text = self.file.as_ref().map(|f| f.display().to_string()).unwrap_or_else(|| tr!("Ningún archivo elegido"));
                    if w::button(ui, &p, t("Elegir…"), Kind::Plain, true).clicked() {
                        let name: String = self.source.2.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
                        if let Some(f) = rfd::FileDialog::new().set_title(t("Guardar la imagen de disco")).set_file_name(format!("{}.img", name.trim_matches('-'))).save_file() {
                            self.file = Some(f);
                            self.error = None;
                        }
                    }
                    let shown = w::fit(ui.painter(), &text, 12.5, 240.0);
                    w::label(ui, &shown, 12.5, if self.file.is_some() { p.text } else { p.faint }).on_hover_text(text);
                });
            }
            Mode::Restore => {
                head(ui, &p, Icon::Restore, p.danger, &tr!("Restaurar una imagen en «{name}»", name = disk.display_name()), &tr!("El contenido actual del disco ({size}) se sustituirá por el de la imagen. Esta acción no se puede deshacer.", size = fmt_size(disk.size)));
                field(ui, &p, t("Imagen"), |ui| {
                    let text = self.file.as_ref().map(|f| f.display().to_string()).unwrap_or_else(|| tr!("Ningún archivo elegido"));
                    if w::button(ui, &p, t("Elegir…"), Kind::Plain, true).clicked() {
                        if let Some(f) = rfd::FileDialog::new().set_title(t("Imagen que restaurar")).add_filter(t("Imágenes de disco"), &["img", "iso", "raw", "bin", "dd", "image"]).add_filter(t("Todos los archivos"), &["*"]).pick_file() {
                            self.file = Some(f);
                            self.error = None;
                        }
                    }
                    let shown = w::fit(ui.painter(), &text, 12.5, 240.0);
                    w::label(ui, &shown, 12.5, if self.file.is_some() { p.text } else { p.faint }).on_hover_text(text);
                });
                if let Some(f) = &self.file {
                    match imaging::check_restore(f, &disk) {
                        Ok(size) => {
                            field(ui, &p, t("Tamaño"), |ui| {
                                w::label(ui, &tr!("{size} (el disco tiene {disk_size})", size = fmt_size(size), disk_size = fmt_size(disk.size)), 13.0, p.text);
                            });
                            problem = check_no_holders(&disk).err();
                        }
                        Err(e) => problem = Some(e),
                    }
                }
                field(ui, &p, "", |ui| {
                    ui.checkbox(&mut self.verify, t("Verificar la copia al terminar"));
                });
            }
            Mode::Clone => {
                head(ui, &p, Icon::Clone, p.danger, &tr!("Clonar «{name}»", name = disk.display_name()), t("Copia el disco entero, sector a sector, en otro disco. Todo lo que haya en el disco de destino se perderá."));
                let others: Vec<&Disk> = app.disks.iter().filter(|x| x.path != disk.path && !x.demo).collect();
                field(ui, &p, t("Destino"), |ui| {
                    let cur = self.target.as_ref().map(|x| format!("{} · {}", x.display_name(), fmt_size(x.size))).unwrap_or_else(|| tr!("Elige un disco"));
                    egui::ComboBox::from_id_salt("destino-clon").width(300.0).selected_text(cur).show_ui(ui, |ui| {
                        for x in &others {
                            let unfit = imaging::check_clone(&disk, x).and_then(|_| check_no_holders(x)).err();
                            let label = format!("{} · {} · {}", x.display_name(), fmt_size(x.size), x.name);
                            let r = ui.add_enabled(unfit.is_none(), egui::SelectableLabel::new(self.target.as_ref().is_some_and(|chosen| same_target(chosen, x)), label));
                            if r.clicked() {
                                self.target = Some((*x).clone());
                                self.error = None;
                            }
                            if let Some(e) = unfit {
                                r.on_disabled_hover_text(e);
                            }
                        }
                    });
                });
                // El destino elegido se suelta si ya no es el mismo disco.
                if let Some(chosen) = &self.target {
                    match others.iter().find(|x| same_target(x, chosen)) {
                        Some(x) => problem = imaging::check_clone(&disk, x).and_then(|_| check_no_holders(x)).err(),
                        None => {
                            self.target = None;
                            self.error = Some(tr!("El disco de destino ha cambiado o se ha desconectado. Vuelve a elegirlo."));
                        }
                    }
                }
                field(ui, &p, "", |ui| {
                    ui.checkbox(&mut self.verify, t("Verificar la copia al terminar"));
                });
            }
        }
        if let Some(e) = problem.as_ref().or(self.error.as_ref()) {
            w::banner(ui, &p, Icon::Warning, p.warn, e);
        }
        let ready = problem.is_none()
            && match self.mode {
                Mode::Create => self.file.is_some(),
                Mode::Restore => self.file.is_some(),
                Mode::Clone => self.target.is_some(),
            };
        let (label, kind) = match self.mode {
            Mode::Create => (t("Crear imagen"), Kind::Primary),
            Mode::Restore => (t("Restaurar"), Kind::Danger),
            Mode::Clone => (t("Clonar"), Kind::Danger),
        };
        let (cancel, accept) = buttons(ui, &p, label, kind, ready);
        if cancel {
            return Outcome::Close;
        }
        if accept {
            self.start(app, ui.ctx(), &disk);
        }
        Outcome::Keep
    }

    fn progress(&mut self, ui: &mut Ui, p: &crate::theme::Palette, state: &Shared) -> Outcome {
        let st = lock(state).clone();
        let title = match self.mode {
            Mode::Create => t("Creando la imagen"),
            Mode::Restore => t("Restaurando la imagen"),
            Mode::Clone => t("Clonando el disco"),
        };
        if !st.done {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(150));
            head(ui, p, Icon::Image, p.accent, title, if st.status.is_empty() { st.phase.label() } else { &st.status });
            w::bar(ui, p, st.progress(), p.accent, 10.0);
            ui.horizontal(|ui| {
                let (done, total) = (fmt_size(st.bytes), fmt_size(st.total));
                let left = if st.phase == Phase::Verifying {
                    tr!("Verificando · {done} de {total}", done = done, total = total)
                } else {
                    tr!("{done} de {total}", done = done, total = total)
                };
                w::label(ui, &left, 12.5, p.weak);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let speed = i18n::fmt_decimal(st.mbs, 0);
                    let right = match st.eta_secs() {
                        Some(eta) => tr!("{speed} MB/s · quedan {time}", speed = speed, time = secs_text(eta)),
                        None => format!("{speed} MB/s"),
                    };
                    if st.total > 0 {
                        w::label(ui, &right, 12.5, p.weak);
                    }
                });
            });
            let mut out = Outcome::Keep;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let stopping = self.stop.load(Ordering::Relaxed);
                if w::button(ui, p, if stopping { t("Deteniendo…") } else { t("Detener") }, Kind::Plain, !stopping).clicked() {
                    self.stop.store(true, Ordering::Relaxed);
                }
            });
            let _ = &mut out;
            return out;
        }
        match (&st.error, st.cancelled) {
            (_, true) => {
                let body = st.error.as_deref().unwrap_or(if self.mode == Mode::Create { t("La imagen incompleta se ha borrado.") } else { t("El disco de destino ha quedado a medias: su contenido no es válido.") });
                // El título ya dice que se ha detenido; el motor da solo la consecuencia.
                head(ui, p, Icon::Stop, p.warn, t("Copia detenida"), body)
            }
            (Some(e), _) => head(ui, p, Icon::Warning, p.warn, t("No se ha podido completar"), e),
            (None, _) => head(ui, p, Icon::Check, p.ok, t("Terminado"), st.ok_message.as_deref().unwrap_or(t("La copia se ha completado."))),
        }
        let mut out = Outcome::Keep;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if w::button(ui, p, t("Aceptar"), Kind::Primary, true).clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                out = Outcome::Close;
            }
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleo::model::{Holder, Partition};

    fn part(n: u32, mounts: &[&str]) -> Partition {
        let mut p = Partition { path: format!("/dev/prueba{n}"), number: n, ..Default::default() };
        p.vol.mountpoints = mounts.iter().map(|m| m.to_string()).collect();
        p
    }

    fn disk(parts: Vec<Partition>) -> Disk {
        Disk { path: "/dev/prueba".into(), partitions: parts, ..Default::default() }
    }

    #[test]
    fn open_failure_says_what_was_left_unmounted() {
        assert_eq!(with_note("No se pudo abrir.".into(), false), "No se pudo abrir.");
        assert!(with_note("No se pudo abrir.".into(), true).ends_with("se han quedado desmontados."));
    }

    #[test]
    fn open_holders_block_overwriting() {
        let mut p = part(1, &[]);
        assert!(check_no_holders(&disk(vec![p.clone()])).is_ok());
        p.vol.holders = vec![Holder::default()];
        assert!(check_no_holders(&disk(vec![p])).is_err());
    }

    #[test]
    fn same_target_ignores_mounts_but_not_layout() {
        let a = disk(vec![part(1, &[])]);
        let mut b = disk(vec![part(1, &["/mnt/a"])]);
        assert!(same_target(&a, &b));
        b.partitions[0].start = 4096;
        assert!(!same_target(&a, &b));
        let mut c = a.clone();
        c.serial = "OTRO".into();
        assert!(!same_target(&a, &c));
        assert!(!same_target(&a, &disk(Vec::new())));
    }
}
