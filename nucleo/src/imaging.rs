//! Imágenes de disco: guardar un disco o una partición en un archivo de imagen, volcar
//! una imagen en un disco y clonar un disco en otro.
//!
//! Cada trabajo corre en su propio hilo y publica su avance en un `ImgState` compartido.
//! Los dispositivos llegan ya abiertos (los abre el `Runner`), de modo que este módulo
//! no necesita privilegios. Garantías de los tres trabajos:
//!
//! - nunca se da por buena una copia incompleta: leer menos de lo esperado es un error;
//! - el avance cuenta datos realmente escritos: cuando el destino pasa por la caché del
//!   sistema, se fuerza su escritura cada pocos bloques, y antes de terminar se hace
//!   una sincronización final (fase «Sincronizando»);
//! - una imagen nueva se escribe en un archivo provisional («nombre.parcial») y solo
//!   al acabar bien ocupa su nombre definitivo: si el trabajo falla o se cancela, la
//!   imagen que ya hubiera con ese nombre queda intacta;
//! - la verificación opcional relee el destino sin caché y lo compara con el origen;
//! - la cancelación se atiende en cada bloque de 4 MiB, y el mensaje final dice en qué
//!   estado queda el destino (sin tocar, a medias o completo sin verificar);
//! - si el hilo falla de forma inesperada, el estado queda igualmente en `done` con un
//!   error, nunca «en marcha» para siempre.
//!
//! Al terminar de escribir en un disco, quien llama debe pedir al sistema que relea la
//! tabla de particiones (con `partx`/`partprobe` a través del `Runner`) y volver a leer
//! la lista de discos.

use crate::fmt_size;
use crate::model::{Disk, Partition, Volume};
use crate::{t, tkey, tr};
use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Tamaño de bloque de copia. Es múltiplo de cualquier tamaño de sector admitido.
const CHUNK: usize = 4 * 1024 * 1024;
/// Alineación mínima del búfer y de las lecturas sin caché.
const ALIGN: usize = 4096;
/// Ventana de la media móvil de velocidad.
const SPEED_WINDOW: Duration = Duration::from_secs(3);
/// Límite de tamaño de archivo en FAT32.
const FAT_MAX_FILE: u64 = 4 * crate::GIB - 1;
/// Cada cuántos bytes se fuerza la escritura real de un destino que pasa por la caché
/// del sistema. Así el avance y la velocidad reflejan lo que ya está en el disco y la
/// sincronización final es corta.
const FLUSH_EVERY: u64 = 32 * crate::MIB;
/// Profundidad máxima al seguir de qué dispositivos depende un archivo.
const MAX_DEPTH: u32 = 8;
/// Sufijo del archivo provisional en el que se escribe una imagen nueva.
const PARTIAL_SUFFIX: &str = ".parcial";
/// Claves fijas con las que un trabajo dice qué papel tiene cada [`Dev`]. No se traducen
/// ni se muestran: los mensajes eligen su frase según el papel (véase `role`).
const SRC_DISK: &str = "el disco de origen";
const IMAGE_FILE: &str = "el archivo de imagen";
const DST_DISK: &str = "el disco de destino";

const CANCEL_CREATE: &str = tkey("No se ha guardado ninguna imagen.");
const CANCEL_CREATE_KEPT: &str = tkey("La imagen que ya existía con ese nombre no se ha tocado.");
const CANCEL_UNTOUCHED: &str = tkey("No se ha escrito nada en el disco de destino.");
const CANCEL_RESTORE_PARTIAL: &str =
    tkey("El disco de destino ha quedado a medias: su contenido no es válido hasta que vuelvas a restaurarlo o lo borres.");
const CANCEL_CLONE_PARTIAL: &str =
    tkey("El disco de destino ha quedado a medias: su contenido no es válido hasta que vuelvas a clonarlo o lo borres.");
const CANCEL_VERIFY: &str = tkey("Verificación cancelada. La copia se ha escrito completa en el disco de destino, pero no se ha comprobado.");

/// Fase del trabajo en curso.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Phase {
    /// Copiando datos del origen al destino.
    #[default]
    Copying,
    /// Esperando a que el sistema termine de escribir en el destino.
    Syncing,
    /// Releyendo el destino para compararlo con el origen.
    Verifying,
}

impl Phase {
    /// Nombre de la fase para mostrar al usuario.
    pub fn label(&self) -> &'static str {
        match self {
            Phase::Copying => t("Copiando"),
            Phase::Syncing => t("Sincronizando"),
            Phase::Verifying => t("Verificando"),
        }
    }
}

/// Estado de un trabajo, compartido entre su hilo y la interfaz.
#[derive(Clone, Debug, Default)]
pub struct ImgState {
    /// Qué se está haciendo ahora, en una frase.
    pub status: String,
    /// Bytes procesados en la fase actual (copiados o verificados).
    pub bytes: u64,
    /// Bytes totales de cada fase.
    pub total: u64,
    /// Velocidad media de los últimos segundos, en MiB/s.
    pub mbs: f64,
    /// El trabajo ha terminado (bien, con error o cancelado).
    pub done: bool,
    pub error: Option<String>,
    pub ok_message: Option<String>,
    pub phase: Phase,
    /// El trabajo incluye la fase de verificación.
    pub verify: bool,
    /// Terminó porque el usuario lo canceló. `error` explica en qué estado queda todo:
    /// destino sin tocar, a medias, o copia completa a la que solo le faltó verificarse.
    pub cancelled: bool,
    /// Se ha lanzado un trabajo con este estado (lo activa el propio trabajo al empezar).
    pub started: bool,
}

impl ImgState {
    /// Estado compartido nuevo, listo para pasarlo a un trabajo.
    pub fn shared() -> Shared {
        Arc::new(Mutex::new(ImgState::default()))
    }

    /// Avance global entre 0 y 1; no retrocede al cambiar de fase. Con verificación,
    /// la copia ocupa la primera mitad y la verificación la segunda.
    pub fn progress(&self) -> f32 {
        if self.done && self.error.is_none() {
            return 1.0;
        }
        let f = if self.total == 0 { 0.0 } else { (self.bytes as f64 / self.total as f64).clamp(0.0, 1.0) as f32 };
        match (self.phase, self.verify) {
            (Phase::Copying, false) => f,
            (Phase::Copying, true) => f * 0.5,
            (Phase::Syncing, false) => 1.0,
            (Phase::Syncing, true) => 0.5,
            (Phase::Verifying, _) => 0.5 + f * 0.5,
        }
    }

    /// Segundos que faltan para acabar la fase actual, si se puede estimar.
    pub fn eta_secs(&self) -> Option<u64> {
        if self.done || self.phase == Phase::Syncing || self.mbs < 0.01 || self.bytes >= self.total {
            return None;
        }
        Some(((self.total - self.bytes) as f64 / (self.mbs * crate::MIB as f64)).ceil() as u64)
    }

    /// Hay un trabajo en marcha: se ha lanzado y todavía no ha terminado. Un estado
    /// recién creado, sin trabajo, no cuenta.
    pub fn running(&self) -> bool {
        self.started && !self.done
    }
}

pub type Shared = Arc<Mutex<ImgState>>;

fn lock(state: &Shared) -> MutexGuard<'_, ImgState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

// ───────────────────────────── Trabajos públicos ─────────────────────────────

/// Disco/partición → archivo de imagen. `src` ya abierto (lo abre el Runner) y `size`
/// es el tamaño exacto que debe tener la imagen. Se escribe en «`dest`.parcial» y solo
/// al terminar bien pasa a llamarse `dest`: si el trabajo falla o se cancela, el
/// archivo provisional se borra y la imagen que ya existiera con ese nombre no se toca.
pub fn create_image(src: File, size: u64, dest: PathBuf, state: Shared, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    spawn_job(state, stop, size, false, CANCEL_CREATE, move |ctx| run_create(ctx, src, size, &dest))
}

/// Archivo de imagen → disco. `dst` abierto para escritura (O_DIRECT|O_EXCL); `sector`
/// es el tamaño de sector lógico del destino. `verify` relee lo escrito y lo compara.
pub fn restore_image(image: PathBuf, dst: File, dst_size: u64, sector: u64, verify: bool, state: Shared, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    let total = std::fs::metadata(&image).map(|m| m.len()).unwrap_or(0);
    spawn_job(state, stop, total, verify, CANCEL_UNTOUCHED, move |ctx| run_restore(ctx, &image, dst, dst_size, sector, verify))
}

/// Disco → disco. Copia `src_size` bytes de `src` al principio de `dst`; `sector` es el
/// tamaño de sector lógico del destino. `verify` relee ambos y los compara.
#[allow(clippy::too_many_arguments)]
pub fn clone_disk(src: File, src_size: u64, dst: File, dst_size: u64, sector: u64, verify: bool, state: Shared, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    spawn_job(state, stop, src_size, verify, CANCEL_UNTOUCHED, move |ctx| run_clone(ctx, src, src_size, dst, dst_size, sector, verify))
}

// ───────────────────────────── Motor de los trabajos ─────────────────────────────

/// Por qué se interrumpe un trabajo.
#[derive(Debug)]
enum Fail {
    Cancelled,
    Error(String),
}

impl From<String> for Fail {
    fn from(s: String) -> Self {
        Fail::Error(s)
    }
}

/// Lo que el cuerpo de un trabajo necesita para informar y atender la cancelación.
struct Ctx {
    state: Shared,
    stop: Arc<AtomicBool>,
    meter: Meter,
    /// Qué decir al usuario si el trabajo se cancela ahora; cada trabajo lo actualiza
    /// según avanza, porque no queda lo mismo al cancelar antes de escribir, a media
    /// copia o durante la verificación.
    cancel_msg: &'static str,
    /// Mensaje de cancelación que pasa a valer en cuanto se escribe en el destino.
    on_write: Option<&'static str>,
    /// Solo en pruebas: pide la cancelación al llegar a estos bytes de esa fase.
    #[cfg(test)]
    cancel_at: Option<(Phase, u64)>,
    /// Solo en pruebas: veces que se ha forzado la escritura a media copia.
    #[cfg(test)]
    flushes: u32,
}

impl Ctx {
    fn new(state: Shared, stop: Arc<AtomicBool>) -> Ctx {
        Ctx {
            state,
            stop,
            meter: Meter::new(),
            cancel_msg: CANCEL_UNTOUCHED,
            on_write: None,
            #[cfg(test)]
            cancel_at: None,
            #[cfg(test)]
            flushes: 0,
        }
    }

    fn check(&self) -> Result<(), Fail> {
        if self.stop.load(Ordering::Relaxed) {
            Err(Fail::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Empieza una fase: la cuenta de bytes y la velocidad vuelven a cero.
    fn begin(&mut self, phase: Phase, status: &str) {
        self.meter = Meter::new();
        let mut st = lock(&self.state);
        st.phase = phase;
        st.status = status.to_string();
        st.bytes = 0;
        st.mbs = 0.0;
    }

    /// Publica el avance dentro de la fase; nunca retrocede.
    fn tick(&mut self, bytes: u64) {
        let mbs = self.meter.sample(Instant::now(), bytes);
        let mut st = lock(&self.state);
        st.bytes = st.bytes.max(bytes).min(st.total);
        st.mbs = mbs;
        #[cfg(test)]
        if self.cancel_at.is_some_and(|(phase, at)| phase == st.phase && bytes >= at) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Velocidad como media móvil de los últimos segundos.
struct Meter {
    samples: VecDeque<(Instant, u64)>,
}

impl Meter {
    fn new() -> Meter {
        let mut samples = VecDeque::new();
        samples.push_back((Instant::now(), 0));
        Meter { samples }
    }

    /// Añade una muestra y devuelve la velocidad media de la ventana en MiB/s.
    fn sample(&mut self, now: Instant, bytes: u64) -> f64 {
        self.samples.push_back((now, bytes));
        // Se conserva siempre una muestra anterior a la ventana para medir contra ella.
        while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= SPEED_WINDOW {
            self.samples.pop_front();
        }
        let (t0, b0) = self.samples[0];
        let secs = now.duration_since(t0).as_secs_f64();
        if secs < 1e-3 {
            return 0.0;
        }
        bytes.saturating_sub(b0) as f64 / secs / crate::MIB as f64
    }
}

/// Deja el estado inicial listo y lanza el hilo del trabajo. Pase lo que pase dentro
/// (incluido un fallo inesperado), el estado acaba con `done = true`.
fn spawn_job<F>(state: Shared, stop: Arc<AtomicBool>, total: u64, verify: bool, cancel_msg: &'static str, job: F) -> JoinHandle<()>
where
    F: FnOnce(&mut Ctx) -> Result<String, Fail> + Send + 'static,
{
    *lock(&state) = ImgState { status: t("Preparando…").into(), total, verify, started: true, ..Default::default() };
    std::thread::spawn(move || {
        let mut ctx = Ctx::new(state.clone(), stop);
        ctx.cancel_msg = cancel_msg;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut ctx)));
        finish(&state, result.unwrap_or_else(|_| Err(Fail::Error(t("Ha ocurrido un error interno y la operación se ha interrumpido. Vuelve a intentarlo.").into()))), ctx.cancel_msg);
    })
}

fn finish(state: &Shared, result: Result<String, Fail>, cancel_msg: &'static str) {
    let mut st = lock(state);
    st.mbs = 0.0;
    match result {
        Ok(msg) => {
            st.bytes = st.total;
            st.status = t("Terminado").into();
            st.ok_message = Some(msg);
        }
        Err(Fail::Cancelled) => {
            st.cancelled = true;
            st.status = t("Cancelado").into();
            st.error = Some(t(cancel_msg).to_string());
        }
        Err(Fail::Error(msg)) => {
            st.status = t("Error").into();
            st.error = Some(msg);
        }
    }
    st.done = true;
}

fn run_create(ctx: &mut Ctx, src: File, size: u64, dest: &Path) -> Result<String, Fail> {
    if size == 0 {
        return Err(t("El origen está vacío: no hay nada que guardar.").to_string().into());
    }
    let src = Dev::new(src, SRC_DISK);
    // Si el nombre elegido es un enlace a otro archivo, la imagen se guarda donde apunta.
    let dest = &final_path(dest);
    // No se escribe nunca sobre algo que no sea un archivo normal (un dispositivo, una
    // carpeta…) ni sobre el propio origen.
    let mut replaces = false;
    if let Ok(meta) = std::fs::metadata(dest) {
        if !meta.is_file() {
            return Err(tr!("«{}» no es un archivo normal. Elige otro nombre para la imagen.", dest.display()).into());
        }
        if src.storage() == Some((meta.dev(), meta.ino())) {
            return Err(t("El archivo de destino es el mismo que el origen. Elige otro nombre para la imagen.").to_string().into());
        }
        replaces = true;
    }
    ctx.cancel_msg = if replaces { CANCEL_CREATE_KEPT } else { CANCEL_CREATE };
    // Se escribe en un archivo provisional: la imagen anterior, si la hay, sigue entera
    // hasta que la nueva esté completa y a salvo en el disco.
    let partial = partial_path(dest);
    let file = create_partial(&partial, dest)?;
    let out = Dev::new(file, IMAGE_FILE);
    let result = (|| -> Result<(), Fail> {
        ctx.begin(Phase::Copying, t("Creando la imagen…"));
        copy(ctx, &src, &out, size, 1)?;
        ctx.check()?;
        sync(ctx, &out, t("Guardando los últimos datos de la imagen…"))?;
        ctx.check()?;
        std::fs::rename(&partial, dest).map_err(|e| create_error(dest, &e))?;
        // Que el cambio de nombre quede también escrito en la carpeta.
        if let Ok(folder) = File::open(parent_of(dest)) {
            let _ = folder.sync_all();
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(tr!("Imagen creada: {size} guardados en «{path}».", size = fmt_size(size), path = dest.display())),
        Err(fail) => {
            // Una imagen a medias no sirve y además engaña: se borra el provisional.
            let _ = std::fs::remove_file(&partial);
            drop(out);
            Err(match fail {
                Fail::Error(msg) if replaces => Fail::Error(format!("{msg} {}", t(CANCEL_CREATE_KEPT))),
                other => other,
            })
        }
    }
}

/// Destino real de una imagen nueva: si `dest` es un enlace simbólico a algo que
/// existe, el archivo al que apunta; si no, el propio `dest`.
fn final_path(dest: &Path) -> PathBuf {
    match std::fs::symlink_metadata(dest) {
        Ok(m) if m.file_type().is_symlink() => std::fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf()),
        _ => dest.to_path_buf(),
    }
}

/// Nombre del archivo provisional de `dest`, en su misma carpeta.
fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(PARTIAL_SUFFIX);
    dest.with_file_name(name)
}

/// Crea el archivo provisional, que no debe existir. Mientras dura el trabajo queda
/// bloqueado, de modo que un resto de un trabajo interrumpido se distingue de una copia
/// que sigue en marcha: el resto se retira; la copia en marcha se respeta.
fn create_partial(partial: &Path, dest: &Path) -> Result<File, String> {
    let create = || std::fs::OpenOptions::new().read(true).write(true).create_new(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(partial);
    let file = match create() {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(partial).map_err(|e| create_error(dest, &e))?;
            if meta.is_file() {
                let old = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(partial);
                if old.is_ok_and(|f| !try_lock(&f)) {
                    return Err(tr!("Ya hay otra copia en marcha que está guardando «{}». Espera a que termine o elige otro nombre.", dest.display()));
                }
            } else if !meta.file_type().is_symlink() {
                return Err(tr!("No se puede usar «{}» como archivo provisional porque no es un archivo normal. Elige otro nombre para la imagen.", partial.display()));
            }
            std::fs::remove_file(partial).and_then(|_| create())
        }
        r => r,
    }
    .map_err(|e| create_error(dest, &e))?;
    // Si el sistema de archivos no admite bloqueos, se sigue sin él.
    let _ = try_lock(&file);
    Ok(file)
}

/// Intenta tomar el bloqueo exclusivo del archivo sin esperar. Devuelve false solo si
/// lo tiene otro.
fn try_lock(file: &File) -> bool {
    // SAFETY: flock sobre un descriptor válido; no toca memoria.
    let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    r == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EWOULDBLOCK)
}

/// Abre un archivo de imagen para leerlo y devuelve también su tamaño. Rechaza lo que
/// no sea un archivo normal, las imágenes vacías y los formatos que no son una copia
/// directa del disco (comprimidos o de máquina virtual).
fn open_image(image: &Path) -> Result<(File, u64), String> {
    let not_image = |m: &std::fs::Metadata| {
        if m.is_dir() {
            Some(tr!("«{}» es una carpeta, no un archivo de imagen.", image.display()))
        } else if !m.is_file() {
            Some(tr!("«{}» no es un archivo de imagen.", image.display()))
        } else {
            None
        }
    };
    // El tipo se mira antes de abrir, y se abre sin bloqueo: abrir una tubería con
    // nombre se quedaría esperando para siempre a que alguien escribiera en ella.
    let meta = std::fs::metadata(image).map_err(|e| image_open_error(image, &e))?;
    if let Some(msg) = not_image(&meta) {
        return Err(msg);
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(image)
        .map_err(|e| image_open_error(image, &e))?;
    let meta = file.metadata().map_err(|e| image_open_error(image, &e))?;
    if let Some(msg) = not_image(&meta) {
        return Err(msg);
    }
    let size = meta.len();
    if size == 0 {
        return Err(tr!("La imagen «{}» está vacía.", image.display()));
    }
    let mut head = [0u8; 32];
    let mut got = 0;
    while got < head.len() {
        match file.read_at(&mut head[got..], got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(image_open_error(image, &e)),
        }
    }
    match foreign_kind(&head[..got]) {
        Some(Foreign::Compressed(kind)) => Err(tr!(
            "«{path}» está comprimida ({kind}). Descomprímela primero y elige el archivo de imagen resultante.",
            path = image.display(),
            kind = kind
        )),
        Some(Foreign::Virtual(kind)) => Err(tr!(
            "«{path}» es un disco de máquina virtual ({kind}), no una copia directa de un disco. Conviértelo antes a una imagen sin formato (.img) y elige el archivo resultante.",
            path = image.display(),
            kind = kind
        )),
        None => Ok((file, size)),
    }
}

fn run_restore(ctx: &mut Ctx, image: &Path, dst: File, dst_size: u64, sector: u64, verify: bool) -> Result<String, Fail> {
    ctx.cancel_msg = CANCEL_UNTOUCHED;
    check_sector(sector)?;
    let (file, total) = open_image(image)?;
    lock(&ctx.state).total = total;
    let src = Dev::new(file, IMAGE_FILE);
    let dst = Dev::new(dst, DST_DISK);
    check_target(&src, &dst, total, dst_size, sector, true)?;

    ctx.on_write = Some(CANCEL_RESTORE_PARTIAL);
    ctx.begin(Phase::Copying, t("Escribiendo la imagen en el disco…"));
    copy(ctx, &src, &dst, total, sector)?;
    ctx.check()?;
    sync(ctx, &dst, t("Sincronizando: terminando de escribir en el disco…"))?;
    if verify {
        // Desde aquí la copia está completa y a salvo: cancelar solo deja sin hacer
        // la comprobación.
        ctx.cancel_msg = CANCEL_VERIFY;
        ctx.check()?;
        ctx.begin(Phase::Verifying, t("Verificando lo escrito…"));
        compare(ctx, &src, &dst, total, sector)?;
        Ok(tr!("Imagen restaurada y verificada: {} escritos en el disco.", fmt_size(total)))
    } else {
        Ok(tr!("Imagen restaurada: {} escritos en el disco.", fmt_size(total)))
    }
}

#[allow(clippy::too_many_arguments)]
fn run_clone(ctx: &mut Ctx, src: File, src_size: u64, dst: File, dst_size: u64, sector: u64, verify: bool) -> Result<String, Fail> {
    ctx.cancel_msg = CANCEL_UNTOUCHED;
    check_sector(sector)?;
    if src_size == 0 {
        return Err(t("El disco de origen está vacío: no hay nada que copiar.").to_string().into());
    }
    let src = Dev::new(src, SRC_DISK);
    let dst = Dev::new(dst, DST_DISK);
    if let Some(real) = src.device_size() {
        if real < src_size {
            return Err(tr!("El disco de origen ha cambiado: ahora mide {actual} y se esperaban {expected}. Actualiza la lista de discos y vuelve a intentarlo.", actual = fmt_size(real), expected = fmt_size(src_size)).into());
        }
    }
    // Entre discos con sectores de distinto tamaño la tabla de particiones copiada no
    // sería válida: las posiciones se cuentan en sectores.
    if let (Some(a), Some(b)) = (src.device_sector(), dst.device_sector()) {
        if a != b {
            return Err(tr!(
                "Los dos discos usan sectores de distinto tamaño ({source} y {target} bytes), así que una copia exacta no funcionaría en el destino. Crea las particiones en el disco nuevo y copia los archivos.",
                source = a,
                target = b
            )
            .into());
        }
    }
    check_target(&src, &dst, src_size, dst_size, sector, false)?;

    ctx.on_write = Some(CANCEL_CLONE_PARTIAL);
    ctx.begin(Phase::Copying, t("Copiando el disco…"));
    copy(ctx, &src, &dst, src_size, sector)?;
    ctx.check()?;
    sync(ctx, &dst, t("Sincronizando: terminando de escribir en el disco…"))?;
    if verify {
        ctx.cancel_msg = CANCEL_VERIFY;
        ctx.check()?;
        ctx.begin(Phase::Verifying, t("Verificando la copia…"));
        compare(ctx, &src, &dst, src_size, sector)?;
        Ok(tr!("Disco clonado y verificado: {} copiados.", fmt_size(src_size)))
    } else {
        Ok(tr!("Disco clonado: {} copiados.", fmt_size(src_size)))
    }
}

/// El tamaño de sector debe ser una potencia de dos razonable; de él dependen la
/// alineación de las escrituras y el relleno del último bloque.
fn check_sector(sector: u64) -> Result<(), String> {
    if sector.is_power_of_two() && (512..=65536).contains(&sector) {
        Ok(())
    } else {
        Err(tr!("El disco de destino informa de un tamaño de sector no admitido ({sector} bytes).", sector = sector))
    }
}

/// Comprobaciones comunes antes de escribir en un destino: que no sea el propio origen,
/// que su tamaño real coincida con el esperado y que los datos quepan enteros.
/// `from_image` dice si lo que se escribe es una imagen (si no, es el disco de origen).
fn check_target(src: &Dev, dst: &Dev, total: u64, dst_size: u64, sector: u64, from_image: bool) -> Result<(), String> {
    if let (Some(a), Some(b)) = (src.identity(), dst.identity()) {
        if a == b {
            return Err(t("El origen y el destino son el mismo. Elige un disco de destino distinto.").into());
        }
    }
    // Dos imágenes conectadas del mismo archivo, o un archivo y su propia conexión,
    // son dispositivos distintos con los mismos datos detrás.
    if let (Some(a), Some(b)) = (src.storage(), dst.storage()) {
        if a == b {
            return Err(t("El origen y el destino usan el mismo archivo de imagen. Elige un disco de destino distinto.").into());
        }
    }
    let mut room = dst_size;
    if let Some(real) = dst.device_size() {
        if real < dst_size {
            return Err(tr!("El disco de destino ha cambiado: ahora mide {actual} y se esperaban {expected}. Actualiza la lista de discos y vuelve a intentarlo.", actual = fmt_size(real), expected = fmt_size(dst_size)));
        }
        room = real.min(dst_size);
    }
    if let Some(real) = dst.device_sector() {
        if real != sector {
            return Err(tr!("El disco de destino ha cambiado (su tamaño de sector es {actual} bytes y se esperaban {expected}). Actualiza la lista de discos y vuelve a intentarlo.", actual = real, expected = sector));
        }
    }
    if total > room {
        let (size, room) = (fmt_size(total), fmt_size(room));
        return Err(if from_image {
            tr!("La imagen ocupa {size} y en el destino solo caben {room}. Hace falta un disco de destino más grande.", size = size, room = room)
        } else {
            tr!("El disco de origen ocupa {size} y en el destino solo caben {room}. Hace falta un disco de destino más grande.", size = size, room = room)
        });
    }
    // El último bloque se rellena con ceros hasta completar un sector.
    if round_up(total, sector) > room {
        return Err(if from_image {
            tr!("La imagen no cabe en el destino al completar el último sector. Hace falta un disco de destino más grande.")
        } else {
            tr!("El disco de origen no cabe en el destino al completar el último sector. Hace falta un disco de destino más grande.")
        });
    }
    Ok(())
}

/// Copia `total` bytes de `src` a `dst`. `pad` es el tamaño de sector del destino: el
/// último bloque se rellena con ceros hasta un múltiplo (1 = sin relleno).
///
/// Si el destino pasa por la caché del sistema (un archivo de imagen, o un disco que
/// no admite el acceso directo), cada `FLUSH_EVERY` bytes se fuerza su escritura real:
/// sin eso la barra mediría la velocidad de la memoria, llegaría al final enseguida y
/// casi todo el trabajo quedaría para una sincronización final que no se puede cancelar.
fn copy(ctx: &mut Ctx, src: &Dev, dst: &Dev, total: u64, pad: u64) -> Result<(), Fail> {
    let align = read_align(src, pad);
    let mut buf = Aligned::new(CHUNK, align);
    let mut done = 0u64;
    let mut flushed = 0u64;
    while done < total {
        ctx.check()?;
        let want = (total - done).min(CHUNK as u64) as usize;
        let ask = round_up(want as u64, align as u64) as usize;
        let got = src.read_full(&mut buf.buf()[..ask], done).map_err(|e| io_text(&e, src.what, false, done))?;
        if got < want {
            return Err(short_read(src.what, done + got as u64, total).into());
        }
        let len = round_up(want as u64, pad) as usize;
        buf.buf()[want..len].fill(0);
        if let Some(msg) = ctx.on_write.take() {
            ctx.cancel_msg = msg;
        }
        dst.write_full(&buf.buf()[..len], done).map_err(|e| io_text(&e, dst.what, true, done))?;
        done += want as u64;
        if dst.direct.get() {
            flushed = done;
        } else if done - flushed >= FLUSH_EVERY && done < total {
            dst.flush().map_err(|e| io_text(&e, dst.what, true, flushed))?;
            flushed = done;
            #[cfg(test)]
            {
                ctx.flushes += 1;
            }
        }
        ctx.tick(done);
    }
    Ok(())
}

/// Fuerza la escritura real en el destino y vacía su caché, para que una verificación
/// posterior lea del disco y no de la memoria.
fn sync(ctx: &mut Ctx, dst: &Dev, status: &str) -> Result<(), Fail> {
    {
        let mut st = lock(&ctx.state);
        st.phase = Phase::Syncing;
        st.status = status.to_string();
        st.bytes = st.total;
        st.mbs = 0.0;
    }
    match dst.file.sync_all() {
        Ok(()) => {}
        // Destinos que no admiten la sincronización (no almacenan nada pendiente).
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
        Err(e) => return Err(io_text(&e, dst.what, true, 0).into()),
    }
    dst.drop_cache();
    Ok(())
}

/// Relee `total` bytes de ambos y los compara.
fn compare(ctx: &mut Ctx, src: &Dev, dst: &Dev, total: u64, sector: u64) -> Result<(), Fail> {
    let align = read_align(src, sector).max(read_align(dst, sector));
    let mut a = Aligned::new(CHUNK, align);
    let mut b = Aligned::new(CHUNK, align);
    let mut done = 0u64;
    while done < total {
        ctx.check()?;
        let want = (total - done).min(CHUNK as u64) as usize;
        let ask = round_up(want as u64, align as u64) as usize;
        let got_a = src.read_full(&mut a.buf()[..ask], done).map_err(|e| io_text(&e, src.what, false, done))?;
        if got_a < want {
            return Err(short_read(src.what, done + got_a as u64, total).into());
        }
        let got_b = dst.read_full(&mut b.buf()[..ask], done).map_err(|e| io_text(&e, dst.what, false, done))?;
        if got_b < want {
            return Err(short_read(dst.what, done + got_b as u64, total).into());
        }
        let (x, y) = (&a.buf()[..want], &b.buf()[..want]);
        if x != y {
            let at = done + x.iter().zip(y).position(|(p, q)| p != q).unwrap_or(0) as u64;
            return Err(tr!(
                "La verificación ha fallado: lo escrito no coincide con el origen a partir del byte {byte} (sector {sector}). El disco de destino puede estar dañado o ser defectuoso; si el origen estaba en uso durante la copia, desmóntalo y repite la operación.",
                byte = at,
                sector = at / sector.max(1)
            )
            .into());
        }
        done += want as u64;
        ctx.tick(done);
    }
    Ok(())
}

fn round_up(v: u64, to: u64) -> u64 {
    if to <= 1 {
        v
    } else {
        v.div_ceil(to) * to
    }
}

/// Alineación de las lecturas: al menos 4096 y, si es mayor, el sector del dispositivo.
fn read_align(dev: &Dev, sector: u64) -> usize {
    let s = dev.device_sector().unwrap_or(0).max(sector).max(ALIGN as u64);
    if s.is_power_of_two() && s as usize <= CHUNK {
        s as usize
    } else {
        ALIGN
    }
}

fn short_read(what: &str, got: u64, total: u64) -> String {
    let (read, expected) = (fmt_size(got), fmt_size(total));
    match role(what) {
        Role::Source => tr!("El disco de origen se ha acabado antes de tiempo: solo se han podido leer {read} de {total}. Puede que se haya desconectado o que haya cambiado de tamaño.", read = read, total = expected),
        Role::Image => tr!("El archivo de imagen se ha acabado antes de tiempo: solo se han podido leer {read} de {total}. Puede que se haya desconectado o que haya cambiado de tamaño.", read = read, total = expected),
        Role::Target => tr!("El disco de destino se ha acabado antes de tiempo: solo se han podido leer {read} de {total}. Puede que se haya desconectado o que haya cambiado de tamaño.", read = read, total = expected),
    }
}

/// Papel de un archivo o dispositivo dentro de un trabajo. Cada mensaje tiene una frase
/// entera por papel, porque el nombre no se puede intercalar igual en todos los idiomas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Source,
    Image,
    Target,
}

/// Papel que corresponde a la clave `what` de un [`Dev`]. La clave es fija (no se
/// traduce ni se muestra); una que no sea de las tres conocidas cuenta como el destino.
fn role(what: &str) -> Role {
    match what {
        SRC_DISK => Role::Source,
        IMAGE_FILE => Role::Image,
        _ => Role::Target,
    }
}

/// Mensaje para un error de lectura o escritura, según el código de Linux.
fn io_text(e: &io::Error, what: &str, writing: bool, offset: u64) -> String {
    let role = role(what);
    match e.raw_os_error() {
        Some(libc::EIO) => {
            let position = fmt_size(offset);
            if writing {
                match role {
                    Role::Source => tr!("Error de escritura en el disco de origen, hacia la posición {position}. El disco puede estar dañado o haberse desconectado.", position = position),
                    Role::Image => tr!("Error de escritura en el archivo de imagen, hacia la posición {position}. El disco puede estar dañado o haberse desconectado.", position = position),
                    Role::Target => tr!("Error de escritura en el disco de destino, hacia la posición {position}. El disco puede estar dañado o haberse desconectado.", position = position),
                }
            } else {
                match role {
                    Role::Source => tr!("Error de lectura en el disco de origen, hacia la posición {position}. El disco puede estar dañado o haberse desconectado.", position = position),
                    Role::Image => tr!("Error de lectura en el archivo de imagen, hacia la posición {position}. El disco puede estar dañado o haberse desconectado.", position = position),
                    Role::Target => tr!("Error de lectura en el disco de destino, hacia la posición {position}. El disco puede estar dañado o haberse desconectado.", position = position),
                }
            }
        }
        Some(libc::ENOSPC) => match role {
            Role::Source => tr!("No queda espacio libre en el disco de origen. Libera espacio o elige otro destino."),
            Role::Image => tr!("No queda espacio libre en el archivo de imagen. Libera espacio o elige otro destino."),
            Role::Target => tr!("No queda espacio libre en el disco de destino. Libera espacio o elige otro destino."),
        },
        Some(libc::EDQUOT) => match role {
            Role::Source => tr!("Se ha alcanzado la cuota de disco al escribir en el disco de origen."),
            Role::Image => tr!("Se ha alcanzado la cuota de disco al escribir en el archivo de imagen."),
            Role::Target => tr!("Se ha alcanzado la cuota de disco al escribir en el disco de destino."),
        },
        Some(libc::EFBIG) => tr!("El archivo supera el tamaño máximo que admite el sistema de archivos de destino (en FAT32, 4 GB). Elige un destino con exFAT, NTFS o ext4."),
        Some(libc::ENODEV) | Some(libc::ENXIO) | Some(libc::ENOMEDIUM) => match role {
            Role::Source => tr!("El disco de origen se ha desconectado durante la operación."),
            Role::Image => tr!("El archivo de imagen se ha desconectado durante la operación."),
            Role::Target => tr!("El disco de destino se ha desconectado durante la operación."),
        },
        Some(libc::EACCES) | Some(libc::EPERM) | Some(libc::EBADF) => {
            if writing {
                match role {
                    Role::Source => tr!("No hay permiso para escribir en el disco de origen."),
                    Role::Image => tr!("No hay permiso para escribir en el archivo de imagen."),
                    Role::Target => tr!("No hay permiso para escribir en el disco de destino."),
                }
            } else {
                match role {
                    Role::Source => tr!("No hay permiso para leer del disco de origen."),
                    Role::Image => tr!("No hay permiso para leer del archivo de imagen."),
                    Role::Target => tr!("No hay permiso para leer del disco de destino."),
                }
            }
        }
        Some(libc::EROFS) => match role {
            Role::Source => tr!("El disco de origen es de solo lectura."),
            Role::Image => tr!("El archivo de imagen es de solo lectura."),
            Role::Target => tr!("El disco de destino es de solo lectura."),
        },
        _ => {
            if writing {
                match role {
                    Role::Source => tr!("Error de escritura en el disco de origen: {error}", error = e),
                    Role::Image => tr!("Error de escritura en el archivo de imagen: {error}", error = e),
                    Role::Target => tr!("Error de escritura en el disco de destino: {error}", error = e),
                }
            } else {
                match role {
                    Role::Source => tr!("Error de lectura en el disco de origen: {error}", error = e),
                    Role::Image => tr!("Error de lectura en el archivo de imagen: {error}", error = e),
                    Role::Target => tr!("Error de lectura en el disco de destino: {error}", error = e),
                }
            }
        }
    }
}

fn create_error(dest: &Path, e: &io::Error) -> String {
    let d = dest.display();
    match e.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => tr!("No tienes permiso para guardar «{path}». Elige otra carpeta.", path = d),
        Some(libc::ENOENT) => tr!("La carpeta de «{path}» no existe.", path = d),
        Some(libc::EROFS) => tr!("No se puede guardar «{path}»: el destino es de solo lectura.", path = d),
        Some(libc::ENOSPC) => t("No queda espacio libre en el destino.").to_string(),
        Some(libc::EISDIR) => tr!("«{path}» es una carpeta. Escribe un nombre de archivo para la imagen.", path = d),
        _ => tr!("No se pudo crear «{path}»: {error}", path = d, error = e),
    }
}

fn image_open_error(image: &Path, e: &io::Error) -> String {
    let d = image.display();
    match e.raw_os_error() {
        Some(libc::ENOENT) => tr!("No se encuentra la imagen «{path}».", path = d),
        Some(libc::EACCES) | Some(libc::EPERM) => tr!("No tienes permiso para leer la imagen «{path}».", path = d),
        _ => tr!("No se pudo abrir la imagen «{path}»: {error}", path = d, error = e),
    }
}

// ───────────────────────────── Acceso a archivos y dispositivos ─────────────────────────────

/// Búfer cuya dirección de memoria es múltiplo de `align`, como exige O_DIRECT.
struct Aligned {
    raw: Vec<u8>,
    off: usize,
    len: usize,
}

impl Aligned {
    fn new(len: usize, align: usize) -> Aligned {
        let align = align.max(1);
        let raw = vec![0u8; len + align];
        let off = (align - (raw.as_ptr() as usize) % align) % align;
        Aligned { raw, off, len }
    }
    fn buf(&mut self) -> &mut [u8] {
        &mut self.raw[self.off..self.off + self.len]
    }
}

/// Qué hay detrás de un descriptor, para detectar que origen y destino son lo mismo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Identity {
    /// Dispositivo de bloques (número de dispositivo).
    Block(u64),
    /// Archivo normal (dispositivo e inodo).
    File(u64, u64),
}

/// Archivo o dispositivo abierto, con lectura y escritura por posición.
struct Dev {
    file: File,
    /// Abierto con O_DIRECT (sin caché); se desactiva si una operación no lo admite.
    direct: Cell<bool>,
    /// Clave fija de su papel en el trabajo (`SRC_DISK`, `IMAGE_FILE` o `DST_DISK`); de
    /// ella sale la frase de cada mensaje. No se muestra tal cual.
    what: &'static str,
}

impl Dev {
    fn new(file: File, what: &'static str) -> Dev {
        // SAFETY: fcntl(F_GETFL) solo consulta las banderas de un descriptor válido.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        Dev { direct: Cell::new(flags >= 0 && flags & libc::O_DIRECT != 0), file, what }
    }

    /// Quita O_DIRECT del descriptor. Devuelve true si estaba puesto y se ha quitado.
    fn drop_direct(&self) -> bool {
        if !self.direct.get() {
            return false;
        }
        let fd = self.file.as_raw_fd();
        // SAFETY: fcntl sobre un descriptor válido; F_SETFL solo cambia sus banderas.
        let ok = unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_DIRECT) == 0
        };
        self.direct.set(false);
        ok
    }

    /// Lee en `offset` hasta llenar `buf` o hasta el final; devuelve lo leído. Si una
    /// lectura sin caché queda desalineada (final de un archivo o de un dispositivo que
    /// no es múltiplo del bloque), continúa con caché.
    fn read_full(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let mut got = 0;
        while got < buf.len() {
            match self.file.read_at(&mut buf[got..], offset + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) && self.drop_direct() => {}
                Err(e) => return Err(e),
            }
        }
        Ok(got)
    }

    /// Escribe `buf` entero en `offset`.
    fn write_full(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let mut put = 0;
        while put < buf.len() {
            match self.file.write_at(&buf[put..], offset + put as u64) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, t("el destino no admite más datos"))),
                Ok(n) => put += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) && self.drop_direct() => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn is_block(&self) -> bool {
        self.file.metadata().map(|m| m.file_type().is_block_device()).unwrap_or(false)
    }

    /// Tamaño real en bytes si es un dispositivo de bloques.
    fn device_size(&self) -> Option<u64> {
        if !self.is_block() {
            return None;
        }
        // Todas las lecturas y escrituras van por posición: mover el cursor no afecta.
        (&self.file).seek(SeekFrom::End(0)).ok()
    }

    /// Tamaño de sector lógico si es un dispositivo de bloques.
    fn device_sector(&self) -> Option<u64> {
        if !self.is_block() {
            return None;
        }
        let mut size: libc::c_int = 0;
        // SAFETY: BLKSSZGET escribe un `int` en el puntero dado, que es válido y vive
        // durante la llamada; el descriptor es un dispositivo de bloques abierto.
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), libc::BLKSSZGET, &mut size as *mut libc::c_int) };
        (r == 0 && size > 0).then_some(size as u64)
    }

    fn identity(&self) -> Option<Identity> {
        let m = self.file.metadata().ok()?;
        if m.file_type().is_block_device() {
            Some(Identity::Block(m.rdev()))
        } else if m.is_file() {
            Some(Identity::File(m.dev(), m.ino()))
        } else {
            None
        }
    }

    /// Archivo que guarda los datos: el propio archivo o, si es una imagen conectada
    /// como dispositivo de bucle, su archivo de respaldo (dispositivo e inodo).
    fn storage(&self) -> Option<(u64, u64)> {
        let m = self.file.metadata().ok()?;
        if m.is_file() {
            return Some((m.dev(), m.ino()));
        }
        if !m.file_type().is_block_device() {
            return None;
        }
        let dir = std::fs::canonicalize(sys_block_dir(m.rdev())).ok()?;
        let back = std::fs::metadata(loop_backing(&dir)?).ok()?;
        Some((back.dev(), back.ino()))
    }

    /// Fuerza la escritura real de lo que el destino tenga pendiente en la caché y la
    /// vacía, para que la memoria no se llene con datos que ya están en el disco.
    fn flush(&self) -> io::Result<()> {
        match self.file.sync_data() {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
            Err(e) => return Err(e),
        }
        self.drop_cache();
        Ok(())
    }

    /// Pide al sistema que olvide lo que tiene en memoria de este archivo o dispositivo.
    fn drop_cache(&self) {
        // SAFETY: posix_fadvise es solo una indicación sobre un descriptor válido.
        unsafe {
            libc::posix_fadvise(self.file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
    }
}

// ───────────────────────────── Comprobaciones previas ─────────────────────────────

/// Comprobaciones antes de guardar el disco entero en `dest`: que el destino sea válido,
/// que no esté dentro del propio disco y que haya espacio libre suficiente.
pub fn check_create(disk: &Disk, dest: &Path) -> Result<(), String> {
    check_dest(disk, None, disk.size, dest)
}

/// Como `check_create`, para una imagen de `size` bytes de la que no se sabe de qué
/// parte del disco sale: se rechaza cualquier destino que esté en ese disco. Para la
/// imagen de una partición concreta usa `check_create_part`, que permite guardarla en
/// otra partición del mismo disco.
pub fn check_create_size(disk: &Disk, size: u64, dest: &Path) -> Result<(), String> {
    check_dest(disk, None, size, dest)
}

/// Comprobaciones antes de guardar la partición `part` de `disk` en `dest`. El destino
/// puede estar en el mismo disco, pero no dentro de la propia partición.
pub fn check_create_part(disk: &Disk, part: &Partition, dest: &Path) -> Result<(), String> {
    check_dest(disk, Some(part), part.size, dest)
}

fn check_dest(disk: &Disk, part: Option<&Partition>, size: u64, dest: &Path) -> Result<(), String> {
    if disk.demo {
        return Err(t("Es un disco de demostración: no se puede crear una imagen de él.").into());
    }
    if size == 0 {
        return Err(t("El origen está vacío: no hay nada que guardar.").into());
    }
    if dest.file_name().is_none() {
        return Err(t("Escribe un nombre de archivo para la imagen.").into());
    }
    // Si el nombre es un enlace a otro archivo, la imagen se guardará donde apunta.
    let dest = &final_path(dest);
    let folder = parent_of(dest);
    match std::fs::metadata(&folder) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(tr!("«{dir}» no es una carpeta.", dir = folder.display())),
        Err(_) => return Err(tr!("La carpeta «{dir}» no existe.", dir = folder.display())),
    }
    let mut previous = 0u64;
    if let Ok(m) = std::fs::metadata(dest) {
        if m.is_dir() {
            return Err(tr!("«{}» es una carpeta. Escribe un nombre de archivo para la imagen.", dest.display()));
        }
        if !m.is_file() {
            return Err(tr!("«{}» no es un archivo normal. Elige otro nombre para la imagen.", dest.display()));
        }
        if same_file(dest, disk.image_file.as_deref()) {
            return Err(t("Ese archivo es la imagen que está conectada como este disco. Elige otro nombre.").into());
        }
        previous = m.blocks() * 512;
    }
    let mounts = read_mounts();
    let real = anchor(&folder);
    let held = devices_holding(&real, &mounts);
    match part {
        Some(p) => {
            if on_part_with(&real, p, &mounts, &held.nodes) {
                return Err(tr!(
                    "La carpeta «{}» está dentro de la partición de la que quieres crear la imagen. Guárdala en otra partición o en otro disco.",
                    folder.display()
                ));
            }
        }
        None => {
            if on_disk_with(&real, disk, &mounts, &held.disks) {
                return Err(tr!(
                    "La carpeta «{}» está en el mismo disco del que quieres crear la imagen. Guárdala en otro disco.",
                    folder.display()
                ));
            }
        }
    }
    let space = fs_space(&folder);
    if space.is_some_and(|s| s.read_only) {
        return Err(tr!("«{}» está en un volumen de solo lectura. Elige otra carpeta.", folder.display()));
    }
    if !writable(&folder) {
        return Err(tr!("No tienes permiso para guardar archivos en «{}». Elige otra carpeta.", folder.display()));
    }
    let fat = mount_of(&real, &mounts).is_some_and(|m| matches!(m.fstype.as_str(), "vfat" | "msdos"));
    if fat && size > FAT_MAX_FILE {
        return Err(tr!(
            "El destino usa FAT32, que no admite archivos de más de 4 GB, y la imagen ocupa {}. Elige un disco con exFAT, NTFS o ext4.",
            fmt_size(size)
        ));
    }
    if let Some(s) = space {
        // La imagen que ya exista con ese nombre se conserva hasta que la nueva esté
        // completa, así que su espacio no cuenta como libre.
        if s.available < size {
            let (needed, free) = (fmt_size(size), fmt_size(s.available));
            return Err(if s.available.saturating_add(previous) >= size {
                tr!(
                    "No hay espacio suficiente en «{path}»: la imagen ocupa {size} y solo quedan {free} libres. La imagen que ya existe con ese nombre se conserva hasta que la nueva esté completa; si ya no la necesitas, bórrala antes para hacer sitio.",
                    path = folder.display(),
                    size = needed,
                    free = free
                )
            } else {
                tr!("No hay espacio suficiente en «{path}»: la imagen ocupa {size} y solo quedan {free} libres.", path = folder.display(), size = needed, free = free)
            });
        }
    }
    Ok(())
}

/// Comprobaciones antes de volcar `image` en `disk`. Devuelve el tamaño de la imagen.
pub fn check_restore(image: &Path, disk: &Disk) -> Result<u64, String> {
    check_writable_target(disk)?;
    let (_, size) = open_image(image)?;
    if same_file(image, disk.image_file.as_deref()) {
        return Err(t("Ese archivo es la imagen que está conectada como este disco. Elige otro disco de destino.").into());
    }
    if on_disk(image, disk, &read_mounts()) {
        return Err(t("La imagen está guardada en el mismo disco en el que quieres escribirla. Cópiala antes a otro disco.").into());
    }
    if size > disk.size || round_up(size, disk.sector.max(1)) > disk.size {
        return Err(tr!(
            "La imagen ocupa {size} y el disco solo tiene {capacity}. Hace falta un disco más grande.",
            size = fmt_size(size),
            capacity = fmt_size(disk.size)
        ));
    }
    Ok(size)
}

/// Comprobaciones antes de clonar `src` en `dst`. El origen no puede estar en uso: la
/// copia de un volumen que cambia mientras se lee no es coherente.
pub fn check_clone(src: &Disk, dst: &Disk) -> Result<(), String> {
    if src.demo {
        return Err(t("El disco de origen es de demostración: no se puede clonar.").into());
    }
    if src.path == dst.path {
        return Err(t("El origen y el destino son el mismo disco. Elige un disco de destino distinto.").into());
    }
    if let (Some(a), Some(b)) = (&src.image_file, &dst.image_file) {
        if a == b || same_file(Path::new(a), Some(b)) {
            return Err(t("El origen y el destino son la misma imagen, conectada dos veces. Elige un disco de destino distinto.").into());
        }
    }
    check_writable_target(dst)?;
    if src.size == 0 {
        return Err(t("El disco de origen está vacío: no hay nada que copiar.").into());
    }
    if src.system() {
        return Err(tr!(
            "«{}» contiene el sistema que está en marcha, y una copia hecha mientras se usa no sería fiable. Para clonarlo, arranca el equipo desde otro disco (por ejemplo, un USB de instalación) y hazlo desde allí.",
            src.display_name()
        ));
    }
    if src.busy() {
        return Err(tr!(
            "«{}» está en uso: tiene volúmenes montados o abiertos. Desmóntalos antes de clonarlo para que la copia sea fiable.",
            src.display_name()
        ));
    }
    if let Some(file) = &dst.image_file {
        if on_disk(Path::new(file), src, &read_mounts()) {
            return Err(t("El destino es una imagen guardada dentro del disco de origen. Elige otro destino.").into());
        }
    }
    if let Some(file) = &src.image_file {
        if on_disk(Path::new(file), dst, &read_mounts()) {
            return Err(t("El origen es una imagen guardada dentro del disco de destino. Elige otro destino.").into());
        }
    }
    if src.size > dst.size {
        return Err(tr!(
            "El disco de origen ({source}) es mayor que el de destino ({target}). Hace falta un disco de destino igual o más grande.",
            source = fmt_size(src.size),
            target = fmt_size(dst.size)
        ));
    }
    if src.sector != dst.sector {
        return Err(tr!(
            "Los dos discos usan sectores de distinto tamaño ({source} y {target} bytes), así que una copia exacta no funcionaría en el destino. Crea las particiones en el disco nuevo y copia los archivos.",
            source = src.sector,
            target = dst.sector
        ));
    }
    Ok(())
}

/// El disco admite que se sobrescriba entero.
fn check_writable_target(disk: &Disk) -> Result<(), String> {
    if disk.demo {
        return Err(t("Es un disco de demostración: no se puede escribir en él.").into());
    }
    if disk.read_only {
        return Err(tr!("«{}» es de solo lectura: no se puede escribir en él.", disk.display_name()));
    }
    if disk.system() {
        return Err(tr!(
            "«{}» contiene el sistema que está en marcha. No se puede sobrescribir; elige otro disco.",
            disk.display_name()
        ));
    }
    if disk.size == 0 {
        return Err(tr!("«{}» no tiene ningún medio o su tamaño es cero.", disk.display_name()));
    }
    Ok(())
}

/// Formatos que no son una copia directa de un disco y no deben volcarse tal cual.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Foreign {
    /// Archivo comprimido: hay que descomprimirlo antes.
    Compressed(&'static str),
    /// Disco de máquina virtual: hay que convertirlo antes.
    Virtual(&'static str),
}

/// Reconoce por los primeros bytes del archivo los formatos que no se pueden volcar.
fn foreign_kind(head: &[u8]) -> Option<Foreign> {
    use Foreign::{Compressed, Virtual};
    const KINDS: [(&[u8], Foreign); 12] = [
        // El tercer byte de gzip es el método de compresión, que siempre vale 8.
        (&[0x1f, 0x8b, 0x08], Compressed("gzip")),
        (&[0xfd, b'7', b'z', b'X', b'Z', 0x00], Compressed("xz")),
        (&[0x28, 0xb5, 0x2f, 0xfd], Compressed("zstd")),
        (b"BZh", Compressed("bzip2")),
        (b"PK\x03\x04", Compressed("zip")),
        (&[b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c], Compressed("7z")),
        (b"QFI\xfb", Virtual("qcow2")),
        (b"KDMV", Virtual("VMDK")),
        (b"# Disk DescriptorFile", Virtual("VMDK")),
        (b"<<< ", Virtual("VDI")),
        (b"vhdxfile", Virtual("VHDX")),
        (b"conectix", Virtual("VHD")),
    ];
    let (magic, kind) = KINDS.iter().find(|(magic, _)| head.starts_with(magic))?;
    // En bzip2, tras la marca va el tamaño de bloque: un dígito del 1 al 9.
    if *magic == b"BZh" && !head.get(3).is_some_and(|b| (b'1'..=b'9').contains(b)) {
        return None;
    }
    Some(*kind)
}

/// Carpeta que contiene `path` («.» si no lleva carpeta).
fn parent_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Ruta canónica del primer antecesor de `path` que existe.
fn anchor(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    loop {
        if let Ok(c) = std::fs::canonicalize(&p) {
            return c;
        }
        match p.parent() {
            Some(up) if !up.as_os_str().is_empty() => p = up.to_path_buf(),
            _ => return std::fs::canonicalize(".").unwrap_or_else(|_| PathBuf::from("/")),
        }
    }
}

/// `a` y `b` son el mismo archivo.
fn same_file(a: &Path, b: Option<&str>) -> bool {
    let Some(b) = b else { return false };
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

#[derive(Clone, Copy)]
struct Space {
    available: u64,
    read_only: bool,
}

/// Espacio disponible para el usuario en el sistema de archivos de `path`.
fn fs_space(path: &Path) -> Option<Space> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` es una cadena C válida y `st` un búfer del tamaño correcto que statvfs
    // rellena; solo se lee si la llamada devuelve 0.
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return None;
        }
        st
    };
    Some(Space { available: (st.f_bavail as u64).saturating_mul(st.f_frsize as u64), read_only: st.f_flag & libc::ST_RDONLY != 0 })
}

/// El usuario puede crear archivos en la carpeta.
fn writable(folder: &Path) -> bool {
    let Ok(c) = CString::new(folder.as_os_str().as_bytes()) else { return false };
    // SAFETY: access solo consulta permisos sobre una cadena C válida.
    unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// Entrada de la tabla de montajes.
#[derive(Clone, Debug, PartialEq)]
struct MountEntry {
    mountpoint: PathBuf,
    fstype: String,
    source: String,
}

fn read_mounts() -> Vec<MountEntry> {
    std::fs::read_to_string("/proc/self/mountinfo").map(|text| parse_mountinfo(&text)).unwrap_or_default()
}

/// Interpreta `/proc/self/mountinfo`:
/// `id padre mayor:menor raíz punto opciones [campos…] - tipo origen opciones`.
fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let Some(mountpoint) = left.split(' ').nth(4) else { continue };
        let mut tail = right.split(' ');
        let (Some(fstype), Some(source)) = (tail.next(), tail.next()) else { continue };
        out.push(MountEntry { mountpoint: PathBuf::from(std::ffi::OsString::from(unescape(mountpoint))), fstype: fstype.to_string(), source: unescape(source) });
    }
    out
}

/// Deshace los escapes octales de mountinfo («\040» es un espacio).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            let v = (b[i + 1] - b'0') as u32 * 64 + (b[i + 2] - b'0') as u32 * 8 + (b[i + 3] - b'0') as u32;
            out.push(v as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Montaje que contiene `path` (ruta canónica): el de punto de montaje más largo; a
/// igualdad, el más reciente, que es el que está encima.
fn mount_of<'a>(path: &Path, mounts: &'a [MountEntry]) -> Option<&'a MountEntry> {
    let mut best: Option<&MountEntry> = None;
    for m in mounts {
        if path.starts_with(&m.mountpoint) && best.is_none_or(|b| m.mountpoint.as_os_str().len() >= b.mountpoint.as_os_str().len()) {
            best = Some(m);
        }
    }
    best
}

/// `path` (exista ya o no) está guardado dentro de `disk`.
fn on_disk(path: &Path, disk: &Disk, mounts: &[MountEntry]) -> bool {
    let real = anchor(path);
    on_disk_with(&real, disk, mounts, &devices_holding(&real, mounts).disks)
}

/// Decide con dos fuentes: los discos físicos que el sistema dice que sostienen la ruta
/// (`held`, nombres como «sda») y los puntos de montaje del modelo.
fn on_disk_with(real: &Path, disk: &Disk, mounts: &[MountEntry], held: &[String]) -> bool {
    if !disk.name.is_empty() && held.iter().any(|n| n == &disk.name) {
        return true;
    }
    std::iter::once(&disk.vol).chain(disk.partitions.iter().map(|p| &p.vol)).any(|vol| mounted_from(real, vol, mounts))
}

/// Como `on_disk_with`, pero para una sola partición: `nodes` son los dispositivos
/// («sda2», «dm-0»…) por los que pasa la ruta, sin subir de la partición a su disco.
fn on_part_with(real: &Path, part: &Partition, mounts: &[MountEntry], nodes: &[String]) -> bool {
    (!part.name.is_empty() && nodes.iter().any(|n| n == &part.name)) || mounted_from(real, &part.vol, mounts)
}

/// El montaje que contiene `real` es uno de los puntos de montaje de `vol` o de sus
/// dispositivos dependientes.
fn mounted_from(real: &Path, vol: &Volume, mounts: &[MountEntry]) -> bool {
    let Some(mount) = mount_of(real, mounts) else { return false };
    let mut points = vol.mountpoints.iter().chain(vol.holders.iter().flat_map(|h| h.mountpoints.iter()));
    points.any(|point| point.starts_with('/') && Path::new(point) == mount.mountpoint)
}

/// Dispositivos de los que depende una ruta.
#[derive(Clone, Debug, Default, PartialEq)]
struct Held {
    /// Discos enteros: «sda», «nvme0n1», «loop3».
    disks: Vec<String>,
    /// Todos los dispositivos del camino tal cual aparecen (particiones, volúmenes
    /// cifrados, LVM, RAID, bucles), sin sustituir una partición por su disco.
    nodes: Vec<String>,
}

/// Dispositivos sobre los que está el sistema de archivos de `real` (ruta canónica),
/// atravesando particiones, cifrado, LVM, RAID e imágenes conectadas como bucle: una
/// imagen montada depende también del disco donde está guardado su archivo.
fn devices_holding(real: &Path, mounts: &[MountEntry]) -> Held {
    let mut out = Held::default();
    hold_path(real, mounts, 0, &mut out);
    for list in [&mut out.disks, &mut out.nodes] {
        list.sort();
        list.dedup();
    }
    out
}

fn hold_path(real: &Path, mounts: &[MountEntry], depth: u32, out: &mut Held) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(meta) = std::fs::metadata(real) else { return };
    if let Ok(dir) = std::fs::canonicalize(sys_block_dir(meta.dev())) {
        sys_walk(&dir, mounts, depth, out);
        return;
    }
    // Sistemas de archivos con número de dispositivo propio (btrfs, por ejemplo): se
    // parte del dispositivo de origen que figura en la tabla de montajes.
    let Some(m) = mount_of(real, mounts) else { return };
    if !m.source.starts_with('/') {
        return;
    }
    let dir = match std::fs::metadata(&m.source) {
        Ok(s) if s.file_type().is_block_device() => match std::fs::canonicalize(sys_block_dir(s.rdev())) {
            Ok(dir) => dir,
            Err(_) => return,
        },
        _ => return,
    };
    let mut dirs = Vec::new();
    if m.fstype == "btrfs" {
        // Un btrfs puede repartirse entre varios dispositivos: cuentan todos.
        dirs = btrfs_members(Path::new("/sys/fs/btrfs"), &dir);
    }
    if !dirs.contains(&dir) {
        dirs.push(dir);
    }
    for d in dirs {
        sys_walk(&d, mounts, depth, out);
    }
}

fn sys_block_dir(dev: u64) -> PathBuf {
    PathBuf::from(format!("/sys/dev/block/{}:{}", libc::major(dev), libc::minor(dev)))
}

/// Carpetas de /sys de todos los dispositivos del btrfs al que pertenece `member`.
/// `root` es «/sys/fs/btrfs», con una carpeta por sistema de archivos y, dentro,
/// «devices» con un enlace a cada dispositivo.
fn btrfs_members(root: &Path, member: &Path) -> Vec<PathBuf> {
    let Ok(all) = std::fs::read_dir(root) else { return Vec::new() };
    for fs in all.flatten() {
        let Ok(devices) = std::fs::read_dir(fs.path().join("devices")) else { continue };
        let dirs: Vec<PathBuf> = devices.flatten().filter_map(|d| std::fs::canonicalize(d.path()).ok()).collect();
        if dirs.iter().any(|d| d == member) {
            return dirs;
        }
    }
    Vec::new()
}

/// Archivo de respaldo de un dispositivo de bucle (o de una de sus particiones), a
/// partir de su carpeta de /sys.
fn loop_backing(dir: &Path) -> Option<PathBuf> {
    let dir = if dir.join("partition").exists() { dir.parent()? } else { dir };
    let text = std::fs::read(dir.join("loop/backing_file")).ok()?;
    let text = text.strip_suffix(b"\n").unwrap_or(&text);
    (!text.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(text)))
}

/// Sube desde la carpeta de /sys de un dispositivo hasta sus discos enteros.
fn sys_walk(dir: &Path, mounts: &[MountEntry], depth: u32, out: &mut Held) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Some(name) = dir.file_name() {
        out.nodes.push(name.to_string_lossy().into_owned());
    }
    // Una imagen conectada depende del disco que guarda su archivo.
    if let Some(real) = loop_backing(dir).and_then(|f| std::fs::canonicalize(f).ok()) {
        hold_path(&real, mounts, depth + 1, out);
    }
    // Una partición cuelga de la carpeta de su disco.
    let dir = if dir.join("partition").exists() { dir.parent().unwrap_or(dir) } else { dir };
    let mut any = false;
    if let Ok(slaves) = std::fs::read_dir(dir.join("slaves")) {
        for entry in slaves.flatten() {
            if let Ok(below) = std::fs::canonicalize(entry.path()) {
                any = true;
                sys_walk(&below, mounts, depth + 1, out);
            }
        }
    }
    if !any {
        if let Some(name) = dir.file_name() {
            out.disks.push(name.to_string_lossy().into_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Holder;
    use crate::runner::{find_program, open_with, Local, OpenMode, Runner};
    use crate::MIB;
    use std::fs;
    use std::sync::atomic::AtomicU32;

    /// Carpeta temporal propia de cada prueba; se borra al terminar.
    ///
    /// Por defecto cuelga de la carpeta temporal del sistema, que suele ser un sistema
    /// de archivos en memoria: admite el acceso directo (O_DIRECT) sin exigir que las
    /// lecturas y escrituras vayan alineadas, así que ahí no se ejercita la renuncia al
    /// acceso directo en la cola desalineada, ni las pruebas que dependen de un disco
    /// real. Para probar también eso, indica una carpeta de un disco (ext4, por ejemplo)
    /// con la variable de entorno DISKNOVA_TEST_DIR:
    ///
    /// `DISKNOVA_TEST_DIR=$HOME/.cache/disknova-pruebas cargo test`
    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Tmp {
            static N: AtomicU32 = AtomicU32::new(0);
            let base = std::env::var_os("DISKNOVA_TEST_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
            let dir = base.join(format!("disknova-img-{}-{}-{name}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir_all(&dir).unwrap();
            Tmp(dir)
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        /// Crea un archivo con `len` bytes pseudoaleatorios y devuelve su ruta y contenido.
        fn file(&self, name: &str, len: usize, seed: u64) -> (PathBuf, Vec<u8>) {
            let p = self.path(name);
            let d = data(len, seed);
            fs::write(&p, &d).unwrap();
            (p, d)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn data(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    fn stop() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn wait(handle: JoinHandle<()>, state: &Shared) -> ImgState {
        handle.join().unwrap();
        lock(state).clone()
    }

    fn rw(path: &Path) -> File {
        fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).unwrap()
    }

    /// El sistema de archivos de `dir` exige que el acceso directo vaya alineado (los
    /// de disco, sí; los de memoria, no). None si no admite el acceso directo.
    fn strict_direct(dir: &Tmp) -> Option<bool> {
        let p = dir.path("sonda-directa");
        fs::write(&p, vec![1u8; 8192]).unwrap();
        let f = open_with(p.to_str().unwrap(), OpenMode::READ_DIRECT).unwrap();
        let direct = Dev::new(f.try_clone().unwrap(), "x").direct.get();
        let mut buf = Aligned::new(4096, ALIGN);
        let strict = f.read_at(&mut buf.buf()[..100], 100).is_err();
        fs::remove_file(&p).unwrap();
        direct.then_some(strict)
    }

    fn disk(name: &str, size: u64) -> Disk {
        Disk { name: name.into(), path: format!("/dev/{name}"), size, ..Default::default() }
    }

    #[test]
    fn aligned_buffer_is_aligned() {
        for align in [512usize, 4096, 65536] {
            let mut b = Aligned::new(CHUNK, align);
            assert_eq!(b.buf().as_ptr() as usize % align, 0);
            assert_eq!(b.buf().len(), CHUNK);
        }
    }

    #[test]
    fn direct_io_stays_direct_until_an_unaligned_tail() {
        let t = Tmp::new("dev");
        let len = CHUNK + 1000;
        let (p, content) = t.file("f", len, 9);
        let Some(strict) = strict_direct(&t) else {
            eprintln!("la carpeta de pruebas no admite el acceso directo: prueba omitida");
            return;
        };
        let dev = Dev::new(open_with(p.to_str().unwrap(), OpenMode::READ_DIRECT).unwrap(), "el origen");
        assert!(dev.direct.get(), "el archivo debe abrirse sin caché");
        assert_eq!(dev.identity(), Dev::new(File::open(&p).unwrap(), "x").identity());
        assert_eq!((dev.device_size(), dev.device_sector()), (None, None));
        let mut buf = Aligned::new(CHUNK, ALIGN);
        // Bloque completo y alineado: lectura directa, sin renunciar a O_DIRECT.
        assert_eq!(dev.read_full(buf.buf(), 0).unwrap(), CHUNK);
        assert!(dev.direct.get());
        assert!(buf.buf()[..] == content[..CHUNK]);
        // Cola que no es múltiplo del bloque: se lee entera igualmente.
        assert_eq!(dev.read_full(&mut buf.buf()[..4096], CHUNK as u64).unwrap(), 1000);
        assert!(buf.buf()[..1000] == content[CHUNK..]);
        // Una lectura desalineada también sale bien. Donde el acceso directo exige
        // alineación (sistemas de archivos de disco) obliga a renunciar a él; donde no
        // (los de memoria), se conserva.
        assert_eq!(dev.read_full(&mut buf.buf()[..300], 777).unwrap(), 300);
        assert!(buf.buf()[..300] == content[777..1077]);
        assert_eq!(dev.direct.get(), !strict, "acceso directo tras una lectura desalineada");
        // Y a partir de ahí se sigue leyendo bien.
        assert_eq!(dev.read_full(buf.buf(), 4096).unwrap(), CHUNK + 1000 - 4096);
        assert!(buf.buf()[..CHUNK + 1000 - 4096] == content[4096..]);
        // Más allá del final no hay nada.
        assert_eq!(dev.read_full(&mut buf.buf()[..4096], 2 * CHUNK as u64).unwrap(), 0);

        // Escritura directa alineada, y una desalineada que obliga a seguir con caché.
        let out = t.path("out");
        fs::write(&out, b"").unwrap();
        let w = Dev::new(open_with(out.to_str().unwrap(), OpenMode::WRITE_DIRECT_EXCL).unwrap(), "el destino");
        assert!(w.direct.get());
        w.write_full(&buf.buf()[..8192], 0).unwrap();
        assert!(w.direct.get());
        let block: Vec<u8> = buf.buf()[..8192].to_vec();
        w.write_full(&buf.buf()[..100], 8192).unwrap();
        assert_eq!(w.direct.get(), !strict, "acceso directo tras la escritura desalineada");
        w.file.sync_all().unwrap();
        assert_eq!(fs::metadata(&out).unwrap().len(), 8292);
        let written = fs::read(&out).unwrap();
        assert!(written[..8192] == block[..] && written[8192..] == block[..100]);
    }

    #[test]
    fn create_image_copies_exactly() {
        let t = Tmp::new("create");
        for (i, len) in [1usize, 511, 4095, 4096, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK + 12345].into_iter().enumerate() {
            let (src, content) = t.file(&format!("src{i}"), len, i as u64 + 1);
            let dest = t.path(&format!("out{i}.img"));
            let state = ImgState::shared();
            let st = wait(create_image(File::open(&src).unwrap(), len as u64, dest.clone(), state.clone(), stop()), &state);
            assert!(st.done && st.error.is_none(), "{len}: {:?}", st.error);
            assert!(!st.cancelled);
            assert_eq!((st.bytes, st.total), (len as u64, len as u64));
            assert_eq!(st.progress(), 1.0);
            assert!(st.ok_message.unwrap().contains("Imagen creada"));
            assert!(fs::read(&dest).unwrap() == content, "contenido distinto con {len} bytes");
        }
    }

    #[test]
    fn create_image_takes_only_declared_size() {
        // El origen es más largo (una partición dentro de un disco, por ejemplo).
        let t = Tmp::new("prefix");
        let (src, content) = t.file("src", CHUNK + 9000, 7);
        let dest = t.path("out.img");
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 5000, dest.clone(), state.clone(), stop()), &state);
        assert!(st.error.is_none());
        assert!(fs::read(&dest).unwrap() == content[..5000]);
    }

    #[test]
    fn create_image_direct_source_with_odd_size() {
        let t = Tmp::new("direct");
        let len = CHUNK + 4096 + 777;
        let (src, content) = t.file("src", len, 3);
        let f = open_with(src.to_str().unwrap(), OpenMode::READ_DIRECT).unwrap();
        let dest = t.path("out.img");
        let state = ImgState::shared();
        let st = wait(create_image(f, len as u64, dest.clone(), state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert!(fs::read(&dest).unwrap() == content);
    }

    #[test]
    fn short_source_is_an_error_and_partial_image_is_removed() {
        let t = Tmp::new("short");
        let (src, _) = t.file("src", CHUNK + 100, 5);
        let dest = t.path("out.img");
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 2 * CHUNK as u64, dest.clone(), state.clone(), stop()), &state);
        assert!(st.done && !st.cancelled);
        let err = st.error.clone().unwrap();
        assert!(err.contains("antes de tiempo"), "{err}");
        assert!(st.ok_message.is_none());
        assert!(st.progress() < 1.0);
        assert!(!dest.exists(), "no debe quedar ninguna imagen");
        assert!(!t.path("out.img.parcial").exists(), "la imagen parcial debe borrarse");
    }

    #[test]
    fn empty_source_is_rejected() {
        let t = Tmp::new("empty");
        let (src, _) = t.file("src", 10, 5);
        let dest = t.path("out.img");
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 0, dest.clone(), state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("vacío"));
        assert!(!dest.exists());
    }

    #[test]
    fn create_image_refuses_special_destinations() {
        let t = Tmp::new("special");
        let (src, content) = t.file("src", 1000, 5);
        // Una carpeta como destino: error y la carpeta sigue ahí.
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 1000, t.0.clone(), state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("no es un archivo normal"));
        assert!(t.0.is_dir());
        // El propio origen como destino: error y el origen queda intacto.
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 1000, src.clone(), state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("el mismo que el origen"));
        assert!(fs::read(&src).unwrap() == content);
        // Carpeta inexistente.
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 1000, t.path("no/existe/out.img"), state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("no existe"));
    }

    #[test]
    fn cancel_before_start_removes_image() {
        let t = Tmp::new("cancel0");
        let (src, _) = t.file("src", CHUNK, 5);
        let dest = t.path("out.img");
        let state = ImgState::shared();
        let flag = stop();
        flag.store(true, Ordering::Relaxed);
        let st = wait(create_image(File::open(&src).unwrap(), CHUNK as u64, dest.clone(), state.clone(), flag), &state);
        assert!(st.done && st.cancelled);
        assert_eq!(st.error.as_deref(), Some(CANCEL_CREATE));
        assert!(st.ok_message.is_none());
        assert!(!dest.exists() && !t.path("out.img.parcial").exists());
    }

    #[test]
    fn cancel_is_honoured_on_the_next_block() {
        let t = Tmp::new("cancel1");
        let (src, _) = t.file("src", 3 * CHUNK, 5);
        let dest = t.path("out.img");
        let state = ImgState::shared();
        lock(&state).total = 3 * CHUNK as u64;
        let mut ctx = Ctx::new(state.clone(), stop());
        ctx.cancel_at = Some((Phase::Copying, CHUNK as u64));
        let res = run_create(&mut ctx, File::open(&src).unwrap(), 3 * CHUNK as u64, &dest);
        assert!(matches!(res, Err(Fail::Cancelled)));
        assert_eq!(lock(&state).bytes, CHUNK as u64, "debe parar justo tras el bloque en curso");
        assert_eq!(ctx.cancel_msg, CANCEL_CREATE);
        assert!(!dest.exists() && !t.path("out.img.parcial").exists());

        // Al restaurar, lo ya escrito se queda y el trabajo termina como cancelado.
        let (image, content) = t.file("image", 3 * CHUNK, 6);
        let target = t.path("target");
        let state = ImgState::shared();
        lock(&state).total = 3 * CHUNK as u64;
        let mut ctx = Ctx::new(state.clone(), stop());
        ctx.cancel_at = Some((Phase::Copying, 2 * CHUNK as u64));
        let res = run_restore(&mut ctx, &image, rw(&target), 4 * CHUNK as u64, 512, true);
        assert!(matches!(res, Err(Fail::Cancelled)));
        assert!(fs::read(&target).unwrap() == content[..2 * CHUNK]);
        finish(&state, res, ctx.cancel_msg);
        let st = lock(&state).clone();
        assert!(st.done && st.cancelled && st.error.as_deref() == Some(CANCEL_RESTORE_PARTIAL));
    }

    #[test]
    fn restore_pads_last_sector_and_verifies() {
        let t = Tmp::new("restore");
        for (i, (len, sector)) in [(1000usize, 512u64), (CHUNK + 513, 512), (CHUNK + 513, 4096), (2 * CHUNK, 4096), (700, 4096)].into_iter().enumerate() {
            let (image, content) = t.file(&format!("image{i}"), len, 11 + i as u64);
            let target = t.path(&format!("target{i}"));
            // El destino empieza lleno de 0xFF para comprobar el relleno con ceros.
            let dst_size = 3 * CHUNK;
            fs::write(&target, vec![0xFFu8; dst_size]).unwrap();
            let state = ImgState::shared();
            let st = wait(restore_image(image, rw(&target), dst_size as u64, sector, true, state.clone(), stop()), &state);
            assert!(st.done && st.error.is_none(), "{len}/{sector}: {:?}", st.error);
            assert_eq!(st.phase, Phase::Verifying);
            assert!(st.verify);
            assert_eq!(st.progress(), 1.0);
            assert!(st.ok_message.unwrap().contains("verificada"));
            let out = fs::read(&target).unwrap();
            assert_eq!(out.len(), dst_size);
            let padded = round_up(len as u64, sector) as usize;
            assert!(out[..len] == content[..]);
            assert!(out[len..padded].iter().all(|b| *b == 0), "el resto del último sector va a ceros");
            assert!(out[padded..].iter().all(|b| *b == 0xFF), "no se toca nada más allá");
        }
    }

    #[test]
    fn restore_with_direct_exclusive_target() {
        let t = Tmp::new("restore-direct");
        let len = CHUNK + 1234;
        let (image, content) = t.file("image", len, 21);
        let target = t.path("target");
        fs::write(&target, vec![0u8; 2 * CHUNK]).unwrap();
        let dst = open_with(target.to_str().unwrap(), OpenMode::WRITE_DIRECT_EXCL).unwrap();
        let state = ImgState::shared();
        let st = wait(restore_image(image, dst, 2 * CHUNK as u64, 512, true, state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert!(fs::read(&target).unwrap()[..len] == content[..]);
    }

    #[test]
    fn restore_without_verify_ends_in_sync_phase() {
        let t = Tmp::new("restore-nv");
        let (image, content) = t.file("image", 5000, 21);
        let target = t.path("target");
        let state = ImgState::shared();
        let st = wait(restore_image(image, rw(&target), MIB, 512, false, state.clone(), stop()), &state);
        assert!(st.error.is_none());
        assert_eq!(st.phase, Phase::Syncing);
        assert!(!st.verify);
        assert!(!st.ok_message.unwrap().contains("verificada"));
        assert!(fs::read(&target).unwrap()[..5000] == content[..]);
    }

    #[test]
    fn restore_rejects_bad_inputs() {
        let t = Tmp::new("restore-bad");
        let (image, _) = t.file("image", 10_000, 1);
        let run = |image: PathBuf, dst_size: u64, sector: u64| {
            let target = t.path("target");
            let state = ImgState::shared();
            let st = wait(restore_image(image, rw(&target), dst_size, sector, true, state.clone(), stop()), &state);
            assert!(st.done);
            (st.error.unwrap(), fs::metadata(&target).unwrap().len())
        };
        // Imagen mayor que el destino: no se escribe nada.
        let (err, written) = run(image.clone(), 8192, 512);
        assert!(err.contains("solo caben"), "{err}");
        assert_eq!(written, 0);
        // Cabe en bytes, pero no al completar el último sector.
        let (err, written) = run(image.clone(), 10_000, 4096);
        assert!(err.contains("último sector"), "{err}");
        assert_eq!(written, 0);
        // Sector imposible.
        let (err, _) = run(image.clone(), MIB, 1000);
        assert!(err.contains("sector no admitido"), "{err}");
        let (err, _) = run(image.clone(), MIB, 0);
        assert!(err.contains("sector no admitido"), "{err}");
        // Imagen que no existe, vacía o que no es un archivo.
        let (err, _) = run(t.path("nada.img"), MIB, 512);
        assert!(err.contains("No se encuentra"), "{err}");
        let (empty, _) = t.file("empty", 0, 1);
        let (err, _) = run(empty, MIB, 512);
        assert!(err.contains("vacía"), "{err}");
        let (err, _) = run(t.0.clone(), MIB, 512);
        assert!(err.contains("es una carpeta, no un archivo de imagen"), "{err}");
        // La imagen y el destino son el mismo archivo.
        let state = ImgState::shared();
        let st = wait(restore_image(image.clone(), rw(&image), MIB, 512, true, state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("son el mismo"));
    }

    #[test]
    fn verification_detects_a_target_that_does_not_keep_the_data() {
        // Un destino abierto en modo «añadir» ignora la posición de escritura: los datos
        // acaban al final y lo que se relee al principio no coincide. Es lo que haría un
        // disco defectuoso que acepta las escrituras pero no las conserva.
        let t = Tmp::new("verify");
        let len = CHUNK + 5000;
        let (image, _) = t.file("image", len, 31);
        let (target, _) = t.file("target", len, 32);
        let dst = fs::OpenOptions::new().read(true).append(true).open(&target).unwrap();
        let state = ImgState::shared();
        let st = wait(restore_image(image.clone(), dst, 4 * CHUNK as u64, 512, true, state.clone(), stop()), &state);
        let err = st.error.expect("la verificación debe fallar");
        assert!(err.contains("verificación ha fallado"), "{err}");
        assert!(!st.cancelled && st.ok_message.is_none());
        assert_eq!(st.phase, Phase::Verifying);

        // Sin verificación, el mismo fallo pasaría inadvertido: por eso existe.
        let dst = fs::OpenOptions::new().read(true).append(true).open(&target).unwrap();
        let state = ImgState::shared();
        let st = wait(restore_image(image, dst, 4 * CHUNK as u64, 512, false, state.clone(), stop()), &state);
        assert!(st.error.is_none());
    }

    #[test]
    fn compare_reports_the_exact_offset() {
        let t = Tmp::new("compare");
        let len = CHUNK + 9000;
        let (a, mut content) = t.file("a", len, 41);
        let at = CHUNK + 1027;
        content[at] ^= 0x40;
        let b = t.path("b");
        fs::write(&b, &content).unwrap();
        let state = ImgState::shared();
        lock(&state).total = len as u64;
        let mut ctx = Ctx::new(state.clone(), stop());
        let (da, db) = (Dev::new(File::open(&a).unwrap(), "el origen"), Dev::new(File::open(&b).unwrap(), "el destino"));
        match compare(&mut ctx, &da, &db, len as u64, 512) {
            Err(Fail::Error(msg)) => assert!(msg.contains(&format!("byte {at} (sector {})", at / 512)), "{msg}"),
            other => panic!("se esperaba un error de verificación: {other:?}"),
        }
        // Iguales en el tramo comparado → sin error, y el avance llega al total.
        assert!(compare(&mut ctx, &da, &db, CHUNK as u64, 512).is_ok());
        // Destino más corto que lo que hay que verificar.
        match compare(&mut ctx, &da, &db, len as u64 + 10, 512) {
            Err(Fail::Error(msg)) => assert!(msg.contains("antes de tiempo"), "{msg}"),
            other => panic!("se esperaba lectura incompleta: {other:?}"),
        }
    }

    #[test]
    fn clone_copies_and_verifies() {
        let t = Tmp::new("clone");
        let len = 2 * CHUNK + 512 * 3;
        let (src, content) = t.file("src", len, 51);
        let target = t.path("dst");
        fs::write(&target, vec![0xAAu8; len + 4096]).unwrap();
        let s = open_with(src.to_str().unwrap(), OpenMode::READ_DIRECT).unwrap();
        let d = open_with(target.to_str().unwrap(), OpenMode::WRITE_DIRECT_EXCL).unwrap();
        let state = ImgState::shared();
        let st = wait(clone_disk(s, len as u64, d, len as u64 + 4096, 512, true, state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert!(st.ok_message.unwrap().contains("clonado y verificado"));
        let out = fs::read(&target).unwrap();
        assert!(out[..len] == content[..]);
        assert!(out[len..].iter().all(|b| *b == 0xAA));
    }

    #[test]
    fn clone_rejects_bad_inputs() {
        let t = Tmp::new("clone-bad");
        let (src, content) = t.file("src", 8192, 51);
        let target = t.path("dst");
        // Destino más pequeño.
        let state = ImgState::shared();
        let st = wait(clone_disk(File::open(&src).unwrap(), 8192, rw(&target), 4096, 512, true, state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("solo caben"));
        assert_eq!(fs::metadata(&target).unwrap().len(), 0);
        // Mismo archivo como origen y destino.
        let state = ImgState::shared();
        let st = wait(clone_disk(File::open(&src).unwrap(), 8192, rw(&src), 8192, 512, true, state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("son el mismo"));
        assert!(fs::read(&src).unwrap() == content);
        // Origen más corto de lo declarado.
        let state = ImgState::shared();
        let st = wait(clone_disk(File::open(&src).unwrap(), 10_000, rw(&target), MIB, 512, true, state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("antes de tiempo"));
        // Origen vacío.
        let state = ImgState::shared();
        let st = wait(clone_disk(File::open(&src).unwrap(), 0, rw(&target), MIB, 512, true, state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("vacío"));
    }

    #[test]
    fn a_panic_in_the_job_still_finishes_the_state() {
        let state = ImgState::shared();
        let handle = spawn_job(state.clone(), stop(), 100, false, "cancelado", |_| -> Result<String, Fail> { panic!("fallo provocado por la prueba") });
        let st = wait(handle, &state);
        assert!(st.done && !st.cancelled);
        assert!(st.error.unwrap().contains("error interno"));
        // Un candado envenenado tampoco bloquea a nadie.
        let poisoned = ImgState::shared();
        let p2 = poisoned.clone();
        let _ = std::thread::spawn(move || {
            let _guard = p2.lock().unwrap();
            panic!("candado envenenado por la prueba");
        })
        .join();
        assert!(poisoned.is_poisoned());
        finish(&poisoned, Ok("bien".into()), "");
        assert!(lock(&poisoned).done);
    }

    #[test]
    fn progress_never_goes_back() {
        let mut st = ImgState { total: 100, verify: true, ..Default::default() };
        let mut seen = Vec::new();
        for b in [0, 30, 100] {
            st.bytes = b;
            seen.push(st.progress());
        }
        st.phase = Phase::Syncing;
        seen.push(st.progress());
        st.phase = Phase::Verifying;
        for b in [0, 50, 100] {
            st.bytes = b;
            seen.push(st.progress());
        }
        st.done = true;
        seen.push(st.progress());
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
        assert_eq!(seen[0], 0.0);
        assert_eq!(*seen.last().unwrap(), 1.0);
        // Sin verificación la copia ocupa toda la barra.
        let st = ImgState { total: 100, bytes: 50, ..Default::default() };
        assert_eq!(st.progress(), 0.5);
        // Un trabajo fallido no aparece como completo.
        let st = ImgState { total: 100, bytes: 40, done: true, error: Some("x".into()), ..Default::default() };
        assert!(st.progress() < 0.5);
        assert_eq!(ImgState::default().progress(), 0.0);

        // Dentro de una fase, un valor menor no hace retroceder la cuenta.
        let state = ImgState::shared();
        lock(&state).total = 1000;
        let mut ctx = Ctx::new(state.clone(), stop());
        ctx.tick(600);
        ctx.tick(200);
        assert_eq!(lock(&state).bytes, 600);
        ctx.tick(5000);
        assert_eq!(lock(&state).bytes, 1000);
    }

    #[test]
    fn progress_is_monotonic_during_a_real_job() {
        let t = Tmp::new("mono");
        let len = 6 * CHUNK + 100;
        let (image, _) = t.file("image", len, 61);
        let target = t.path("target");
        let state = ImgState::shared();
        let handle = restore_image(image, rw(&target), 8 * CHUNK as u64, 512, true, state.clone(), stop());
        let mut last = 0.0f32;
        loop {
            let st = lock(&state).clone();
            let p = st.progress();
            assert!(p >= last, "el avance ha retrocedido de {last} a {p}");
            assert!(st.bytes <= st.total);
            last = p;
            if st.done {
                break;
            }
            std::thread::yield_now();
        }
        handle.join().unwrap();
        assert_eq!(last, 1.0);
    }

    #[test]
    fn speed_is_a_moving_average() {
        let mut m = Meter::new();
        let t0 = m.samples[0].0;
        let s = |n: u64| t0 + Duration::from_millis(n);
        // 10 MiB/s durante 4 s…
        for i in 1..=8u64 {
            let v = m.sample(s(i * 500), i * 5 * MIB);
            assert!((v - 10.0).abs() < 0.01, "{v}");
        }
        // …y luego 2 s parado: la media de la ventana baja; la media total diría 6,7.
        let v = m.sample(s(6000), 40 * MIB);
        assert!(v < 5.0, "{v}");
        let v = m.sample(s(9000), 40 * MIB);
        assert!(v < 0.01, "{v}");
        assert!(m.samples.len() <= 8, "las muestras antiguas se descartan");
    }

    #[test]
    fn eta() {
        let st = ImgState { total: 110 * MIB, bytes: 10 * MIB, mbs: 50.0, ..Default::default() };
        assert_eq!(st.eta_secs(), Some(2));
        assert_eq!(ImgState { mbs: 0.0, ..st.clone() }.eta_secs(), None);
        assert_eq!(ImgState { done: true, ..st.clone() }.eta_secs(), None);
        assert_eq!(ImgState { phase: Phase::Syncing, ..st }.eta_secs(), None);
        assert_eq!(Phase::Syncing.label(), "Sincronizando");
    }

    #[test]
    fn error_messages_use_linux_codes() {
        let e = |code| io::Error::from_raw_os_error(code);
        assert!(io_text(&e(libc::EIO), "el disco de origen", false, 0).contains("Error de lectura en el disco de origen"));
        assert!(io_text(&e(libc::ENOSPC), "el archivo de imagen", true, 0).contains("No queda espacio"));
        assert!(io_text(&e(libc::ENODEV), "el disco de destino", true, 0).starts_with("El disco de destino se ha desconectado"));
        assert!(io_text(&e(libc::EACCES), "el disco de destino", true, 0).contains("No hay permiso para escribir"));
        assert!(io_text(&e(libc::EFBIG), "el archivo de imagen", true, 0).contains("FAT32"));
        assert!(short_read("el archivo de imagen", MIB, 2 * MIB).starts_with("El archivo de imagen se ha acabado"));
    }

    #[test]
    fn mountinfo_parsing() {
        let text = "\
29 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
35 29 0:31 / /tmp rw,nosuid shared:5 - tmpfs tmpfs rw
96 29 8:17 / /media/ana/Mis\\040fotos rw shared:60 - vfat /dev/sdb1 rw,uid=1000
97 29 0:50 /@home /home rw - btrfs /dev/mapper/datos rw
linea rota sin separador
98 29 8:33 / /media/ana/Mis rw - exfat /dev/sdc1 rw
";
        let m = parse_mountinfo(text);
        assert_eq!(m.len(), 5);
        assert_eq!(m[2].mountpoint, PathBuf::from("/media/ana/Mis fotos"));
        assert_eq!((m[2].fstype.as_str(), m[2].source.as_str()), ("vfat", "/dev/sdb1"));
        let at = |p: &str| mount_of(Path::new(p), &m).map(|e| e.source.clone()).unwrap();
        assert_eq!(at("/tmp/x/y"), "tmpfs");
        assert_eq!(at("/home/ana/a.img"), "/dev/mapper/datos");
        assert_eq!(at("/media/ana/Mis fotos/a.img"), "/dev/sdb1");
        // «/media/ana/Mis» no es prefijo de «/media/ana/Mis fotos» por componentes.
        assert_eq!(at("/media/ana/Mis/a.img"), "/dev/sdc1");
        assert_eq!(at("/media/ana"), "/dev/nvme0n1p2");
        assert_eq!(unescape("a\\134b\\011c\\04"), "a\\b\tc\\04");
    }

    #[test]
    fn detects_files_inside_the_disk() {
        let mounts = parse_mountinfo(
            "29 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n96 29 8:17 / /media/usb rw - vfat /dev/sdb1 rw\n97 29 253:0 / /datos rw - ext4 /dev/mapper/cifrado rw\n",
        );
        let mut usb = disk("sdb", 8 * crate::GIB);
        usb.partitions.push(Partition { vol: Volume { mountpoints: vec!["/media/usb".into()], ..Default::default() }, ..Default::default() });
        assert!(on_disk_with(Path::new("/media/usb/copia.img"), &usb, &mounts, &[]));
        assert!(!on_disk_with(Path::new("/home/ana/copia.img"), &usb, &mounts, &[]));
        // Volumen cifrado abierto: el montaje está en el dispositivo dependiente.
        let mut luks = disk("sdc", 8 * crate::GIB);
        luks.partitions.push(Partition {
            vol: Volume { holders: vec![Holder { mountpoints: vec!["/datos".into()], ..Default::default() }], ..Default::default() },
            ..Default::default()
        });
        assert!(on_disk_with(Path::new("/datos/a/b.img"), &luks, &mounts, &[]));
        assert!(!on_disk_with(Path::new("/media/usb/b.img"), &luks, &mounts, &[]));
        // Disco sin tabla formateado entero.
        let mut whole = disk("sdd", crate::GIB);
        whole.vol.mountpoints = vec!["/".into()];
        assert!(on_disk_with(Path::new("/home/ana/copia.img"), &whole, &mounts, &[]));
        assert!(!on_disk_with(Path::new("/media/usb/copia.img"), &whole, &mounts, &[]));
        // Lo que diga el sistema sobre el disco físico manda aunque el modelo no lo sepa.
        let bare = disk("nvme0n1", crate::GIB);
        assert!(on_disk_with(Path::new("/home/x"), &bare, &mounts, &["nvme0n1".to_string()]));
        assert!(!on_disk_with(Path::new("/home/x"), &bare, &mounts, &["nvme1n1".to_string()]));
        // El intercambio activo no es una ruta.
        let mut swap = disk("sde", crate::GIB);
        swap.vol.mountpoints = vec!["[SWAP]".into()];
        assert!(!on_disk_with(Path::new("/home/x"), &swap, &mounts, &[]));
    }

    #[test]
    fn real_paths_resolve_to_real_disks() {
        // Solo lectura de /sys y /proc: no debe fallar ni inventar nombres.
        let mounts = read_mounts();
        assert!(!mounts.is_empty());
        for p in ["/", "/home", "/tmp", "/boot"] {
            for name in devices_holding(&anchor(Path::new(p)), &mounts).disks {
                assert!(Path::new("/sys/block").join(&name).exists(), "{p}: «{name}» no es un disco");
            }
        }
        assert_eq!(anchor(Path::new("/no/existe/de/verdad")), PathBuf::from("/"));
    }

    #[test]
    fn check_create_rules() {
        let t = Tmp::new("check-create");
        let dest = t.path("copia.img");
        let small = disk("zzz9", MIB);
        assert_eq!(check_create(&small, &dest), Ok(()));
        // Sobrescribir un archivo existente está permitido.
        fs::write(&dest, b"x").unwrap();
        assert_eq!(check_create(&small, &dest), Ok(()));

        let demo = Disk { demo: true, ..small.clone() };
        assert!(check_create(&demo, &dest).unwrap_err().contains("demostración"));
        assert!(check_create(&disk("zzz9", 0), &dest).unwrap_err().contains("vacío"));
        assert!(check_create(&small, &t.path("no/hay/copia.img")).unwrap_err().contains("no existe"));
        assert!(check_create(&small, &t.0).unwrap_err().contains("es una carpeta"));
        assert!(check_create(&small, &dest.join("dentro.img")).unwrap_err().contains("no es una carpeta"));
        assert!(check_create(&small, Path::new("/")).unwrap_err().contains("nombre de archivo"));
        assert!(check_create(&small, Path::new("/dev/null")).unwrap_err().contains("no es un archivo normal"));
        assert!(check_create(&small, Path::new("/proc/copia.img")).is_err());

        // Sin espacio suficiente.
        let huge = disk("zzz9", 1 << 60);
        let err = check_create(&huge, &dest).unwrap_err();
        assert!(err.contains("No hay espacio suficiente") && err.contains("libres"), "{err}");
        // Una partición pequeña de ese mismo disco sí cabe.
        assert_eq!(check_create_size(&huge, MIB, &dest), Ok(()));

        // Destino dentro del propio disco de origen.
        let mounts = read_mounts();
        let here = mount_of(&anchor(&t.0), &mounts).unwrap().mountpoint.to_string_lossy().into_owned();
        let mut own = small.clone();
        own.partitions.push(Partition { vol: Volume { mountpoints: vec![here], ..Default::default() }, ..Default::default() });
        assert!(check_create(&own, &dest).unwrap_err().contains("mismo disco"));

        // El archivo que respalda al propio disco (imagen conectada).
        let attached = Disk { image_file: Some(dest.to_string_lossy().into_owned()), ..small.clone() };
        assert!(check_create(&attached, &dest).unwrap_err().contains("conectada como este disco"));
        assert_eq!(check_create(&attached, &t.path("otra.img")), Ok(()));

        // Carpeta sin permiso de escritura (si las pruebas no corren como root).
        let locked = t.path("cerrada");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
        if fs::write(locked.join("prueba"), b"x").is_err() {
            assert!(check_create(&small, &locked.join("copia.img")).unwrap_err().contains("No tienes permiso"));
        }
        fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }

    #[test]
    fn check_restore_rules() {
        let t = Tmp::new("check-restore");
        let (image, _) = t.file("sistema.img", 10_000, 1);
        let target = disk("zzz9", MIB);
        assert_eq!(check_restore(&image, &target), Ok(10_000));
        assert_eq!(check_restore(&image, &disk("zzz9", 10_240)), Ok(10_000));

        let err = check_restore(&image, &disk("zzz9", 9_728)).unwrap_err();
        assert!(err.contains("Hace falta un disco más grande"), "{err}");
        // Cabe en bytes pero no en sectores de 4096.
        let tight = Disk { sector: 4096, ..disk("zzz9", 10_000) };
        assert!(check_restore(&image, &tight).is_err());

        assert!(check_restore(&image, &Disk { demo: true, ..target.clone() }).unwrap_err().contains("demostración"));
        assert!(check_restore(&image, &Disk { read_only: true, ..target.clone() }).unwrap_err().contains("solo lectura"));
        let mut system = target.clone();
        system.partitions.push(Partition { vol: Volume { mountpoints: vec!["/boot/efi".into()], ..Default::default() }, ..Default::default() });
        assert!(check_restore(&image, &system).unwrap_err().contains("sistema que está en marcha"));
        assert!(check_restore(&image, &disk("zzz9", 0)).unwrap_err().contains("tamaño es cero"));

        assert!(check_restore(&t.path("nada.img"), &target).unwrap_err().contains("No se encuentra"));
        assert!(check_restore(&t.0, &target).unwrap_err().contains("es una carpeta"));
        assert!(check_restore(Path::new("/dev/null"), &target).unwrap_err().contains("no es un archivo de imagen"));
        let (empty, _) = t.file("vacia.img", 0, 1);
        assert!(check_restore(&empty, &target).unwrap_err().contains("vacía"));

        for (name, magic, kind) in [("a.gz", &[0x1f, 0x8b, 8, 0][..], "gzip"), ("a.xz", &[0xfd, b'7', b'z', b'X', b'Z', 0][..], "xz"), ("a.zst", &[0x28, 0xb5, 0x2f, 0xfd][..], "zstd"), ("a.zip", b"PK\x03\x04"[..].as_ref(), "zip")] {
            let p = t.path(name);
            let mut content = magic.to_vec();
            content.extend_from_slice(&[0u8; 600]);
            fs::write(&p, content).unwrap();
            let err = check_restore(&p, &target).unwrap_err();
            assert!(err.contains("comprimida") && err.contains(kind), "{err}");
        }
        // Un sector de arranque normal no se confunde con un archivo comprimido.
        assert_eq!(foreign_kind(&[0xEB, 0x63, 0x90, 0x00]), None);
        assert_eq!(foreign_kind(&[]), None);

        // Imagen guardada en el disco de destino.
        let mounts = read_mounts();
        let here = mount_of(&anchor(&t.0), &mounts).unwrap().mountpoint.to_string_lossy().into_owned();
        let mut own = target.clone();
        own.vol.mountpoints = vec![here];
        // (Si las pruebas corren en el disco del sistema, salta antes la protección del sistema.)
        let err = check_restore(&image, &own).unwrap_err();
        assert!(err.contains("mismo disco") || err.contains("sistema que está en marcha"), "{err}");
        assert!(on_disk(&image, &own, &mounts));
        // Imagen que es el respaldo del propio disco de bucle.
        let attached = Disk { image_file: Some(image.to_string_lossy().into_owned()), ..target };
        assert!(check_restore(&image, &attached).unwrap_err().contains("conectada como este disco"));
    }

    #[test]
    fn check_clone_rules() {
        let a = disk("zzz8", 4 * MIB);
        let b = disk("zzz9", 8 * MIB);
        assert_eq!(check_clone(&a, &b), Ok(()));
        assert_eq!(check_clone(&a, &disk("zzz9", 4 * MIB)), Ok(()));
        assert!(check_clone(&b, &a).unwrap_err().contains("es mayor que el de destino"));
        assert!(check_clone(&a, &a).unwrap_err().contains("mismo disco"));
        assert!(check_clone(&Disk { demo: true, ..a.clone() }, &b).unwrap_err().contains("demostración"));
        assert!(check_clone(&a, &Disk { demo: true, ..b.clone() }).unwrap_err().contains("demostración"));
        assert!(check_clone(&a, &Disk { read_only: true, ..b.clone() }).unwrap_err().contains("solo lectura"));
        assert!(check_clone(&a, &Disk { sector: 4096, ..b.clone() }).unwrap_err().contains("sectores de distinto tamaño"));
        assert!(check_clone(&disk("zzz8", 0), &b).unwrap_err().contains("vacío"));
        let mut system = b.clone();
        system.vol.mountpoints = vec!["/".into()];
        assert!(check_clone(&a, &system).unwrap_err().contains("sistema que está en marcha"));
        // Clonar DESDE el disco del sistema en marcha tampoco: la copia no sería fiable.
        let err = check_clone(&system, &disk("zzz7", 8 * MIB)).unwrap_err();
        assert!(err.contains("sistema que está en marcha") && err.contains("arranca el equipo desde otro disco"), "{err}");
        // Ni desde un disco con volúmenes montados o abiertos (cifrado, LVM).
        let mut mounted = a.clone();
        mounted.partitions.push(Partition { vol: Volume { mountpoints: vec!["/media/ana/datos".into()], ..Default::default() }, ..Default::default() });
        assert!(check_clone(&mounted, &b).unwrap_err().contains("Desmóntalos antes de clonarlo"));
        let mut open = a.clone();
        open.partitions.push(Partition { vol: Volume { holders: vec![Holder::default()], ..Default::default() }, ..Default::default() });
        assert!(check_clone(&open, &b).unwrap_err().contains("está en uso"));
        let mut swap = a.clone();
        swap.vol.mountpoints = vec!["[SWAP]".into()];
        assert!(check_clone(&swap, &b).is_err());
        // Un destino montado (que no sea del sistema) no es asunto de esta comprobación:
        // se desmonta antes de escribir y la apertura exclusiva lo confirma.
        let mut busy_target = b.clone();
        busy_target.vol.mountpoints = vec!["/media/ana/usb".into()];
        assert_eq!(check_clone(&a, &busy_target), Ok(()));

        // La misma imagen conectada dos veces: son dos dispositivos, pero un solo archivo.
        let t = Tmp::new("check-clone");
        let (image, _) = t.file("disco.img", 4096, 1);
        let alias = t.path("alias.img");
        std::os::unix::fs::symlink(&image, &alias).unwrap();
        let l1 = Disk { image_file: Some(image.to_string_lossy().into_owned()), ..disk("loop90", 4 * MIB) };
        let l2 = Disk { image_file: Some(alias.to_string_lossy().into_owned()), ..disk("loop91", 4 * MIB) };
        assert!(check_clone(&l1, &Disk { name: "loop92".into(), path: "/dev/loop92".into(), ..l1.clone() }).unwrap_err().contains("misma imagen"));
        assert!(check_clone(&l1, &l2).unwrap_err().contains("misma imagen"));
        let (other, _) = t.file("otro.img", 4096, 2);
        let l3 = Disk { image_file: Some(other.to_string_lossy().into_owned()), ..disk("loop93", 4 * MIB) };
        assert_eq!(check_clone(&l1, &l3), Ok(()));
    }

    // ───────────── La imagen anterior sobrevive a un trabajo fallido ─────────────

    #[test]
    fn existing_image_survives_a_failed_or_cancelled_copy() {
        let t = Tmp::new("keep");
        let (src, content) = t.file("src", 3 * CHUNK, 5);
        let dest = t.path("copia.img");
        let partial = t.path("copia.img.parcial");
        fs::write(&dest, b"copia buena anterior").unwrap();

        // Origen más corto de lo declarado: error, y la copia anterior sigue ahí.
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 5 * CHUNK as u64, dest.clone(), state.clone(), stop()), &state);
        let err = st.error.unwrap();
        assert!(err.contains("antes de tiempo") && err.ends_with(CANCEL_CREATE_KEPT), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"copia buena anterior");
        assert!(!partial.exists(), "el provisional debe borrarse");

        // Cancelación a media copia: lo mismo, y el mensaje lo dice.
        let state = ImgState::shared();
        lock(&state).total = 3 * CHUNK as u64;
        let mut ctx = Ctx::new(state.clone(), stop());
        ctx.cancel_at = Some((Phase::Copying, CHUNK as u64));
        let res = run_create(&mut ctx, File::open(&src).unwrap(), 3 * CHUNK as u64, &dest);
        assert!(matches!(res, Err(Fail::Cancelled)));
        assert_eq!(ctx.cancel_msg, CANCEL_CREATE_KEPT);
        assert_eq!(fs::read(&dest).unwrap(), b"copia buena anterior");
        assert!(!partial.exists());

        // Cancelación ya pedida antes de empezar, por la interfaz pública.
        let state = ImgState::shared();
        let flag = stop();
        flag.store(true, Ordering::Relaxed);
        let st = wait(create_image(File::open(&src).unwrap(), 3 * CHUNK as u64, dest.clone(), state.clone(), flag), &state);
        assert!(st.cancelled);
        assert_eq!(st.error.as_deref(), Some(CANCEL_CREATE_KEPT));
        assert_eq!(fs::read(&dest).unwrap(), b"copia buena anterior");

        // Solo cuando la nueva está completa sustituye a la anterior.
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 3 * CHUNK as u64, dest.clone(), state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert!(fs::read(&dest).unwrap() == content);
        assert!(!partial.exists());
    }

    #[test]
    fn symlink_destination_is_followed_and_never_emptied() {
        let t = Tmp::new("link");
        let (src, content) = t.file("src", 1000, 5);
        let real = t.path("precioso.dat");
        let link = t.path("enlace.img");
        fs::write(&real, b"datos valiosos").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // Fallo: ni se vacía el archivo apuntado ni desaparece el enlace.
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 5000, link.clone(), state.clone(), stop()), &state);
        assert!(st.error.is_some());
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&real).unwrap(), b"datos valiosos");
        assert!(!t.path("precioso.dat.parcial").exists() && !t.path("enlace.img.parcial").exists());

        // Éxito: la imagen queda en el archivo apuntado y el enlace sigue siendo un enlace.
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 1000, link.clone(), state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(fs::read(&real).unwrap() == content);

        // Enlace roto: se sustituye por la imagen, sin crear nada en otro sitio.
        let broken = t.path("roto.img");
        std::os::unix::fs::symlink(t.path("no-existe"), &broken).unwrap();
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 1000, broken.clone(), state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert!(fs::symlink_metadata(&broken).unwrap().is_file());
        assert!(fs::read(&broken).unwrap() == content);
        assert!(!t.path("no-existe").exists());
    }

    #[test]
    fn stale_partial_is_reclaimed_and_a_live_one_is_respected() {
        let t = Tmp::new("partial");
        let (src, content) = t.file("src", 5000, 5);
        let dest = t.path("copia.img");
        let partial = partial_path(&dest);
        assert_eq!(partial, t.path("copia.img.parcial"));

        // Resto de un trabajo interrumpido: no estorba.
        fs::write(&partial, b"restos").unwrap();
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 5000, dest.clone(), state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert!(fs::read(&dest).unwrap() == content && !partial.exists());

        // Otra copia en marcha hacia el mismo archivo (tiene bloqueado el provisional).
        fs::write(&partial, b"en marcha").unwrap();
        let busy = File::open(&partial).unwrap();
        assert!(try_lock(&busy));
        fs::write(&dest, b"anterior").unwrap();
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 5000, dest.clone(), state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("otra copia en marcha"));
        assert_eq!(fs::read(&partial).unwrap(), b"en marcha");
        assert_eq!(fs::read(&dest).unwrap(), b"anterior");
        drop(busy);

        // Algo que no es un archivo con ese nombre: error claro y no se toca.
        fs::remove_file(&partial).unwrap();
        fs::create_dir(&partial).unwrap();
        let state = ImgState::shared();
        let st = wait(create_image(File::open(&src).unwrap(), 5000, dest.clone(), state.clone(), stop()), &state);
        assert!(st.error.unwrap().contains("archivo provisional"));
        assert!(partial.is_dir());
    }

    // ───────────── El avance mide datos escritos de verdad ─────────────

    #[test]
    fn cached_destination_is_flushed_while_copying() {
        let t = Tmp::new("flush");
        let total = 2 * FLUSH_EVERY + CHUNK as u64 + 5;
        let src = t.path("src");
        File::create(&src).unwrap().set_len(total).unwrap();
        let run = |dst: File| {
            let state = ImgState::shared();
            lock(&state).total = total;
            let mut ctx = Ctx::new(state, stop());
            let d = Dev::new(dst, "el destino");
            copy(&mut ctx, &Dev::new(File::open(&src).unwrap(), "el origen"), &d, total, 1).unwrap();
            (ctx.flushes, d.direct.get())
        };
        // Destino con caché: se fuerza la escritura cada FLUSH_EVERY bytes.
        let cached = t.path("cached");
        assert_eq!(run(rw(&cached)), (2, false));
        assert_eq!(fs::metadata(&cached).unwrap().len(), total);
        // Destino sin caché: no hace falta, salvo que la cola desalineada obligue a
        // dejar el acceso directo justo al final.
        let direct = t.path("direct");
        fs::write(&direct, b"").unwrap();
        let f = open_with(direct.to_str().unwrap(), OpenMode::WRITE_DIRECT_EXCL).unwrap();
        if Dev::new(f.try_clone().unwrap(), "x").direct.get() {
            assert_eq!(run(f).0, 0);
        }
        // Crear una imagen pasa por ese camino.
        let state = ImgState::shared();
        lock(&state).total = total;
        let mut ctx = Ctx::new(state, stop());
        run_create(&mut ctx, File::open(&src).unwrap(), total, &t.path("out.img")).unwrap();
        assert_eq!(ctx.flushes, 2);
        // Una copia que cabe en un tramo no añade sincronizaciones.
        let state = ImgState::shared();
        let mut ctx = Ctx::new(state, stop());
        run_create(&mut ctx, File::open(&src).unwrap(), FLUSH_EVERY, &t.path("small.img")).unwrap();
        assert_eq!(ctx.flushes, 0);
    }

    // ───────────── Mensajes de cancelación según el momento ─────────────

    #[test]
    fn cancel_message_tells_what_state_the_target_is_in() {
        let t = Tmp::new("cancel-msg");
        let (image, content) = t.file("image", 3 * CHUNK + 700, 6);
        let total = content.len() as u64;

        // Antes de escribir nada: el destino no se ha tocado.
        let target = t.path("t0");
        let flag = stop();
        flag.store(true, Ordering::Relaxed);
        let state = ImgState::shared();
        let st = wait(restore_image(image.clone(), rw(&target), 8 * CHUNK as u64, 512, true, state.clone(), flag.clone()), &state);
        assert!(st.done && st.cancelled);
        assert_eq!(st.error.as_deref(), Some(CANCEL_UNTOUCHED));
        assert_eq!(fs::metadata(&target).unwrap().len(), 0);
        let state = ImgState::shared();
        let st = wait(clone_disk(File::open(&image).unwrap(), total, rw(&target), 8 * CHUNK as u64, 512, true, state.clone(), flag), &state);
        assert_eq!(st.error.as_deref(), Some(CANCEL_UNTOUCHED));
        assert_eq!(fs::metadata(&target).unwrap().len(), 0);

        // A media copia: el destino queda a medias.
        let target = t.path("t1");
        let mut ctx = Ctx::new(ImgState::shared(), stop());
        ctx.cancel_at = Some((Phase::Copying, CHUNK as u64));
        assert!(matches!(run_restore(&mut ctx, &image, rw(&target), 8 * CHUNK as u64, 512, true), Err(Fail::Cancelled)));
        assert_eq!(ctx.cancel_msg, CANCEL_RESTORE_PARTIAL);
        let mut ctx = Ctx::new(ImgState::shared(), stop());
        ctx.cancel_at = Some((Phase::Copying, CHUNK as u64));
        assert!(matches!(run_clone(&mut ctx, File::open(&image).unwrap(), total, rw(&target), 8 * CHUNK as u64, 512, true), Err(Fail::Cancelled)));
        assert_eq!(ctx.cancel_msg, CANCEL_CLONE_PARTIAL);

        // Durante la verificación: la copia está completa, solo falta comprobarla.
        for at in [CHUNK as u64, total] {
            let target = t.path("t2");
            let _ = fs::remove_file(&target);
            let state = ImgState::shared();
            let mut ctx = Ctx::new(state.clone(), stop());
            // Cancelar justo al acabar la copia equivale a hacerlo al empezar a verificar.
            ctx.cancel_at = Some(if at == total { (Phase::Copying, total) } else { (Phase::Verifying, at) });
            let res = run_restore(&mut ctx, &image, rw(&target), 8 * CHUNK as u64, 512, true);
            if at == total {
                // La cancelación llega con la copia hecha pero sin sincronizar todavía.
                assert!(matches!(res, Err(Fail::Cancelled)));
                assert_eq!(ctx.cancel_msg, CANCEL_RESTORE_PARTIAL);
                continue;
            }
            assert!(matches!(res, Err(Fail::Cancelled)));
            assert_eq!(ctx.cancel_msg, CANCEL_VERIFY);
            assert_eq!(lock(&state).phase, Phase::Verifying);
            assert!(fs::read(&target).unwrap()[..content.len()] == content[..], "la copia está entera");
            finish(&state, res, ctx.cancel_msg);
            let st = lock(&state).clone();
            assert!(st.done && st.cancelled);
            assert!(st.error.unwrap().contains("se ha escrito completa"));
        }
        let target = t.path("t3");
        let mut ctx = Ctx::new(ImgState::shared(), stop());
        ctx.cancel_at = Some((Phase::Verifying, CHUNK as u64));
        assert!(matches!(run_clone(&mut ctx, File::open(&image).unwrap(), total, rw(&target), 8 * CHUNK as u64, 512, true), Err(Fail::Cancelled)));
        assert_eq!(ctx.cancel_msg, CANCEL_VERIFY);
        assert!(fs::read(&target).unwrap()[..content.len()] == content[..]);
    }

    // ───────────── Imágenes que no son archivos normales o no son copias directas ─────────────

    #[test]
    fn a_named_pipe_as_image_does_not_hang_the_job() {
        let t = Tmp::new("fifo");
        let pipe = t.path("imagen.img");
        let c = CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: mkfifo con una cadena C válida, dentro de la carpeta de la prueba.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let target = t.path("target");
        let state = ImgState::shared();
        let _job = restore_image(pipe.clone(), rw(&target), MIB, 512, false, state.clone(), stop());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !lock(&state).done {
            assert!(Instant::now() < deadline, "el trabajo se ha quedado esperando a la tubería");
            std::thread::sleep(Duration::from_millis(5));
        }
        let st = lock(&state).clone();
        assert!(!st.running());
        assert!(st.error.unwrap().contains("no es un archivo de imagen"));
        assert_eq!(fs::metadata(&target).unwrap().len(), 0);
        assert!(check_restore(&pipe, &disk("zzz9", MIB)).unwrap_err().contains("no es un archivo de imagen"));
    }

    #[test]
    fn virtual_machine_disks_and_compressed_files_are_recognised() {
        use Foreign::{Compressed, Virtual};
        assert_eq!(foreign_kind(b"QFI\xfb\0\0\0\x03"), Some(Virtual("qcow2")));
        assert_eq!(foreign_kind(b"KDMV\x01\0\0\0"), Some(Virtual("VMDK")));
        assert_eq!(foreign_kind(b"# Disk DescriptorFile\nversion=1"), Some(Virtual("VMDK")));
        assert_eq!(foreign_kind(b"<<< imagen de disco >>>\n"), Some(Virtual("VDI")));
        assert_eq!(foreign_kind(b"vhdxfile\0\0"), Some(Virtual("VHDX")));
        assert_eq!(foreign_kind(b"conectix\0\0\0\x02"), Some(Virtual("VHD")));
        assert_eq!(foreign_kind(&[0x1f, 0x8b, 0x08, 0x00]), Some(Compressed("gzip")));
        assert_eq!(foreign_kind(b"BZh91AY&SY"), Some(Compressed("bzip2")));
        // Datos crudos que solo se parecen: no se rechazan.
        assert_eq!(foreign_kind(&[0x1f, 0x8b, 0xc0, 0x8e]), None);
        assert_eq!(foreign_kind(&[0x1f, 0x8b]), None);
        assert_eq!(foreign_kind(b"BZh"), None);
        assert_eq!(foreign_kind(b"BZhola"), None);
        assert_eq!(foreign_kind(b"# Disk"), None);

        let t = Tmp::new("foreign");
        let target = disk("zzz9", MIB);
        for (name, magic, kind) in [("a.qcow2", &b"QFI\xfb"[..], "qcow2"), ("a.vmdk", &b"KDMV"[..], "VMDK"), ("b.vmdk", &b"# Disk DescriptorFile"[..], "VMDK"), ("a.vhdx", &b"vhdxfile"[..], "VHDX")] {
            let p = t.path(name);
            let mut content = magic.to_vec();
            content.extend_from_slice(&[0u8; 70_000]);
            fs::write(&p, content).unwrap();
            let err = check_restore(&p, &target).unwrap_err();
            assert!(err.contains("máquina virtual") && err.contains(kind) && !err.contains("comprimida"), "{err}");
            // El trabajo tampoco lo vuelca aunque no se haya llamado a la comprobación.
            let out = t.path("destino");
            fs::write(&out, vec![0xEEu8; 4096]).unwrap();
            let state = ImgState::shared();
            let st = wait(restore_image(p, rw(&out), MIB, 512, false, state.clone(), stop()), &state);
            assert!(st.error.unwrap().contains("máquina virtual"));
            assert!(fs::read(&out).unwrap().iter().all(|b| *b == 0xEE), "el destino no se toca");
        }
        // Una imagen cruda que empieza por 1f 8b pero no es gzip se acepta.
        let raw = t.path("cruda.img");
        fs::write(&raw, [&[0x1f, 0x8b, 0xc0, 0x8e][..], &[7u8; 2000][..]].concat()).unwrap();
        assert_eq!(check_restore(&raw, &target), Ok(2004));
        // Una imagen más corta que la cabecera que se inspecciona.
        let tiny = t.path("mini.img");
        fs::write(&tiny, b"abc").unwrap();
        assert_eq!(check_restore(&tiny, &target), Ok(3));
    }

    // ───────────── Estado sin trabajo ─────────────

    #[test]
    fn a_fresh_state_is_not_running() {
        assert!(!lock(&ImgState::shared()).running());
        assert!(!ImgState::default().running());
        let state = ImgState::shared();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let handle = spawn_job(state.clone(), stop(), 10, false, CANCEL_CREATE, move |_| {
            let _ = rx.recv();
            Ok("hecho".into())
        });
        assert!(lock(&state).running(), "en marcha desde que se lanza");
        tx.send(()).unwrap();
        let st = wait(handle, &state);
        assert!(st.started && st.done && !st.running());
    }

    // ───────────── Destino de la imagen de una partición ─────────────

    #[test]
    fn partition_image_may_live_elsewhere_on_the_same_disk() {
        let mounts = parse_mountinfo("29 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n30 29 259:1 / /boot/efi rw - vfat /dev/nvme0n1p1 rw\n31 29 253:0 / /datos rw - ext4 /dev/mapper/cifrado rw\n");
        let part = |name: &str, mount: &str| Partition {
            name: name.into(),
            size: MIB,
            vol: Volume { mountpoints: if mount.is_empty() { vec![] } else { vec![mount.into()] }, ..Default::default() },
            ..Default::default()
        };
        let home = Path::new("/home/ana/efi.img");
        let nodes = ["nvme0n1p2".to_string()];
        // La partición EFI se puede guardar en la carpeta personal, que está en otra.
        assert!(!on_part_with(home, &part("nvme0n1p1", "/boot/efi"), &mounts, &nodes));
        // Pero no dentro de sí misma, se sepa por el dispositivo o por el montaje.
        assert!(on_part_with(home, &part("nvme0n1p2", ""), &mounts, &nodes));
        assert!(on_part_with(home, &part("", "/"), &mounts, &[]));
        assert!(on_part_with(Path::new("/boot/efi/copia.img"), &part("nvme0n1p1", "/boot/efi"), &mounts, &[]));
        // Volumen cifrado abierto sobre la partición: cuenta el dispositivo de debajo.
        let mut luks = part("nvme0n1p3", "");
        luks.vol.holders.push(Holder { mountpoints: vec!["/datos".into()], ..Default::default() });
        assert!(on_part_with(Path::new("/datos/a.img"), &luks, &mounts, &[]));
        assert!(on_part_with(Path::new("/datos/a.img"), &part("nvme0n1p3", ""), &mounts, &["dm-0".to_string(), "nvme0n1p3".to_string()]));
        assert!(!on_part_with(home, &luks, &mounts, &nodes));

        // Con la carpeta de pruebas de verdad.
        let t = Tmp::new("check-part");
        let dest = t.path("efi.img");
        let real_mounts = read_mounts();
        let here = mount_of(&anchor(&t.0), &real_mounts).unwrap().mountpoint.to_string_lossy().into_owned();
        let held = devices_holding(&anchor(&t.0), &real_mounts);
        let name = held.disks.first().cloned().unwrap_or_else(|| "zzz9".into());
        let mut own = disk(&name, 64 * MIB);
        own.partitions.push(part("zzz9p1", "/punto/que/no/existe"));
        own.partitions.push(part(held.nodes.first().map(String::as_str).unwrap_or("zzz9p2"), &here));
        // La otra partición del disco sí puede guardarse aquí…
        assert_eq!(check_create_part(&own, &own.partitions[0], &dest), Ok(()));
        // …la que contiene la carpeta no…
        assert!(check_create_part(&own, &own.partitions[1], &dest).unwrap_err().contains("dentro de la partición"));
        // …y el disco entero tampoco.
        assert!(check_create(&own, &dest).unwrap_err().contains("mismo disco"));
        assert!(check_create_size(&own, MIB, &dest).unwrap_err().contains("mismo disco"));
        if let Some(node) = held.nodes.first() {
            // Aunque el modelo no conozca el montaje, el sistema dice dónde está la carpeta.
            let bare = Disk { partitions: vec![part(node, ""), part("zzz9p7", "")], ..disk(&name, 64 * MIB) };
            assert!(check_create_part(&bare, &bare.partitions[0], &dest).unwrap_err().contains("dentro de la partición"));
            assert_eq!(check_create_part(&bare, &bare.partitions[1], &dest), Ok(()));
            assert!(check_create(&bare, &dest).unwrap_err().contains("mismo disco"));
        }
        // El resto de reglas son las mismas.
        assert!(check_create_part(&Disk { demo: true, ..own.clone() }, &own.partitions[0], &dest).unwrap_err().contains("demostración"));
        assert!(check_create_part(&own, &part("zzz9p3", ""), &t.path("no/hay/efi.img")).unwrap_err().contains("no existe"));
        assert!(check_create_part(&own, &Partition::default(), &dest).unwrap_err().contains("vacío"));
    }

    #[test]
    fn replacing_an_image_needs_room_for_both() {
        // La imagen anterior se conserva hasta el final: su espacio no cuenta como libre.
        let t = Tmp::new("room");
        let dest = t.path("copia.img");
        let free = fs_space(&t.0).unwrap().available;
        let big = disk("zzz9", free.saturating_mul(2).saturating_add(4 * MIB));
        let err = check_create(&big, &dest).unwrap_err();
        assert!(err.contains("No hay espacio suficiente") && !err.contains("bórrala antes"), "{err}");
        fs::write(&dest, vec![1u8; 16 * MIB as usize]).unwrap();
        // Aquí la imagen nueva tiene que caber solo si se cuenta el sitio de la anterior.
        // Otras pruebas llenan y vacían la misma carpeta temporal a la vez, así que el
        // espacio libre puede cambiar entre la medida y la comprobación: se repite hasta
        // que una medida aguante.
        let mut last = String::new();
        let hinted = (0..50).any(|_| {
            let free = fs_space(&t.0).unwrap().available;
            last = check_create(&disk("zzz9", free.saturating_add(8 * MIB)), &dest).err().unwrap_or_default();
            last.contains("No hay espacio suficiente") && last.contains("bórrala antes")
        });
        assert!(hinted, "{last}");
        // El enlace a una imagen se comprueba donde apunta.
        let link = t.path("enlace.img");
        std::os::unix::fs::symlink(&dest, &link).unwrap();
        let attached = Disk { image_file: Some(dest.to_string_lossy().into_owned()), ..disk("zzz9", MIB) };
        assert!(check_create(&attached, &link).unwrap_err().contains("conectada como este disco"));
    }

    // ───────────── De qué dispositivos depende una ruta ─────────────

    /// Árbol que imita /sys/devices: discos, particiones, dependencias y bucles.
    fn fake_sys(t: &Tmp, backing: &str) -> PathBuf {
        let root = t.path("sys");
        for d in ["sdz/sdz3", "sdy/sdy1", "dm-7/slaves", "loop77/loop", "loop77/loop77p1", "loop78", "btrfs/aaaa/devices", "btrfs/bbbb/devices"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        for p in ["sdz/sdz3/partition", "sdy/sdy1/partition", "loop77/loop77p1/partition"] {
            fs::write(root.join(p), "1\n").unwrap();
        }
        fs::write(root.join("loop77/loop/backing_file"), format!("{backing}\n")).unwrap();
        let link = |to: &str, at: &str| std::os::unix::fs::symlink(root.join(to), root.join(at)).unwrap();
        link("sdz/sdz3", "dm-7/slaves/sdz3");
        link("sdz/sdz3", "btrfs/aaaa/devices/sdz3");
        link("sdy/sdy1", "btrfs/aaaa/devices/sdy1");
        link("loop78", "btrfs/bbbb/devices/loop78");
        fs::canonicalize(root).unwrap()
    }

    #[test]
    fn walks_through_partitions_mappings_and_loop_images() {
        let t = Tmp::new("sysfs");
        // El archivo de respaldo del bucle ficticio es un archivo real del sistema.
        let backing = "/etc/hostname";
        let root = fake_sys(&t, backing);
        let mounts = read_mounts();
        let walk = |dir: &str| {
            let mut h = Held::default();
            sys_walk(&root.join(dir), &mounts, 0, &mut h);
            h.disks.sort();
            h.nodes.sort();
            h
        };
        // Partición → su disco; el nombre de la partición queda en el camino.
        assert_eq!(walk("sdz/sdz3"), Held { disks: vec!["sdz".into()], nodes: vec!["sdz3".into()] });
        // Volumen cifrado o LVM → partición de debajo → disco.
        assert_eq!(walk("dm-7"), Held { disks: vec!["sdz".into()], nodes: vec!["dm-7".into(), "sdz3".into()] });
        // Bucle sin archivo de respaldo.
        assert_eq!(walk("loop78"), Held { disks: vec!["loop78".into()], nodes: vec!["loop78".into()] });

        // Imagen conectada: además del bucle, cuenta todo lo que sostiene su archivo.
        assert_eq!(loop_backing(&root.join("loop77")), Some(PathBuf::from(backing)));
        assert_eq!(loop_backing(&root.join("loop77/loop77p1")), Some(PathBuf::from(backing)));
        assert_eq!(loop_backing(&root.join("sdz/sdz3")), None);
        let below = devices_holding(&fs::canonicalize(backing).unwrap_or_else(|_| PathBuf::from("/")), &mounts);
        for dir in ["loop77", "loop77/loop77p1"] {
            let h = walk(dir);
            assert!(h.disks.contains(&"loop77".to_string()), "{h:?}");
            for d in &below.disks {
                assert!(h.disks.contains(d), "{dir}: falta «{d}», el disco donde está guardada la imagen: {h:?}");
            }
            for n in &below.nodes {
                assert!(h.nodes.contains(n), "{dir}: falta «{n}»: {h:?}");
            }
        }
        assert!(walk("loop77/loop77p1").nodes.contains(&"loop77p1".to_string()));
        // Un archivo de respaldo que ya no existe no rompe nada.
        fs::write(root.join("loop77/loop/backing_file"), "/no/existe/imagen.img (deleted)\n").unwrap();
        assert_eq!(walk("loop77").disks, vec!["loop77".to_string()]);

        // btrfs repartido entre varios dispositivos: salen todos sus miembros.
        let mut members = btrfs_members(&root.join("btrfs"), &root.join("sdy/sdy1"));
        members.sort();
        assert_eq!(members, vec![root.join("sdy/sdy1"), root.join("sdz/sdz3")]);
        assert_eq!(btrfs_members(&root.join("btrfs"), &root.join("loop78")), vec![root.join("loop78")]);
        assert!(btrfs_members(&root.join("btrfs"), &root.join("dm-7")).is_empty());
        assert!(btrfs_members(&root.join("no-existe"), &root.join("dm-7")).is_empty());
    }

    #[test]
    fn mounted_loop_images_depend_on_the_disk_that_stores_them() {
        // Con las imágenes que haya montadas en este equipo (solo lectura de /sys y /proc).
        let mounts = read_mounts();
        let mut checked = 0;
        for m in mounts.iter().filter(|m| m.source.starts_with("/dev/loop")).take(3) {
            let Ok(meta) = fs::metadata(&m.source) else { continue };
            let Ok(dir) = fs::canonicalize(sys_block_dir(meta.rdev())) else { continue };
            let Some(file) = loop_backing(&dir).and_then(|f| fs::canonicalize(f).ok()) else { continue };
            let Ok(real) = fs::canonicalize(&m.mountpoint) else { continue };
            let held = devices_holding(&real, &mounts);
            let below = devices_holding(&file, &mounts);
            assert!(held.disks.iter().any(|d| d.starts_with("loop")), "{held:?}");
            for d in &below.disks {
                assert!(held.disks.contains(d), "{}: falta «{d}» en {held:?}", m.mountpoint.display());
            }
            checked += 1;
        }
        if checked == 0 {
            eprintln!("no hay imágenes montadas: prueba sin casos reales");
        }
    }

    #[test]
    fn storage_of_a_plain_file_is_the_file_itself() {
        let t = Tmp::new("storage");
        let (a, _) = t.file("a", 100, 1);
        let (b, _) = t.file("b", 100, 1);
        let da = Dev::new(File::open(&a).unwrap(), "a");
        let m = fs::metadata(&a).unwrap();
        assert_eq!(da.storage(), Some((m.dev(), m.ino())));
        assert_ne!(da.storage(), Dev::new(File::open(&b).unwrap(), "b").storage());
        assert_eq!(Dev::new(File::open(&t.0).unwrap(), "carpeta").storage(), None);
    }

    /// Ida y vuelta con las herramientas reales del sistema sobre archivos de imagen:
    /// tabla GPT hecha con sfdisk y sistema de archivos ext4 dentro de la partición.
    #[test]
    fn round_trip_with_system_tools() {
        if ["sfdisk", "mkfs.ext4", "e2fsck"].iter().any(|p| find_program(p).is_none()) {
            eprintln!("faltan sfdisk/mkfs.ext4/e2fsck: prueba omitida");
            return;
        }
        let t = Tmp::new("tools");
        let run = |program: &str, args: &[&str], stdin: Option<&str>| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            Local.run(program, &args, stdin, &mut |_| {}).unwrap()
        };
        // Disco de origen: 48 MiB con una partición de 16 MiB en el MiB 1.
        let src = t.path("origen.img");
        let src_s = src.to_str().unwrap();
        File::create(&src).unwrap().set_len(48 * MIB).unwrap();
        let out = run("sfdisk", &["--no-reread", "--no-tell-kernel", src_s], Some("label: gpt\nstart=2048, size=32768, type=L, name=datos\n"));
        assert!(out.ok(), "{}", out.message());
        // Sistema de archivos creado aparte y colocado en el hueco de la partición.
        let part = t.path("particion.img");
        File::create(&part).unwrap().set_len(16 * MIB).unwrap();
        let out = run("mkfs.ext4", &["-F", "-q", "-L", "datos", part.to_str().unwrap()], None);
        assert!(out.ok(), "{}", out.message());
        let fs_bytes = fs::read(&part).unwrap();
        rw(&src).write_all_at(&fs_bytes, MIB).unwrap();

        // 1) Imagen del disco entero, leyendo sin caché como hará la aplicación.
        let image = t.path("copia.img");
        let state = ImgState::shared();
        let f = Local.open(src_s, OpenMode::READ_DIRECT).unwrap();
        let st = wait(create_image(f, 48 * MIB, image.clone(), state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert!(fs::read(&image).unwrap() == fs::read(&src).unwrap());

        // 2) Imagen de solo la partición (1 MiB de desplazamiento no aplica: el Runner
        //    abriría el nodo de la partición; aquí se usa el archivo aparte).
        let part_image = t.path("particion-copia.img");
        let state = ImgState::shared();
        let f = Local.open(part.to_str().unwrap(), OpenMode::READ_DIRECT).unwrap();
        let st = wait(create_image(f, 16 * MIB, part_image.clone(), state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        let out = run("e2fsck", &["-f", "-n", part_image.to_str().unwrap()], None);
        assert_eq!(out.code, 0, "{}", out.message());

        // 3) Restaurar la imagen en un «disco» mayor, con verificación.
        let target = t.path("destino.img");
        let target_s = target.to_str().unwrap();
        File::create(&target).unwrap().set_len(64 * MIB).unwrap();
        let state = ImgState::shared();
        let d = Local.open(target_s, OpenMode::WRITE_DIRECT_EXCL).unwrap();
        let st = wait(restore_image(image.clone(), d, 64 * MIB, 512, true, state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert_eq!(fs::metadata(&target).unwrap().len(), 64 * MIB);
        let json = run("sfdisk", &["--json", target_s], None);
        let v: serde_json::Value = serde_json::from_str(&json.stdout).unwrap_or_else(|e| panic!("{e}: {}", json.message()));
        let p = &v["partitiontable"]["partitions"][0];
        assert_eq!(v["partitiontable"]["label"], "gpt");
        assert_eq!((p["start"].as_u64(), p["size"].as_u64()), (Some(2048), Some(32768)));
        assert_eq!(p["name"], "datos");
        // El sistema de archivos restaurado está íntegro.
        let restored = fs::read(&target).unwrap();
        let back = t.path("vuelta.img");
        fs::write(&back, &restored[MIB as usize..17 * MIB as usize]).unwrap();
        let out = run("e2fsck", &["-f", "-n", back.to_str().unwrap()], None);
        assert_eq!(out.code, 0, "{}", out.message());

        // 4) Clonar el origen en otro «disco» del mismo tamaño y comparar.
        let twin = t.path("gemelo.img");
        File::create(&twin).unwrap().set_len(48 * MIB).unwrap();
        let state = ImgState::shared();
        let s = Local.open(src_s, OpenMode::READ_DIRECT).unwrap();
        let d = Local.open(twin.to_str().unwrap(), OpenMode::WRITE_DIRECT_EXCL).unwrap();
        let st = wait(clone_disk(s, 48 * MIB, d, 48 * MIB, 512, true, state.clone(), stop()), &state);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert!(fs::read(&twin).unwrap() == fs::read(&src).unwrap());
        let out = run("sfdisk", &["--verify", twin.to_str().unwrap()], None);
        assert!(out.ok(), "{}", out.message());
    }
}
