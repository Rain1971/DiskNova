//! Vista «Archivos»: dos paneles, uno junto al otro, para copiar o mover archivos de
//! una carpeta a otra, dentro de una partición o de una partición a otra. Las carpetas
//! se leen en un hilo aparte y las copias, los traslados y las eliminaciones los hace
//! el motor (`nucleo::files`) en segundo plano, siempre como el propio usuario.

use crate::app::{Act, App, Target};
use crate::icons::{self, Icon};
use crate::jobs::lock;
use crate::sheets::{self, Outcome, Sheet};
use crate::theme::{self, Palette};
use crate::usage_view::{crumbs_to_skip, CRUMB_SEP, DOTS};
use crate::widgets::{self as w, Kind};
use egui::{pos2, vec2, Align, Align2, Context, CursorIcon, Key, Layout, Modifiers, Rect, Rounding, Sense, Stroke, Ui};
use nucleo::files::{self, Conflict, Entry, Plan, Progress};
use nucleo::i18n::fmt_decimal;
use nucleo::model::{PartKind, Table, Volume};
use nucleo::{fmt_size, t, tkey, tr, trn};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Alto de cada fila de la lista.
const ROW_H: f32 = 26.0;
/// Separación entre los dos paneles.
const PANE_GAP: f32 = 12.0;
/// Tiempo, en milisegundos, que una tarea puede durar sin que se muestre su hoja.
const QUIET_MS: u128 = 400;
/// Segundos como mucho entre las dos pulsaciones de un doble clic sobre una fila.
const DOUBLE_CLICK_SECS: f64 = 0.4;
/// Tiempo, en milisegundos, que una carpeta puede tardar en leerse sin mostrar la espera.
const SPINNER_MS: u128 = 250;
/// Nombre del lugar que representa la carpeta personal.
const HOME_NAME: &str = tkey("Carpeta personal");
/// Nombre de la raíz del sistema cuando ningún volumen de la lista la representa.
const ROOT_NAME: &str = tkey("Equipo");

/// Clic que no entra en el recorrido del tabulador (hay miles de filas).
const CLICK: Sense = Sense { click: true, drag: false, focusable: false };

type Slot<T> = Arc<Mutex<Option<T>>>;

/// Acciones de la vista. La fila de botones, el menú contextual y los atajos usan las
/// mismas, con los mismos nombres.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAct {
    Copy,
    Move,
    NewFolder,
    Rename,
    Delete,
    ToggleHidden,
    Refresh,
}

/// Resultado de leer una carpeta.
struct Listing {
    entries: Vec<Entry>,
    error: Option<String>,
    free: Option<u64>,
}

/// Uno de los dos paneles.
#[derive(Default)]
struct Pane {
    dir: PathBuf,
    entries: Arc<Vec<Entry>>,
    error: Option<String>,
    /// Espacio libre del sistema de archivos de la carpeta.
    free: Option<u64>,
    /// Lectura en curso y momento en que empezó.
    loading: Option<(Slot<Listing>, Instant)>,
    selected: HashSet<PathBuf>,
    /// Fila desde la que se extiende la selección con Mayús.
    anchor: Option<usize>,
    /// Última fila pulsada o alcanzada con el teclado.
    cursor: Option<usize>,
    /// Elemento que seleccionar cuando termine la lectura en curso.
    select_next: Option<PathBuf>,
    /// Hay que desplazar la lista hasta el cursor.
    reveal: bool,
    /// Desplazamiento de la lista en el fotograma anterior.
    offset: f32,
    /// Cambia con la carpeta: cada carpeta empieza con la lista arriba.
    epoch: u64,
    /// Última fila pulsada y cuándo: dos pulsaciones seguidas en la misma son un doble clic.
    last_click: Option<(PathBuf, f64)>,
}

impl Pane {
    /// Lee (o vuelve a leer) la carpeta actual en un hilo aparte.
    fn load(&mut self, ctx: &Context, show_hidden: bool) {
        let slot: Slot<Listing> = Arc::new(Mutex::new(None));
        let (dir, slot2, ctx2) = (self.dir.clone(), slot.clone(), ctx.clone());
        std::thread::spawn(move || {
            let (entries, error) = match files::list_dir(&dir, show_hidden) {
                Ok(list) => (list, None),
                Err(e) => (Vec::new(), Some(e)),
            };
            let free = files::free_space(&dir);
            *lock(&slot2) = Some(Listing { entries, error, free });
            ctx2.request_repaint();
        });
        // La lectura anterior, si la había, se descarta: su resultado ya no interesa.
        self.loading = Some((slot, Instant::now()));
    }

    /// Cambia de carpeta. Al subir, queda seleccionada la carpeta de la que se viene.
    fn navigate(&mut self, dir: PathBuf, ctx: &Context, show_hidden: bool) {
        if dir != self.dir {
            if let Ok(rest) = self.dir.strip_prefix(&dir) {
                self.select_next = rest.components().next().map(|c| dir.join(c.as_os_str()));
            }
            self.dir = dir;
            self.entries = Arc::new(Vec::new());
            self.error = None;
            self.selected.clear();
            self.anchor = None;
            self.cursor = None;
            self.offset = 0.0;
            self.epoch += 1;
        }
        // En la carpeta nueva, la primera pulsación nunca completa un doble clic anterior.
        self.last_click = None;
        self.load(ctx, show_hidden);
    }

    /// Recoge la lectura en curso, si ha terminado.
    fn poll(&mut self) {
        let Some((slot, _)) = &self.loading else { return };
        let Some(listing) = lock(slot).take() else { return };
        self.loading = None;
        let cursor_path = self.cursor.and_then(|i| self.entries.get(i)).map(|e| e.path.clone());
        self.entries = Arc::new(listing.entries);
        self.error = listing.error;
        self.free = listing.free;
        let present: HashSet<&PathBuf> = self.entries.iter().map(|e| &e.path).collect();
        self.selected.retain(|path| present.contains(path));
        let index_of = |path: &PathBuf| self.entries.iter().position(|e| &e.path == path);
        match self.select_next.take().and_then(|path| index_of(&path)) {
            Some(i) => {
                self.selected = HashSet::from([self.entries[i].path.clone()]);
                self.cursor = Some(i);
                self.reveal = true;
            }
            None => self.cursor = cursor_path.and_then(|path| index_of(&path)),
        }
        self.anchor = self.cursor;
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
        self.cursor = None;
    }

    fn select_only(&mut self, i: usize) {
        self.selected.clear();
        if let Some(e) = self.entries.get(i) {
            self.selected.insert(e.path.clone());
        }
        self.anchor = Some(i);
        self.cursor = Some(i);
    }

    fn select_range(&mut self, from: usize, to: usize, keep: bool) {
        if !keep {
            self.selected.clear();
        }
        for e in self.entries.iter().take(from.max(to) + 1).skip(from.min(to)) {
            self.selected.insert(e.path.clone());
        }
        self.cursor = Some(to);
    }

    /// Pulsación en una fila en el instante `now` (en segundos). La primera selecciona;
    /// la segunda seguida sobre la misma fila, sin Ctrl ni Mayús, es un doble clic y
    /// devuelve `true`. Tras un doble clic la cuenta empieza de nuevo.
    fn press(&mut self, i: usize, ctrl: bool, shift: bool, now: f64) -> bool {
        let Some(path) = self.entries.get(i).map(|e| e.path.clone()) else { return false };
        let again = !ctrl && !shift && self.last_click.as_ref().is_some_and(|(last, when)| *last == path && now - *when < DOUBLE_CLICK_SECS);
        if again {
            self.last_click = None;
            return true;
        }
        self.click(i, ctrl, shift);
        self.last_click = Some((path, now));
        false
    }

    /// Clic en una fila: simple, con Ctrl (añade o quita) o con Mayús (rango).
    fn click(&mut self, i: usize, ctrl: bool, shift: bool) {
        match (shift, self.anchor) {
            (true, Some(anchor)) => self.select_range(anchor, i, ctrl),
            _ if ctrl => {
                if let Some(e) = self.entries.get(i) {
                    if !self.selected.remove(&e.path) {
                        self.selected.insert(e.path.clone());
                    }
                }
                self.anchor = Some(i);
                self.cursor = Some(i);
            }
            _ => self.select_only(i),
        }
    }

    /// Mueve el cursor con las flechas; con Mayús extiende la selección.
    fn step(&mut self, down: bool, shift: bool) {
        if self.entries.is_empty() {
            return;
        }
        let last = self.entries.len() - 1;
        let next = match self.cursor {
            None => {
                if down {
                    0
                } else {
                    last
                }
            }
            Some(c) if down => (c + 1).min(last),
            Some(c) => c.saturating_sub(1),
        };
        match (shift, self.anchor) {
            (true, Some(anchor)) => self.select_range(anchor, next, false),
            _ => self.select_only(next),
        }
        self.reveal = true;
    }

    fn select_all(&mut self) {
        self.selected = self.entries.iter().map(|e| e.path.clone()).collect();
    }

    /// Elementos seleccionados, en el orden de la lista.
    fn selection(&self) -> Vec<&Entry> {
        self.entries.iter().filter(|e| self.selected.contains(&e.path)).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskKind {
    Copy,
    Move,
    Delete,
}

enum Stage {
    /// Se están midiendo los orígenes y comprobando el destino; `stop` detiene el recuento.
    Planning { slot: Slot<Result<Plan, String>>, stop: Arc<AtomicBool> },
    Running { state: Arc<Mutex<Progress>>, stop: Arc<AtomicBool> },
}

/// Copia, traslado o eliminación en marcha.
struct Task {
    kind: TaskKind,
    stage: Stage,
    started: Instant,
    /// Cuántos elementos eligió el usuario.
    count: usize,
    /// Nombre de la carpeta de destino (vacío al eliminar).
    dest: String,
}

pub struct FilesView {
    panes: [Pane; 2],
    active: usize,
    show_hidden: bool,
    inited: bool,
    /// Selección de la barra lateral, con su punto de montaje, ya atendida.
    followed: Option<(String, Target, Option<PathBuf>)>,
    task: Option<Task>,
    /// Puntos de montaje conocidos la última vez: si cambian, se releen las carpetas.
    mounts: Vec<PathBuf>,
    /// Tab ha cambiado de panel en este fotograma: no debe mover además el foco.
    took_tab: bool,
    /// Pasos del guion de pruebas que quedan por ejecutar.
    script: VecDeque<(String, String)>,
    /// Panel cuyo desplegable de lugares hay que abrir (guion de pruebas).
    open_places: Option<usize>,
}

impl Default for FilesView {
    fn default() -> Self {
        FilesView { panes: [Pane::default(), Pane::default()], active: 0, show_hidden: false, inited: false, followed: None, task: None, mounts: Vec::new(), took_tab: false, script: VecDeque::new(), open_places: None }
    }
}

impl FilesView {
    /// Hay una tarea de archivos en marcha (preparándose o trabajando).
    pub fn busy(&self) -> bool {
        self.task.is_some()
    }

    /// Hay una tarea escribiendo o borrando: no se debe cerrar la ventana.
    pub fn writing(&self) -> bool {
        matches!(&self.task, Some(Task { stage: Stage::Running { .. }, .. }))
    }

    /// La tarea lleva lo bastante en marcha como para mostrar su hoja.
    pub fn task_visible(&self) -> bool {
        self.task.as_ref().is_some_and(|task| task.started.elapsed().as_millis() >= QUIET_MS)
    }

    /// Añade un paso del guion de pruebas («izq», «der», «panel», «sel», «ocultos», «lugares», «accion»).
    pub fn push_script(&mut self, key: &str, value: &str) {
        self.script.push_back((key.to_string(), value.to_string()));
    }

    /// Al final del fotograma: si Tab cambió de panel, el foco de teclado no se queda
    /// en ningún control.
    pub fn end_frame(&mut self, ctx: &Context) {
        if std::mem::take(&mut self.took_tab) {
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
    }

    fn reload_all(&mut self, ctx: &Context) {
        let hidden = self.show_hidden;
        for pane in &mut self.panes {
            pane.load(ctx, hidden);
        }
    }

    fn go(&mut self, idx: usize, dir: PathBuf, ctx: &Context) {
        self.active = idx;
        let hidden = self.show_hidden;
        self.panes[idx].navigate(dir, ctx, hidden);
    }

    /// Prepara los paneles la primera vez, sigue a la barra lateral y recoge las lecturas.
    fn sync(&mut self, ctx: &Context, key: (String, Target, Option<PathBuf>), places: &[Place]) {
        if !self.inited {
            self.inited = true;
            let home = files::home_dir().unwrap_or_else(|| PathBuf::from("/"));
            let left = key.2.clone().unwrap_or_else(|| home.clone());
            self.go(1, home, ctx);
            self.go(0, left, ctx);
            self.followed = Some(key);
        } else if self.followed.as_ref() != Some(&key) {
            // El panel activo salta al volumen recién seleccionado (o recién montado),
            // salvo que ya esté dentro de él.
            if let Some(mount) = &key.2 {
                let pane = &self.panes[self.active];
                let inside = place_of(&pane.dir, places).is_some_and(|i| places[i].path == *mount);
                if !inside {
                    self.go(self.active, mount.clone(), ctx);
                }
            }
            self.followed = Some(key);
        }
        // Algo se ha montado o desmontado: lo que muestran los paneles puede haber cambiado.
        let mounts: Vec<PathBuf> = places.iter().map(|x| x.path.clone()).collect();
        if mounts != self.mounts {
            if !self.mounts.is_empty() {
                self.reload_all(ctx);
            }
            self.mounts = mounts;
        }
        for pane in &mut self.panes {
            pane.poll();
            if pane.loading.is_some() {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
            }
        }
    }

    fn plan(&mut self, ctx: &Context, items: Vec<PathBuf>, dest: PathBuf, moving: bool) {
        let slot: Slot<Result<Plan, String>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (slot2, ctx2, dest2, stop2) = (slot.clone(), ctx.clone(), dest.clone(), stop.clone());
        let count = items.len();
        std::thread::spawn(move || {
            let plan = files::plan_transfer(&items, &dest2, moving, &stop2);
            *lock(&slot2) = Some(plan);
            ctx2.request_repaint();
        });
        self.task = Some(Task { kind: if moving { TaskKind::Move } else { TaskKind::Copy }, stage: Stage::Planning { slot, stop }, started: Instant::now(), count, dest: folder_name(&dest) });
    }

    /// Lanza la copia o el traslado. `started` es el momento desde el que se cuenta la
    /// espera antes de mostrar la hoja: si la tarea viene de una preparación que ya
    /// estaba a la vista, la hoja no debe desaparecer entre una fase y la otra.
    fn start_transfer(&mut self, plan: Plan, moving: bool, on_conflict: Conflict, started: Instant) {
        let state = Arc::new(Mutex::new(Progress { total_bytes: plan.total_bytes, total_files: plan.total_files, ..Progress::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        let (count, dest) = (plan.items.len(), folder_name(&plan.dest));
        // El hilo sigue por su cuenta: su estado se consulta en `state`.
        let _ = files::transfer(plan, moving, on_conflict, state.clone(), stop.clone());
        self.task = Some(Task { kind: if moving { TaskKind::Move } else { TaskKind::Copy }, stage: Stage::Running { state, stop }, started, count, dest });
    }

    fn start_delete(&mut self, items: Vec<PathBuf>) {
        let state = Arc::new(Mutex::new(Progress::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let count = items.len();
        let _ = files::delete(items, state.clone(), stop.clone());
        self.task = Some(Task { kind: TaskKind::Delete, stage: Stage::Running { state, stop }, started: Instant::now(), count, dest: String::new() });
    }
}

/// Nombre con el que se menciona una carpeta en los textos.
fn folder_name(dir: &Path) -> String {
    if files::home_dir().as_deref() == Some(dir) {
        return t(HOME_NAME).to_string();
    }
    dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| dir.display().to_string())
}

// ---------------------------------------------------------------------- lugares

/// Sitio por el que empezar a navegar: la carpeta personal o un volumen montado.
struct Place {
    name: String,
    path: PathBuf,
    free: Option<u64>,
    icon: Icon,
}

/// Volumen sin montar que se puede montar desde el desplegable.
struct Unmounted {
    name: String,
    /// Nombre del disco, para distinguir volúmenes que se llaman igual.
    disk_name: String,
    disk: String,
    target: Target,
}

fn mountable(vol: &Volume) -> bool {
    !vol.busy() && !vol.fs.is_empty() && !matches!(vol.fs.as_str(), "swap" | "crypto_LUKS" | "BitLocker" | "LVM2_member" | "linux_raid_member")
}

/// Lugares del desplegable: la carpeta personal, los volúmenes montados de todos los
/// discos y, aparte, los que se pueden montar. Los discos de demostración no cuentan.
fn places(app: &App) -> (Vec<Place>, Vec<Unmounted>) {
    let mut list: Vec<Place> = Vec::new();
    let mut unmounted = Vec::new();
    let add = |list: &mut Vec<Place>, name: String, path: &str, free: Option<u64>| {
        let path = PathBuf::from(path);
        if !list.iter().any(|x| x.path == path) {
            list.push(Place { name, path, free, icon: Icon::Volume });
        }
    };
    for d in app.disks.iter().filter(|d| !d.demo) {
        let mut vols: Vec<(&Volume, String, Target)> = Vec::new();
        if d.table == Table::None && !d.vol.fs.is_empty() {
            vols.push((&d.vol, d.display_name(), Target::Disk));
        }
        for part in d.partitions.iter().filter(|x| x.kind != PartKind::Extended) {
            vols.push((&part.vol, part.display_name(), Target::Part(part.path.clone())));
        }
        for (vol, name, target) in vols {
            if let Some(m) = vol.mountpoint() {
                add(&mut list, name.clone(), m, vol.free());
            }
            for h in &vol.holders {
                if let Some(m) = h.mountpoints.iter().find(|m| m.starts_with('/')) {
                    let free = match (h.fs_size, h.used) {
                        (Some(total), Some(used)) => Some(total.saturating_sub(used)),
                        _ => None,
                    };
                    add(&mut list, if h.label.is_empty() { h.name.clone() } else { h.label.clone() }, m, free);
                }
            }
            if mountable(vol) {
                unmounted.push(Unmounted { name, disk_name: d.display_name(), disk: d.path.clone(), target });
            }
        }
    }
    if !list.iter().any(|x| x.path == Path::new("/")) {
        list.push(Place { name: t(ROOT_NAME).to_string(), path: PathBuf::from("/"), free: None, icon: Icon::Drive });
    }
    if let Some(home) = files::home_dir() {
        // El espacio libre es el del volumen en el que está, o el que ya haya leído un panel.
        let free = place_of(&home, &list).and_then(|i| list[i].free).or_else(|| app.files.panes.iter().find(|x| x.dir.starts_with(&home)).and_then(|x| x.free));
        list.retain(|x| x.path != home);
        list.insert(0, Place { name: t(HOME_NAME).to_string(), path: home, free, icon: Icon::Home });
    }
    (list, unmounted)
}

/// Lugar más concreto que contiene a `dir`.
fn place_of(dir: &Path, places: &[Place]) -> Option<usize> {
    places.iter().enumerate().filter(|(_, x)| dir.starts_with(&x.path)).max_by_key(|(_, x)| x.path.components().count()).map(|(i, _)| i)
}

/// Punto de montaje del volumen seleccionado en la barra lateral, si es de verdad.
fn target_mount(app: &App) -> Option<PathBuf> {
    if app.disk().is_some_and(|d| !d.demo) {
        app.selected_mountpoint().map(PathBuf::from)
    } else {
        None
    }
}

// ---------------------------------------------------------------------- acciones

impl App {
    /// ¿Se puede hacer ahora esta acción? Si no, el motivo (se muestra al pasar el ratón).
    pub fn can_file(&self, act: FileAct) -> Result<(), String> {
        let no = |s: &str| Err(s.to_string());
        if matches!(act, FileAct::ToggleHidden | FileAct::Refresh) {
            return Ok(());
        }
        if self.busy() {
            return no(t("Hay una operación en curso."));
        }
        let f = &self.files;
        let (pane, other) = (&f.panes[f.active], &f.panes[1 - f.active]);
        match act {
            FileAct::Copy | FileAct::Move => {
                if pane.selected.is_empty() {
                    return no(if act == FileAct::Copy { t("Selecciona lo que quieres copiar.") } else { t("Selecciona lo que quieres mover.") });
                }
                if other.error.is_some() {
                    return no(t("La carpeta del otro panel no se puede abrir."));
                }
                if act == FileAct::Move && pane.dir == other.dir {
                    return no(t("Los dos paneles muestran la misma carpeta."));
                }
                Ok(())
            }
            FileAct::NewFolder => {
                if pane.error.is_some() {
                    return no(t("Esta carpeta no se puede abrir."));
                }
                Ok(())
            }
            FileAct::Rename => match pane.selected.len() {
                1 => Ok(()),
                0 => no(t("Selecciona el elemento al que quieres cambiar el nombre.")),
                _ => no(t("Selecciona un solo elemento.")),
            },
            FileAct::Delete => {
                if pane.selected.is_empty() {
                    return no(t("Selecciona lo que quieres eliminar."));
                }
                Ok(())
            }
            FileAct::ToggleHidden | FileAct::Refresh => Ok(()),
        }
    }

    /// Ejecuta la acción o, si no se puede, avisa del motivo.
    pub fn try_file(&mut self, ctx: &Context, act: FileAct) {
        if let Err(why) = self.can_file(act) {
            self.toast(why, false);
            return;
        }
        let f = &mut self.files;
        let (dir, other) = (f.panes[f.active].dir.clone(), f.panes[1 - f.active].dir.clone());
        let chosen: Vec<(PathBuf, String, bool)> = f.panes[f.active].selection().into_iter().map(|e| (e.path.clone(), e.name.clone(), e.is_dir && !e.is_symlink)).collect();
        let sheet = match act {
            FileAct::Copy | FileAct::Move => {
                f.plan(ctx, chosen.into_iter().map(|c| c.0).collect(), other, act == FileAct::Move);
                None
            }
            FileAct::NewFolder => Some(FilesSheet::NewFolder { dir, name: tr!("Carpeta nueva"), failed: None, focus: true }),
            FileAct::Rename => chosen.into_iter().next().map(|(path, name, _)| FilesSheet::Rename { path, old: name.clone(), name, failed: None, focus: true }),
            FileAct::Delete => Some(FilesSheet::Delete { folders: chosen.iter().any(|c| c.2), names: chosen.iter().map(|c| c.1.clone()).collect(), items: chosen.into_iter().map(|c| c.0).collect() }),
            FileAct::ToggleHidden => {
                f.show_hidden = !f.show_hidden;
                f.reload_all(ctx);
                None
            }
            FileAct::Refresh => {
                f.reload_all(ctx);
                None
            }
        };
        if let Some(sheet) = sheet {
            self.sheet = Some(Sheet::Files(Box::new(sheet)));
            self.sheet_origin = None;
        }
    }

    /// Sigue la tarea de archivos en marcha: pasa de la preparación a la copia y, al
    /// terminar, actualiza los paneles y cuenta el resultado.
    pub fn poll_files(&mut self, ctx: &Context) {
        let Some(task) = &self.files.task else { return };
        let (kind, started) = (task.kind, task.started);
        match &task.stage {
            Stage::Planning { slot, .. } => {
                let Some(result) = lock(slot).take() else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                };
                self.files.task = None;
                let moving = kind == TaskKind::Move;
                match result {
                    Err(e) => self.message(false, if moving { t("No se puede mover") } else { t("No se puede copiar") }, e, Vec::new()),
                    Ok(plan) if plan.conflicts.is_empty() => self.files.start_transfer(plan, moving, Conflict::Skip, started),
                    Ok(plan) => {
                        self.sheet = Some(Sheet::Files(Box::new(FilesSheet::Conflicts { plan, moving })));
                        self.sheet_origin = None;
                    }
                }
            }
            Stage::Running { state, .. } => {
                let st = lock(state).clone();
                if !st.done {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                }
                self.files.task = None;
                self.files.reload_all(ctx);
                if st.error.is_none() && !st.cancelled && st.issues.is_empty() {
                    self.toast(st.summary, true);
                    return;
                }
                // El motor antepone este aviso al resumen; aquí sobra, porque ya lo dice el
                // título. Si en algún idioma no coincide, el resumen se muestra entero.
                let summary = st.summary.strip_prefix(t("Operación cancelada.")).map(str::trim_start).unwrap_or(&st.summary).to_string();
                let (title, body) = match (&st.error, st.cancelled) {
                    (_, true) => (
                        match kind {
                            TaskKind::Copy => t("Copia detenida"),
                            TaskKind::Move => t("Traslado detenido"),
                            TaskKind::Delete => t("Eliminación detenida"),
                        },
                        summary,
                    ),
                    (Some(e), _) if *e == summary => (t("No se ha podido completar"), summary),
                    (Some(e), _) => (t("No se ha podido completar"), format!("{e} {summary}")),
                    (None, _) => (t("Terminado con incidencias"), summary),
                };
                self.message(false, title, body, st.issues);
            }
        }
    }

    fn message(&mut self, ok: bool, title: &str, body: String, details: Vec<String>) {
        let show_details = !details.is_empty();
        self.sheet = Some(Sheet::Message { ok, title: title.to_string(), body, details, show_details });
        self.sheet_origin = None;
    }

    /// Hoja de la tarea en marcha: preparación o progreso, con su botón para pararla.
    pub fn files_task_sheet(&mut self, ctx: &Context) {
        let p = self.p;
        let Some(task) = &self.files.task else { return };
        let mut cancel = false;
        let count = task.count;
        sheets::frame(ctx, &p, 470.0, |ui| match &task.stage {
            Stage::Planning { .. } => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(26.0).color(p.accent));
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        w::strong(ui, if task.kind == TaskKind::Move { t("Preparando el traslado…") } else { t("Preparando la copia…") }, 15.5, p.text);
                        w::wrapped(ui, t("Contando los archivos y comprobando el destino."), 13.0, p.weak);
                    });
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    cancel = w::button(ui, &p, t("Cancelar"), Kind::Plain, true).clicked();
                });
            }
            Stage::Running { state, stop } => {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
                let st = lock(state).clone();
                let (icon, title) = match task.kind {
                    TaskKind::Copy => (Icon::Clone, trn!(count, "Copiando {n} elemento a «{dest}»", "Copiando {n} elementos a «{dest}»", dest = task.dest)),
                    TaskKind::Move => (Icon::Move, trn!(count, "Moviendo {n} elemento a «{dest}»", "Moviendo {n} elementos a «{dest}»", dest = task.dest)),
                    TaskKind::Delete => (Icon::Trash, trn!(count, "Eliminando {n} elemento", "Eliminando {n} elementos")),
                };
                let room = ui.available_width() - 66.0;
                let title = w::fit(ui.painter(), &title, 16.0, room);
                // Solo el nombre, en una línea: una ruta larga no dejaría ver qué archivo es.
                let current = Path::new(&st.current).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let current = w::fit(ui.painter(), if current.is_empty() { "…" } else { &current }, 13.0, room);
                sheets::head(ui, &p, icon, if task.kind == TaskKind::Delete { p.danger } else { p.accent }, &title, &current);
                let fraction = if st.total_bytes > 0 {
                    st.bytes as f64 / st.total_bytes as f64
                } else if st.total_files > 0 {
                    st.files as f64 / st.total_files as f64
                } else {
                    0.0
                };
                w::bar(ui, &p, fraction as f32, if task.kind == TaskKind::Delete { p.danger } else { p.accent }, 10.0);
                ui.horizontal(|ui| {
                    let left = if task.kind == TaskKind::Delete {
                        trn!(st.total_files, "{done} de {n} elemento", "{done} de {n} elementos", done = st.files)
                    } else {
                        trn!(st.total_files, "{bytes} de {total} · {done} de {n} archivo", "{bytes} de {total} · {done} de {n} archivos", bytes = fmt_size(st.bytes), total = fmt_size(st.total_bytes), done = st.files)
                    };
                    w::label(ui, &left, 12.5, p.weak);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if task.kind != TaskKind::Delete && st.mbs >= 0.05 {
                            w::label(ui, &format!("{} MB/s", fmt_decimal(st.mbs, 1)), 12.5, p.weak);
                        }
                    });
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let stopping = stop.load(Ordering::Relaxed);
                    if w::button(ui, &p, if stopping { t("Deteniendo…") } else { t("Detener") }, Kind::Plain, !stopping).clicked() {
                        stop.store(true, Ordering::Relaxed);
                    }
                });
            }
        });
        if cancel {
            // Se avisa al hilo del recuento para que deje de recorrer los orígenes.
            if let Some(Task { stage: Stage::Planning { stop, .. }, .. }) = &self.files.task {
                stop.store(true, Ordering::Relaxed);
            }
            self.files.task = None;
        }
    }
}

// ---------------------------------------------------------------------- hojas

/// Hojas de la vista: piden un nombre o una confirmación antes de actuar.
pub enum FilesSheet {
    /// `failed` guarda el nombre que no se pudo usar y el motivo que dio el motor.
    NewFolder { dir: PathBuf, name: String, failed: Option<(String, String)>, focus: bool },
    Rename { path: PathBuf, old: String, name: String, failed: Option<(String, String)>, focus: bool },
    Delete { items: Vec<PathBuf>, names: Vec<String>, folders: bool },
    Conflicts { plan: Plan, moving: bool },
}

/// «a, b, c y 4 más»: los primeros nombres de una lista, recortados.
fn name_list(names: &[String]) -> String {
    let short = |n: &String| if n.chars().count() > 28 { n.chars().take(27).collect::<String>() + "…" } else { n.clone() };
    let shown = names.iter().take(4).map(short).collect::<Vec<_>>().join(", ");
    if names.len() > 4 {
        trn!(names.len() - 4, "{names} y {n} más", "{names} y {n} más", names = shown)
    } else {
        shown
    }
}

/// Campo «Nombre» de una hoja, con el aviso de por qué no vale lo escrito. Devuelve si
/// se ha pulsado Intro en él.
fn name_field(ui: &mut Ui, p: &Palette, name: &mut String, focus: &mut bool, failed: &Option<(String, String)>) -> bool {
    let mut enter = false;
    sheets::field(ui, p, t("Nombre"), |ui| {
        let resp = w::text_field(ui, name, "", 250.0);
        if std::mem::take(focus) {
            resp.request_focus();
        }
        enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
    });
    let problem = match (files::valid_name(name.trim()), failed) {
        (Err(e), _) if !name.trim().is_empty() => Some(e),
        (Ok(()), Some((tried, why))) if tried == name.trim() => Some(why.clone()),
        _ => None,
    };
    if let Some(e) = problem {
        sheets::field(ui, p, "", |ui| {
            ui.set_max_width(260.0);
            w::wrapped(ui, &e, 12.0, p.warn);
        });
    }
    enter
}

impl FilesSheet {
    pub fn show(&mut self, app: &mut App, ui: &mut Ui) -> Outcome {
        let p = app.p;
        let ctx = ui.ctx().clone();
        match self {
            FilesSheet::NewFolder { dir, name, failed, focus } => {
                sheets::head(ui, &p, Icon::FolderPlus, p.accent, t("Nueva carpeta"), &tr!("Se creará en «{folder}».", folder = folder_name(dir)));
                let enter = name_field(ui, &p, name, focus, failed);
                let clean = name.trim().to_string();
                let (cancel, accept) = sheets::buttons(ui, &p, t("Crear"), Kind::Primary, files::valid_name(&clean).is_ok());
                if cancel {
                    return Outcome::Close;
                }
                if (accept || enter) && files::valid_name(&clean).is_ok() {
                    match files::make_dir(dir, &clean) {
                        Ok(path) => {
                            let f = &mut app.files;
                            f.panes[f.active].select_next = Some(path);
                            f.reload_all(&ctx);
                            return Outcome::Close;
                        }
                        Err(e) => *failed = Some((clean, e)),
                    }
                }
                Outcome::Keep
            }
            FilesSheet::Rename { path, old, name, failed, focus } => {
                sheets::head(ui, &p, Icon::Tag, p.accent, t("Cambiar nombre"), &tr!("Nombre nuevo para «{name}».", name = old));
                let enter = name_field(ui, &p, name, focus, failed);
                let clean = name.trim().to_string();
                let (cancel, accept) = sheets::buttons(ui, &p, t("Guardar"), Kind::Primary, files::valid_name(&clean).is_ok());
                if cancel {
                    return Outcome::Close;
                }
                if (accept || enter) && files::valid_name(&clean).is_ok() {
                    match files::rename(path, &clean) {
                        Ok(new) => {
                            let f = &mut app.files;
                            f.panes[f.active].select_next = Some(new);
                            f.reload_all(&ctx);
                            return Outcome::Close;
                        }
                        Err(e) => *failed = Some((clean, e)),
                    }
                }
                Outcome::Keep
            }
            FilesSheet::Delete { items, names, folders } => {
                let (title, body) = match names.as_slice() {
                    [one] => (
                        tr!("¿Eliminar «{name}»?", name = w::fit(ui.painter(), one, 16.0, 250.0)),
                        if *folders { tr!("La carpeta se eliminará para siempre, con todo lo que contiene. No hay papelera: no se puede deshacer.") } else { tr!("Se eliminará para siempre. No hay papelera: no se puede deshacer.") },
                    ),
                    _ => (
                        trn!(names.len(), "¿Eliminar {n} elemento?", "¿Eliminar {n} elementos?"),
                        if *folders { tr!("Se eliminarán para siempre, con todo lo que contienen las carpetas. No hay papelera: no se puede deshacer.") } else { tr!("Se eliminarán para siempre. No hay papelera: no se puede deshacer.") },
                    ),
                };
                sheets::head(ui, &p, Icon::Trash, p.danger, &title, &body);
                if names.len() > 1 {
                    w::wrapped(ui, &name_list(names), 12.5, p.weak);
                }
                let (cancel, accept) = sheets::buttons(ui, &p, t("Eliminar"), Kind::Danger, true);
                if accept {
                    app.files.start_delete(std::mem::take(items));
                }
                if cancel || accept {
                    Outcome::Close
                } else {
                    Outcome::Keep
                }
            }
            FilesSheet::Conflicts { plan, moving } => {
                let dest = folder_name(&plan.dest);
                let title = match plan.conflicts.as_slice() {
                    [one] => tr!("«{name}» ya existe en el destino", name = w::fit(ui.painter(), one, 16.0, 190.0)),
                    many => trn!(many.len(), "{n} elemento ya existe en el destino", "{n} elementos ya existen en el destino"),
                };
                sheets::head(ui, &p, Icon::Warning, p.warn, &title, &tr!("En «{dest}» ya hay elementos con el mismo nombre. Reemplazar los sustituye (las carpetas se fusionan), Conservar ambos trae los nuevos con otro nombre y Omitir los deja como están.", dest = dest));
                if plan.conflicts.len() > 1 {
                    w::wrapped(ui, &name_list(&plan.conflicts), 12.5, p.weak);
                }
                let mut choice = None;
                let mut cancel = false;
                ui.add_space(4.0);
                // Ningún botón responde a Intro: hay que elegir con el ratón.
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if w::button(ui, &p, t("Conservar ambos"), Kind::Primary, true).clicked() {
                        choice = Some(Conflict::KeepBoth);
                    }
                    if w::button(ui, &p, t("Reemplazar"), Kind::Plain, true).clicked() {
                        choice = Some(Conflict::Replace);
                    }
                    if w::button(ui, &p, t("Omitir"), Kind::Plain, true).clicked() {
                        choice = Some(Conflict::Skip);
                    }
                    cancel = w::button(ui, &p, t("Cancelar"), Kind::Plain, true).clicked();
                });
                match choice {
                    Some(on_conflict) => {
                        app.files.start_transfer(plan.clone(), *moving, on_conflict, Instant::now());
                        Outcome::Close
                    }
                    None if cancel => Outcome::Close,
                    None => Outcome::Keep,
                }
            }
        }
    }
}

// ---------------------------------------------------------------------- teclado

/// Atajos de la vista. Se atienden antes que los generales, de modo que Supr, F2 y
/// Ctrl+N actúan aquí sobre archivos y nunca sobre particiones.
pub fn shortcuts(app: &mut App, ctx: &Context) {
    let key = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
    let shift = ctx.input(|i| i.modifiers.shift);
    if key(Modifiers::COMMAND, Key::A) {
        let f = &mut app.files;
        f.panes[f.active].select_all();
    }
    let combos = [(Modifiers::COMMAND, Key::N, FileAct::NewFolder), (Modifiers::NONE, Key::F5, FileAct::Refresh), (Modifiers::NONE, Key::F2, FileAct::Rename), (Modifiers::NONE, Key::Delete, FileAct::Delete)];
    for (m, k, act) in combos {
        if key(m, k) {
            app.try_file(ctx, act);
        }
    }
    let f = &mut app.files;
    if key(Modifiers::NONE, Key::Tab) {
        f.active = 1 - f.active;
        f.took_tab = true;
    }
    let (active, hidden) = (f.active, f.show_hidden);
    if key(Modifiers::NONE, Key::Enter) {
        let pane = &f.panes[active];
        let folder = pane.cursor.and_then(|i| pane.entries.get(i)).filter(|e| e.is_dir && pane.selected.contains(&e.path)).map(|e| e.path.clone());
        if let Some(dir) = folder {
            f.panes[active].navigate(dir, ctx, hidden);
        }
    }
    if key(Modifiers::NONE, Key::Backspace) {
        if let Some(parent) = f.panes[active].dir.parent().map(Path::to_path_buf) {
            f.panes[active].navigate(parent, ctx, hidden);
        }
    }
    let down = key(Modifiers::NONE, Key::ArrowDown);
    let up = key(Modifiers::NONE, Key::ArrowUp);
    if down || up {
        f.panes[active].step(down, shift);
    }
}

/// Ejecuta los pasos del guion de pruebas, esperando a que las carpetas estén leídas.
fn run_script(app: &mut App, ctx: &Context) {
    while app.files.panes.iter().all(|x| x.loading.is_none()) {
        let Some((key, value)) = app.files.script.pop_front() else { return };
        let f = &mut app.files;
        match key.as_str() {
            "izq" => f.go(0, PathBuf::from(value), ctx),
            "der" => f.go(1, PathBuf::from(value), ctx),
            "panel" => f.active = value.parse::<usize>().unwrap_or(0).min(1),
            "sel" => {
                let n = value.parse::<usize>().unwrap_or(1);
                let pane = &mut f.panes[f.active];
                pane.selected = pane.entries.iter().take(n).map(|e| e.path.clone()).collect();
                pane.anchor = Some(0);
                pane.cursor = Some(n.saturating_sub(1));
            }
            "ocultos" => app.try_file(ctx, FileAct::ToggleHidden),
            "lugares" => f.open_places = Some(value.parse::<usize>().unwrap_or(0).min(1)),
            "accion" => {
                let act = match value.as_str() {
                    "copiar" => FileAct::Copy,
                    "mover" => FileAct::Move,
                    "carpeta" => FileAct::NewFolder,
                    "nombre" => FileAct::Rename,
                    "eliminar" => FileAct::Delete,
                    _ => FileAct::Refresh,
                };
                app.try_file(ctx, act);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------- dibujo

pub fn show(app: &mut App, ui: &mut Ui, acts: &mut Vec<Act>) {
    let ctx = ui.ctx().clone();
    let (places, unmounted) = places(app);
    let key = (app.sel_disk.clone(), app.sel.clone(), target_mount(app));
    app.files.sync(&ctx, key, &places);
    run_script(app, &ctx);
    egui::Frame::none().inner_margin(egui::Margin { left: 22.0, right: 22.0, top: 2.0, bottom: 18.0 }).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        action_row(app, ui);
        ui.add_space(12.0);
        let area = ui.available_rect_before_wrap();
        ui.allocate_rect(area, Sense::hover());
        let half = ((area.width() - PANE_GAP) / 2.0).floor();
        for idx in 0..2 {
            let left = area.left() + idx as f32 * (half + PANE_GAP);
            pane(app, ui, idx, Rect::from_min_size(pos2(left, area.top()), vec2(half, area.height())), &places, &unmounted, acts);
        }
    });
}

/// Flecha de «Copiar» y «Mover»: apunta al panel que recibe lo seleccionado.
fn transfer_arrow(left_active: bool) -> Icon {
    if left_active {
        Icon::ArrowRight
    } else {
        Icon::ArrowLeft
    }
}

/// Fila de acciones: copiar y mover al otro panel, y las que cambian la carpeta activa.
fn action_row(app: &mut App, ui: &mut Ui) {
    let p = app.p;
    let ctx = ui.ctx().clone();
    let left_active = app.files.active == 0;
    let arrow = transfer_arrow(left_active);
    // Icono, si va detrás del nombre, nombre, explicación, icono en compacto y acción.
    // «Copiar» y «Mover» llevan la flecha en el lado del panel de destino.
    let items = [
        (arrow, left_active, t("Copiar"), t("Copia lo seleccionado a la carpeta del otro panel"), Icon::Clone, FileAct::Copy),
        (arrow, left_active, t("Mover"), t("Mueve lo seleccionado a la carpeta del otro panel"), Icon::Move, FileAct::Move),
        (Icon::FolderPlus, false, t("Nueva carpeta"), t("Crea una carpeta en el panel activo (Ctrl+N)"), Icon::FolderPlus, FileAct::NewFolder),
        (Icon::Tag, false, t("Cambiar nombre"), t("Cambia el nombre del elemento seleccionado (F2)"), Icon::Tag, FileAct::Rename),
        (Icon::Trash, false, t("Eliminar"), t("Elimina lo seleccionado para siempre (Supr)"), Icon::Trash, FileAct::Delete),
    ];
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
    // A la derecha van dos botones redondos; lo demás es para las acciones con nombre.
    let room = rect.width() - 2.0 * 30.0 - 4.0 - 16.0;
    let full: f32 = items.iter().map(|it| w::action_button_width(ui, &p, it.2, false)).sum::<f32>() + 6.0 * 4.0 + 8.0;
    let compact = full > room;
    let mut pending = None;
    let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)));
    lui.spacing_mut().item_spacing.x = 6.0;
    for (n, (icon, trailing, text, tip, compact_icon, act)) in items.into_iter().enumerate() {
        if n == 2 {
            lui.add_space(8.0);
        }
        let state = app.can_file(act);
        let resp = w::action_button(&mut lui, &p, icon, trailing, text, state.is_ok(), compact, compact_icon);
        match state {
            Ok(()) => {
                if resp.clicked() {
                    pending = Some(act);
                }
                resp.on_hover_text(if compact { format!("{text}\n{tip}") } else { tip.to_string() });
            }
            Err(why) => {
                resp.on_hover_text(if compact { format!("{text}\n{why}") } else { why });
            }
        }
    }
    let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(Layout::right_to_left(Align::Center)));
    rui.spacing_mut().item_spacing.x = 4.0;
    if w::icon_button(&mut rui, &p, Icon::Refresh, 30.0, t("Actualizar (F5)")).clicked() {
        pending = Some(FileAct::Refresh);
    }
    let hidden = app.files.show_hidden;
    let (r, resp) = rui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
    if hidden {
        rui.painter().rect_filled(r, Rounding::same(9.0), theme::with_alpha(p.accent, 0.32));
    } else if resp.hovered() {
        rui.painter().rect_filled(r, Rounding::same(9.0), theme::with_alpha(p.text, 0.10));
    }
    icons::paint(rui.painter(), r.shrink(6.6), Icon::Eye, if hidden || resp.hovered() { p.text } else { p.weak });
    if resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(if hidden { t("Mostrar ocultos (activado)") } else { t("Mostrar ocultos") }).clicked() {
        pending = Some(FileAct::ToggleHidden);
    }
    if let Some(act) = pending {
        app.try_file(&ctx, act);
    }
}

/// Menú contextual de la lista: las mismas acciones que la fila de botones.
fn context_menu(app: &App, ui: &mut Ui, pending: &mut Option<FileAct>) {
    let p = app.p;
    ui.set_min_width(250.0);
    let arrow = transfer_arrow(app.files.active == 0);
    let items = [
        (arrow, t("Copiar"), "", FileAct::Copy),
        (arrow, t("Mover"), "", FileAct::Move),
        (Icon::FolderPlus, t("Nueva carpeta…"), "Ctrl+N", FileAct::NewFolder),
        (Icon::Tag, t("Cambiar nombre…"), "F2", FileAct::Rename),
        (Icon::Trash, t("Eliminar…"), t("Supr"), FileAct::Delete),
        (if app.files.show_hidden { Icon::Check } else { Icon::Eye }, t("Mostrar ocultos"), "", FileAct::ToggleHidden),
        (Icon::Refresh, t("Actualizar"), "F5", FileAct::Refresh),
    ];
    for (n, (icon, text, shortcut, act)) in items.into_iter().enumerate() {
        if n == 2 || n == 5 {
            w::menu_separator(ui, &p);
        }
        let state = app.can_file(act);
        let before = ui.cursor().min;
        if w::menu_item(ui, &p, icon, text, shortcut, state.is_ok()) {
            *pending = Some(act);
        }
        if let Err(why) = state {
            let rect = Rect::from_min_max(before, pos2(ui.max_rect().right(), ui.cursor().min.y));
            ui.interact(rect, ui.id().with(("motivo", n)), Sense::hover()).on_hover_text(why);
        }
    }
}

fn pane(app: &mut App, ui: &mut Ui, idx: usize, rect: Rect, places: &[Place], unmounted: &[Unmounted], acts: &mut Vec<Act>) {
    let p = app.p;
    let active = app.files.active == idx;
    w::glass(ui.painter(), rect, 12.0, p.card, &p);
    if active {
        // El panel activo, el que recibe el teclado y del que salen las copias, lleva el
        // borde del color de acento.
        ui.painter().rect_stroke(rect.shrink(0.5), Rounding::same(12.0), Stroke::new(1.5, theme::with_alpha(p.accent, 0.85)));
    }
    let bg = ui.interact(rect, ui.id().with(("panel", idx)), CLICK);
    if bg.clicked() || bg.secondary_clicked() {
        app.files.active = idx;
    }
    let head = Rect::from_min_size(rect.min + vec2(10.0, 10.0), vec2(rect.width() - 20.0, 28.0));
    let foot = Rect::from_min_max(pos2(rect.left() + 16.0, rect.bottom() - 30.0), pos2(rect.right() - 16.0, rect.bottom() - 2.0));
    let cols = Rect::from_min_max(pos2(rect.left() + 1.0, head.bottom() + 8.0), pos2(rect.right() - 1.0, head.bottom() + 30.0));
    let body = Rect::from_min_max(pos2(cols.left(), cols.bottom() + 3.0), pos2(cols.right(), foot.top() - 1.0));
    pane_head(app, ui, idx, head, places, unmounted, acts);
    pane_list(app, ui, idx, cols, body);

    // Pie: cuántos elementos hay (o cuántos están seleccionados) y el espacio libre.
    let pane = &app.files.panes[idx];
    ui.painter().line_segment([pos2(rect.left() + 1.0, foot.top()), pos2(rect.right() - 1.0, foot.top())], Stroke::new(1.0, p.border));
    let (chosen, total) = (pane.selected.len(), pane.entries.len());
    let text = match (chosen, pane.free.map(fmt_size)) {
        (0, None) => trn!(total, "{n} elemento", "{n} elementos"),
        (0, Some(free)) => trn!(total, "{n} elemento · {free} libres", "{n} elementos · {free} libres", free = free),
        (_, None) => trn!(chosen, "{n} seleccionado de {total}", "{n} seleccionados de {total}", total = total),
        (_, Some(free)) => trn!(chosen, "{n} seleccionado de {total} · {free} libres", "{n} seleccionados de {total} · {free} libres", total = total, free = free),
    };
    let text = w::fit(ui.painter(), &text, 12.0, foot.width());
    ui.painter().text(foot.left_center(), Align2::LEFT_CENTER, text, theme::regular(12.0), p.weak);
}

/// Cabecera del panel: el lugar (desplegable), la ruta de migas y el botón de subir.
fn pane_head(app: &mut App, ui: &mut Ui, idx: usize, rect: Rect, places: &[Place], unmounted: &[Unmounted], acts: &mut Vec<Act>) {
    let p = app.p;
    let ctx = ui.ctx().clone();
    let dir = app.files.panes[idx].dir.clone();
    let Some(place) = place_of(&dir, places).map(|i| &places[i]) else { return };
    let mut go: Option<PathBuf> = None;
    let width = |s: &str| ui.painter().layout_no_wrap(s.to_owned(), theme::regular(13.0), p.text).size().x;

    // Migas: el lugar y, detrás, las carpetas que hay hasta la actual.
    let mut names: Vec<String> = Vec::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut walk = place.path.clone();
    if let Ok(rest) = dir.strip_prefix(&place.path) {
        for c in rest.components() {
            walk.push(c.as_os_str());
            names.push(c.as_os_str().to_string_lossy().into_owned());
            paths.push(walk.clone());
        }
    }
    let parent = dir.parent().map(Path::to_path_buf);
    let budget = rect.width() - if parent.is_some() { 34.0 } else { 0.0 };
    let pill_name = w::fit(ui.painter(), &place.name, 13.0, if names.is_empty() { budget - 58.0 } else { (budget * 0.5).min(220.0) - 58.0 }.max(40.0));
    let pill_w = width(&pill_name) + 58.0;
    let mut widths: Vec<f32> = vec![pill_w];
    widths.extend(names.iter().map(|n| width(n)));
    let last = widths.len() - 1;
    let skip = crumbs_to_skip(&widths, width(DOTS), budget);
    if last > 0 {
        // Si aun resumiendo los niveles intermedios no cabe, se recorta la carpeta actual.
        let fixed = CRUMB_SEP * (last - skip) as f32 + if skip > 0 { width(DOTS) + CRUMB_SEP } else { 0.0 };
        let middle: f32 = widths.iter().enumerate().filter(|(n, _)| *n > skip && *n < last).map(|(_, x)| *x).sum();
        let room = (budget - fixed - pill_w - middle).max(30.0);
        if widths[last] > room {
            names[last - 1] = w::fit(ui.painter(), &names[last - 1], 13.0, room);
        }
    }

    let mut hui = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)));
    hui.spacing_mut().item_spacing.x = 2.0;
    // Desplegable de lugares.
    let (r, resp) = hui.allocate_exact_size(vec2(pill_w, 28.0), Sense::click());
    let popup = hui.id().with(("lugares", idx));
    let open = hui.memory(|m| m.is_popup_open(popup));
    hui.painter().rect_filled(r, Rounding::same(8.0), if open { p.selected } else if resp.hovered() { p.card_hover } else { p.field });
    hui.painter().rect_stroke(r, Rounding::same(8.0), Stroke::new(1.0, p.border));
    icons::paint(hui.painter(), Rect::from_center_size(pos2(r.left() + 17.0, r.center().y), vec2(15.0, 15.0)), place.icon, p.accent_text);
    hui.painter().text(pos2(r.left() + 31.0, r.center().y), Align2::LEFT_CENTER, &pill_name, theme::regular(13.0), p.text);
    icons::paint(hui.painter(), Rect::from_center_size(pos2(r.right() - 14.0, r.center().y), vec2(11.0, 11.0)), Icon::ChevronDown, p.weak);
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if resp.clicked() || app.files.open_places == Some(idx) {
        hui.memory_mut(|m| m.toggle_popup(popup));
        app.files.active = idx;
        app.files.open_places = None;
    }
    egui::popup_below_widget(&hui, popup, &resp, egui::PopupCloseBehavior::CloseOnClick, |ui| {
        ui.set_min_width(330.0);
        // Con muchos discos la lista no cabe en la ventana: se desplaza.
        egui::ScrollArea::vertical().max_height((ui.ctx().screen_rect().bottom() - r.bottom() - 40.0).max(160.0)).show(ui, |ui| {
            for place in places {
                let free = place.free.map(|f| tr!("{size} libres", size = fmt_size(f))).unwrap_or_default();
                let name = w::fit(ui.painter(), &place.name, 13.5, 180.0);
                if w::menu_item(ui, &p, place.icon, &name, &free, true) {
                    go = Some(place.path.clone());
                }
            }
            if !unmounted.is_empty() {
                w::menu_separator(ui, &p);
                w::menu_header(ui, &p, t("Sin montar"));
                for u in unmounted {
                    let name = w::fit(ui.painter(), &tr!("Montar «{name}»", name = u.name), 13.5, 180.0);
                    let disk = w::fit(ui.painter(), &u.disk_name, 12.0, 96.0);
                    if w::menu_item(ui, &p, Icon::Mount, &name, &disk, true) {
                        // Al montarse, el panel activo salta solo al volumen.
                        app.files.active = idx;
                        acts.push(Act::Select(u.disk.clone(), u.target.clone()));
                        acts.push(Act::Mount);
                    }
                }
            }
        });
    });

    let arrow = |ui: &mut Ui| {
        let (cr, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
        icons::paint(ui.painter(), cr.shrink(2.0), Icon::ChevronRight, p.faint);
    };
    for n in 1..=last {
        if n <= skip {
            if n == skip {
                arrow(&mut hui);
                let r = hui.add(egui::Label::new(egui::RichText::new(DOTS).size(13.0).color(p.weak)).selectable(false).sense(Sense::click()));
                if r.on_hover_text(names[..skip].join(" › ")).on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    go = Some(paths[n - 1].clone());
                }
            }
            continue;
        }
        arrow(&mut hui);
        let is_last = n == last;
        let r = hui.add(egui::Label::new(egui::RichText::new(&names[n - 1]).size(13.0).color(if is_last { p.text } else { p.weak })).selectable(false).sense(Sense::click()));
        if !is_last && r.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            go = Some(paths[n - 1].clone());
        }
    }
    if let Some(parent) = parent {
        let up = Rect::from_min_size(pos2(rect.right() - 28.0, rect.top()), vec2(28.0, 28.0));
        let mut uui = ui.new_child(egui::UiBuilder::new().max_rect(up));
        if w::icon_button(&mut uui, &p, Icon::Up, 28.0, t("Subir un nivel (Retroceso)")).clicked() {
            go = Some(parent);
        }
    }
    if let Some(dir) = go {
        app.files.go(idx, dir, &ctx);
    }
}

/// Lista del panel: cabecera de columnas y filas con desplazamiento.
fn pane_list(app: &mut App, ui: &mut Ui, idx: usize, cols: Rect, body: Rect) {
    let p = app.p;
    let ctx = ui.ctx().clone();
    let active = app.files.active == idx;
    let hidden = app.files.show_hidden;

    // Columnas: nombre, tamaño y, si el panel es lo bastante ancho, fecha.
    let date_w = if cols.width() >= 430.0 { 128.0 } else { 0.0 };
    let name_x = cols.left() + 41.0;
    let date_x = cols.right() - 16.0 - date_w;
    let size_right = date_x - if date_w > 0.0 { 16.0 } else { 0.0 };
    let name_max = (size_right - 74.0 - name_x).max(40.0);
    let head_font = theme::regular(11.5);
    ui.painter().text(pos2(name_x, cols.center().y), Align2::LEFT_CENTER, t("Nombre"), head_font.clone(), p.faint);
    ui.painter().text(pos2(size_right, cols.center().y), Align2::RIGHT_CENTER, t("Tamaño"), head_font.clone(), p.faint);
    if date_w > 0.0 {
        ui.painter().text(pos2(date_x, cols.center().y), Align2::LEFT_CENTER, t("Modificado"), head_font, p.faint);
    }
    ui.painter().line_segment([cols.left_bottom(), cols.right_bottom()], Stroke::new(1.0, p.border));

    let mut pending: Option<FileAct> = None;
    let mut enter: Option<PathBuf> = None;
    // Fondo de la lista: un clic en el hueco quita la selección.
    let bg = ui.interact(body, ui.id().with(("fondo", idx)), CLICK);
    if bg.clicked() || bg.secondary_clicked() {
        app.files.active = idx;
        app.files.panes[idx].clear_selection();
    }
    bg.context_menu(|ui| context_menu(app, ui, &mut pending));

    let pane = &mut app.files.panes[idx];
    let entries = pane.entries.clone();
    let waiting = pane.loading.as_ref().is_some_and(|(_, since)| since.elapsed().as_millis() >= SPINNER_MS);
    if let Some(error) = pane.error.clone() {
        let mut mui = ui.new_child(egui::UiBuilder::new().max_rect(body.shrink2(vec2(24.0, 0.0))));
        mui.add_space((body.height() * 0.28).max(12.0));
        mui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            let (r, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
            icons::paint(ui.painter(), r, Icon::Warning, p.warn);
            w::wrapped(ui, &error, 13.0, p.weak);
        });
    } else if entries.is_empty() {
        if waiting {
            let mut mui = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_center_size(body.center() - vec2(0.0, body.height() * 0.12), vec2(26.0, 26.0))));
            mui.add(egui::Spinner::new().size(24.0).color(p.accent));
        } else if pane.loading.is_none() {
            ui.painter().text(body.center() - vec2(0.0, body.height() * 0.12), Align2::CENTER_CENTER, t("Carpeta vacía"), theme::regular(13.0), p.faint);
        }
    } else {
        // Con el teclado, la lista se desplaza lo justo para que se vea el cursor.
        let force = if std::mem::take(&mut pane.reveal) {
            pane.cursor.and_then(|c| {
                let top = c as f32 * ROW_H;
                if top < pane.offset {
                    Some(top)
                } else if top + ROW_H > pane.offset + body.height() {
                    Some(top + ROW_H - body.height())
                } else {
                    None
                }
            })
        } else {
            None
        };
        let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(body));
        lui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let mut area = egui::ScrollArea::vertical().id_salt(("lista", idx, pane.epoch)).auto_shrink([false, false]).drag_to_scroll(false);
        if let Some(y) = force {
            area = area.vertical_scroll_offset(y);
        }
        let out = area.show_rows(&mut lui, ROW_H, entries.len(), |ui, range| {
            let mods = ui.input(|i| i.modifiers);
            for i in range {
                let e = &entries[i];
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), CLICK);
                if resp.clicked() {
                    // El doble clic se reconoce aquí, por fila: así, varios seguidos (bajar
                    // nivel a nivel pulsando en el mismo sitio) cuentan cada uno por separado.
                    app.files.active = idx;
                    let now = ui.input(|i| i.time);
                    if app.files.panes[idx].press(i, mods.command, mods.shift, now) && e.is_dir {
                        enter = Some(e.path.clone());
                    }
                } else if resp.secondary_clicked() {
                    // El menú actúa sobre lo seleccionado: si la fila no lo estaba, pasa
                    // a ser la única seleccionada.
                    app.files.active = idx;
                    if !app.files.panes[idx].selected.contains(&e.path) {
                        app.files.panes[idx].select_only(i);
                    }
                }
                let selected = app.files.panes[idx].selected.contains(&e.path);
                if ui.is_rect_visible(r) {
                    let mark = r.shrink2(vec2(6.0, 1.0));
                    let strong = selected && active;
                    if selected {
                        // En el panel activo la selección lleva el color de acento; en el otro, gris.
                        ui.painter().rect_filled(mark, Rounding::same(6.0), if active { theme::with_alpha(p.accent, if p.dark { 0.50 } else { 0.90 }) } else { p.selected });
                    } else if resp.hovered() {
                        ui.painter().rect_filled(mark, Rounding::same(6.0), theme::with_alpha(p.text, 0.05));
                    }
                    let (icon, icon_color) = if e.is_dir { (Icon::Folder, p.accent_text) } else { (Icon::File, p.weak) };
                    let icon_color = if strong { p.on_accent } else { icon_color };
                    icons::paint(ui.painter(), Rect::from_center_size(pos2(r.left() + 23.0, r.center().y), vec2(16.0, 16.0)), icon, if e.readable || strong { icon_color } else { p.faint });
                    let color = if strong {
                        p.on_accent
                    } else if !e.readable {
                        p.faint
                    } else if e.hidden {
                        p.weak
                    } else {
                        p.text
                    };
                    let name = w::fit(ui.painter(), &e.name, 13.0, name_max);
                    let cut = name != e.name;
                    ui.painter().text(pos2(name_x, r.center().y), Align2::LEFT_CENTER, name, theme::regular(13.0), color);
                    let detail = if strong { p.on_accent } else { p.weak };
                    ui.painter().text(pos2(size_right, r.center().y), Align2::RIGHT_CENTER, if e.is_dir { "—".to_string() } else { fmt_size(e.size) }, theme::regular(12.0), detail);
                    if date_w > 0.0 {
                        ui.painter().text(pos2(date_x, r.center().y), Align2::LEFT_CENTER, files::format_time(e.modified), theme::regular(12.0), detail);
                    }
                    let mut tip = Vec::new();
                    if cut {
                        tip.push(e.name.clone());
                    }
                    if e.is_symlink {
                        tip.push(tr!("Enlace simbólico"));
                    }
                    if !e.readable {
                        tip.push(if e.is_dir { tr!("No tienes permiso para abrir esta carpeta") } else { tr!("No tienes permiso para leer este archivo") });
                    }
                    if !tip.is_empty() {
                        resp.clone().on_hover_text(tip.join("\n"));
                    }
                }
                resp.context_menu(|ui| context_menu(app, ui, &mut pending));
            }
        });
        app.files.panes[idx].offset = out.state.offset.y;
    }
    if let Some(dir) = enter {
        app.files.panes[idx].navigate(dir, &ctx, hidden);
    }
    if let Some(act) = pending {
        app.try_file(&ctx, act);
    }
}

#[cfg(test)]
impl FilesView {
    /// Abre dos carpetas en los paneles, sin esperar a la barra lateral.
    pub fn open_for_test(&mut self, ctx: &Context, left: &Path, right: &Path) {
        self.inited = true;
        self.go(1, right.to_path_buf(), ctx);
        self.go(0, left.to_path_buf(), ctx);
    }

    /// No queda ninguna lectura ni tarea pendiente.
    pub fn idle(&self) -> bool {
        self.task.is_none() && self.panes.iter().all(|x| x.loading.is_none())
    }

    pub fn select_all_for_test(&mut self) {
        let pane = &mut self.panes[self.active];
        pane.select_all();
    }

    pub fn names(&self, idx: usize) -> Vec<String> {
        self.panes[idx].entries.iter().map(|e| e.name.clone()).collect()
    }

    pub fn active_pane(&self) -> usize {
        self.active
    }

    pub fn selected_count(&self) -> usize {
        self.panes[self.active].selected.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> Entry {
        Entry { name: name.to_string(), path: PathBuf::from("/prueba").join(name), is_dir: true, is_symlink: false, size: 0, modified: 0, hidden: false, readable: true }
    }

    /// Varios dobles clics seguidos cuentan cada uno por separado, aunque entre uno y el
    /// siguiente pase muy poco tiempo.
    #[test]
    fn quick_double_clicks_each_count() {
        let mut pane = Pane { entries: Arc::new(vec![entry("a"), entry("b")]), ..Pane::default() };
        assert!(!pane.press(0, false, false, 1.00));
        assert!(pane.selected.contains(Path::new("/prueba/a")));
        assert!(pane.press(0, false, false, 1.10));
        // Otro doble clic inmediato en el mismo sitio: es uno nuevo, no un tercer clic.
        assert!(!pane.press(0, false, false, 1.20));
        assert!(pane.press(0, false, false, 1.30));
        // Dos pulsaciones lentas, en filas distintas o con Ctrl o Mayús no lo son.
        assert!(!pane.press(0, false, false, 2.00));
        assert!(!pane.press(0, false, false, 2.50));
        assert!(!pane.press(1, false, false, 2.60));
        assert!(!pane.press(1, true, false, 2.70));
        assert!(!pane.press(1, false, true, 2.80));
        // Una fila que ya no existe no hace nada.
        assert!(!pane.press(9, false, false, 2.85));
    }
}
