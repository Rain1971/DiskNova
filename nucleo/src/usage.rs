//! Análisis del uso del espacio: recorre una carpeta o un volumen montado y calcula qué
//! ocupa sitio. Produce un árbol de carpetas con sus tamaños, la lista de los archivos
//! más grandes y un resumen por tipo de archivo. Incluye también el reparto en cuadros
//! (`squarify`) con el que la interfaz dibuja el mapa.
//!
//! Criterios del recorrido:
//! - No sale del sistema de archivos de la carpeta analizada: lo que haya montado dentro
//!   (otros discos, `/proc`, carpetas de red, archivos enlazados desde otro sitio…) no
//!   se recorre ni se suma, y se cuenta en `ScanResult::other_fs`. Se decide por el
//!   identificador de montaje que da el núcleo; en sistemas antiguos que no lo ofrecen
//!   se usa la tabla de montajes y el número de dispositivo.
//! - Los puntos de montaje conocidos se descartan sin llegar a consultarlos, para que
//!   una carpeta de red que no responde no deje el análisis esperando.
//! - Los subvolúmenes anidados (volúmenes independientes dentro del mismo disco, como
//!   las instantáneas) tampoco se recorren: se cuentan en `ScanResult::nested_volumes`.
//! - No sigue enlaces simbólicos.
//! - El tamaño es el espacio realmente asignado en disco (los archivos dispersos o
//!   comprimidos cuentan por lo que ocupan); el tamaño aparente se guarda aparte.
//! - Un archivo con varios enlaces duros se cuenta una sola vez.
//! - Solo cuentan como archivos los archivos normales; los enlaces simbólicos, las
//!   tuberías, los sockets y los dispositivos se ignoran.
//! - Las carpetas se abren paso a paso cuando hace falta, así que la longitud total de
//!   una ruta no limita la profundidad del árbol.
//! - Lo que desaparece mientras se recorre no cuenta como error de lectura.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::{t, tkey, tr};

/// Cuántos archivos se guardan en la lista de los más grandes.
pub const TOP_FILES: usize = 1000;

/// Nombre con el que se agrupan en `ScanResult::exts` los archivos sin extensión.
pub const NO_EXTENSION: &str = "(sin extensión)";

/// Una carpeta del árbol analizado. El árbol es plano: los nodos viven en
/// `ScanResult::nodes`, la raíz es el índice 0 y un hijo siempre tiene un índice mayor
/// que su padre.
#[derive(Clone, Debug, PartialEq)]
pub struct DirNode {
    /// Nombre de la carpeta tal cual está en disco (puede no ser UTF-8). En la raíz es
    /// la ruta completa que se pidió analizar.
    pub name: OsString,
    /// Índice de la carpeta que la contiene (0 en la raíz).
    pub parent: u32,
    /// Espacio asignado en disco, en bytes: todo su contenido más lo que ocupa la
    /// propia carpeta.
    pub size: u64,
    /// Tamaño aparente (suma de las longitudes de los archivos), en bytes.
    pub apparent: u64,
    /// Archivos que contiene, contando los de las subcarpetas.
    pub files: u64,
    /// Subcarpetas que contiene, a cualquier profundidad.
    pub dirs: u64,
    /// Archivos que están directamente en esta carpeta.
    pub own_files: u64,
    /// Espacio asignado a los archivos que están directamente en esta carpeta. Un
    /// contenido con varios enlaces duros solo se suma en la primera carpeta en la que
    /// se encuentra.
    pub own_size: u64,
    /// Fecha de modificación más reciente (segundos desde 1970, UTC) de la carpeta o
    /// de cualquier cosa que contenga.
    pub modified: i64,
    /// Subcarpetas, ordenadas de mayor a menor tamaño.
    pub children: Vec<u32>,
}

impl DirNode {
    /// Nombre para mostrar (los bytes que no son UTF-8 se sustituyen).
    pub fn display_name(&self) -> String {
        self.name.to_string_lossy().into_owned()
    }
}

/// Uno de los archivos más grandes encontrados.
#[derive(Clone, Debug, PartialEq)]
pub struct BigFile {
    /// Espacio asignado en disco, en bytes.
    pub size: u64,
    /// Tamaño aparente (longitud del archivo), en bytes.
    pub apparent: u64,
    /// Índice de la carpeta que lo contiene.
    pub dir: u32,
    /// Nombre tal cual está en disco (puede no ser UTF-8).
    pub name: OsString,
    /// Fecha de modificación (segundos desde 1970, UTC).
    pub modified: i64,
}

impl BigFile {
    /// Nombre para mostrar (los bytes que no son UTF-8 se sustituyen).
    pub fn display_name(&self) -> String {
        self.name.to_string_lossy().into_owned()
    }
}

/// Un archivo de la lista de una carpeta (`ScanResult::list_files`).
#[derive(Clone, Debug, PartialEq)]
pub struct DirFile {
    /// Nombre tal cual está en disco (puede no ser UTF-8). La ruta real es
    /// `path_of(idx).join(&name)`.
    pub name: OsString,
    /// Espacio asignado en disco, en bytes.
    pub size: u64,
    /// Tamaño aparente (longitud del archivo), en bytes.
    pub apparent: u64,
    /// Fecha de modificación (segundos desde 1970, UTC).
    pub modified: i64,
    /// Nombres (enlaces duros) que comparten este mismo contenido; 1 es lo normal. Con
    /// más de uno, borrar este archivo no libera el espacio mientras quede otro nombre.
    pub links: u64,
}

impl DirFile {
    /// Nombre para mostrar (los bytes que no son UTF-8 se sustituyen).
    pub fn display_name(&self) -> String {
        self.name.to_string_lossy().into_owned()
    }
}

/// Lista de los archivos que hay directamente en una carpeta.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DirListing {
    /// Los archivos más grandes, de mayor a menor (como mucho, el límite pedido).
    pub files: Vec<DirFile>,
    /// Cuántos archivos hay en total en la carpeta en este momento.
    pub total: u64,
    /// La carpeta no se pudo leer (o no se pudo leer entera): la lista puede estar
    /// incompleta o vacía.
    pub unreadable: bool,
}

impl DirListing {
    /// Hay más archivos de los que se devuelven en `files`.
    pub fn truncated(&self) -> bool {
        self.total > self.files.len() as u64
    }
}

/// Resultado de un análisis.
#[derive(Clone, Debug, Default)]
pub struct ScanResult {
    /// Árbol de carpetas; la raíz es el índice 0.
    pub nodes: Vec<DirNode>,
    /// Los archivos más grandes (hasta `TOP_FILES`), de mayor a menor.
    pub top: Vec<BigFile>,
    /// Por extensión en minúsculas: (extensión, espacio asignado, número de archivos),
    /// de mayor a menor espacio. Los archivos sin extensión van en `NO_EXTENSION`.
    pub exts: Vec<(String, u64, u64)>,
    /// Carpetas o entradas que no se pudieron leer (casi siempre, por falta de permiso).
    pub errors: u64,
    /// Duración del análisis en segundos.
    pub secs: f64,
    /// El análisis se detuvo antes de terminar: las cifras son parciales.
    pub cancelled: bool,
    /// Carpetas (y archivos sueltos) que no se han incluido porque son puntos de
    /// montaje: su contenido está en otro volumen, o es otra vista de este mismo que
    /// se contaría dos veces. En los sistemas que no informan del identificador de
    /// montaje incluye también los subvolúmenes anidados.
    pub other_fs: u64,
    /// Subvolúmenes anidados que no se han recorrido: carpetas que no son puntos de
    /// montaje pero forman un volumen aparte dentro del mismo disco (instantáneas,
    /// contenedores…). Ocupan espacio en el disco analizado que no está en el total.
    pub nested_volumes: u64,
}

impl ScanResult {
    /// Ruta completa de la carpeta `idx`. Con un índice que no existe devuelve la raíz.
    pub fn path_of(&self, idx: u32) -> PathBuf {
        let mut parts: Vec<&OsStr> = Vec::new();
        let mut i = idx as usize;
        if i >= self.nodes.len() {
            i = 0;
        }
        while let Some(node) = self.nodes.get(i) {
            parts.push(node.name.as_os_str());
            let parent = node.parent as usize;
            // Un hijo siempre tiene índice mayor que su padre; cualquier otra cosa
            // sería un árbol corrupto y se corta para no dar vueltas.
            if i == 0 || parent >= i {
                break;
            }
            i = parent;
        }
        let mut path = PathBuf::new();
        for part in parts.iter().rev() {
            path.push(part);
        }
        path
    }

    /// Ruta completa de uno de los archivos de `top`.
    pub fn file_path(&self, file: &BigFile) -> PathBuf {
        self.path_of(file.dir).join(&file.name)
    }

    /// Índice de la carpeta que corresponde a `path`, si forma parte del árbol analizado.
    pub fn find(&self, path: &Path) -> Option<u32> {
        let root = self.nodes.first()?;
        let rest = path.strip_prefix(Path::new(&root.name)).ok()?;
        let mut idx = 0u32;
        for part in rest.components() {
            let name = part.as_os_str();
            idx = *self.nodes[idx as usize].children.iter().find(|&&c| self.nodes[c as usize].name == name)?;
        }
        Some(idx)
    }

    /// Archivos que hay directamente en la carpeta `idx`, de mayor a menor, como mucho
    /// `limit`, con el nombre real de cada uno y el total de archivos de la carpeta.
    ///
    /// Lee la carpeta en el momento, así que refleja su estado actual y puede tardar en
    /// carpetas enormes o en discos lentos: conviene llamarla fuera del hilo de la
    /// interfaz. Cada archivo lleva su tamaño completo aunque comparta el contenido con
    /// otros nombres (`DirFile::links` mayor que 1), mientras que el análisis cuenta
    /// ese contenido una sola vez: por eso la suma de la lista puede superar
    /// `DirNode::own_size`.
    pub fn list_files(&self, idx: u32, limit: usize) -> DirListing {
        let mut listing = DirListing::default();
        if idx as usize >= self.nodes.len() {
            return listing;
        }
        let opened = open_dir(&self.path_of(idx), idx == 0).and_then(|fd| {
            let (own, use_statx) = probe(fd.as_raw_fd(), true)?;
            Ok((DirStream::new(fd)?, own, use_statx))
        });
        let Ok((mut stream, own, use_statx)) = opened else {
            listing.unreadable = true;
            return listing;
        };
        let fd = stream.fd();
        loop {
            let (name, kind) = match stream.next() {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(_) => {
                    listing.unreadable = true;
                    break;
                }
            };
            if kind != libc::DT_REG && kind != libc::DT_UNKNOWN {
                continue;
            }
            let Ok(st) = stat_at(fd, name, use_statx) else { continue };
            if !st.is_file() {
                continue;
            }
            // Igual que en el análisis: lo que está montado encima no es de esta carpeta.
            if matches!((st.mnt, own.mnt), (Some(a), Some(b)) if a != b) {
                continue;
            }
            listing.total += 1;
            if limit == 0 {
                continue;
            }
            listing.files.push(DirFile { name: os_name(name), size: st.allocated(), apparent: st.size, modified: st.mtime, links: st.nlink });
            // En carpetas enormes no se guarda todo: se poda de vez en cuando.
            if listing.files.len() >= limit.saturating_mul(2).saturating_add(4096) {
                sort_files(&mut listing.files);
                listing.files.truncate(limit);
            }
        }
        sort_files(&mut listing.files);
        listing.files.truncate(limit);
        listing
    }

    /// Versión resumida de `list_files`: (nombre para mostrar, espacio asignado, fecha
    /// de modificación), de mayor a menor, como mucho `limit`. El nombre es solo para
    /// mostrarlo: si no es UTF-8 no sirve para abrir el archivo. Para eso, y para saber
    /// si la lista está cortada o hay enlaces duros, usa `list_files`.
    pub fn files_in(&self, idx: u32, limit: usize) -> Vec<(String, u64, i64)> {
        self.list_files(idx, limit).files.into_iter().map(|f| (f.display_name(), f.size, f.modified)).collect()
    }
}

fn sort_files(files: &mut [DirFile]) {
    files.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
}

/// Estado de un análisis en marcha, compartido con la interfaz. Los contadores se
/// actualizan mientras se recorre; al acabar se publica `result` (o `error`) y después
/// `done` pasa a ser verdadero, siempre, también si algo falla por dentro.
#[derive(Default)]
pub struct Progress {
    /// Archivos contados hasta ahora.
    pub files: AtomicU64,
    /// Carpetas recorridas hasta ahora.
    pub dirs: AtomicU64,
    /// Espacio asignado sumado hasta ahora, en bytes.
    pub bytes: AtomicU64,
    /// Carpetas o entradas que no se han podido leer.
    pub errors: AtomicU64,
    /// El análisis ha terminado (bien, con error o detenido).
    pub done: AtomicBool,
    /// Se detuvo antes de terminar; `result` contiene lo que dio tiempo a recorrer.
    pub cancelled: AtomicBool,
    /// Carpeta que se está leyendo, para mostrarla.
    pub current: Mutex<String>,
    /// Resultado, cuando lo hay.
    pub result: Mutex<Option<Arc<ScanResult>>>,
    /// Motivo por el que no se pudo analizar, para mostrarlo al usuario.
    pub error: Mutex<Option<String>>,
}

/// Bloqueo que no se rinde si otro hilo falló con el cerrojo cogido.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------- acceso al sistema

/// Datos de una entrada, sin seguir enlaces simbólicos.
#[derive(Clone, Copy, Debug)]
struct Stat {
    mode: u32,
    nlink: u64,
    ino: u64,
    dev: u64,
    size: u64,
    blocks: u64,
    mtime: i64,
    /// Identificador del montaje al que pertenece, si el núcleo lo da (5.8 o posterior).
    mnt: Option<u64>,
}

impl Stat {
    fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }
    fn is_file(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFREG
    }
    /// Espacio asignado en disco: los bloques van siempre en unidades de 512 bytes.
    fn allocated(&self) -> u64 {
        self.blocks.saturating_mul(512)
    }
}

/// Consulta `name` dentro de la carpeta abierta `dir`; con un nombre vacío, la propia
/// carpeta. Con `use_statx` se obtiene además el identificador de montaje.
fn stat_at(dir: RawFd, name: &CStr, use_statx: bool) -> io::Result<Stat> {
    let mut flags = libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT;
    if name.is_empty() {
        flags |= libc::AT_EMPTY_PATH;
    }
    if use_statx {
        let mut buf = MaybeUninit::<libc::statx>::zeroed();
        // SAFETY: `name` es una cadena C válida y `buf` tiene el tamaño que espera el núcleo.
        let rc = unsafe { libc::statx(dir, name.as_ptr(), flags, libc::STATX_BASIC_STATS | libc::STATX_MNT_ID, buf.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: la llamada ha ido bien y la memoria partía de ceros, válidos para esta estructura.
        let s = unsafe { buf.assume_init() };
        Ok(Stat {
            mode: u32::from(s.stx_mode),
            nlink: u64::from(s.stx_nlink),
            ino: s.stx_ino,
            dev: (u64::from(s.stx_dev_major) << 32) | u64::from(s.stx_dev_minor),
            size: s.stx_size,
            blocks: s.stx_blocks,
            mtime: s.stx_mtime.tv_sec,
            mnt: (s.stx_mask & libc::STATX_MNT_ID != 0).then_some(s.stx_mnt_id),
        })
    } else {
        let mut buf = MaybeUninit::<libc::stat64>::zeroed();
        // SAFETY: `name` es una cadena C válida y `buf` tiene el tamaño que espera el núcleo.
        let rc = unsafe { libc::fstatat64(dir, name.as_ptr(), buf.as_mut_ptr(), flags) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: la llamada ha ido bien y la memoria partía de ceros, válidos para esta estructura.
        let s = unsafe { buf.assume_init() };
        Ok(Stat {
            mode: s.st_mode,
            nlink: s.st_nlink as u64,
            ino: s.st_ino,
            dev: s.st_dev,
            size: u64::try_from(s.st_size).unwrap_or(0),
            blocks: u64::try_from(s.st_blocks).unwrap_or(0),
            mtime: s.st_mtime,
            mnt: None,
        })
    }
}

/// Datos de la carpeta abierta `fd` y si en este sistema se puede usar la consulta que
/// da el identificador de montaje. Si no se puede (núcleos antiguos o entornos que la
/// bloquean), se recurre a la consulta clásica.
fn probe(fd: RawFd, allow_statx: bool) -> io::Result<(Stat, bool)> {
    if allow_statx {
        if let Ok(st) = stat_at(fd, c"", true) {
            return Ok((st, true));
        }
    }
    Ok((stat_at(fd, c"", false)?, false))
}

fn c_name(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn os_name(name: &CStr) -> OsString {
    OsString::from_vec(name.to_bytes().to_vec())
}

fn open_at(dir: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    loop {
        // SAFETY: `name` es una cadena C válida que vive durante la llamada.
        let fd = unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC) };
        if fd >= 0 {
            // SAFETY: el descriptor es nuevo y nadie más lo posee.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

/// Abre una carpeta para leerla. Con `follow` falso, si el último tramo resulta ser un
/// enlace simbólico no se abre. Las rutas más largas de lo que el sistema admite de una
/// vez se abren por tramos.
fn open_dir(path: &Path, follow: bool) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | if follow { 0 } else { libc::O_NOFOLLOW };
    let bytes = path.as_os_str().as_bytes();
    match open_at(libc::AT_FDCWD, &c_name(bytes)?, flags) {
        Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) => open_dir_in_steps(bytes, flags),
        other => other,
    }
}

fn open_dir_in_steps(path: &[u8], last_flags: libc::c_int) -> io::Result<OwnedFd> {
    /// Longitud a partir de la cual se abre lo acumulado y se sigue desde ahí.
    const STEP: usize = 2048;
    let parts: Vec<&[u8]> = path.split(|&b| b == b'/').filter(|part| !part.is_empty()).collect();
    let mut chunk: Vec<u8> = if path.first() == Some(&b'/') { b"/".to_vec() } else { Vec::new() };
    let mut dir: Option<OwnedFd> = None;
    for (n, part) in parts.iter().enumerate() {
        if !chunk.is_empty() && !chunk.ends_with(b"/") {
            chunk.push(b'/');
        }
        chunk.extend_from_slice(part);
        let last = n + 1 == parts.len();
        if last || chunk.len() >= STEP {
            // Las carpetas intermedias solo se atraviesan: no hace falta poder leerlas.
            let flags = if last { last_flags } else { libc::O_PATH | libc::O_DIRECTORY };
            let from = dir.as_ref().map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
            dir = Some(open_at(from, &c_name(&chunk)?, flags)?);
            chunk.clear();
        }
    }
    dir.ok_or_else(|| io::Error::from_raw_os_error(libc::ENAMETOOLONG))
}

/// Lectura de las entradas de una carpeta ya abierta.
struct DirStream(*mut libc::DIR);

impl DirStream {
    fn new(fd: OwnedFd) -> io::Result<DirStream> {
        let raw = fd.into_raw_fd();
        // SAFETY: `raw` es un descriptor válido de una carpeta; si la llamada va bien,
        // pasa a ser propiedad del lector.
        let dirp = unsafe { libc::fdopendir(raw) };
        if dirp.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: la llamada ha fallado, así que el descriptor sigue siendo nuestro.
            unsafe { libc::close(raw) };
            return Err(e);
        }
        Ok(DirStream(dirp))
    }

    fn fd(&self) -> RawFd {
        // SAFETY: el lector está abierto mientras exista `self`.
        unsafe { libc::dirfd(self.0) }
    }

    /// Siguiente entrada (nombre y tipo según la carpeta), sin «.» ni «..». El nombre
    /// solo vale hasta la siguiente llamada.
    fn next(&mut self) -> io::Result<Option<(&CStr, u8)>> {
        loop {
            // SAFETY: el lector está abierto y solo lo usa este hilo. El final de la
            // carpeta y un error se distinguen por `errno`, que se pone a cero antes.
            let entry = unsafe {
                *libc::__errno_location() = 0;
                libc::readdir64(self.0)
            };
            if entry.is_null() {
                let e = io::Error::last_os_error();
                return match e.raw_os_error() {
                    None | Some(0) => Ok(None),
                    Some(_) => Err(e),
                };
            }
            // SAFETY: `entry` apunta a una entrada válida hasta la siguiente lectura y
            // su nombre termina en cero.
            let (name, kind) = unsafe { (CStr::from_ptr(std::ptr::addr_of!((*entry).d_name).cast::<libc::c_char>()), std::ptr::addr_of!((*entry).d_type).read_unaligned()) };
            if name.to_bytes() != b"." && name.to_bytes() != b".." {
                return Ok(Some((name, kind)));
            }
        }
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: el lector está abierto y no se vuelve a usar.
        unsafe { libc::closedir(self.0) };
    }
}

// ---------------------------------------------------------------- análisis

/// Publica `done` pase lo que pase, incluso si el hilo coordinador termina con un fallo.
struct Finish(Arc<Progress>);

impl Drop for Finish {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut error = lock(&self.0.error);
            if error.is_none() {
                *error = Some(t(INTERNAL_ERROR).to_string());
            }
        }
        self.0.done.store(true, Ordering::SeqCst);
    }
}

const INTERNAL_ERROR: &str = tkey("El análisis se ha interrumpido por un error interno. Vuelve a intentarlo.");

/// Analiza `root` en segundo plano: lanza los hilos y vuelve enseguida. El avance y el
/// resultado se consultan en `progress`; poner `stop` a verdadero detiene el análisis
/// (se publica igualmente un resultado parcial, marcado como `cancelled`).
pub fn scan(root: PathBuf, progress: Arc<Progress>, stop: Arc<AtomicBool>) {
    let for_thread = progress.clone();
    let spawned = std::thread::Builder::new().name("uso-espacio".into()).spawn(move || {
        let finish = Finish(for_thread);
        let progress = &finish.0;
        match run_scan(&root, progress, &stop, true) {
            Ok(result) => {
                progress.cancelled.store(result.cancelled, Ordering::SeqCst);
                *lock(&progress.result) = Some(Arc::new(result));
            }
            Err(message) => *lock(&progress.error) = Some(message),
        }
    });
    if spawned.is_err() {
        *lock(&progress.error) = Some(tr!("No se pudo iniciar el análisis porque el sistema no admite más tareas en este momento. Cierra algún programa y vuelve a intentarlo."));
        progress.done.store(true, Ordering::SeqCst);
    }
}

fn root_error(root: &Path, e: &io::Error) -> String {
    let shown = root.display();
    match e.raw_os_error() {
        Some(libc::ENOENT) => tr!("La carpeta «{path}» no existe. Puede que se haya movido, borrado o que el disco ya no esté conectado.", path = shown),
        Some(libc::EACCES) | Some(libc::EPERM) => tr!("No tienes permiso para leer «{path}». Elige otra carpeta.", path = shown),
        Some(libc::ENOTDIR) => tr!("«{path}» no es una carpeta.", path = shown),
        Some(libc::ELOOP) => tr!("No se pudo abrir «{path}»: hay un bucle de enlaces simbólicos que se apuntan entre sí. Elige la carpeta real.", path = shown),
        Some(libc::ENAMETOOLONG) => tr!("No se pudo abrir «{path}»: la ruta o alguno de sus nombres es demasiado largo. Elige otra carpeta.", path = shown),
        Some(libc::EINVAL) => tr!("La ruta «{path}» no es válida. Elige otra carpeta.", path = shown),
        Some(libc::EIO) => tr!("Error de lectura del disco al abrir «{path}». El disco puede estar dañado: copia cuanto antes lo que necesites.", path = shown),
        Some(libc::ESTALE) | Some(libc::ENOTCONN) | Some(libc::EHOSTDOWN) | Some(libc::EHOSTUNREACH) | Some(libc::ETIMEDOUT) | Some(libc::ENODEV) | Some(libc::ENXIO) => {
            tr!("«{path}» ya no responde. Si es una carpeta de red o un disco externo, comprueba la conexión y vuelve a intentarlo.", path = shown)
        }
        Some(libc::EMFILE) | Some(libc::ENFILE) | Some(libc::ENOMEM) => tr!("El sistema no tiene recursos libres para leer «{path}» ahora mismo. Cierra algún programa y vuelve a intentarlo.", path = shown),
        Some(code) => tr!("No se pudo leer «{path}» (código de error {code}). Comprueba que el disco sigue conectado y vuelve a intentarlo.", path = shown, code = code),
        None => tr!("No se pudo leer «{path}». Comprueba que el disco sigue conectado y vuelve a intentarlo.", path = shown),
    }
}

/// Carpeta pendiente de leer: índice de su nodo y su ruta.
type Job = (u32, PathBuf);

struct Queue {
    jobs: Vec<Job>,
    /// Carpetas en la cola más las que algún hilo está leyendo. Cuando llega a cero,
    /// no queda nada por hacer.
    pending: usize,
    /// Un hilo ha fallado: los demás deben terminar.
    aborted: bool,
}

/// Puntos de montaje visibles dentro de la carpeta analizada: por cada carpeta (ruta
/// relativa a la raíz del análisis), los nombres de sus entradas que tienen algo
/// montado encima.
type MountTable = HashMap<PathBuf, HashSet<OsString>>;

struct Shared<'a> {
    root: &'a Path,
    root_dev: u64,
    /// Identificador de montaje de la raíz, si el sistema lo da.
    root_mnt: Option<u64>,
    /// Qué consulta se usa para los datos de cada entrada (ver `probe`).
    use_statx: bool,
    mounts: MountTable,
    queue: Mutex<Queue>,
    wake: Condvar,
    nodes: Mutex<Vec<DirNode>>,
    /// Archivos con varios enlaces duros ya contados: (dispositivo, inodo).
    links: Mutex<HashSet<(u64, u64)>>,
    other_fs: AtomicU64,
    nested: AtomicU64,
    progress: &'a Progress,
    stop: &'a AtomicBool,
}

/// Qué hacer con una entrada según a qué volumen pertenece.
#[derive(Debug, PartialEq)]
enum Place {
    /// Es del volumen analizado.
    Inside,
    /// Tiene otro sistema de archivos (u otra vista de este) montado encima.
    Mounted,
    /// Carpeta que es un subvolumen anidado.
    Nested,
}

impl Shared<'_> {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn error(&self) {
        self.progress.errors.fetch_add(1, Ordering::Relaxed);
    }

    fn place(&self, st: &Stat) -> Place {
        match (st.mnt, self.root_mnt) {
            (Some(entry), Some(root)) => {
                if entry != root {
                    Place::Mounted
                } else if st.is_dir() && st.dev != self.root_dev {
                    Place::Nested
                } else {
                    // Un archivo puede tener otro número de dispositivo sin salir del
                    // volumen (ocurre en los sistemas de archivos por capas).
                    Place::Inside
                }
            }
            // Sin identificador de montaje: los puntos de montaje conocidos ya se han
            // descartado con la tabla; de lo demás solo se distingue el dispositivo.
            _ if st.is_dir() && st.dev != self.root_dev => Place::Mounted,
            _ => Place::Inside,
        }
    }
}

/// Lo que acumula cada hilo por su cuenta y se fusiona al final.
#[derive(Default)]
struct Tally {
    top: BinaryHeap<Reverse<(u64, u64, i64, u32, OsString)>>,
    exts: HashMap<String, (u64, u64)>,
}

impl Tally {
    fn add_top(&mut self, size: u64, apparent: u64, modified: i64, dir: u32, name: OsString) {
        if self.top.len() < TOP_FILES {
            self.top.push(Reverse((size, apparent, modified, dir, name)));
        } else if let Some(Reverse(smallest)) = self.top.peek() {
            if size > smallest.0 {
                self.top.pop();
                self.top.push(Reverse((size, apparent, modified, dir, name)));
            }
        }
    }
}

/// Si el hilo termina por un fallo, avisa a los demás para que no esperen para siempre.
struct WorkerGuard<'a, 'b>(&'a Shared<'b>);

impl Drop for WorkerGuard<'_, '_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            lock(&self.0.queue).aborted = true;
        }
        self.0.wake.notify_all();
    }
}

/// `allow_statx` falso obliga a usar el camino de los sistemas antiguos (para probarlo).
fn run_scan(root: &Path, progress: &Progress, stop: &AtomicBool, allow_statx: bool) -> Result<ScanResult, String> {
    let started = Instant::now();
    // Abrirla ya comprueba que existe, que es una carpeta y que se puede leer, para
    // dar un error claro en vez de un resultado vacío.
    let (root_st, use_statx) = open_dir(root, true).and_then(|fd| probe(fd.as_raw_fd(), allow_statx)).map_err(|e| root_error(root, &e))?;

    let shared = Shared {
        root,
        root_dev: root_st.dev,
        root_mnt: root_st.mnt,
        use_statx,
        mounts: mount_table(root),
        queue: Mutex::new(Queue { jobs: vec![(0, root.to_path_buf())], pending: 1, aborted: false }),
        wake: Condvar::new(),
        nodes: Mutex::new(vec![DirNode {
            name: root.as_os_str().to_os_string(),
            parent: 0,
            size: root_st.allocated(),
            apparent: 0,
            files: 0,
            dirs: 0,
            own_files: 0,
            own_size: 0,
            modified: root_st.mtime,
            children: Vec::new(),
        }]),
        links: Mutex::new(HashSet::new()),
        other_fs: AtomicU64::new(0),
        nested: AtomicU64::new(0),
        progress,
        stop,
    };
    progress.dirs.fetch_add(1, Ordering::Relaxed);

    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 12);
    let mut locals: Vec<Tally> = Vec::new();
    let mut failed = false;
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for k in 0..workers {
            let shared = &shared;
            match std::thread::Builder::new().name(format!("uso-espacio-{k}")).spawn_scoped(scope, move || worker(shared)) {
                Ok(handle) => handles.push(handle),
                Err(_) => break,
            }
        }
        if handles.is_empty() {
            // No se pudo crear ningún hilo: se recorre en este mismo.
            locals.push(worker(&shared));
        }
        for handle in handles {
            match handle.join() {
                Ok(local) => locals.push(local),
                Err(_) => failed = true,
            }
        }
    });
    if failed || lock(&shared.queue).aborted {
        return Err(t(INTERNAL_ERROR).to_string());
    }
    let cancelled = lock(&shared.queue).pending > 0;

    let mut nodes = std::mem::take(&mut *lock(&shared.nodes));
    // Totales de abajo arriba: un hijo siempre tiene índice mayor que su padre.
    for i in (1..nodes.len()).rev() {
        let (size, apparent, files, dirs, modified, parent) = {
            let n = &nodes[i];
            (n.size, n.apparent, n.files, n.dirs, n.modified, n.parent as usize)
        };
        let p = &mut nodes[parent];
        p.size = p.size.saturating_add(size);
        p.apparent = p.apparent.saturating_add(apparent);
        p.files += files;
        p.dirs += dirs + 1;
        p.modified = p.modified.max(modified);
    }
    let order: Vec<(u64, OsString)> = nodes.iter().map(|n| (n.size, n.name.clone())).collect();
    for n in nodes.iter_mut() {
        n.children.sort_by(|&a, &b| {
            let (a, b) = (&order[a as usize], &order[b as usize]);
            b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1))
        });
    }
    drop(order);

    let mut top: Vec<BigFile> = Vec::new();
    let mut by_ext: HashMap<String, (u64, u64)> = HashMap::new();
    for local in locals {
        top.extend(local.top.into_iter().map(|Reverse((size, apparent, modified, dir, name))| BigFile { size, apparent, dir, name, modified }));
        for (ext, (size, count)) in local.exts {
            let total = by_ext.entry(ext).or_insert((0, 0));
            total.0 += size;
            total.1 += count;
        }
    }
    top.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| b.apparent.cmp(&a.apparent)).then_with(|| a.name.cmp(&b.name)).then_with(|| a.dir.cmp(&b.dir)));
    top.truncate(TOP_FILES);
    let mut exts: Vec<(String, u64, u64)> = by_ext.into_iter().map(|(ext, (size, count))| (ext, size, count)).collect();
    exts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)).then_with(|| a.0.cmp(&b.0)));

    Ok(ScanResult {
        nodes,
        top,
        exts,
        errors: progress.errors.load(Ordering::Relaxed),
        secs: started.elapsed().as_secs_f64(),
        cancelled,
        other_fs: shared.other_fs.load(Ordering::Relaxed),
        nested_volumes: shared.nested.load(Ordering::Relaxed),
    })
}

fn worker(shared: &Shared) -> Tally {
    let _guard = WorkerGuard(shared);
    let mut local = Tally::default();
    loop {
        let job = {
            let mut queue = lock(&shared.queue);
            loop {
                if shared.stopped() || queue.aborted {
                    break None;
                }
                if let Some(job) = queue.jobs.pop() {
                    break Some(job);
                }
                if queue.pending == 0 {
                    break None;
                }
                // Con límite de tiempo solo para atender pronto a una petición de parada.
                queue = shared.wake.wait_timeout(queue, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
            }
        };
        let Some((idx, path)) = job else { break };
        let (subdirs, complete) = read_dir(shared, idx, &path, &mut local);
        let mut queue = lock(&shared.queue);
        queue.pending += subdirs.len();
        queue.jobs.extend(subdirs);
        // Una carpeta a medias (parada) se deja como pendiente: así se sabe que el
        // resultado es parcial.
        if complete {
            queue.pending -= 1;
        }
        let finished = queue.pending == 0;
        drop(queue);
        if finished {
            shared.wake.notify_all();
        } else {
            shared.wake.notify_one();
        }
    }
    local
}

/// Solo para los tests: nombre de carpeta que provoca un fallo interno al leerla.
#[cfg(test)]
static FAIL_ON: Mutex<Option<OsString>> = Mutex::new(None);

/// Subcarpeta encontrada: nombre, fecha de modificación y espacio que ocupa ella misma.
type SubDir = (OsString, i64, u64);

/// Abre la carpeta de un trabajo. `None` si no hay nada que leer: ha desaparecido, no
/// se puede abrir (cuenta como error) o al abrirla resulta ser de otro volumen.
fn open_job(shared: &Shared, idx: u32, path: &Path) -> Option<DirStream> {
    let is_root = idx == 0;
    let fd = match open_dir(path, is_root) {
        Ok(fd) => fd,
        Err(e) => {
            // Que desaparezca mientras se recorre (o la cambien por otra cosa) no es
            // un error de lectura.
            let gone = match e.raw_os_error() {
                Some(libc::ENOENT) => true,
                Some(libc::ELOOP) | Some(libc::ENOTDIR) => !is_root,
                _ => false,
            };
            if !gone {
                shared.error();
            }
            return None;
        }
    };
    if !is_root {
        // Entre que se vio y se abrió pueden haber montado algo encima.
        match stat_at(fd.as_raw_fd(), c"", shared.use_statx) {
            Ok(st) if shared.place(&st) == Place::Inside => {}
            Ok(_) => {
                shared.other_fs.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            Err(_) => {
                shared.error();
                return None;
            }
        }
    }
    match DirStream::new(fd) {
        Ok(stream) => Some(stream),
        Err(_) => {
            shared.error();
            None
        }
    }
}

/// Lee una carpeta: suma sus archivos, crea los nodos de sus subcarpetas y devuelve los
/// trabajos nuevos. El segundo valor es falso si se dejó a medias por una parada.
fn read_dir(shared: &Shared, idx: u32, path: &Path, local: &mut Tally) -> (Vec<Job>, bool) {
    #[cfg(test)]
    if path.file_name().is_some() && lock(&FAIL_ON).as_deref() == path.file_name() {
        panic!("fallo provocado por el test");
    }
    if let Ok(mut current) = shared.progress.current.try_lock() {
        *current = path.to_string_lossy().into_owned();
    }
    let mut own_size = 0u64;
    let mut own_apparent = 0u64;
    let mut own_files = 0u64;
    let mut newest = i64::MIN;
    let mut subdirs: Vec<SubDir> = Vec::new();
    let mut complete = true;
    // Lo contado desde el último aviso de avance (las carpetas enormes avisan por tandas).
    let (mut seen_files, mut seen_bytes) = (0u64, 0u64);

    if let Some(mut stream) = open_job(shared, idx, path) {
        let fd = stream.fd();
        // Entradas de esta carpeta que tienen algo montado encima, si las hay.
        let mounted_here = if shared.mounts.is_empty() { None } else { path.strip_prefix(shared.root).ok().and_then(|rel| shared.mounts.get(rel)) };
        loop {
            if shared.stopped() {
                complete = false;
                break;
            }
            let (name, kind) = match stream.next() {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(_) => {
                    shared.error();
                    break;
                }
            };
            if !matches!(kind, libc::DT_DIR | libc::DT_REG | libc::DT_UNKNOWN) {
                continue; // enlaces simbólicos, tuberías, sockets y dispositivos
            }
            // Los puntos de montaje conocidos se descartan antes de consultarlos: si lo
            // montado es una carpeta de red que no responde, la consulta no volvería.
            if mounted_here.is_some_and(|names| names.contains(OsStr::from_bytes(name.to_bytes()))) {
                shared.other_fs.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            // No sigue enlaces: son los datos de la propia entrada.
            let st = match stat_at(fd, name, shared.use_statx) {
                Ok(st) => st,
                Err(e) => {
                    // Que desaparezca mientras se recorre no es un error de lectura.
                    if e.raw_os_error() != Some(libc::ENOENT) {
                        shared.error();
                    }
                    continue;
                }
            };
            if !st.is_dir() && !st.is_file() {
                continue;
            }
            match shared.place(&st) {
                Place::Inside => {}
                Place::Mounted => {
                    shared.other_fs.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                Place::Nested => {
                    shared.nested.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            let name = os_name(name);
            if st.is_dir() {
                subdirs.push((name, st.mtime, st.allocated()));
                continue;
            }
            own_files += 1;
            seen_files += 1;
            newest = newest.max(st.mtime);
            let ext = extension_of(&name);
            // Con varios enlaces duros, el espacio solo se cuenta la primera vez.
            let first = st.nlink <= 1 || lock(&shared.links).insert((st.dev, st.ino));
            let stats = local.exts.entry(ext).or_insert((0, 0));
            stats.1 += 1;
            if first {
                let (size, apparent) = (st.allocated(), st.size);
                own_size = own_size.saturating_add(size);
                own_apparent = own_apparent.saturating_add(apparent);
                seen_bytes = seen_bytes.saturating_add(size);
                stats.0 += size;
                local.add_top(size, apparent, st.mtime, idx, name);
            }
            if seen_files >= 4096 {
                shared.progress.files.fetch_add(seen_files, Ordering::Relaxed);
                shared.progress.bytes.fetch_add(seen_bytes, Ordering::Relaxed);
                (seen_files, seen_bytes) = (0, 0);
            }
        }
    }
    shared.progress.files.fetch_add(seen_files, Ordering::Relaxed);
    shared.progress.bytes.fetch_add(seen_bytes, Ordering::Relaxed);

    let mut jobs: Vec<Job> = Vec::with_capacity(subdirs.len());
    let mut dropped = 0u64;
    {
        let mut nodes = lock(&shared.nodes);
        if let Some(node) = nodes.get_mut(idx as usize) {
            node.own_size = own_size;
            node.own_files = own_files;
            node.size = node.size.saturating_add(own_size);
            node.apparent = own_apparent;
            node.files = own_files;
            node.modified = node.modified.max(newest);
        }
        for (name, modified, own_blocks) in subdirs {
            // Los índices son de 32 bits; un árbol que no quepa se corta y se avisa.
            let Ok(child) = u32::try_from(nodes.len()) else {
                dropped += 1;
                continue;
            };
            jobs.push((child, path.join(&name)));
            nodes.push(DirNode {
                name,
                parent: idx,
                size: own_blocks,
                apparent: 0,
                files: 0,
                dirs: 0,
                own_files: 0,
                own_size: 0,
                modified,
                children: Vec::new(),
            });
            if let Some(node) = nodes.get_mut(idx as usize) {
                node.children.push(child);
            }
        }
    }
    if dropped > 0 {
        shared.progress.errors.fetch_add(dropped, Ordering::Relaxed);
    }
    shared.progress.dirs.fetch_add(jobs.len() as u64, Ordering::Relaxed);
    (jobs, complete)
}

/// Extensión en minúsculas para agrupar por tipo. Lo que hay tras el último punto solo
/// se toma como extensión si es corto y sencillo; así los nombres con puntos que no
/// indican un tipo («copia.de.2019 final») no generan miles de tipos falsos.
fn extension_of(name: &OsStr) -> String {
    let bytes = name.as_bytes();
    let ext = match bytes.iter().rposition(|&b| b == b'.') {
        Some(dot) if dot > 0 => &bytes[dot + 1..],
        _ => return NO_EXTENSION.to_string(),
    };
    let simple = !ext.is_empty() && ext.len() <= 12 && ext.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'~'));
    if !simple {
        return NO_EXTENSION.to_string();
    }
    String::from_utf8_lossy(ext).to_ascii_lowercase()
}

// ---------------------------------------------------------------- tabla de montajes

/// Puntos de montaje visibles que hay dentro de `root`, leídos de `/proc/self/mountinfo`.
/// Si algo no se puede leer, la tabla queda vacía y decide la consulta de cada entrada.
fn mount_table(root: &Path) -> MountTable {
    let (Ok(real), Ok(data)) = (std::fs::canonicalize(root), std::fs::read("/proc/self/mountinfo")) else {
        return MountTable::new();
    };
    mounts_under(&real, &visible_mount_points(&data))
}

/// Agrupa por carpeta los puntos de montaje que caen dentro de `real_root` (ruta real).
fn mounts_under(real_root: &Path, points: &HashSet<PathBuf>) -> MountTable {
    let mut table = MountTable::new();
    for point in points {
        let Ok(rel) = point.strip_prefix(real_root) else { continue };
        if let (Some(parent), Some(name)) = (rel.parent(), rel.file_name()) {
            table.entry(parent.to_path_buf()).or_default().insert(name.to_os_string());
        }
    }
    table
}

/// Una línea de la tabla de montajes: identificador, montaje que lo contiene y ruta.
struct Mount {
    id: u64,
    parent: u64,
    point: PathBuf,
}

fn parse_mounts(data: &[u8]) -> Vec<Mount> {
    let number = |field: &[u8]| std::str::from_utf8(field).ok().and_then(|s| s.parse::<u64>().ok());
    data.split(|&b| b == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|&b| b == b' ');
            let id = number(fields.next()?)?;
            let parent = number(fields.next()?)?;
            let point = fields.nth(2).filter(|field| field.first() == Some(&b'/'))?;
            Some(Mount { id, parent, point: PathBuf::from(OsString::from_vec(unescape_mount(point))) })
        })
        .collect()
}

/// Rutas en las que de verdad hay algo montado a la vista. La tabla del sistema sigue
/// listando los montajes que han quedado tapados por otro posterior en una carpeta
/// superior; esos se descartan, porque en su ruta puede haber ahora una carpeta normal.
fn visible_mount_points(data: &[u8]) -> HashSet<PathBuf> {
    let mounts = parse_mounts(data);
    let mut hidden = vec![false; mounts.len()];
    // Tapado directamente: otro montaje con el mismo padre en una carpeta superior.
    let mut siblings: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, m) in mounts.iter().enumerate() {
        siblings.entry(m.parent).or_default().push(i);
    }
    for group in siblings.values() {
        for &i in group {
            hidden[i] = group.iter().any(|&j| j != i && mounts[i].point != mounts[j].point && mounts[i].point.starts_with(&mounts[j].point));
        }
    }
    // Tapado indirectamente: cuelga de un montaje tapado.
    let by_id: HashMap<u64, usize> = mounts.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
    loop {
        let mut changed = false;
        for i in 0..mounts.len() {
            if !hidden[i] && by_id.get(&mounts[i].parent).is_some_and(|&p| p != i && hidden[p]) {
                hidden[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    mounts.into_iter().zip(hidden).filter(|(_, hidden)| !hidden).map(|(m, _)| m.point).collect()
}

/// El núcleo escribe los espacios, tabuladores, saltos de línea y barras invertidas de
/// las rutas como «\040», «\011», «\012» y «\134» (octal).
fn unescape_mount(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        if field[i] == b'\\' && i + 3 < field.len() && field[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b)) {
            let value = field[i + 1..i + 4].iter().fold(0u32, |acc, b| acc * 8 + u32::from(b - b'0'));
            if let Ok(byte) = u8::try_from(value) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(field[i]);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------- mapa de cuadros

/// Rectángulo en coordenadas de pantalla: esquina superior izquierda, ancho y alto.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> RectF {
        RectF { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn area(&self) -> f32 {
        self.w * self.h
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

/// Reparte `items` (identificador, valor) dentro de `rect` en cuadros de área
/// proporcional al valor y lo más cuadrados posible. Los valores que no son positivos
/// se descartan. El resultado es mejor si los elementos llegan de mayor a menor.
pub fn squarify(items: &[(usize, f64)], rect: RectF) -> Vec<(usize, RectF)> {
    let mut out = Vec::new();
    let valid = |v: f64| v.is_finite() && v > 0.0;
    let total: f64 = items.iter().map(|i| i.1).filter(|&v| valid(v)).sum();
    if !valid(total) || !rect.w.is_finite() || !rect.h.is_finite() || rect.w < 1.0 || rect.h < 1.0 {
        return out;
    }
    let scale = f64::from(rect.w) * f64::from(rect.h) / total;
    let areas: Vec<(usize, f64)> = items.iter().filter(|i| valid(i.1)).map(|&(k, v)| (k, v * scale)).filter(|a| a.1 > 0.0).collect();
    out.reserve(areas.len());
    // Rectángulo que queda por repartir, en f64 para no acumular error.
    let (mut x, mut y, mut w, mut h) = (f64::from(rect.x), f64::from(rect.y), f64::from(rect.w), f64::from(rect.h));
    let mut i = 0;
    while i < areas.len() {
        let short = w.min(h).max(1e-9);
        // La fila crece mientras sus cuadros no se alarguen.
        let mut j = i + 1;
        let mut best = worst(&areas[i..j], short);
        while j < areas.len() {
            let candidate = worst(&areas[i..j + 1], short);
            if candidate > best {
                break;
            }
            best = candidate;
            j += 1;
        }
        let row = &areas[i..j];
        let sum: f64 = row.iter().map(|a| a.1).sum();
        let last_row = j == areas.len();
        if w >= h {
            // Columna a la izquierda de lo que queda.
            let col_w = if last_row { w } else { (sum / h.max(1e-9)).min(w) };
            let mut cy = y;
            for (n, &(k, area)) in row.iter().enumerate() {
                let cell_h = if n + 1 == row.len() { (y + h - cy).max(0.0) } else { (area / col_w.max(1e-9)).min((y + h - cy).max(0.0)) };
                out.push((k, RectF { x: x as f32, y: cy as f32, w: col_w as f32, h: cell_h as f32 }));
                cy += cell_h;
            }
            x += col_w;
            w = (w - col_w).max(0.0);
        } else {
            // Fila en la parte de arriba de lo que queda.
            let row_h = if last_row { h } else { (sum / w.max(1e-9)).min(h) };
            let mut cx = x;
            for (n, &(k, area)) in row.iter().enumerate() {
                let cell_w = if n + 1 == row.len() { (x + w - cx).max(0.0) } else { (area / row_h.max(1e-9)).min((x + w - cx).max(0.0)) };
                out.push((k, RectF { x: cx as f32, y: y as f32, w: cell_w as f32, h: row_h as f32 }));
                cx += cell_w;
            }
            y += row_h;
            h = (h - row_h).max(0.0);
        }
        i = j;
    }
    out
}

/// Peor proporción (lado largo / lado corto) de los cuadros de una fila.
fn worst(row: &[(usize, f64)], short: f64) -> f64 {
    let sum: f64 = row.iter().map(|a| a.1).sum();
    let max = row.iter().map(|a| a.1).fold(0.0, f64::max);
    let min = row.iter().map(|a| a.1).fold(f64::INFINITY, f64::min);
    let (s2, w2) = (sum * sum, short * short);
    (w2 * max / s2).max(s2 / (w2 * min))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::atomic::AtomicUsize;

    /// Carpeta temporal propia de cada test; se borra al terminar.
    struct TempTree(PathBuf);

    impl TempTree {
        fn new(tag: &str) -> TempTree {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
            let name = format!("disknova-uso-{tag}-{}-{}-{nanos}", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst));
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).unwrap();
            TempTree(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            restore_permissions(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn restore_permissions(dir: &Path) {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    restore_permissions(&e.path());
                }
            }
        }
    }

    fn write(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![0xA5u8; bytes]).unwrap();
    }

    fn blocks(path: &Path) -> u64 {
        fs::symlink_metadata(path).unwrap().blocks() * 512
    }

    fn run(root: &Path) -> (Arc<Progress>, Result<Arc<ScanResult>, String>) {
        let progress = Arc::new(Progress::default());
        scan(root.to_path_buf(), progress.clone(), Arc::new(AtomicBool::new(false)));
        wait(&progress);
        let outcome = match lock(&progress.result).clone() {
            Some(result) => Ok(result),
            None => Err(lock(&progress.error).clone().expect("sin resultado ni error")),
        };
        (progress, outcome)
    }

    fn wait(progress: &Progress) {
        let started = Instant::now();
        while !progress.done.load(Ordering::SeqCst) {
            assert!(started.elapsed() < Duration::from_secs(120), "el análisis no termina");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn child<'a>(res: &'a ScanResult, parent: u32, name: &str) -> (u32, &'a DirNode) {
        let idx = *res.nodes[parent as usize].children.iter().find(|&&c| res.nodes[c as usize].name == name).unwrap_or_else(|| panic!("falta la carpeta {name}"));
        (idx, &res.nodes[idx as usize])
    }

    #[test]
    fn totals_tree_and_lists() {
        let tmp = TempTree::new("totales");
        let root = tmp.path();
        write(&root.join("a/grande.bin"), 300_000);
        write(&root.join("a/b/medio.TXT"), 50_000);
        write(&root.join("a/b/c/peque.txt"), 10);
        write(&root.join("d/otro.txt"), 20_000);
        write(&root.join("suelto"), 10_000);
        write(&root.join(".oculto"), 5);
        write(&root.join("copia.de.2019 final"), 7);
        fs::create_dir_all(root.join("vacia")).unwrap();

        let (progress, outcome) = run(root);
        let res = outcome.unwrap();
        assert!(!res.cancelled && !progress.cancelled.load(Ordering::SeqCst));
        assert_eq!(res.errors, 0);
        assert_eq!(res.other_fs, 0);

        let r = &res.nodes[0];
        assert_eq!(r.name, root.as_os_str());
        assert_eq!(r.files, 7);
        assert_eq!(r.own_files, 3);
        assert_eq!(r.dirs, 5);
        assert_eq!(r.apparent, 300_000 + 50_000 + 10 + 20_000 + 10_000 + 5 + 7);
        assert_eq!(res.nodes.len(), 6);

        // El espacio asignado coincide con sumar st_blocks de todo el árbol, carpetas incluidas.
        fn tree_blocks(dir: &Path) -> u64 {
            let mut sum = blocks(dir);
            for e in fs::read_dir(dir).unwrap().flatten() {
                if e.file_type().unwrap().is_dir() {
                    sum += tree_blocks(&e.path());
                } else {
                    sum += blocks(&e.path());
                }
            }
            sum
        }
        assert_eq!(r.size, tree_blocks(root));
        assert_eq!(r.own_size, blocks(&root.join("suelto")) + blocks(&root.join(".oculto")) + blocks(&root.join("copia.de.2019 final")));

        // Hijos de mayor a menor.
        let sizes: Vec<u64> = r.children.iter().map(|&c| res.nodes[c as usize].size).collect();
        assert!(sizes.windows(2).all(|w| w[0] >= w[1]));
        assert_eq!(res.nodes[r.children[0] as usize].name, "a");

        let (a_idx, a) = child(&res, 0, "a");
        assert_eq!((a.files, a.own_files, a.dirs), (3, 1, 2));
        assert_eq!(a.size, tree_blocks(&root.join("a")));
        let (b_idx, b) = child(&res, a_idx, "b");
        let (c_idx, c) = child(&res, b_idx, "c");
        assert_eq!((c.files, c.dirs, c.apparent), (1, 0, 10));
        assert_eq!(b.parent, a_idx);
        assert_eq!(res.path_of(c_idx), root.join("a/b/c"));
        assert_eq!(res.path_of(0), root);
        assert_eq!(res.path_of(9999), root);
        assert_eq!(res.find(&root.join("a/b/c")), Some(c_idx));
        assert_eq!(res.find(root), Some(0));
        assert_eq!(res.find(&root.join("a/nada")), None);
        assert_eq!(res.find(Path::new("/otra/parte")), None);
        let (_, vacia) = child(&res, 0, "vacia");
        assert_eq!((vacia.files, vacia.dirs, vacia.apparent), (0, 0, 0));

        // Los más grandes, en orden, con su ruta.
        assert_eq!(res.top.len(), 7);
        assert_eq!(res.top[0].name, "grande.bin");
        assert_eq!(res.top[0].apparent, 300_000);
        assert_eq!(res.top[0].dir, a_idx);
        assert_eq!(res.file_path(&res.top[0]), root.join("a/grande.bin"));
        assert!(res.top.windows(2).all(|w| w[0].size >= w[1].size));

        // Tipos: extensiones en minúsculas y lo raro, sin extensión.
        let ext = |name: &str| res.exts.iter().find(|e| e.0 == name).cloned().unwrap_or_else(|| panic!("falta el tipo {name}"));
        assert_eq!(ext("txt").2, 3);
        assert_eq!(ext("bin").2, 1);
        assert_eq!(ext("bin").1, blocks(&root.join("a/grande.bin")));
        assert_eq!(ext(NO_EXTENSION).2, 3);
        assert_eq!(res.exts.len(), 3);
        assert_eq!(res.exts[0].0, "bin");
        assert_eq!(res.exts.iter().map(|e| e.2).sum::<u64>(), r.files);

        // Contadores en vivo coherentes con el resultado.
        assert_eq!(progress.files.load(Ordering::SeqCst), 7);
        assert_eq!(progress.dirs.load(Ordering::SeqCst), 6);
        assert_eq!(progress.bytes.load(Ordering::SeqCst), res.nodes.iter().map(|n| n.own_size).sum::<u64>());
        assert!(lock(&progress.error).is_none());

        // Archivos de una carpeta, de mayor a menor y con límite.
        let here = res.files_in(0, 10);
        assert_eq!(here.len(), 3);
        assert_eq!(here[0].0, "suelto");
        assert!(here[0].2 > 1_600_000_000);
        assert_eq!(res.files_in(0, 1).len(), 1);
        assert!(res.files_in(0, 0).is_empty());
        assert!(res.files_in(9999, 10).is_empty());
        assert_eq!(res.files_in(a_idx, 10), vec![("grande.bin".to_string(), blocks(&root.join("a/grande.bin")), fs::metadata(root.join("a/grande.bin")).unwrap().mtime())]);
    }

    #[test]
    fn sparse_files_count_what_they_occupy() {
        let tmp = TempTree::new("disperso");
        let file = tmp.path().join("disco.img");
        let f = fs::File::create(&file).unwrap();
        f.set_len(64 * 1024 * 1024).unwrap();
        drop(f);
        let on_disk = blocks(&file);
        assert!(on_disk < 1024 * 1024, "el sistema de archivos temporal no admite archivos dispersos");

        let res = run(tmp.path()).1.unwrap();
        let r = &res.nodes[0];
        assert_eq!(r.apparent, 64 * 1024 * 1024);
        assert_eq!(r.own_size, on_disk);
        assert!(r.size < 1024 * 1024);
        assert_eq!(res.top[0].size, on_disk);
        assert_eq!(res.top[0].apparent, 64 * 1024 * 1024);
    }

    #[test]
    fn hard_links_count_once() {
        let tmp = TempTree::new("duros");
        let root = tmp.path();
        write(&root.join("uno/datos.bin"), 200_000);
        fs::create_dir_all(root.join("dos")).unwrap();
        fs::hard_link(root.join("uno/datos.bin"), root.join("dos/copia.bin")).unwrap();
        fs::hard_link(root.join("uno/datos.bin"), root.join("tercera.bin")).unwrap();

        let res = run(root).1.unwrap();
        let r = &res.nodes[0];
        assert_eq!(r.files, 3, "cada nombre cuenta como archivo");
        assert_eq!(r.apparent, 200_000, "el contenido se cuenta una sola vez");
        let data = blocks(&root.join("uno/datos.bin"));
        let dirs = blocks(root) + blocks(&root.join("uno")) + blocks(&root.join("dos"));
        assert_eq!(r.size, data + dirs);
        assert_eq!(res.top.len(), 1);
        assert_eq!(res.exts, vec![("bin".to_string(), data, 3)]);
    }

    #[test]
    fn symlinks_are_not_followed() {
        let tmp = TempTree::new("enlaces");
        let outside = TempTree::new("fuera");
        write(&outside.path().join("enorme.bin"), 500_000);
        let root = tmp.path();
        write(&root.join("real/a.txt"), 1_000);
        std::os::unix::fs::symlink(outside.path(), root.join("a-fuera")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("enorme.bin"), root.join("a-archivo")).unwrap();
        std::os::unix::fs::symlink(root, root.join("real/bucle")).unwrap();
        std::os::unix::fs::symlink("/no/existe", root.join("roto")).unwrap();

        let res = run(root).1.unwrap();
        let r = &res.nodes[0];
        assert_eq!((r.files, r.dirs, r.apparent), (1, 1, 1_000));
        assert_eq!(res.nodes.len(), 2);
        assert_eq!(res.errors, 0);
        assert!(res.files_in(0, 10).is_empty());
    }

    #[test]
    fn root_given_through_a_symlink() {
        let tmp = TempTree::new("raiz-enlace");
        let real = tmp.path().join("real");
        write(&real.join("sub/a.txt"), 123);
        let link = tmp.path().join("enlace");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let res = run(&link).1.unwrap();
        assert_eq!((res.nodes[0].files, res.nodes[0].dirs), (1, 1));
        let (sub, _) = child(&res, 0, "sub");
        assert_eq!(res.path_of(sub), link.join("sub"));
        assert_eq!(res.files_in(sub, 5).len(), 1);
    }

    #[test]
    fn unreadable_folders_are_counted() {
        let tmp = TempTree::new("permisos");
        let root = tmp.path();
        write(&root.join("visible/a.txt"), 100);
        write(&root.join("cerrada/secreto.txt"), 100);
        fs::set_permissions(root.join("cerrada"), fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(root.join("cerrada")).is_ok() {
            return; // con privilegios de administrador no hay nada que comprobar
        }
        let (progress, outcome) = run(root);
        let res = outcome.unwrap();
        assert_eq!(res.errors, 1);
        assert_eq!(progress.errors.load(Ordering::SeqCst), 1);
        assert_eq!((res.nodes[0].files, res.nodes[0].dirs), (1, 2));
        let (idx, closed) = child(&res, 0, "cerrada");
        assert_eq!(closed.files, 0);
        assert!(res.files_in(idx, 10).is_empty());
    }

    #[test]
    fn names_that_are_not_utf8() {
        let tmp = TempTree::new("nombres");
        let root = tmp.path();
        let dir_name = OsString::from_vec(b"carpeta-\xff\xfe".to_vec());
        let file_name = OsString::from_vec(b"foto-\xe9.JPG".to_vec());
        if fs::create_dir(root.join(&dir_name)).is_err() {
            return; // el sistema de archivos temporal exige nombres UTF-8
        }
        fs::write(root.join(&dir_name).join(&file_name), b"12345").unwrap();

        let res = run(root).1.unwrap();
        assert_eq!(res.errors, 0);
        let idx = res.nodes[0].children[0];
        assert_eq!(res.nodes[idx as usize].name, dir_name);
        assert!(res.nodes[idx as usize].display_name().starts_with("carpeta-"));
        assert!(res.path_of(idx).is_dir(), "la ruta reconstruida debe existir");
        assert_eq!(res.find(&root.join(&dir_name)), Some(idx));
        assert_eq!(res.top[0].name, file_name);
        assert!(res.file_path(&res.top[0]).is_file());
        assert_eq!(res.exts[0].0, "jpg");
        let here = res.files_in(idx, 10);
        assert_eq!(here.len(), 1);
        assert!(here[0].0.ends_with(".JPG"));
    }

    #[test]
    fn special_files_are_ignored() {
        let tmp = TempTree::new("especiales");
        let root = tmp.path();
        write(&root.join("normal.txt"), 10);
        let fifo = std::ffi::CString::new(root.join("tuberia").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` es una cadena C válida que vive durante la llamada.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let _socket = std::os::unix::net::UnixListener::bind(root.join("zocalo")).unwrap();

        let res = run(root).1.unwrap();
        assert_eq!(res.nodes[0].files, 1);
        assert_eq!(res.top.len(), 1);
        assert_eq!(res.files_in(0, 10).len(), 1);
    }

    #[test]
    fn root_errors_are_explained() {
        let tmp = TempTree::new("errores");
        let (progress, outcome) = run(&tmp.path().join("no-existe"));
        let message = outcome.unwrap_err();
        assert!(message.contains("no existe"), "{message}");
        assert!(progress.done.load(Ordering::SeqCst));
        assert!(lock(&progress.result).is_none());

        write(&tmp.path().join("archivo"), 1);
        let message = run(&tmp.path().join("archivo")).1.unwrap_err();
        assert!(message.contains("no es una carpeta"), "{message}");

        let closed = tmp.path().join("cerrada");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&closed).is_err() {
            let message = run(&closed).1.unwrap_err();
            assert!(message.contains("permiso"), "{message}");
        }
    }

    #[test]
    fn stopping_gives_a_partial_result() {
        let tmp = TempTree::new("parada");
        write(&tmp.path().join("a/b/c.txt"), 10);
        // Parado desde el principio: no se recorre nada y se marca como parcial.
        let progress = Arc::new(Progress::default());
        scan(tmp.path().to_path_buf(), progress.clone(), Arc::new(AtomicBool::new(true)));
        wait(&progress);
        let res = lock(&progress.result).clone().unwrap();
        assert!(res.cancelled);
        assert!(progress.cancelled.load(Ordering::SeqCst));
        assert_eq!(res.nodes.len(), 1);
        assert_eq!(res.nodes[0].files, 0);
        assert!(lock(&progress.error).is_none());
    }

    #[test]
    fn stopping_midway_is_quick() {
        let tmp = TempTree::new("parada-rapida");
        for i in 0..40 {
            for j in 0..25 {
                write(&tmp.path().join(format!("d{i}/s{j}/f.txt")), 1);
            }
        }
        let progress = Arc::new(Progress::default());
        let stop = Arc::new(AtomicBool::new(false));
        scan(tmp.path().to_path_buf(), progress.clone(), stop.clone());
        while progress.dirs.load(Ordering::SeqCst) < 20 && !progress.done.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        stop.store(true, Ordering::SeqCst);
        let asked = Instant::now();
        wait(&progress);
        assert!(asked.elapsed() < Duration::from_secs(2));
        let res = lock(&progress.result).clone().unwrap();
        // Según la carrera, puede haber terminado antes de la parada; si no, es parcial.
        if res.cancelled {
            assert!(res.nodes[0].files < 1000);
        } else {
            assert_eq!(res.nodes[0].files, 1000);
        }
        assert_eq!(res.nodes[0].files, res.nodes.iter().map(|n| n.own_files).sum::<u64>());
    }

    #[test]
    fn many_folders_in_parallel() {
        let tmp = TempTree::new("paralelo");
        let mut expected = 0u64;
        for i in 0..30 {
            for j in 0..20 {
                let n = (i * 7 + j * 3) % 5 + 1;
                for k in 0..n {
                    write(&tmp.path().join(format!("n{i}/m{j}/f{k}.dat")), 100 + k);
                    expected += 100 + k as u64;
                }
            }
        }
        for _ in 0..5 {
            let res = run(tmp.path()).1.unwrap();
            assert_eq!(res.nodes[0].apparent, expected);
            assert_eq!(res.nodes[0].dirs, 30 + 30 * 20);
            assert_eq!(res.nodes.len(), 1 + 30 + 600);
            // Todo hijo tiene índice mayor que su padre y aparece una sola vez.
            let mut seen = vec![false; res.nodes.len()];
            for (i, n) in res.nodes.iter().enumerate() {
                for &c in &n.children {
                    assert!(c as usize > i);
                    assert_eq!(res.nodes[c as usize].parent as usize, i);
                    assert!(!std::mem::replace(&mut seen[c as usize], true));
                }
            }
            assert!(seen.iter().skip(1).all(|&s| s));
            assert!(!res.cancelled);
        }
    }

    #[test]
    fn top_list_is_limited() {
        let tmp = TempTree::new("mayores");
        for i in 0..(TOP_FILES + 50) {
            write(&tmp.path().join(format!("c{}/f{i}", i % 7)), if i == 77 { 100_000 } else { 1 });
        }
        let res = run(tmp.path()).1.unwrap();
        assert_eq!(res.top.len(), TOP_FILES);
        assert_eq!(res.top[0].name, "f77");
        assert_eq!(res.nodes[0].files, (TOP_FILES + 50) as u64);
    }

    #[test]
    fn other_filesystems_are_not_entered() {
        // Punto de montaje real dentro de una carpeta pequeña de otro sistema de archivos.
        let (parent, mounted) = (Path::new("/sys/fs"), Path::new("/sys/fs/cgroup"));
        let (Ok(a), Ok(b)) = (fs::metadata(parent), fs::metadata(mounted)) else { return };
        if a.dev() == b.dev() {
            return;
        }
        let res = run(parent).1.unwrap();
        assert!(res.other_fs >= 1);
        assert!(res.nodes[0].children.iter().all(|&c| res.nodes[c as usize].name != "cgroup"));
        assert!(res.find(mounted).is_none());
    }

    #[test]
    fn mount_table_is_parsed() {
        let table = b"36 28 0:31 / /mnt/con\\040espacio rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
            37 28 0:32 /sub /datos/copia rw - ext4 /dev/sda1 rw\n\
            38 1 0:33 / / rw - ext4 /dev/sda1 rw\n\
            linea rara\n\
            x y 0:34 / /sin/numeros rw - ext4 /dev/sda1 rw\n";
        let mounts = parse_mounts(table);
        assert_eq!(mounts.len(), 3);
        assert_eq!((mounts[1].id, mounts[1].parent, mounts[1].point.as_path()), (37, 28, Path::new("/datos/copia")));
        let points = visible_mount_points(table);
        assert_eq!(points.len(), 3);
        assert!(points.contains(Path::new("/mnt/con espacio")));
        assert!(points.contains(Path::new("/datos/copia")));
        assert_eq!(unescape_mount(b"a\\134b\\011c\\0"), b"a\\b\tc\\0");
        assert_eq!(unescape_mount(b"\\999\\04"), b"\\999\\04");
        assert_eq!(unescape_mount(b"fin\\040"), b"fin ");
        let real = fs::read("/proc/self/mountinfo").map(|data| visible_mount_points(&data)).unwrap_or_default();
        if !real.is_empty() {
            assert!(real.contains(Path::new("/")));
        }
        // La tabla de una carpeta sin montajes dentro está vacía; la de una ruta que no existe, también.
        let tmp = TempTree::new("sin-montajes");
        assert!(mount_table(tmp.path()).is_empty());
        assert!(mount_table(&tmp.path().join("no-existe")).is_empty());
    }

    #[test]
    fn done_is_published_even_if_the_thread_fails() {
        let progress = Arc::new(Progress::default());
        let inner = progress.clone();
        let outcome = std::thread::spawn(move || {
            let _finish = Finish(inner);
            panic!("fallo provocado por el test");
        })
        .join();
        assert!(outcome.is_err());
        assert!(progress.done.load(Ordering::SeqCst));
        assert_eq!(lock(&progress.error).as_deref(), Some(INTERNAL_ERROR));
        // Un cerrojo envenenado no impide seguir usándolo.
        let poisoned = Arc::new(Mutex::new(1));
        let p = poisoned.clone();
        let _ = std::thread::spawn(move || {
            let _held = p.lock().unwrap();
            panic!("fallo provocado por el test");
        })
        .join();
        assert_eq!(*lock(&poisoned), 1);
    }

    #[test]
    fn extensions() {
        let ext = |name: &str| extension_of(OsStr::new(name));
        assert_eq!(ext("Foto.JPG"), "jpg");
        assert_eq!(ext("archivo.tar.gz"), "gz");
        assert_eq!(ext("copia.c++"), "c++");
        assert_eq!(ext(".bashrc"), NO_EXTENSION);
        assert_eq!(ext("Makefile"), NO_EXTENSION);
        assert_eq!(ext("termina."), NO_EXTENSION);
        assert_eq!(ext("informe.de ventas"), NO_EXTENSION);
        assert_eq!(ext("x.unaextensiondemasiadolarga"), NO_EXTENSION);
        assert_eq!(ext("..oculto.txt"), "txt");
        assert_eq!(extension_of(OsStr::from_bytes(b"a.\xff\xfe")), NO_EXTENSION);
    }

    fn overlap(a: &RectF, b: &RectF) -> f32 {
        let w = a.right().min(b.right()) - a.x.max(b.x);
        let h = a.bottom().min(b.bottom()) - a.y.max(b.y);
        if w > 0.0 && h > 0.0 {
            w * h
        } else {
            0.0
        }
    }

    #[test]
    fn squarify_fills_the_rectangle_without_overlap() {
        let rect = RectF::new(10.0, 20.0, 640.0, 360.0);
        let cases: Vec<Vec<f64>> = vec![
            vec![6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0],
            vec![1.0],
            vec![1000.0, 1.0, 1.0, 1.0],
            (1..=200).rev().map(f64::from).collect(),
            vec![5.0; 37],
        ];
        for values in cases {
            let items: Vec<(usize, f64)> = values.iter().copied().enumerate().collect();
            let total: f64 = values.iter().sum();
            let out = squarify(&items, rect);
            assert_eq!(out.len(), items.len());
            let mut area = 0.0f64;
            for (n, (k, r)) in out.iter().enumerate() {
                assert_eq!(*k, n, "se conserva el orden");
                assert!(r.w >= 0.0 && r.h >= 0.0);
                assert!(r.x >= rect.x - 0.01 && r.y >= rect.y - 0.01 && r.right() <= rect.right() + 0.01 && r.bottom() <= rect.bottom() + 0.01, "{r:?} se sale");
                let expected = values[*k] / total * f64::from(rect.area());
                assert!((f64::from(r.area()) - expected).abs() <= expected * 0.02 + 2.0, "área {} en vez de {expected}", r.area());
                area += f64::from(r.area());
                for (_, other) in &out[n + 1..] {
                    assert!(overlap(r, other) < 0.5, "{r:?} pisa a {other:?}");
                }
            }
            assert!((area - f64::from(rect.area())).abs() < f64::from(rect.area()) * 0.001);
        }
    }

    #[test]
    fn squarify_keeps_cells_reasonably_square() {
        let items: Vec<(usize, f64)> = [6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0].iter().copied().enumerate().collect();
        let out = squarify(&items, RectF::new(0.0, 0.0, 600.0, 400.0));
        // Reparto de referencia del algoritmo para estos valores: primera columna con los dos mayores.
        assert_eq!(out[0].1, RectF::new(0.0, 0.0, 300.0, 200.0));
        assert_eq!(out[1].1, RectF::new(0.0, 200.0, 300.0, 200.0));
        for (_, r) in &out {
            let ratio = (r.w / r.h).max(r.h / r.w);
            assert!(ratio < 3.0, "cuadro demasiado alargado: {r:?}");
        }
    }

    #[test]
    fn squarify_edge_cases() {
        let rect = RectF::new(0.0, 0.0, 100.0, 50.0);
        assert!(squarify(&[], rect).is_empty());
        assert!(squarify(&[(0, 0.0), (1, -3.0), (2, f64::NAN)], rect).is_empty());
        assert!(squarify(&[(0, 1.0)], RectF::new(0.0, 0.0, 0.5, 50.0)).is_empty());
        assert!(squarify(&[(0, 1.0)], RectF::new(0.0, 0.0, f32::NAN, 50.0)).is_empty());
        let out = squarify(&[(7, 0.0), (9, 2.0), (3, f64::INFINITY), (4, 2.0)], rect);
        assert_eq!(out.iter().map(|o| o.0).collect::<Vec<_>>(), vec![9, 4]);
        assert_eq!(out[0].1, RectF::new(0.0, 0.0, 50.0, 50.0));
        assert_eq!(out[1].1, RectF::new(50.0, 0.0, 50.0, 50.0));
        assert!(out[0].1.contains(10.0, 10.0) && !out[0].1.contains(50.0, 10.0));
        // Valores enormes y diminutos a la vez no producen cuadros inválidos.
        let out = squarify(&[(0, 1e18), (1, 1.0), (2, 1e-9)], rect);
        assert!(out.iter().all(|(_, r)| r.w.is_finite() && r.h.is_finite() && r.w >= 0.0 && r.h >= 0.0));
    }

    // ------------------------------------------------------------ casos de la revisión

    /// Análisis en este mismo hilo, eligiendo si se usa el identificador de montaje.
    fn run_direct(root: &Path, allow_statx: bool) -> (Progress, ScanResult) {
        let progress = Progress::default();
        let res = run_scan(root, &progress, &AtomicBool::new(false), allow_statx).unwrap();
        (progress, res)
    }

    fn shared_for<'a>(root: &'a Path, progress: &'a Progress, stop: &'a AtomicBool, mounts: MountTable) -> Shared<'a> {
        let (st, use_statx) = probe(open_dir(root, true).unwrap().as_raw_fd(), true).unwrap();
        Shared {
            root,
            root_dev: st.dev,
            root_mnt: st.mnt,
            use_statx,
            mounts,
            queue: Mutex::new(Queue { jobs: Vec::new(), pending: 0, aborted: false }),
            wake: Condvar::new(),
            nodes: Mutex::new(vec![DirNode { name: root.as_os_str().to_os_string(), parent: 0, size: 0, apparent: 0, files: 0, dirs: 0, own_files: 0, own_size: 0, modified: 0, children: Vec::new() }]),
            links: Mutex::new(HashSet::new()),
            other_fs: AtomicU64::new(0),
            nested: AtomicU64::new(0),
            progress,
            stop,
        }
    }

    #[test]
    fn both_ways_of_reading_agree() {
        let tmp = TempTree::new("consultas");
        let root = tmp.path();
        write(&root.join("a/uno.bin"), 70_000);
        write(&root.join("a/b/dos.txt"), 3_000);
        write(&root.join("tres"), 9);
        fs::hard_link(root.join("tres"), root.join("a/tres-otra-vez")).unwrap();
        std::os::unix::fs::symlink(root, root.join("a/bucle")).unwrap();

        let (_, modern) = run_direct(root, true);
        let (_, classic) = run_direct(root, false);
        for res in [&modern, &classic] {
            assert_eq!((res.errors, res.other_fs, res.nested_volumes), (0, 0, 0));
            assert_eq!((res.nodes[0].files, res.nodes[0].dirs, res.nodes[0].apparent), (4, 2, 73_009));
        }
        assert_eq!(modern.nodes[0].size, classic.nodes[0].size);
        assert_eq!(modern.nodes[0].modified, classic.nodes[0].modified);
        assert_eq!(modern.nodes[0].modified, fs::metadata(root.join("a/b/dos.txt")).unwrap().mtime().max(fs::metadata(root).unwrap().mtime()).max(modern.nodes[0].modified));
        assert_eq!(modern.exts, classic.exts);
        // Los datos de una entrada coinciden con los de la biblioteca estándar.
        let dir = open_dir(&root.join("a"), false).unwrap();
        let md = fs::symlink_metadata(root.join("a/uno.bin")).unwrap();
        for use_statx in [true, false] {
            let Ok(st) = stat_at(dir.as_raw_fd(), c"uno.bin", use_statx) else {
                assert!(use_statx, "la consulta clásica tiene que funcionar siempre");
                continue;
            };
            assert!(st.is_file() && !st.is_dir());
            assert_eq!((st.size, st.allocated(), st.mtime, st.nlink, st.ino), (md.len(), md.blocks() * 512, md.mtime(), md.nlink(), md.ino()));
            assert_eq!(st.mnt.is_some(), use_statx && st.mnt.is_some());
            let link = stat_at(dir.as_raw_fd(), c"bucle", use_statx).unwrap();
            assert!(!link.is_dir() && !link.is_file(), "los enlaces simbólicos no se siguen");
        }
    }

    #[test]
    fn hidden_mounts_are_not_mount_points() {
        // /h/a/b se montó primero y luego quedó tapado por el montaje de /h/a; lo que
        // cuelga de él (/h/a/b/c) también. /h/x está montado dos veces, una sobre otra.
        let table = b"20 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
            30 20 0:40 / /h/a/b rw - tmpfs tmpfs rw\n\
            31 30 0:41 / /h/a/b/c rw - tmpfs tmpfs rw\n\
            32 20 0:42 / /h/a rw - tmpfs tmpfs rw\n\
            33 32 0:43 / /h/a/dentro rw - tmpfs tmpfs rw\n\
            34 20 0:44 / /h/x rw - tmpfs tmpfs rw\n\
            35 34 0:45 / /h/x rw - tmpfs tmpfs rw\n\
            36 20 0:46 / /h/ab rw - tmpfs tmpfs rw\n";
        let points = visible_mount_points(table);
        let mut shown: Vec<&str> = points.iter().map(|p| p.to_str().unwrap()).collect();
        shown.sort_unstable();
        assert_eq!(shown, vec!["/", "/h/a", "/h/a/dentro", "/h/ab", "/h/x"]);

        let under = mounts_under(Path::new("/h"), &points);
        assert_eq!(under.len(), 2);
        let names = |dir: &str| {
            let mut names: Vec<&str> = under[Path::new(dir)].iter().map(|n| n.to_str().unwrap()).collect();
            names.sort_unstable();
            names
        };
        assert_eq!(names(""), vec!["a", "ab", "x"]);
        assert_eq!(names("a"), vec!["dentro"]);
        // La propia raíz del análisis no cuenta, ni lo que queda fuera de ella.
        let under = mounts_under(Path::new("/h/a"), &points);
        assert_eq!(under.len(), 1);
        assert!(under[Path::new("")].contains(OsStr::new("dentro")));
        assert!(mounts_under(Path::new("/otra"), &points).is_empty());
    }

    #[test]
    fn known_mount_points_are_skipped_without_touching_them() {
        let tmp = TempTree::new("tabla");
        let root = tmp.path();
        write(&root.join("normal/a.txt"), 10);
        write(&root.join("montada/b.txt"), 10);
        write(&root.join("normal/montado.bin"), 10);
        // Sin permisos: si se llegara a abrir o a recorrer, contaría como error.
        fs::set_permissions(root.join("montada"), fs::Permissions::from_mode(0o000)).unwrap();
        let mut mounts = MountTable::new();
        mounts.entry(PathBuf::new()).or_default().insert(OsString::from("montada"));
        mounts.entry(PathBuf::from("normal")).or_default().insert(OsString::from("montado.bin"));
        mounts.entry(PathBuf::from("otra")).or_default().insert(OsString::from("a.txt"));

        let (progress, stop) = (Progress::default(), AtomicBool::new(false));
        let shared = shared_for(root, &progress, &stop, mounts);
        let mut local = Tally::default();
        let (jobs, complete) = read_dir(&shared, 0, root, &mut local);
        assert!(complete);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].1, root.join("normal"));
        assert_eq!(shared.other_fs.load(Ordering::SeqCst), 1);
        let (jobs, _) = read_dir(&shared, jobs[0].0, &jobs[0].1, &mut local);
        assert!(jobs.is_empty());
        assert_eq!(shared.other_fs.load(Ordering::SeqCst), 2);
        assert_eq!(progress.files.load(Ordering::SeqCst), 1, "solo a.txt");
        assert_eq!(progress.errors.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn where_an_entry_belongs() {
        let (progress, stop) = (Progress::default(), AtomicBool::new(false));
        let tmp = TempTree::new("lugar");
        let mut shared = shared_for(tmp.path(), &progress, &stop, MountTable::new());
        let entry = |mode: u32, dev: u64, mnt: Option<u64>| Stat { mode, nlink: 1, ino: 1, dev, size: 0, blocks: 0, mtime: 0, mnt };
        (shared.root_dev, shared.root_mnt) = (7, Some(100));
        assert_eq!(shared.place(&entry(libc::S_IFDIR, 7, Some(100))), Place::Inside);
        assert_eq!(shared.place(&entry(libc::S_IFREG, 7, Some(100))), Place::Inside);
        // Otro montaje, aunque sea del mismo dispositivo.
        assert_eq!(shared.place(&entry(libc::S_IFDIR, 7, Some(101))), Place::Mounted);
        assert_eq!(shared.place(&entry(libc::S_IFREG, 7, Some(101))), Place::Mounted);
        assert_eq!(shared.place(&entry(libc::S_IFREG, 9, Some(101))), Place::Mounted);
        // Mismo montaje y otro dispositivo: subvolumen si es carpeta; en un archivo es normal.
        assert_eq!(shared.place(&entry(libc::S_IFDIR, 9, Some(100))), Place::Nested);
        assert_eq!(shared.place(&entry(libc::S_IFREG, 9, Some(100))), Place::Inside);
        // Sistemas sin identificador de montaje: solo queda el dispositivo de las carpetas.
        shared.root_mnt = None;
        assert_eq!(shared.place(&entry(libc::S_IFDIR, 9, None)), Place::Mounted);
        assert_eq!(shared.place(&entry(libc::S_IFDIR, 7, None)), Place::Inside);
        assert_eq!(shared.place(&entry(libc::S_IFREG, 9, None)), Place::Inside);
        shared.root_mnt = Some(100);
        assert_eq!(shared.place(&entry(libc::S_IFDIR, 9, None)), Place::Mounted);
    }

    const NS_ROOT: &str = "DISKNOVA_TEST_MONTAJES";
    const NS_STARTED: &str = "espacio-privado-iniciado";
    const NS_SKIPPED: &str = "espacio-privado-sin-montajes";

    fn mount(source: &Path, target: &Path, bind: bool) -> bool {
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        let (source, target) = (c(source), c(target));
        // SAFETY: cadenas C válidas durante la llamada. Solo se usa dentro del espacio
        // de nombres privado del test, sobre su carpeta temporal.
        let rc = unsafe {
            if bind {
                libc::mount(source.as_ptr(), target.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null())
            } else {
                libc::mount(c"tmpfs".as_ptr(), target.as_ptr(), c"tmpfs".as_ptr(), 0, std::ptr::null())
            }
        };
        rc == 0
    }

    /// Montajes de verdad dentro del árbol. Para no necesitar privilegios ni tocar el
    /// sistema, el test se relanza a sí mismo en un espacio de nombres privado, donde
    /// los montajes solo existen para ese proceso y desaparecen con él. Si el equipo no
    /// lo permite, no se comprueba nada.
    #[test]
    fn real_mounts_inside_the_tree() {
        if let Some(root) = std::env::var_os(NS_ROOT) {
            real_mounts_in_private_namespace(Path::new(&root));
            return;
        }
        let tmp = TempTree::new("montajes");
        let me = std::env::current_exe().unwrap();
        let run = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount"])
            .arg(me)
            .args(["--exact", "usage::tests::real_mounts_inside_the_tree", "--nocapture", "--test-threads=1"])
            .env(NS_ROOT, tmp.path())
            .output();
        let Ok(run) = run else { return };
        let text = format!("{}{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));
        if !text.contains(NS_STARTED) || text.contains(NS_SKIPPED) {
            eprintln!("montajes reales sin comprobar: este equipo no permite espacios de nombres privados");
            return;
        }
        assert!(run.status.success(), "{text}");
    }

    fn real_mounts_in_private_namespace(base: &Path) {
        eprintln!("{NS_STARTED}");
        let covered = base.join("h/a/b");
        fs::create_dir_all(&covered).unwrap();
        if !mount(Path::new("tmpfs"), &covered, false) {
            eprintln!("{NS_SKIPPED}");
            return;
        }
        // 1. Un montaje tapado por otro posterior en la carpeta de arriba: en su ruta
        //    hay ahora una carpeta normal, que tiene que contarse.
        write(&covered.join("tapado.bin"), 50_000);
        assert!(mount(Path::new("tmpfs"), &base.join("h/a"), false));
        write(&covered.join("visible.bin"), 100_000);
        for allow_statx in [true, false] {
            let (_, res) = run_direct(&base.join("h/a"), allow_statx);
            assert_eq!((res.nodes[0].files, res.nodes[0].dirs, res.nodes[0].apparent, res.other_fs, res.errors), (1, 1, 100_000, 0, 0), "tapado, consulta moderna: {allow_statx}");
            let (_, res) = run_direct(&base.join("h"), allow_statx);
            assert_eq!((res.nodes[0].files, res.nodes[0].dirs, res.other_fs), (0, 0, 1), "desde fuera, consulta moderna: {allow_statx}");
        }

        // 2. Montajes normales: otro sistema de archivos y otra vista del mismo.
        let tree = base.join("tree");
        write(&tree.join("x.txt"), 1_000);
        write(&tree.join("orig/datos.bin"), 20_000);
        fs::create_dir_all(tree.join("copia")).unwrap();
        fs::create_dir_all(tree.join("otro")).unwrap();
        assert!(mount(&tree.join("orig"), &tree.join("copia"), true));
        assert!(mount(Path::new("tmpfs"), &tree.join("otro"), false));
        write(&tree.join("otro/ajeno.bin"), 30_000);
        let link = base.join("enlace");
        std::os::unix::fs::symlink(&tree, &link).unwrap();
        for allow_statx in [true, false] {
            for root in [&tree, &link] {
                let (_, res) = run_direct(root, allow_statx);
                assert_eq!((res.nodes[0].files, res.nodes[0].dirs, res.nodes[0].apparent, res.other_fs, res.nested_volumes), (2, 1, 21_000, 2, 0), "normales, consulta moderna: {allow_statx}");
                assert!(res.find(&root.join("copia")).is_none() && res.find(&root.join("otro")).is_none());
            }
        }

        // 3. Un archivo de otro sistema de archivos montado sobre un archivo del árbol.
        let outside = base.join("fuera");
        fs::create_dir_all(&outside).unwrap();
        assert!(mount(Path::new("tmpfs"), &outside, false));
        write(&outside.join("grande.bin"), 300_000);
        write(&tree.join("orig/montado.bin"), 1);
        let before = run_direct(&tree, true).1;
        assert_eq!(before.nodes[0].files, 3);
        assert!(mount(&outside.join("grande.bin"), &tree.join("orig/montado.bin"), true));
        assert_eq!(fs::metadata(tree.join("orig/montado.bin")).unwrap().len(), 300_000);
        for allow_statx in [true, false] {
            let (_, res) = run_direct(&tree, allow_statx);
            assert_eq!((res.nodes[0].files, res.nodes[0].apparent, res.other_fs), (2, 21_000, 3), "archivo montado, consulta moderna: {allow_statx}");
            assert!(res.top.iter().all(|f| f.name != "montado.bin"));
            assert!(res.nodes[0].size < before.nodes[0].size);
        }
        let res = run_direct(&tree, true).1;
        if probe(open_dir(&tree, true).unwrap().as_raw_fd(), true).unwrap().0.mnt.is_some() {
            let (orig, _) = child(&res, 0, "orig");
            let listing = res.list_files(orig, 10);
            assert_eq!(listing.files.iter().map(|f| f.display_name()).collect::<Vec<_>>(), vec!["datos.bin"]);
            assert_eq!(listing.total, 1);
        }
    }

    #[test]
    fn folder_listing_has_real_names_links_and_total() {
        let tmp = TempTree::new("lista");
        let outside = TempTree::new("lista-fuera");
        let root = tmp.path();
        write(&outside.path().join("datos"), 100_000);
        fs::create_dir(root.join("dir")).unwrap();
        fs::hard_link(outside.path().join("datos"), root.join("dir/l1")).unwrap();
        fs::hard_link(outside.path().join("datos"), root.join("dir/l2")).unwrap();
        write(&root.join("dir/solo.txt"), 10);
        let odd = OsString::from_vec(b"raro-\xff.dat".to_vec());
        let odd_made = fs::write(root.join("dir").join(&odd), vec![1u8; 20_000]).is_ok();

        let res = run(root).1.unwrap();
        let (dir, node) = child(&res, 0, "dir");
        let shared_size = blocks(&root.join("dir/l1"));
        let listing = res.list_files(dir, 100);
        assert!(!listing.unreadable && !listing.truncated());
        assert_eq!(listing.total, node.own_files);
        assert_eq!(listing.files.len() as u64, node.own_files);
        assert_eq!(listing.files[0].name, "l1");
        assert_eq!(listing.files[1].name, "l2");
        assert_eq!((listing.files[0].size, listing.files[0].apparent, listing.files[0].links), (shared_size, 100_000, 3));
        assert_eq!(listing.files[1].links, 3);
        let alone = listing.files.iter().find(|f| f.name == "solo.txt").unwrap();
        assert_eq!((alone.links, alone.apparent, alone.modified), (1, 10, fs::metadata(root.join("dir/solo.txt")).unwrap().mtime()));
        // El análisis cuenta el contenido compartido una vez; la lista, en cada nombre.
        let listed: u64 = listing.files.iter().map(|f| f.size).sum();
        assert_eq!(listed, node.own_size + shared_size);
        // Con el nombre real se llega al archivo aunque no sea UTF-8.
        if odd_made {
            let file = listing.files.iter().find(|f| f.name == odd).expect("falta el archivo de nombre raro");
            assert_eq!(fs::read(res.path_of(dir).join(&file.name)).unwrap().len(), 20_000);
            assert!(file.display_name().starts_with("raro-"));
        }
        // Lista cortada: se sabe cuántos hay en total.
        let short = res.list_files(dir, 1);
        assert_eq!(short.files.len(), 1);
        assert_eq!(short.total, node.own_files);
        assert!(short.truncated());
        let none = res.list_files(dir, 0);
        assert!(none.files.is_empty() && none.total == node.own_files);
        // La versión resumida da lo mismo, con nombres para mostrar.
        let brief = res.files_in(dir, 2);
        assert_eq!(brief, vec![("l1".to_string(), shared_size, listing.files[0].modified), ("l2".to_string(), shared_size, listing.files[1].modified)]);
        // Carpeta que ya no existe o índice inválido.
        fs::remove_dir_all(root.join("dir")).unwrap();
        let gone = res.list_files(dir, 10);
        assert!(gone.unreadable && gone.files.is_empty() && gone.total == 0);
        assert_eq!(res.list_files(9999, 10), DirListing::default());
    }

    #[test]
    fn huge_listing_keeps_the_biggest() {
        let tmp = TempTree::new("lista-grande");
        for i in 0..5000 {
            write(&tmp.path().join(format!("f{i:04}")), if i == 4321 { 50_000 } else { 0 });
        }
        let res = run(tmp.path()).1.unwrap();
        let listing = res.list_files(0, 3);
        assert_eq!(listing.total, 5000);
        assert_eq!(listing.files.len(), 3);
        assert_eq!(listing.files[0].name, "f4321");
        assert_eq!(listing.files[1].name, "f0000");
    }

    #[test]
    fn vanished_folders_are_not_errors() {
        let tmp = TempTree::new("desaparece");
        let root = tmp.path();
        write(&root.join("queda/a.txt"), 1);
        fs::write(root.join("archivo"), b"x").unwrap();
        std::os::unix::fs::symlink(root.join("queda"), root.join("enlace")).unwrap();
        let (progress, stop) = (Progress::default(), AtomicBool::new(false));
        let shared = shared_for(root, &progress, &stop, MountTable::new());
        let mut local = Tally::default();
        // Una carpeta encolada que ya no está, o que han cambiado por un archivo o un enlace.
        for name in ["borrada", "archivo", "enlace"] {
            let (jobs, complete) = read_dir(&shared, 1, &root.join(name), &mut local);
            assert!(jobs.is_empty() && complete);
        }
        assert_eq!(progress.errors.load(Ordering::SeqCst), 0);
        assert_eq!(progress.files.load(Ordering::SeqCst), 0, "no se entra por el enlace");
        // Sin permiso sí es un error.
        fs::create_dir(root.join("cerrada")).unwrap();
        fs::set_permissions(root.join("cerrada"), fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(root.join("cerrada")).is_err() {
            read_dir(&shared, 1, &root.join("cerrada"), &mut local);
            assert_eq!(progress.errors.load(Ordering::SeqCst), 1);
        }

        // Y con un árbol que cambia mientras se analiza no aparece ningún error.
        let busy = TempTree::new("cambia");
        for i in 0..20 {
            write(&busy.path().join(format!("fijo{i}/f.txt")), 1);
        }
        let halt = Arc::new(AtomicBool::new(false));
        let (halt2, base) = (halt.clone(), busy.path().to_path_buf());
        let churn = std::thread::spawn(move || {
            let mut n = 0u32;
            while !halt2.load(Ordering::SeqCst) {
                let dir = base.join(format!("va-y-viene-{}", n % 8));
                let _ = fs::create_dir_all(dir.join("dentro"));
                let _ = fs::write(dir.join("dentro/f"), b"x");
                let _ = fs::remove_dir_all(&dir);
                n += 1;
            }
        });
        let mut errors = 0;
        for _ in 0..150 {
            let res = run(busy.path()).1.unwrap();
            errors += res.errors;
            assert!(res.nodes[0].files >= 20);
        }
        halt.store(true, Ordering::SeqCst);
        churn.join().unwrap();
        assert_eq!(errors, 0);
    }

    #[test]
    fn very_deep_trees_are_read_whole() {
        const LEVELS: usize = 30;
        let tmp = TempTree::new("profundo");
        let name = std::ffi::CString::new("n".repeat(200)).unwrap();
        // Se crea carpeta a carpeta, porque la ruta completa (unos 6000 bytes) no se
        // puede usar de una vez.
        let mut dir = open_dir(tmp.path(), true).unwrap();
        for _ in 0..LEVELS {
            // SAFETY: descriptor y cadenas C válidos durante las llamadas.
            unsafe {
                assert_eq!(libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o755), 0);
                let file = libc::openat(dir.as_raw_fd(), c"f.txt".as_ptr(), libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC, 0o644);
                assert!(file >= 0);
                assert_eq!(libc::write(file, b"abc".as_ptr().cast(), 3), 3);
                libc::close(file);
            }
            dir = open_at(dir.as_raw_fd(), &name, libc::O_RDONLY | libc::O_DIRECTORY).unwrap();
        }
        drop(dir);

        for allow_statx in [true, false] {
            let (_, res) = run_direct(tmp.path(), allow_statx);
            assert_eq!(res.errors, 0);
            assert_eq!((res.nodes[0].dirs, res.nodes[0].files, res.nodes[0].apparent), (LEVELS as u64, LEVELS as u64, 3 * LEVELS as u64));
        }
        let res = run(tmp.path()).1.unwrap();
        let deepest = (res.nodes.len() - 1) as u32;
        assert!(res.path_of(deepest).as_os_str().len() > 4096 + 1000);
        assert!(fs::read_dir(res.path_of(deepest)).is_err(), "el sistema no admite la ruta entera de una vez");
        // La lista de archivos también llega hasta allí (la última carpeta está vacía).
        assert_eq!(res.list_files(deepest, 10), DirListing::default());
        let last_with_file = res.nodes[deepest as usize].parent;
        let listing = res.list_files(last_with_file, 10);
        assert_eq!((listing.total, listing.unreadable), (1, false));
        assert_eq!(listing.files[0].name, "f.txt");
        // Una ruta absoluta y otra relativa, por tramos.
        let long = res.path_of(deepest);
        assert!(open_dir(&long, false).is_ok());
        assert_eq!(open_dir(&long.join("no-existe"), false).unwrap_err().raw_os_error(), Some(libc::ENOENT));
    }

    #[test]
    fn root_errors_are_in_plain_words() {
        let tmp = TempTree::new("errores-raiz");
        let (a, b) = (tmp.path().join("bucle-a"), tmp.path().join("bucle-b"));
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        let message = run(&a).1.unwrap_err();
        assert!(message.contains("bucle de enlaces"), "{message}");
        let message = run(&tmp.path().join("n".repeat(300))).1.unwrap_err();
        assert!(message.contains("demasiado largo"), "{message}");
        let message = run(&tmp.path().join("con\0nulo")).1.unwrap_err();
        assert!(message.contains("no es válida"), "{message}");

        let root = Path::new("/datos/fotos");
        let codes = [libc::ENOENT, libc::EACCES, libc::EPERM, libc::ENOTDIR, libc::ELOOP, libc::ENAMETOOLONG, libc::EINVAL, libc::EIO, libc::ESTALE, libc::ENOTCONN, libc::EHOSTDOWN, libc::EMFILE, libc::EBUSY, 9999];
        for code in codes {
            let e = io::Error::from_raw_os_error(code);
            let message = root_error(root, &e);
            assert!(message.contains("«/datos/fotos»"), "{message}");
            assert!(!message.contains("os error") && !message.contains(&e.to_string()), "texto del sistema sin traducir: {message}");
            assert!(message.ends_with('.'));
        }
        assert!(root_error(root, &io::Error::from_raw_os_error(libc::EIO)).contains("dañado"));
        assert!(root_error(root, &io::Error::from_raw_os_error(libc::ESTALE)).contains("ya no responde"));
        assert!(root_error(root, &io::Error::from_raw_os_error(libc::EBUSY)).contains(&format!("código de error {}", libc::EBUSY)));
        assert!(!root_error(root, &io::Error::other("raro")).contains("raro"));
    }

    #[test]
    fn a_failing_worker_ends_the_scan_with_an_error() {
        let tmp = TempTree::new("fallo");
        let bad = format!("provoca-el-fallo-{}", std::process::id());
        for i in 0..60 {
            for j in 0..10 {
                write(&tmp.path().join(format!("d{i}/s{j}/f.txt")), 1);
            }
        }
        write(&tmp.path().join("d30/s5").join(&bad).join("f.txt"), 1);
        // Sin el fallo provocado, el árbol se analiza bien.
        assert_eq!(run(tmp.path()).1.unwrap().nodes[0].files, 601);

        *lock(&FAIL_ON) = Some(OsString::from(&bad));
        for _ in 0..5 {
            let (progress, outcome) = run(tmp.path());
            assert_eq!(outcome.unwrap_err(), INTERNAL_ERROR);
            assert!(progress.done.load(Ordering::SeqCst));
            assert!(lock(&progress.result).is_none());
            assert!(!progress.cancelled.load(Ordering::SeqCst));
        }
        *lock(&FAIL_ON) = None;
        assert_eq!(run(tmp.path()).1.unwrap().nodes[0].files, 601);
    }

    #[test]
    fn stopping_inside_a_big_folder_gives_a_partial_result() {
        const TOTAL: u64 = 20_000;
        let tmp = TempTree::new("parada-grande");
        for i in 0..TOTAL {
            fs::File::create(tmp.path().join(format!("f{i}"))).unwrap();
        }
        // Se pide la parada en cuanto llega el primer aviso de avance. Si el equipo
        // está tan cargado que el análisis acaba antes de que este hilo lo vea, se
        // repite; con que una vez se pare a medias, queda comprobado.
        let mut stopped_midway = false;
        for _ in 0..20 {
            let progress = Arc::new(Progress::default());
            let stop = Arc::new(AtomicBool::new(false));
            scan(tmp.path().to_path_buf(), progress.clone(), stop.clone());
            while progress.files.load(Ordering::Relaxed) < 4096 && !progress.done.load(Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            stop.store(true, Ordering::SeqCst);
            let asked = Instant::now();
            wait(&progress);
            assert!(asked.elapsed() < Duration::from_secs(2), "la parada tarda demasiado");
            let res = lock(&progress.result).clone().unwrap();
            assert_eq!(res.cancelled, progress.cancelled.load(Ordering::SeqCst));
            assert_eq!(res.nodes[0].files, progress.files.load(Ordering::SeqCst), "resultado y avance coinciden");
            assert_eq!(res.nodes[0].own_files, res.nodes[0].files);
            if res.cancelled {
                assert!(res.nodes[0].files >= 4096 && res.nodes[0].files < TOTAL, "{}", res.nodes[0].files);
                assert!(lock(&progress.error).is_none());
                stopped_midway = true;
                break;
            }
            assert_eq!(res.nodes[0].files, TOTAL);
        }
        assert!(stopped_midway, "el análisis nunca se detuvo a medias");
    }
}
