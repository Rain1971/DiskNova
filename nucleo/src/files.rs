//! Gestor de archivos sencillo: lista carpetas y copia, mueve, renombra o elimina
//! archivos dentro de una partición o de una partición a otra.
//!
//! Criterios de seguridad de los datos:
//! - No se siguen enlaces simbólicos: un enlace se copia como enlace y, al eliminar, se
//!   quita el enlace y nunca aquello a lo que apunta.
//! - Un archivo se copia primero con un nombre provisional («.NOMBRE.disknova-parte») en
//!   la carpeta de destino, se guarda en disco y solo entonces recibe su nombre final.
//!   Si la copia se cancela o falla, el provisional se borra: nunca queda un archivo a
//!   medias con el nombre definitivo, y reemplazar nunca destruye el archivo anterior
//!   antes de tener completo el nuevo.
//! - Reemplazar una carpeta por otra las fusiona; una carpeta nunca se cambia por un
//!   archivo ni al revés: ese elemento se omite y se anota.
//! - Mover entre sistemas de archivos distintos es copiar y, solo si la copia de ese
//!   elemento ha terminado sin ningún problema, quitar el original.
//! - El origen y el destino se comparan por identidad (sistema de archivos e inodo), no
//!   solo por su ruta: un mismo volumen puede verse por dos rutas distintas. Lo que ya
//!   es el mismo elemento se deja como está, y nunca se escribe dentro de la carpeta de
//!   origen que se está recorriendo.
//! - Un problema con un elemento no detiene el resto: se anota en `Progress::issues`.
//!   Solo detienen la tarea los problemas que afectan a todo lo demás (destino lleno,
//!   de solo lectura o desaparecido).
//! - Eliminar es definitivo, no cruza a otros sistemas de archivos montados dentro y se
//!   niega a borrar «/», la carpeta personal entera y los puntos de montaje.
//! - Se conservan permisos y fecha de modificación (y el propietario cuando el sistema
//!   lo permite). No se conservan los enlaces duros entre archivos ni los atributos
//!   extendidos.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::{fmt_size, t, tkey, tr, trn};

/// Tamaño de los bloques con los que se copian los datos.
const BLOCK: usize = 1024 * 1024;

/// Cuántos problemas se guardan como mucho en `Progress::issues`.
pub const MAX_ISSUES: usize = 200;

/// Longitud máxima, en bytes, del nombre de un archivo o de una carpeta.
const NAME_MAX: usize = 255;

/// Final del nombre provisional con el que se escribe un archivo mientras se copia.
const PART_SUFFIX: &str = ".disknova-parte";

/// Pila del hilo de trabajo: los árboles de carpetas muy profundos se recorren a fondo.
const STACK_SIZE: usize = 32 * 1024 * 1024;

/// Respuesta de `plan_transfer` cuando se cancela el recuento.
const CANCELLED: &str = tkey("Operación cancelada.");

const INTERNAL_ERROR: &str = tkey("Se ha producido un error interno y la tarea no ha podido terminar.");

// ---------------------------------------------------------------------------------------
// Listado de carpetas
// ---------------------------------------------------------------------------------------

/// Un elemento de una carpeta.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Nombre para mostrar. Si el nombre real no es texto válido, lleva el signo de
    /// sustitución; para operar hay que usar siempre `path`.
    pub name: String,
    /// Ruta real del elemento.
    pub path: PathBuf,
    /// Es una carpeta, o un enlace simbólico que lleva a una carpeta.
    pub is_dir: bool,
    pub is_symlink: bool,
    /// Longitud en bytes de los archivos; 0 en las carpetas.
    pub size: u64,
    /// Fecha de modificación, en segundos desde 1970 (UTC).
    pub modified: i64,
    /// El nombre empieza por punto.
    pub hidden: bool,
    /// El usuario puede leer el archivo o entrar en la carpeta.
    pub readable: bool,
}

/// Contenido de una carpeta: primero las carpetas y después los archivos, cada grupo en
/// orden natural («foto 2» antes que «foto 10») y sin distinguir mayúsculas ni acentos.
pub fn list_dir(dir: &Path, show_hidden: bool) -> Result<Vec<Entry>, String> {
    let reader = fs::read_dir(dir).map_err(|e| match e.raw_os_error() {
        Some(libc::ENOENT) => tr!("La carpeta «{dir}» no existe.", dir = dir.display()),
        Some(libc::EACCES) | Some(libc::EPERM) => tr!("No tienes permiso para ver la carpeta «{dir}».", dir = dir.display()),
        Some(libc::ENOTDIR) => tr!("«{dir}» no es una carpeta.", dir = dir.display()),
        _ => tr!("No se puede abrir la carpeta «{dir}»: {reason}.", dir = dir.display(), reason = explain(&e)),
    })?;
    let mut rows: Vec<(Vec<char>, Entry)> = Vec::new();
    for item in reader {
        // Lo que desaparece mientras se lee la carpeta sencillamente no se muestra.
        let Ok(item) = item else { continue };
        let raw = item.file_name();
        let hidden = raw.as_bytes().first() == Some(&b'.');
        if hidden && !show_hidden {
            continue;
        }
        let path = item.path();
        let Ok(own) = fs::symlink_metadata(&path) else { continue };
        let is_symlink = own.file_type().is_symlink();
        // De un enlace interesa a qué lleva; si está roto, se describe el propio enlace.
        let meta = if is_symlink { fs::metadata(&path).unwrap_or(own) } else { own };
        let is_dir = meta.is_dir();
        let name = raw.to_string_lossy().into_owned();
        let entry = Entry {
            name: name.clone(),
            readable: accessible(&path, if is_dir { libc::R_OK | libc::X_OK } else { libc::R_OK }),
            path,
            is_dir,
            is_symlink,
            size: if is_dir { 0 } else { meta.len() },
            modified: meta.mtime(),
            hidden,
        };
        rows.push((fold(&name), entry));
    }
    rows.sort_by(|(ka, a), (kb, b)| b.is_dir.cmp(&a.is_dir).then_with(|| natural_cmp(ka, kb)).then_with(|| a.name.cmp(&b.name)).then_with(|| a.path.cmp(&b.path)));
    Ok(rows.into_iter().map(|(_, e)| e).collect())
}

/// Indica si el usuario tiene sobre `path` los permisos de `mode` (`libc::R_OK`…).
fn accessible(path: &Path, mode: libc::c_int) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: `c` es una cadena C válida durante toda la llamada.
    unsafe { libc::access(c.as_ptr(), mode) == 0 }
}

/// Texto preparado para ordenar: en minúsculas y sin acentos.
fn fold(name: &str) -> Vec<char> {
    name.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ä' | 'ã' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            other => other,
        })
        .collect()
}

/// Orden natural: los tramos de cifras se comparan por su valor numérico.
fn natural_cmp(a: &[char], b: &[char]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (start_a, start_b) = (i, j);
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let (num_a, num_b) = (significant(&a[start_a..i]), significant(&b[start_b..j]));
            match num_a.len().cmp(&num_b.len()).then_with(|| num_a.cmp(num_b)) {
                Ordering::Equal => continue,
                other => return other,
            }
        }
        match a[i].cmp(&b[j]) {
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
            other => return other,
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

/// Un número sin sus ceros a la izquierda.
fn significant(digits: &[char]) -> &[char] {
    let zeros = digits.iter().take_while(|c| **c == '0').count();
    &digits[zeros.min(digits.len().saturating_sub(1))..]
}

/// Fecha y hora locales en formato corto, según el idioma actual: «28 nov 2026 14:05»
/// en español, «2026-11-28 14:05» en chino, japonés y coreano.
pub fn format_time(secs: i64) -> String {
    let when = secs as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `when` y `tm` son válidos durante la llamada, que rellena `tm` si no
    // devuelve un puntero nulo.
    let filled = unsafe { !libc::localtime_r(&when, tm.as_mut_ptr()).is_null() };
    if !filled {
        return "—".to_string();
    }
    // SAFETY: la llamada ha terminado bien, así que la estructura está inicializada.
    let tm = unsafe { tm.assume_init() };
    crate::i18n::fmt_date(tm.tm_year as i64 + 1900, tm.tm_mon as usize, tm.tm_mday as u32, tm.tm_hour as u32, tm.tm_min as u32)
}

// ---------------------------------------------------------------------------------------
// Lugares y espacio
// ---------------------------------------------------------------------------------------

/// Un lugar por el que empezar a navegar: la carpeta personal, una partición montada…
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub name: String,
    pub path: PathBuf,
    /// Tamaño del sistema de archivos, en bytes, si se puede consultar.
    pub total: Option<u64>,
    /// Espacio que le queda al usuario, en bytes, si se puede consultar.
    pub free: Option<u64>,
    /// No se puede escribir en él: está montado en solo lectura.
    pub read_only: bool,
}

/// Describe la carpeta `path` como lugar, con su espacio total y libre.
pub fn location(name: &str, path: &Path) -> Location {
    let stat = fs_stat(path);
    Location { name: name.to_string(), path: path.to_path_buf(), total: stat.map(|s| s.total), free: stat.map(|s| s.free), read_only: stat.is_some_and(|s| s.read_only) }
}

/// Carpeta personal del usuario, si se conoce.
pub fn home_dir() -> Option<PathBuf> {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => Some(PathBuf::from(home)),
        _ => None,
    }
}

/// Espacio que le queda al usuario, en bytes, en el sistema de archivos de `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    fs_stat(path).map(|s| s.free)
}

#[derive(Clone, Copy)]
struct FsStat {
    total: u64,
    free: u64,
    read_only: bool,
}

fn fs_stat(path: &Path) -> Option<FsStat> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c` es una cadena C válida y `st` apunta a memoria del tamaño de
    // `libc::statvfs`, que la llamada rellena si devuelve 0.
    if unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: la llamada ha terminado bien, así que la estructura está inicializada.
    let st = unsafe { st.assume_init() };
    let unit = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
    Some(FsStat { total: (st.f_blocks as u64).saturating_mul(unit), free: (st.f_bavail as u64).saturating_mul(unit), read_only: st.f_flag & libc::ST_RDONLY != 0 })
}

// ---------------------------------------------------------------------------------------
// Nombres
// ---------------------------------------------------------------------------------------

/// Comprueba que `name` sirve como nombre de archivo o de carpeta.
pub fn valid_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(tr!("Escribe un nombre."));
    }
    if name == "." || name == ".." {
        return Err(tr!("«.» y «..» no se pueden usar como nombre."));
    }
    if name.contains('/') {
        return Err(tr!("El nombre no puede contener una barra («/»)."));
    }
    if name.contains('\0') {
        return Err(tr!("El nombre contiene un carácter que no está permitido."));
    }
    if name.len() > NAME_MAX {
        return Err(tr!("El nombre es demasiado largo."));
    }
    Ok(())
}

/// Crea la carpeta `name` dentro de `parent` y devuelve su ruta.
pub fn make_dir(parent: &Path, name: &str) -> Result<PathBuf, String> {
    valid_name(name)?;
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => Ok(path),
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Err(tr!("Ya existe un elemento llamado «{name}» en esta carpeta.", name = name)),
        Err(e) => Err(tr!("No se ha podido crear la carpeta «{name}»: {reason}.", name = name, reason = explain(&e))),
    }
}

/// Cambia el nombre de `path` sin moverlo de carpeta y devuelve la ruta nueva. Nunca
/// sustituye a otro elemento que ya se llame así.
pub fn rename(path: &Path, new_name: &str) -> Result<PathBuf, String> {
    valid_name(new_name)?;
    let Some(old_name) = path.file_name() else {
        return Err(tr!("«{path}» no se puede renombrar.", path = path.display()));
    };
    let target = parent_of(path).join(new_name);
    if old_name == OsStr::new(new_name) {
        return Ok(target);
    }
    let failed = |e: &io::Error| tr!("No se ha podido cambiar el nombre de «{name}»: {reason}.", name = old_name.to_string_lossy(), reason = explain(e));
    let taken = || tr!("Ya existe un elemento llamado «{name}» en esta carpeta.", name = new_name);
    let source = fs::symlink_metadata(path).map_err(|e| failed(&e))?;
    match rename_no_replace(path, &target) {
        Ok(()) => Ok(target),
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
            // En los sistemas de archivos que no distinguen mayúsculas, «foto» y «Foto»
            // son el mismo elemento: ahí sí se puede cambiar solo la grafía.
            let same = fs::symlink_metadata(&target).map(|m| m.dev() == source.dev() && m.ino() == source.ino() && source.nlink() == 1).unwrap_or(false);
            if !same {
                return Err(taken());
            }
            fs::rename(path, &target).map(|()| target).map_err(|e| failed(&e))
        }
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS) | Some(libc::EINVAL)) => {
            // El sistema de archivos no ofrece el cambio de nombre sin reemplazo.
            if fs::symlink_metadata(&target).is_ok() {
                return Err(taken());
            }
            fs::rename(path, &target).map(|()| target).map_err(|e| failed(&e))
        }
        Err(e) => Err(failed(&e)),
    }
}

/// Cambia un nombre por otro y falla con `EEXIST` si el nuevo ya está ocupado.
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: las dos rutas son cadenas C válidas durante toda la llamada.
    let rc = unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Carpeta que contiene a `path` («.» si la ruta es solo un nombre).
fn parent_of(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Recorta `bytes` a `max` como mucho, sin partir un carácter por la mitad.
fn clip(bytes: &[u8], max: usize) -> &[u8] {
    if bytes.len() <= max {
        return bytes;
    }
    let mut cut = max;
    while cut > 0 && bytes[cut] & 0xC0 == 0x80 {
        cut -= 1;
    }
    &bytes[..cut]
}

/// Nombre con número para conservar dos elementos que se llaman igual: «informe (2).pdf».
fn numbered_name(name: &OsStr, n: u32, is_dir: bool) -> OsString {
    let bytes = name.as_bytes();
    let mut split = bytes.len();
    if !is_dir {
        if let Some(dot) = bytes.iter().rposition(|b| *b == b'.') {
            // Un punto inicial marca un archivo oculto, no una extensión.
            if dot > 0 && bytes.len() - dot <= 16 {
                split = dot;
                if bytes[..dot].ends_with(b".tar") && dot > 4 {
                    split = dot - 4;
                }
            }
        }
    }
    let (stem, ext) = bytes.split_at(split);
    let mark = format!(" ({n})");
    let room = NAME_MAX.saturating_sub(mark.len() + ext.len());
    let mut out = clip(stem, room).to_vec();
    out.extend_from_slice(mark.as_bytes());
    out.extend_from_slice(ext);
    OsString::from_vec(out)
}

/// Primera ruta libre de la forma «nombre (2)», «nombre (3)»… dentro de `dir`.
fn free_name(dir: &Path, name: &OsStr, is_dir: bool) -> Option<PathBuf> {
    (2..10_000u32).map(|n| dir.join(numbered_name(name, n, is_dir))).find(|candidate| matches!(fs::symlink_metadata(candidate), Err(e) if e.raw_os_error() == Some(libc::ENOENT)))
}

/// Ruta provisional número `n` con la que se escribe `dst` mientras se copia.
fn part_path(dst: &Path, n: u32) -> PathBuf {
    let name = dst.file_name().map(|s| s.as_bytes()).unwrap_or(b"archivo");
    let tail = if n == 0 { PART_SUFFIX.to_string() } else { format!("{PART_SUFFIX}{n}") };
    let mut out = vec![b'.'];
    out.extend_from_slice(clip(name, NAME_MAX.saturating_sub(1 + tail.len())));
    out.extend_from_slice(tail.as_bytes());
    parent_of(dst).join(OsString::from_vec(out))
}

/// Explica un error del sistema con palabras llanas, para completar una frase.
fn explain(e: &io::Error) -> String {
    let text = match e.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => t("no tienes permiso"),
        Some(libc::ENOENT) => t("ya no existe"),
        Some(libc::ENOSPC) => t("no queda espacio libre"),
        Some(libc::EDQUOT) => t("has agotado tu cuota de espacio"),
        Some(libc::EROFS) => t("el sistema de archivos es de solo lectura"),
        Some(libc::ENAMETOOLONG) => t("el nombre o la ruta son demasiado largos"),
        Some(libc::ENOTEMPTY) => t("la carpeta no está vacía"),
        Some(libc::EEXIST) => t("ya existe un elemento con ese nombre"),
        Some(libc::EBUSY) => t("está en uso"),
        Some(libc::EIO) => t("el disco ha dado un error de lectura o de escritura"),
        Some(libc::EFBIG) => t("es demasiado grande para el sistema de archivos de destino"),
        Some(libc::ELOOP) => t("hay demasiados enlaces simbólicos encadenados"),
        Some(libc::EINVAL) => t("el sistema de archivos no admite ese nombre o esa operación"),
        Some(libc::ENOTDIR) => t("una parte de la ruta no es una carpeta"),
        Some(libc::EISDIR) => t("es una carpeta"),
        Some(libc::EMFILE) | Some(libc::ENFILE) => t("hay demasiados archivos abiertos"),
        Some(libc::ENOMEM) => t("no queda memoria"),
        Some(libc::EXDEV) => t("está en otro sistema de archivos"),
        Some(libc::ETXTBSY) => t("es un programa que se está ejecutando"),
        Some(code) => return tr!("error {code} del sistema", code = code),
        None => return tr!("error inesperado del sistema"),
    };
    text.to_string()
}

// ---------------------------------------------------------------------------------------
// Preparación de una copia o de un traslado
// ---------------------------------------------------------------------------------------

/// Qué hacer cuando en el destino ya hay un elemento con el mismo nombre.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    /// Dejar el del destino y no traer el del origen.
    Skip,
    /// Sustituir el del destino. Dos carpetas se fusionan.
    Replace,
    /// Traer el del origen con otro nombre: «nombre (2).ext».
    KeepBoth,
}

/// Una copia o un traslado ya comprobados y medidos, listos para `transfer`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Elementos de origen.
    pub items: Vec<PathBuf>,
    /// Carpeta de destino.
    pub dest: PathBuf,
    /// Bytes de todos los archivos que se van a tratar.
    pub total_bytes: u64,
    /// Archivos y enlaces que se van a tratar (las carpetas no cuentan).
    pub total_files: u64,
    /// Nombres de los elementos de origen que ya existen en el destino.
    pub conflicts: Vec<String>,
    /// Bytes y archivos de cada elemento de `items`, en el mismo orden.
    pub weights: Vec<(u64, u64)>,
}

/// Comprueba que `items` se pueden copiar (o mover, si `moving`) a la carpeta `dest` y
/// mide cuánto ocupan. Recorre los orígenes enteros, así que con muchos archivos tarda:
/// conviene llamarla desde un hilo de trabajo. Poner `stop` a `true` interrumpe el
/// recuento, y entonces devuelve un error.
///
/// Copiar un elemento a la carpeta en la que ya está se admite y no cuenta como
/// conflicto: `transfer` crea un duplicado «nombre (2)».
pub fn plan_transfer(items: &[PathBuf], dest: &Path, moving: bool, stop: &AtomicBool) -> Result<Plan, String> {
    if items.is_empty() {
        return Err(tr!("No hay ningún elemento seleccionado."));
    }
    let dest_meta = fs::metadata(dest).map_err(|e| match e.raw_os_error() {
        Some(libc::ENOENT) => tr!("La carpeta de destino «{dest}» no existe.", dest = dest.display()),
        _ => tr!("No se puede usar «{dest}» como destino: {reason}.", dest = dest.display(), reason = explain(&e)),
    })?;
    if !dest_meta.is_dir() {
        return Err(tr!("El destino «{dest}» no es una carpeta.", dest = dest.display()));
    }
    let dest_real = fs::canonicalize(dest).map_err(|e| tr!("No se puede usar «{dest}» como destino: {reason}.", dest = dest.display(), reason = explain(&e)))?;
    let stat = fs_stat(dest);
    if stat.is_some_and(|s| s.read_only) {
        return Err(tr!("El destino «{dest}» es de solo lectura: no se puede escribir en él.", dest = dest.display()));
    }
    if !accessible(dest, libc::W_OK | libc::X_OK) {
        return Err(tr!("No tienes permiso para escribir en «{dest}».", dest = dest.display()));
    }

    let mut plan = Plan { items: items.to_vec(), dest: dest.to_path_buf(), total_bytes: 0, total_files: 0, conflicts: Vec::new(), weights: Vec::with_capacity(items.len()) };
    let mut names: HashSet<OsString> = HashSet::new();
    let mut needed: u64 = 0;
    for item in items {
        let shown = item.display();
        let Some(name) = item.file_name() else {
            return Err(if moving { tr!("«{item}» no se puede mover.", item = shown) } else { tr!("«{item}» no se puede copiar.", item = shown) });
        };
        let meta = fs::symlink_metadata(item).map_err(|e| match e.raw_os_error() {
            Some(libc::ENOENT) => tr!("«{item}» ya no existe.", item = shown),
            _ => tr!("No se puede leer «{item}»: {reason}.", item = shown, reason = explain(&e)),
        })?;
        if meta.is_dir() && contains(item, &dest_real) {
            return Err(if moving { tr!("No se puede mover la carpeta «{name}» dentro de sí misma.", name = name.to_string_lossy()) } else { tr!("No se puede copiar la carpeta «{name}» dentro de sí misma.", name = name.to_string_lossy()) });
        }
        let in_place = same_folder(item, &dest_real);
        if in_place && moving {
            return Err(tr!("«{name}» ya está en la carpeta de destino.", name = name.to_string_lossy()));
        }
        // Dos orígenes con el mismo nombre chocan entre sí aunque el destino esté vacío.
        let repeated = !names.insert(name.to_os_string());
        if !in_place && (repeated || fs::symlink_metadata(dest.join(name)).is_ok()) {
            let shown_name = name.to_string_lossy().into_owned();
            if !plan.conflicts.contains(&shown_name) {
                plan.conflicts.push(shown_name);
            }
        }
        let size = measure(item, &meta, Some(stop));
        if stop.load(AtomicOrdering::Relaxed) {
            return Err(t(CANCELLED).to_string());
        }
        plan.total_bytes = plan.total_bytes.saturating_add(size.bytes);
        plan.total_files = plan.total_files.saturating_add(size.files);
        plan.weights.push((size.bytes, size.files));
        // Mover dentro del mismo sistema de archivos solo cambia nombres: no gasta sitio.
        if !(moving && meta.dev() == dest_meta.dev()) {
            needed = needed.saturating_add(size.bytes);
        }
    }
    if let Some(free) = stat.map(|s| s.free) {
        if needed > free {
            return Err(tr!("No hay espacio suficiente en el destino: hacen falta {needed} y quedan {free} libres.", needed = fmt_size(needed), free = fmt_size(free)));
        }
    }
    Ok(plan)
}

/// Indica si la carpeta de destino (ya resuelta) es `dir` o está dentro de ella. Además
/// de las rutas se compara la identidad de cada carpeta que hay por encima del destino:
/// un mismo volumen puede estar montado en dos sitios y entonces las rutas no coinciden.
fn contains(dir: &Path, dest_real: &Path) -> bool {
    if fs::canonicalize(dir).map(|real| dest_real.starts_with(real)).unwrap_or(false) {
        return true;
    }
    let Ok(own) = fs::metadata(dir) else { return false };
    dest_real.ancestors().any(|up| fs::metadata(up).is_ok_and(|m| same_element(&m, &own)))
}

/// Indica si `item` está directamente en la carpeta de destino (ya resuelta), aunque se
/// llegue a ella por otra ruta.
fn same_folder(item: &Path, dest_real: &Path) -> bool {
    let parent = parent_of(item);
    if fs::canonicalize(parent).map(|real| real == dest_real).unwrap_or(false) {
        return true;
    }
    match (fs::metadata(parent), fs::metadata(dest_real)) {
        (Ok(a), Ok(b)) => same_element(&a, &b),
        _ => false,
    }
}

/// Indica si dos lecturas describen el mismo elemento del mismo sistema de archivos.
fn same_element(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[derive(Clone, Copy, Default)]
struct Measure {
    /// Bytes de los archivos normales.
    bytes: u64,
    /// Todo lo que no es carpeta.
    files: u64,
    /// Todo, carpetas incluidas.
    entries: u64,
}

/// Mide un elemento sin seguir enlaces simbólicos. Lo que no se puede leer se ignora:
/// ya se anotará al tratarlo.
fn measure(path: &Path, meta: &Metadata, stop: Option<&AtomicBool>) -> Measure {
    let mut out = Measure { entries: 1, ..Measure::default() };
    if !meta.is_dir() {
        out.files = 1;
        if meta.is_file() {
            out.bytes = meta.len();
        }
        return out;
    }
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if stop.is_some_and(|s| s.load(AtomicOrdering::Relaxed)) {
            break;
        }
        let Ok(reader) = fs::read_dir(&dir) else { continue };
        for item in reader.flatten() {
            let Ok(kind) = item.file_type() else { continue };
            out.entries += 1;
            if kind.is_dir() {
                pending.push(item.path());
                continue;
            }
            out.files += 1;
            if kind.is_file() {
                out.bytes = out.bytes.saturating_add(item.metadata().map(|m| m.len()).unwrap_or(0));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Tareas en segundo plano
// ---------------------------------------------------------------------------------------

/// Estado de una copia, un traslado o una eliminación en marcha.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Progress {
    /// Bytes tratados hasta ahora.
    pub bytes: u64,
    pub total_bytes: u64,
    /// Elementos tratados hasta ahora.
    pub files: u64,
    pub total_files: u64,
    /// Ruta del elemento con el que se está trabajando.
    pub current: String,
    /// Velocidad reciente, en MB por segundo.
    pub mbs: f64,
    /// La tarea ha terminado, bien o mal. Se publica siempre.
    pub done: bool,
    /// La tarea se interrumpió porque se pidió cancelarla.
    pub cancelled: bool,
    /// Motivo por el que la tarea tuvo que detenerse, si lo hubo.
    pub error: Option<String>,
    /// Elementos que no se pudieron tratar, con su motivo. Como mucho `MAX_ISSUES`.
    pub issues: Vec<String>,
    /// Frase final con el resultado, lista para mostrar.
    pub summary: String,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Lo que la tarea toma del sistema y las pruebas pueden sustituir.
struct Env {
    /// Cambio de nombre dentro de un mismo sistema de archivos.
    rename: fn(&Path, &Path) -> io::Result<()>,
    /// Se deja que el sistema copie los datos por su cuenta cuando sabe hacerlo.
    direct_copy: bool,
    /// Aviso tras cada bloque de datos copiado.
    on_block: Option<Box<dyn Fn() + Send>>,
    /// Carpeta personal, que no se deja eliminar.
    home: Option<PathBuf>,
    /// Puntos de montaje, que no se dejan eliminar.
    mounts: HashSet<PathBuf>,
}

impl Env {
    fn real() -> Env {
        let rename: fn(&Path, &Path) -> io::Result<()> = |from, to| fs::rename(from, to);
        Env { rename, direct_copy: true, on_block: None, home: home_dir(), mounts: crate::sys::mounts().into_iter().map(|m| PathBuf::from(m.mountpoint)).collect() }
    }
}

/// Motivo por el que una tarea se interrumpe entera.
enum Halt {
    Cancelled,
    Fatal(String),
}

/// Fallo al copiar un elemento concreto.
enum Fail {
    Halt(Halt),
    /// No se pudo leer el origen.
    Source(io::Error),
    /// No se pudo escribir en el destino.
    Dest(io::Error),
}

impl From<Halt> for Fail {
    fn from(h: Halt) -> Fail {
        Fail::Halt(h)
    }
}

fn source(e: io::Error) -> Fail {
    Fail::Source(e)
}

fn target(e: io::Error) -> Fail {
    Fail::Dest(e)
}

/// Qué clase de tarea es, para redactar el resultado.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Copy,
    Move,
    Delete,
}

/// Archivo o enlace provisional que se borra solo si no llega a recibir su nombre final.
struct Part {
    path: PathBuf,
    keep: bool,
}

impl Drop for Part {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Lanza la copia (o el traslado, si `moving`) preparada por `plan_transfer`. El avance
/// se publica en `state` y la tarea se cancela poniendo `stop` a `true`. Al terminar,
/// `state.done` queda siempre a `true`.
pub fn transfer(plan: Plan, moving: bool, on_conflict: Conflict, state: Arc<Mutex<Progress>>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    transfer_with(plan, moving, on_conflict, state, stop, Env::real)
}

fn transfer_with(plan: Plan, moving: bool, on_conflict: Conflict, state: Arc<Mutex<Progress>>, stop: Arc<AtomicBool>, env: impl FnOnce() -> Env + Send + 'static) -> JoinHandle<()> {
    {
        let mut p = lock(&state);
        *p = Progress { total_bytes: plan.total_bytes, total_files: plan.total_files, ..Progress::default() };
    }
    let kind = if moving { Kind::Move } else { Kind::Copy };
    spawn_job(state, stop, kind, env, move |job| job.run_transfer(&plan, moving, on_conflict))
}

/// Elimina `items` para siempre (no hay papelera). El avance se publica en `state` y la
/// tarea se cancela poniendo `stop` a `true`. Al terminar, `state.done` queda siempre a
/// `true`.
pub fn delete(items: Vec<PathBuf>, state: Arc<Mutex<Progress>>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    delete_with(items, state, stop, Env::real)
}

fn delete_with(items: Vec<PathBuf>, state: Arc<Mutex<Progress>>, stop: Arc<AtomicBool>, env: impl FnOnce() -> Env + Send + 'static) -> JoinHandle<()> {
    *lock(&state) = Progress::default();
    spawn_job(state, stop, Kind::Delete, env, move |job| job.run_delete(&items))
}

/// Ejecuta `body` en un hilo. Pase lo que pase (también si el hilo sufre un fallo
/// interno o no llega a arrancar) el estado acaba con `done`.
fn spawn_job(state: Arc<Mutex<Progress>>, stop: Arc<AtomicBool>, kind: Kind, env: impl FnOnce() -> Env + Send + 'static, body: impl FnOnce(&mut Job) -> Result<(), Halt> + Send + 'static) -> JoinHandle<()> {
    let shared = state.clone();
    let work = move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut job = Job::new(&shared, &stop, env(), kind);
            let outcome = body(&mut job);
            job.finish(outcome);
        }));
        if result.is_err() {
            let mut p = lock(&shared);
            p.error = Some(t(INTERNAL_ERROR).to_string());
            p.summary = t(INTERNAL_ERROR).to_string();
            p.done = true;
        }
    };
    match std::thread::Builder::new().name("disknova-archivos".to_string()).stack_size(STACK_SIZE).spawn(work) {
        Ok(handle) => handle,
        Err(_) => {
            let message = tr!("No se ha podido iniciar la tarea: el sistema no permite crear más hilos.");
            let mut p = lock(&state);
            p.error = Some(message.clone());
            p.summary = message;
            p.done = true;
            drop(p);
            std::thread::spawn(|| {})
        }
    }
}

/// Una tarea en marcha: lleva la cuenta y publica el avance.
struct Job<'a> {
    state: &'a Mutex<Progress>,
    stop: &'a AtomicBool,
    env: Env,
    kind: Kind,
    /// Carpeta de destino de la copia, para detectar que ha desaparecido.
    dest: PathBuf,
    /// Memoria para copiar cuando el sistema no puede hacerlo por su cuenta.
    buf: Vec<u8>,
    bytes: u64,
    files: u64,
    /// Elementos de primer nivel tratados sin ningún problema.
    completed: u64,
    /// Elementos de primer nivel que se dejaron porque ya existían en el destino.
    skipped: u64,
    /// Problemas anotados, aunque no quepan todos en `Progress::issues`.
    issue_count: u64,
    /// Momento y bytes de la última medida de velocidad.
    rate_mark: (Instant, u64),
    mbs: f64,
    /// Carpetas de origen que se están recorriendo (sistema de archivos e inodo): nada
    /// se escribe dentro de ellas.
    walking: Vec<(u64, u64)>,
    /// Rutas del destino que esta misma tarea ya ha entregado: «Reemplazar» se refiere
    /// a lo que había antes, no a lo recién traído.
    delivered: HashSet<PathBuf>,
}

impl<'a> Job<'a> {
    fn new(state: &'a Mutex<Progress>, stop: &'a AtomicBool, env: Env, kind: Kind) -> Job<'a> {
        Job { state, stop, env, kind, dest: PathBuf::new(), buf: Vec::new(), bytes: 0, files: 0, completed: 0, skipped: 0, issue_count: 0, rate_mark: (Instant::now(), 0), mbs: 0.0, walking: Vec::new(), delivered: HashSet::new() }
    }

    /// Interrumpe la tarea si se ha pedido cancelarla.
    fn check(&self) -> Result<(), Halt> {
        if self.stop.load(AtomicOrdering::Relaxed) {
            Err(Halt::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Anota un elemento que no se ha podido tratar.
    fn issue(&mut self, path: &Path, reason: &str) {
        self.issue_count += 1;
        let mut p = lock(self.state);
        if p.issues.len() < MAX_ISSUES {
            p.issues.push(tr!("«{path}»: {reason}", path = path.to_string_lossy(), reason = reason));
        }
    }

    fn set_current(&self, path: &Path) {
        lock(self.state).current = path.to_string_lossy().into_owned();
    }

    fn add_bytes(&mut self, n: u64) {
        self.bytes = self.bytes.saturating_add(n);
        let elapsed = self.rate_mark.0.elapsed().as_secs_f64();
        if elapsed >= 0.5 {
            let recent = (self.bytes - self.rate_mark.1) as f64 / elapsed / 1_048_576.0;
            self.mbs = if self.mbs > 0.0 { self.mbs * 0.6 + recent * 0.4 } else { recent };
            self.rate_mark = (Instant::now(), self.bytes);
        }
        self.publish();
    }

    fn add_file(&mut self) {
        self.files += 1;
        self.publish();
    }

    fn publish(&self) {
        let mut p = lock(self.state);
        p.bytes = if p.total_bytes > 0 { self.bytes.min(p.total_bytes) } else { self.bytes };
        p.files = if p.total_files > 0 { self.files.min(p.total_files) } else { self.files };
        p.mbs = self.mbs;
    }

    /// Publica el resultado final. Es lo último que hace la tarea.
    fn finish(&mut self, outcome: Result<(), Halt>) {
        let n = self.completed;
        let done = match (self.kind, n) {
            (Kind::Copy, 0) => tr!("No se ha copiado nada."),
            (Kind::Copy, _) => trn!(n, "Se ha copiado {n} elemento.", "Se han copiado {n} elementos."),
            (Kind::Move, 0) => tr!("No se ha movido nada."),
            (Kind::Move, _) => trn!(n, "Se ha movido {n} elemento.", "Se han movido {n} elementos."),
            (Kind::Delete, 0) => tr!("No se ha eliminado nada."),
            (Kind::Delete, _) => trn!(n, "Se ha eliminado {n} elemento.", "Se han eliminado {n} elementos."),
        };
        // Cada dato es una frase completa; el resumen las pone una detrás de otra.
        let mut sentences: Vec<String> = Vec::new();
        match &outcome {
            Ok(()) => {}
            Err(Halt::Cancelled) => sentences.push(t(CANCELLED).to_string()),
            Err(Halt::Fatal(_)) => sentences.push(tr!("La operación se ha detenido antes de terminar.")),
        }
        sentences.push(done);
        if self.skipped > 0 {
            sentences.push(trn!(self.skipped, "{n} se ha dejado como estaba porque ya existía en el destino.", "{n} se han dejado como estaban porque ya existían en el destino."));
        }
        if self.issue_count > 0 {
            sentences.push(trn!(self.issue_count, "{n} elemento no se ha podido tratar.", "{n} elementos no se han podido tratar."));
        }
        let summary = sentences.join(" ");
        let mut p = lock(self.state);
        p.current.clear();
        p.mbs = 0.0;
        match outcome {
            Ok(()) => {
                // Lo medido al preparar la tarea puede no coincidir con lo tratado.
                p.bytes = p.total_bytes;
                p.files = p.total_files;
            }
            Err(Halt::Cancelled) => p.cancelled = true,
            Err(Halt::Fatal(message)) => p.error = Some(message),
        }
        p.summary = summary;
        p.done = true;
    }

    // -----------------------------------------------------------------------------------
    // Copiar y mover
    // -----------------------------------------------------------------------------------

    fn run_transfer(&mut self, plan: &Plan, moving: bool, policy: Conflict) -> Result<(), Halt> {
        self.dest = plan.dest.clone();
        let dest_real = match fs::canonicalize(&plan.dest) {
            Ok(real) if real.is_dir() => real,
            _ => return Err(Halt::Fatal(tr!("La carpeta de destino «{dest}» ya no está disponible.", dest = plan.dest.display()))),
        };
        let (mut base_bytes, mut base_files) = (0u64, 0u64);
        for (i, item) in plan.items.iter().enumerate() {
            self.check()?;
            self.transfer_item(item, &plan.dest, &dest_real, moving, policy)?;
            // Al acabar cada elemento el avance se ajusta a lo que se midió de él.
            let (bytes, files) = plan.weights.get(i).copied().unwrap_or((0, 0));
            base_bytes = base_bytes.saturating_add(bytes);
            base_files = base_files.saturating_add(files);
            self.bytes = base_bytes;
            self.files = base_files;
            self.rate_mark.1 = self.rate_mark.1.min(self.bytes);
            self.publish();
        }
        // Se pide al sistema que guarde ya los nombres nuevos de la carpeta de destino.
        if let Ok(dir) = File::open(&plan.dest) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Trata un elemento de primer nivel: decide su nombre en el destino y lo trae.
    fn transfer_item(&mut self, item: &Path, dest: &Path, dest_real: &Path, moving: bool, policy: Conflict) -> Result<(), Halt> {
        let Some(name) = item.file_name() else {
            self.issue(item, t("no es un elemento que se pueda copiar o mover"));
            return Ok(());
        };
        let meta = match fs::symlink_metadata(item) {
            Ok(meta) => meta,
            Err(e) => {
                self.issue(item, &tr!("no se ha podido leer ({reason})", reason = explain(&e)));
                return Ok(());
            }
        };
        if meta.is_dir() && contains(item, dest_real) {
            self.issue(item, t("una carpeta no se puede copiar ni mover dentro de sí misma"));
            return Ok(());
        }
        let mut target_path = dest.join(name);
        let crowded = t("hay demasiados elementos con ese nombre en el destino");
        if same_folder(item, dest_real) {
            if moving {
                self.issue(item, t("ya está en la carpeta de destino"));
                return Ok(());
            }
            // Copiar en la misma carpeta crea un duplicado con otro nombre.
            match free_name(dest, name, meta.is_dir()) {
                Some(free) => target_path = free,
                None => {
                    self.issue(item, crowded);
                    return Ok(());
                }
            }
        } else if let Ok(existing) = fs::symlink_metadata(&target_path) {
            // Dos orígenes con el mismo nombre: el segundo no pisa al primero.
            let policy = if policy == Conflict::Replace && self.delivered.contains(&target_path) { Conflict::KeepBoth } else { policy };
            match policy {
                Conflict::Skip => {
                    self.skipped += 1;
                    return Ok(());
                }
                Conflict::KeepBoth => match free_name(dest, name, meta.is_dir()) {
                    Some(free) => target_path = free,
                    None => {
                        self.issue(item, crowded);
                        return Ok(());
                    }
                },
                Conflict::Replace => {
                    if meta.is_dir() != existing.is_dir() {
                        self.issue(item, mismatch(meta.is_dir()));
                        return Ok(());
                    }
                }
            }
        }
        self.delivered.insert(target_path.clone());
        let clean = if moving { self.move_entry(item, &target_path)? } else { self.copy_entry(item, &target_path)? };
        if clean {
            self.completed += 1;
        }
        Ok(())
    }

    /// Copia `src` como `dst`. Si `dst` ya existe, dos carpetas se fusionan y un archivo
    /// o un enlace sustituyen al que hubiera. Devuelve si todo se copió sin problemas.
    fn copy_entry(&mut self, src: &Path, dst: &Path) -> Result<bool, Halt> {
        self.check()?;
        self.set_current(src);
        let meta = match fs::symlink_metadata(src) {
            Ok(meta) => meta,
            Err(e) => {
                self.issue(src, &tr!("no se ha podido leer ({reason})", reason = explain(&e)));
                return Ok(false);
            }
        };
        if let Some(reason) = self.overlap(&meta, dst) {
            self.issue(src, reason);
            return Ok(false);
        }
        let kind = meta.file_type();
        if kind.is_dir() {
            self.walking.push((meta.dev(), meta.ino()));
            let clean = self.copy_dir(src, dst, &meta);
            self.walking.pop();
            return clean;
        }
        let result = if kind.is_symlink() {
            self.copy_symlink(src, dst, &meta)
        } else if kind.is_file() {
            self.copy_file(src, dst)
        } else {
            let what = if kind.is_fifo() {
                t("es una tubería y no se copia")
            } else if kind.is_socket() {
                t("es un socket y no se copia")
            } else {
                t("es un archivo de dispositivo y no se copia")
            };
            self.issue(src, what);
            self.add_file();
            return Ok(false);
        };
        self.add_file();
        match result {
            Ok(clean) => Ok(clean),
            Err(Fail::Halt(halt)) => Err(halt),
            Err(Fail::Source(e)) => {
                self.issue(src, &tr!("no se ha podido leer ({reason})", reason = explain(&e)));
                Ok(false)
            }
            Err(Fail::Dest(e)) => {
                if let Some(message) = self.fatal(&e) {
                    return Err(Halt::Fatal(message));
                }
                self.issue(src, &tr!("no se ha podido escribir en el destino ({reason})", reason = explain(&e)));
                Ok(false)
            }
        }
    }

    /// Motivo por el que `src` (ya leído en `meta`) no se debe llevar a `dst`: porque
    /// `dst` es el mismo elemento visto por otra ruta (otro punto de montaje del mismo
    /// volumen, un enlace duro), y copiarlo sobre sí mismo o quitar después el original
    /// lo destruiría; o porque `dst` es una de las carpetas de origen que se están
    /// recorriendo, y escribir en ella alteraría lo que aún queda por tratar.
    fn overlap(&self, meta: &Metadata, dst: &Path) -> Option<&'static str> {
        let existing = fs::symlink_metadata(dst).ok()?;
        if same_element(&existing, meta) {
            return Some(t("el origen y el destino son el mismo elemento y se deja como está"));
        }
        if existing.is_dir() && self.walking.contains(&(existing.dev(), existing.ino())) {
            return Some(t("su destino es la propia carpeta de origen y se deja como está"));
        }
        None
    }

    /// Indica si un error de escritura impide seguir con el resto de la tarea.
    fn fatal(&self, e: &io::Error) -> Option<String> {
        if let Some(message) = fatal_reason(e) {
            return Some(message.to_string());
        }
        if !self.dest.as_os_str().is_empty() && !self.dest.is_dir() {
            return Some(tr!("La carpeta de destino «{dest}» ya no está disponible.", dest = self.dest.display()));
        }
        None
    }

    fn copy_dir(&mut self, src: &Path, dst: &Path, meta: &Metadata) -> Result<bool, Halt> {
        let created = match fs::symlink_metadata(dst) {
            Ok(existing) if existing.is_dir() => false,
            Ok(_) => {
                self.issue(src, mismatch(true));
                return Ok(false);
            }
            Err(_) => {
                // Se crea solo para el usuario; los permisos del original se ponen al
                // final, por si no dejan escribir dentro.
                if let Err(e) = fs::DirBuilder::new().mode(0o700).create(dst) {
                    if let Some(message) = self.fatal(&e) {
                        return Err(Halt::Fatal(message));
                    }
                    self.issue(src, &tr!("no se ha podido crear la carpeta en el destino ({reason})", reason = explain(&e)));
                    return Ok(false);
                }
                true
            }
        };
        let mut clean = true;
        match fs::read_dir(src) {
            Ok(reader) => {
                for item in reader {
                    self.check()?;
                    match item {
                        Ok(item) => clean &= self.copy_entry(&item.path(), &dst.join(item.file_name()))?,
                        Err(e) => {
                            self.issue(src, &tr!("no se ha podido leer entera ({reason})", reason = explain(&e)));
                            clean = false;
                        }
                    }
                }
            }
            Err(e) => {
                self.issue(src, &tr!("no se ha podido abrir ({reason})", reason = explain(&e)));
                clean = false;
            }
        }
        if created {
            let _ = std::os::unix::fs::chown(dst, Some(meta.uid()), Some(meta.gid()));
            let _ = fs::set_permissions(dst, fs::Permissions::from_mode(meta.mode() & 0o7777));
            if let (Ok(dir), Ok(modified)) = (File::open(dst), meta.modified()) {
                let _ = dir.set_modified(modified);
            }
        }
        Ok(clean)
    }

    fn copy_symlink(&mut self, src: &Path, dst: &Path, meta: &Metadata) -> Result<bool, Fail> {
        if fs::symlink_metadata(dst).is_ok_and(|existing| existing.is_dir()) {
            self.issue(src, mismatch(false));
            return Ok(false);
        }
        let points_to = fs::read_link(src).map_err(source)?;
        let mut part = None;
        for n in 0..100 {
            let path = part_path(dst, n);
            match std::os::unix::fs::symlink(&points_to, &path) {
                Ok(()) => {
                    part = Some(Part { path, keep: false });
                    break;
                }
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => continue,
                Err(e) => return Err(target(e)),
            }
        }
        let Some(mut part) = part else { return Err(target(io::Error::from_raw_os_error(libc::EEXIST))) };
        let _ = std::os::unix::fs::lchown(&part.path, Some(meta.uid()), Some(meta.gid()));
        set_link_time(&part.path, meta);
        fs::rename(&part.path, dst).map_err(target)?;
        part.keep = true;
        Ok(true)
    }

    fn copy_file(&mut self, src: &Path, dst: &Path) -> Result<bool, Fail> {
        if fs::symlink_metadata(dst).is_ok_and(|existing| existing.is_dir()) {
            self.issue(src, mismatch(false));
            return Ok(false);
        }
        // Sin seguir enlaces y sin quedarse esperando si entretanto lo han cambiado por
        // una tubería.
        let input = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(src).map_err(source)?;
        let opened = input.metadata().map_err(source)?;
        if !opened.is_file() {
            self.issue(src, t("ha cambiado mientras se copiaba y ya no es un archivo normal"));
            return Ok(false);
        }
        let mut found = None;
        for n in 0..100 {
            let path = part_path(dst, n);
            match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
                Ok(file) => {
                    found = Some((file, Part { path, keep: false }));
                    break;
                }
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => continue,
                Err(e) => return Err(target(e)),
            }
        }
        let Some((output, mut part)) = found else { return Err(target(io::Error::from_raw_os_error(libc::EEXIST))) };

        self.copy_data(&input, &output)?;

        // Propietario antes que permisos: cambiar de dueño puede quitar permisos
        // especiales. Si el dueño no se puede conservar, esos permisos no se copian.
        let owned = std::os::unix::fs::fchown(&output, Some(opened.uid()), Some(opened.gid())).is_ok();
        let mode = opened.mode() & if owned { 0o7777 } else { 0o1777 };
        let _ = output.set_permissions(fs::Permissions::from_mode(mode));
        if let Ok(modified) = opened.modified() {
            let _ = output.set_modified(modified);
        }
        output.sync_all().map_err(target)?;
        drop(output);
        self.check()?;
        fs::rename(&part.path, dst).map_err(target)?;
        part.keep = true;
        Ok(true)
    }

    /// Pasa los datos de un archivo a otro por bloques, con avance y cancelación.
    fn copy_data(&mut self, input: &File, output: &File) -> Result<(), Fail> {
        // Primero se deja que el sistema copie por su cuenta, que es lo más rápido; si
        // no puede (o no dice por qué ha fallado), se lee y se escribe a mano.
        let mut direct = self.env.direct_copy;
        loop {
            self.check()?;
            let copied = if direct {
                // SAFETY: los dos descriptores están abiertos mientras dura la llamada y
                // los desplazamientos nulos indican que se usen las posiciones de cada uno.
                let n = unsafe { libc::copy_file_range(input.as_raw_fd(), std::ptr::null_mut(), output.as_raw_fd(), std::ptr::null_mut(), BLOCK, 0) };
                if n > 0 {
                    n as u64
                } else {
                    if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    direct = false;
                    continue;
                }
            } else {
                if self.buf.len() != BLOCK {
                    self.buf = vec![0u8; BLOCK];
                }
                let n = loop {
                    match (&*input).read(&mut self.buf) {
                        Ok(n) => break n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(source(e)),
                    }
                };
                if n == 0 {
                    return Ok(());
                }
                (&*output).write_all(&self.buf[..n]).map_err(target)?;
                n as u64
            };
            self.add_bytes(copied);
            if let Some(hook) = &self.env.on_block {
                hook();
            }
        }
    }

    /// Mueve `src` a `dst`. Dentro del mismo sistema de archivos es un cambio de nombre;
    /// si no, se copia y el original solo se quita cuando su copia está completa.
    fn move_entry(&mut self, src: &Path, dst: &Path) -> Result<bool, Halt> {
        self.check()?;
        self.set_current(src);
        let meta = match fs::symlink_metadata(src) {
            Ok(meta) => meta,
            Err(e) => {
                self.issue(src, &tr!("no se ha podido leer ({reason})", reason = explain(&e)));
                return Ok(false);
            }
        };
        if let Some(reason) = self.overlap(&meta, dst) {
            self.issue(src, reason);
            return Ok(false);
        }
        if let Ok(existing) = fs::symlink_metadata(dst) {
            if meta.is_dir() != existing.is_dir() {
                self.issue(src, mismatch(meta.is_dir()));
                return Ok(false);
            }
            if meta.is_dir() {
                self.walking.push((meta.dev(), meta.ino()));
                let clean = self.move_into(src, dst);
                self.walking.pop();
                return clean;
            }
        }
        match (self.env.rename)(src, dst) {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                if !self.copy_entry(src, dst)? {
                    self.issue(src, t("no se ha quitado del origen porque no se pudo copiar entero"));
                    return Ok(false);
                }
                Ok(self.remove_source(src))
            }
            Err(e) => {
                if let Some(message) = fatal_reason(&e) {
                    return Err(Halt::Fatal(message.to_string()));
                }
                self.issue(src, &tr!("no se ha podido mover ({reason})", reason = explain(&e)));
                Ok(false)
            }
        }
    }

    /// Fusiona la carpeta `src` con la carpeta `dst`, que ya existe, moviendo su
    /// contenido elemento a elemento.
    fn move_into(&mut self, src: &Path, dst: &Path) -> Result<bool, Halt> {
        let reader = match fs::read_dir(src) {
            Ok(reader) => reader,
            Err(e) => {
                self.issue(src, &tr!("no se ha podido abrir ({reason})", reason = explain(&e)));
                return Ok(false);
            }
        };
        let mut clean = true;
        for item in reader {
            self.check()?;
            match item {
                Ok(item) => clean &= self.move_entry(&item.path(), &dst.join(item.file_name()))?,
                Err(e) => {
                    self.issue(src, &tr!("no se ha podido leer entera ({reason})", reason = explain(&e)));
                    clean = false;
                }
            }
        }
        if !clean {
            return Ok(false);
        }
        // Ya vacía, la carpeta de origen sobra. `remove_dir` no borra nada con contenido.
        if let Err(e) = fs::remove_dir(src) {
            self.issue(src, &tr!("su contenido se ha movido, pero la carpeta no se ha podido quitar ({reason})", reason = explain(&e)));
            return Ok(false);
        }
        Ok(true)
    }

    /// Quita del origen un elemento cuya copia ha terminado bien. No se puede cancelar:
    /// a estas alturas lo seguro es terminar.
    fn remove_source(&mut self, src: &Path) -> bool {
        let Some(name) = src.file_name().and_then(|n| CString::new(n.as_bytes()).ok()) else { return false };
        let opened = open_dir(parent_of(src)).and_then(|fd| fd_stat(fd.as_raw_fd()).map(|st| (fd, st.st_dev)));
        let (parent, dev) = match opened {
            Ok(found) => found,
            Err(e) => {
                self.issue(src, &tr!("se ha copiado, pero no se ha podido quitar del origen ({reason})", reason = explain(&e)));
                return false;
            }
        };
        let real = fs::canonicalize(parent_of(src)).map(|p| p.join(OsStr::from_bytes(name.as_bytes()))).unwrap_or_else(|_| src.to_path_buf());
        let before = self.issue_count;
        let removed = matches!(self.remove_tree(parent.as_raw_fd(), &name, &real, dev, false), Ok(true));
        if !removed && self.issue_count == before {
            self.issue(src, t("se ha copiado, pero no se ha podido quitar del origen"));
        }
        removed
    }

    // -----------------------------------------------------------------------------------
    // Eliminar
    // -----------------------------------------------------------------------------------

    fn run_delete(&mut self, items: &[PathBuf]) -> Result<(), Halt> {
        let home = self.env.home.as_deref().and_then(|h| fs::canonicalize(h).ok());
        // Lo que se va a rechazar no se mide: recorrer la carpeta personal entera o un
        // volumen solo para acabar diciendo que no se puede eliminar sería esperar en balde.
        let mut total = 0u64;
        for item in items {
            let allowed = locate(item).is_ok_and(|(parent, name)| refusal(&parent.join(OsStr::from_bytes(name.as_bytes())), home.as_deref(), &self.env.mounts).is_none());
            if !allowed {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(item) {
                total = total.saturating_add(measure(item, &meta, Some(self.stop)).entries);
            }
        }
        lock(self.state).total_files = total;
        for item in items {
            self.check()?;
            self.set_current(item);
            let (parent_real, name) = match locate(item) {
                Ok(found) => found,
                Err(reason) => {
                    self.issue(item, &reason);
                    continue;
                }
            };
            let real = parent_real.join(OsStr::from_bytes(name.as_bytes()));
            if let Some(reason) = refusal(&real, home.as_deref(), &self.env.mounts) {
                self.issue(item, reason);
                continue;
            }
            let opened = open_dir(&parent_real).and_then(|fd| fd_stat(fd.as_raw_fd()).map(|st| (fd, st.st_dev)));
            let (parent, dev) = match opened {
                Ok(found) => found,
                Err(e) => {
                    self.issue(item, &tr!("no se ha podido eliminar ({reason})", reason = explain(&e)));
                    continue;
                }
            };
            if self.remove_tree(parent.as_raw_fd(), &name, &real, dev, true)? {
                self.completed += 1;
            }
        }
        Ok(())
    }

    /// Elimina el elemento `name` de la carpeta abierta `parent`, con todo su contenido.
    /// Trabaja siempre sobre carpetas ya abiertas y sin seguir enlaces, de modo que no
    /// puede acabar borrando en otro sitio aunque el árbol cambie mientras tanto.
    /// `path` solo sirve para los mensajes y para reconocer puntos de montaje; `dev` es
    /// el sistema de archivos de `parent`. Devuelve si el elemento desapareció entero.
    fn remove_tree(&mut self, parent: RawFd, name: &CStr, path: &Path, dev: libc::dev_t, counted: bool) -> Result<bool, Halt> {
        if counted {
            self.check()?;
        }
        let failed = |e: &io::Error| tr!("no se ha podido eliminar ({reason})", reason = explain(e));
        let st = match stat_at(parent, name) {
            Ok(st) => st,
            Err(e) => {
                self.issue(path, &failed(&e));
                return Ok(false);
            }
        };
        let is_dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
        if is_dir {
            if st.st_dev != dev || self.env.mounts.contains(path) {
                self.issue(path, t("es otro sistema de archivos montado aquí y no se toca"));
                return Ok(false);
            }
            let dir = match open_dir_at(parent, name) {
                Ok(dir) => dir,
                Err(e) => {
                    self.issue(path, &failed(&e));
                    return Ok(false);
                }
            };
            // La carpeta abierta tiene que ser la misma que se acaba de examinar.
            match fd_stat(dir.as_raw_fd()) {
                Ok(now) if now.st_dev == st.st_dev && now.st_ino == st.st_ino => {}
                _ => {
                    self.issue(path, t("ha cambiado mientras se eliminaba y se deja como está"));
                    return Ok(false);
                }
            }
            let names = match read_names(&dir) {
                Ok(names) => names,
                Err(e) => {
                    self.issue(path, &failed(&e));
                    return Ok(false);
                }
            };
            let mut clean = true;
            for child in &names {
                let child_path = path.join(OsStr::from_bytes(child.as_bytes()));
                clean &= self.remove_tree(dir.as_raw_fd(), child, &child_path, st.st_dev, counted)?;
            }
            if !clean {
                return Ok(false);
            }
        }
        if counted {
            self.set_current(path);
        }
        if let Err(e) = unlink_at(parent, name, is_dir) {
            self.issue(path, &failed(&e));
            return Ok(false);
        }
        if counted {
            self.add_file();
        }
        Ok(true)
    }
}

/// Explicación de por qué no se sustituye una carpeta por un archivo ni al revés.
fn mismatch(source_is_dir: bool) -> &'static str {
    if source_is_dir {
        t("en el destino ya hay un archivo con ese nombre y no se sustituye por una carpeta")
    } else {
        t("en el destino ya hay una carpeta con ese nombre y no se sustituye por un archivo")
    }
}

/// Errores de escritura que afectan a todo lo que quede por copiar.
fn fatal_reason(e: &io::Error) -> Option<&'static str> {
    match e.raw_os_error() {
        Some(libc::ENOSPC) => Some(t("El destino se ha quedado sin espacio libre.")),
        Some(libc::EDQUOT) => Some(t("Has agotado tu cuota de espacio en el destino.")),
        Some(libc::EROFS) => Some(t("El destino es de solo lectura: no se puede escribir en él.")),
        _ => None,
    }
}

/// Pone a un enlace simbólico la fecha de modificación del original, si se puede.
fn set_link_time(path: &Path, meta: &Metadata) {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return };
    let times = [libc::timespec { tv_sec: meta.atime() as libc::time_t, tv_nsec: meta.atime_nsec() as libc::c_long }, libc::timespec { tv_sec: meta.mtime() as libc::time_t, tv_nsec: meta.mtime_nsec() as libc::c_long }];
    // SAFETY: `c` es una cadena C válida y `times` tiene los dos elementos que espera
    // la llamada. Si falla, el enlace se queda con la fecha actual.
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
    }
}

/// Resuelve la carpeta que contiene a `item` (sin seguir el propio elemento, que puede
/// ser un enlace) y devuelve esa carpeta y el nombre del elemento dentro de ella.
fn locate(item: &Path) -> Result<(PathBuf, CString), String> {
    let name = match item.file_name() {
        Some(name) if !item.as_os_str().as_bytes().ends_with(b"/.") => name,
        _ => return Err(tr!("no es un elemento que se pueda eliminar")),
    };
    let name = CString::new(name.as_bytes()).map_err(|_| tr!("su nombre no es válido"))?;
    let parent = fs::canonicalize(parent_of(item)).map_err(|e| tr!("no se ha podido eliminar ({reason})", reason = explain(&e)))?;
    Ok((parent, name))
}

/// Motivo por el que un elemento (con la ruta ya resuelta) no se deja eliminar.
fn refusal(real: &Path, home: Option<&Path>, mounts: &HashSet<PathBuf>) -> Option<&'static str> {
    if real.parent().is_none() {
        return Some(t("la raíz del sistema no se puede eliminar"));
    }
    if let Some(home) = home {
        if home == real {
            return Some(t("es tu carpeta personal y no se puede eliminar entera"));
        }
        if home.starts_with(real) {
            return Some(t("contiene tu carpeta personal y no se puede eliminar"));
        }
    }
    if mounts.contains(real) {
        return Some(t("es un punto de montaje: desmonta el volumen en lugar de eliminarlo"));
    }
    None
}

// ---------------------------------------------------------------------------------------
// Operaciones sobre carpetas abiertas
// ---------------------------------------------------------------------------------------

fn open_dir(path: &Path) -> io::Result<OwnedFd> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(path)?;
    Ok(OwnedFd::from(file))
}

/// Abre la subcarpeta `name` de la carpeta abierta `parent`, sin seguir enlaces.
fn open_dir_at(parent: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `parent` es un descriptor abierto y `name` una cadena C válida.
    let fd = unsafe { libc::openat(parent, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` es un descriptor recién abierto que nadie más posee.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Datos del elemento `name` de la carpeta abierta `parent`, sin seguir enlaces.
fn stat_at(parent: RawFd, name: &CStr) -> io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `parent` es un descriptor abierto, `name` una cadena C válida y `st`
    // apunta a memoria del tamaño de `libc::stat`.
    if unsafe { libc::fstatat(parent, name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: la llamada ha terminado bien, así que la estructura está inicializada.
    Ok(unsafe { st.assume_init() })
}

fn fd_stat(fd: RawFd) -> io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` es un descriptor abierto y `st` apunta a memoria del tamaño de
    // `libc::stat`.
    if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: la llamada ha terminado bien, así que la estructura está inicializada.
    Ok(unsafe { st.assume_init() })
}

/// Quita el elemento `name` de la carpeta abierta `parent`. Una carpeta tiene que estar
/// vacía; de un enlace simbólico se quita el enlace.
fn unlink_at(parent: RawFd, name: &CStr, is_dir: bool) -> io::Result<()> {
    // SAFETY: `parent` es un descriptor abierto y `name` una cadena C válida.
    let rc = unsafe { libc::unlinkat(parent, name.as_ptr(), if is_dir { libc::AT_REMOVEDIR } else { 0 }) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Nombres de todo lo que hay en una carpeta abierta, sin «.» ni «..».
fn read_names(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    struct Stream(*mut libc::DIR);
    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: el puntero viene de `fdopendir` y se cierra una sola vez.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let copy = dir.try_clone()?.into_raw_fd();
    // SAFETY: `copy` es un descriptor propio; si la llamada va bien pasa a ser del flujo.
    let raw = unsafe { libc::fdopendir(copy) };
    if raw.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: la llamada ha fallado, así que el descriptor sigue siendo nuestro.
        unsafe {
            libc::close(copy);
        }
        return Err(e);
    }
    let stream = Stream(raw);
    // La copia comparte posición de lectura con el original: se empieza por el principio.
    // SAFETY: `stream.0` es un flujo de carpeta abierto.
    unsafe {
        libc::rewinddir(stream.0);
    }
    let mut names = Vec::new();
    loop {
        // SAFETY: `stream.0` es un flujo abierto; `errno` se pone a cero para distinguir
        // el final de la carpeta de un error, y el nombre devuelto es una cadena C
        // válida hasta la siguiente lectura, por lo que se copia enseguida.
        let name = unsafe {
            *libc::__errno_location() = 0;
            let entry = libc::readdir64(stream.0);
            if entry.is_null() {
                let e = io::Error::last_os_error();
                if e.raw_os_error().unwrap_or(0) != 0 {
                    return Err(e);
                }
                break;
            }
            CStr::from_ptr((*entry).d_name.as_ptr()).to_owned()
        };
        if name.as_bytes() != b"." && name.as_bytes() != b".." {
            names.push(name);
        }
    }
    Ok(names)
}

// ---------------------------------------------------------------------------------------
// Pruebas
// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicU32;

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Carpeta temporal propia de cada prueba; se borra al terminar.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let n = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
            let path = std::env::temp_dir().join(format!("disknova-archivos-{}-{tag}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Temp(fs::canonicalize(&path).unwrap())
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn dir(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(&p).unwrap();
            p
        }
        fn file(&self, rel: &str, content: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, content).unwrap();
            p
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            open_up(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Devuelve los permisos a todo el árbol para poder borrarlo.
    fn open_up(path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else { return };
        if meta.is_dir() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
            if let Ok(reader) = fs::read_dir(path) {
                for item in reader.flatten() {
                    open_up(&item.path());
                }
            }
        }
    }

    fn is_root() -> bool {
        // SAFETY: llamada sin argumentos que no puede fallar.
        unsafe { libc::geteuid() == 0 }
    }

    fn test_env() -> Env {
        let rename: fn(&Path, &Path) -> io::Result<()> = |from, to| fs::rename(from, to);
        Env { rename, direct_copy: true, on_block: None, home: None, mounts: HashSet::new() }
    }

    fn cross_device_env() -> Env {
        let rename: fn(&Path, &Path) -> io::Result<()> = |_, _| Err(io::Error::from_raw_os_error(libc::EXDEV));
        Env { rename, ..test_env() }
    }

    fn run(items: &[PathBuf], dest: &Path, moving: bool, policy: Conflict, env: fn() -> Env) -> Progress {
        let plan = plan_transfer(items, dest, moving, &AtomicBool::new(false)).unwrap();
        let state = Arc::new(Mutex::new(Progress::default()));
        transfer_with(plan, moving, policy, state.clone(), Arc::new(AtomicBool::new(false)), env).join().unwrap();
        let out = lock(&state).clone();
        assert!(out.done);
        out
    }

    fn copy(items: &[PathBuf], dest: &Path, policy: Conflict) -> Progress {
        run(items, dest, false, policy, test_env)
    }

    fn remove(items: Vec<PathBuf>, env: impl FnOnce() -> Env + Send + 'static) -> Progress {
        let state = Arc::new(Mutex::new(Progress::default()));
        delete_with(items, state.clone(), Arc::new(AtomicBool::new(false)), env).join().unwrap();
        let out = lock(&state).clone();
        assert!(out.done);
        out
    }

    /// Nombres de todo lo que hay en una carpeta, ocultos incluidos, ordenados.
    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        out.sort();
        out
    }

    fn no_parts(dir: &Path) {
        // Las carpetas que la prueba ha dejado sin permiso de lectura no se miran.
        let Ok(reader) = fs::read_dir(dir) else { return };
        for item in reader.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            assert!(!name.contains(PART_SUFFIX), "queda un archivo provisional: {name}");
            if item.file_type().unwrap().is_dir() {
                no_parts(&item.path());
            }
        }
    }

    // ----- Nombres, orden y fechas -----

    #[test]
    fn names_are_validated() {
        assert!(valid_name("informe final.pdf").is_ok());
        assert!(valid_name("ñandú").is_ok());
        assert!(valid_name("").is_err());
        assert!(valid_name(".").is_err());
        assert!(valid_name("..").is_err());
        assert!(valid_name("a/b").is_err());
        assert!(valid_name("a\0b").is_err());
        assert!(valid_name(&"x".repeat(255)).is_ok());
        assert!(valid_name(&"x".repeat(256)).is_err());
        assert!(valid_name(&"ñ".repeat(128)).is_err());
    }

    #[test]
    fn numbered_names_keep_the_extension() {
        let n = |name: &str, i, dir| numbered_name(OsStr::new(name), i, dir).to_string_lossy().into_owned();
        assert_eq!(n("informe.pdf", 2, false), "informe (2).pdf");
        assert_eq!(n("informe.pdf", 3, false), "informe (3).pdf");
        assert_eq!(n("copia.tar.gz", 2, false), "copia (2).tar.gz");
        assert_eq!(n("notas", 2, false), "notas (2)");
        assert_eq!(n(".bashrc", 2, false), ".bashrc (2)");
        assert_eq!(n("carpeta.v2", 2, true), "carpeta.v2 (2)");
        let long = n(&format!("{}.txt", "ñ".repeat(125)), 2, false);
        assert!(long.len() <= NAME_MAX);
        assert!(long.ends_with(" (2).txt"));
        assert!(long.starts_with("ññ"));
    }

    #[test]
    fn part_names_fit_in_the_limit() {
        let part = part_path(Path::new("/tmp/x/foto.jpg"), 0);
        assert_eq!(part, Path::new("/tmp/x/.foto.jpg.disknova-parte"));
        assert_eq!(part_path(Path::new("/tmp/x/foto.jpg"), 3), Path::new("/tmp/x/.foto.jpg.disknova-parte3"));
        let long = part_path(&Path::new("/tmp").join("a".repeat(255)), 0);
        assert_eq!(long.file_name().unwrap().len(), NAME_MAX);
    }

    #[test]
    fn natural_order_ignores_case_and_accents() {
        let mut v = vec!["foto 10.jpg", "Foto 2.jpg", "árbol", "zeta", "Beta", "foto 1.jpg", "foto 002.jpg"];
        v.sort_by(|a, b| natural_cmp(&fold(a), &fold(b)).then_with(|| a.cmp(b)));
        assert_eq!(v, vec!["árbol", "Beta", "foto 1.jpg", "Foto 2.jpg", "foto 002.jpg", "foto 10.jpg", "zeta"]);
        assert_eq!(natural_cmp(&fold("a"), &fold("a1")), Ordering::Less);
        assert_eq!(natural_cmp(&fold("99999999999999999999999"), &fold("100000000000000000000000")), Ordering::Less);
    }

    #[test]
    fn time_is_formatted_in_spanish() {
        let text = format_time(1_795_871_100);
        let parts: Vec<&str> = text.split(' ').collect();
        assert_eq!(parts.len(), 4, "{text}");
        assert!(parts[0].parse::<u32>().is_ok());
        assert!(["ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic"].contains(&parts[1]));
        assert!(parts[2] == "2026" || parts[2] == "2027", "{text}");
        assert_eq!(parts[3].len(), 5);
        assert_eq!(&parts[3][2..3], ":");
    }

    // ----- Listado -----

    #[test]
    fn listing_sorts_and_describes() {
        let t = Temp::new("lista");
        t.file("b.txt", b"hola");
        t.file("A 10.txt", b"");
        t.file("a 9.txt", b"123456");
        t.file(".oculto", b"x");
        t.dir("Zeta");
        t.dir("alfa");
        symlink(t.path().join("alfa"), t.path().join("enlace a carpeta")).unwrap();
        symlink("no-existe", t.path().join("roto")).unwrap();
        let raw = OsStr::from_bytes(b"mal\xffnombre");
        fs::write(t.path().join(raw), b"z").unwrap();

        let shown: Vec<Entry> = list_dir(t.path(), false).unwrap();
        let labels: Vec<&str> = shown.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(labels, vec!["alfa", "enlace a carpeta", "Zeta", "a 9.txt", "A 10.txt", "b.txt", "mal\u{fffd}nombre", "roto"]);
        let by = |name: &str| shown.iter().find(|e| e.name == name).unwrap();
        assert!(by("alfa").is_dir && !by("alfa").is_symlink && by("alfa").size == 0);
        assert!(by("enlace a carpeta").is_dir && by("enlace a carpeta").is_symlink);
        assert!(!by("roto").is_dir && by("roto").is_symlink && !by("roto").readable);
        assert_eq!(by("a 9.txt").size, 6);
        assert!(by("a 9.txt").readable && !by("a 9.txt").hidden);
        assert!(by("a 9.txt").modified > 1_600_000_000);
        // Con el nombre real, no con el mostrado, se llega al archivo.
        assert_eq!(fs::read(&by("mal\u{fffd}nombre").path).unwrap(), b"z");

        let all = list_dir(t.path(), true).unwrap();
        assert_eq!(all.len(), shown.len() + 1);
        assert!(all.iter().any(|e| e.name == ".oculto" && e.hidden));
    }

    #[test]
    fn listing_errors_are_explained() {
        let t = Temp::new("lista-errores");
        let file = t.file("archivo", b"x");
        assert!(list_dir(&t.path().join("nada"), false).unwrap_err().contains("no existe"));
        assert!(list_dir(&file, false).unwrap_err().contains("no es una carpeta"));
        if !is_root() {
            let closed = t.dir("cerrada");
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(list_dir(&closed, false).unwrap_err().contains("No tienes permiso"));
            let listed = list_dir(t.path(), false).unwrap();
            assert!(!listed.iter().find(|e| e.name == "cerrada").unwrap().readable);
        }
    }

    #[test]
    fn locations_report_space() {
        let t = Temp::new("lugar");
        let place = location("Pruebas", t.path());
        assert_eq!(place.name, "Pruebas");
        assert!(place.total.unwrap() > 0);
        assert!(place.free.unwrap() <= place.total.unwrap());
        assert!(!place.read_only);
        assert!(free_space(t.path()).unwrap() <= place.total.unwrap());
        assert!(free_space(&t.path().join("no-existe")).is_none());
        assert!(location("Nada", &t.path().join("no-existe")).total.is_none());
    }

    // ----- Crear carpeta y renombrar -----

    #[test]
    fn folders_are_created_once() {
        let t = Temp::new("crear");
        let made = make_dir(t.path(), "Nueva carpeta").unwrap();
        assert!(made.is_dir());
        assert!(make_dir(t.path(), "Nueva carpeta").unwrap_err().contains("Ya existe"));
        assert!(make_dir(t.path(), "a/b").is_err());
        assert!(make_dir(&t.path().join("no-existe"), "x").is_err());
    }

    #[test]
    fn renaming_never_replaces() {
        let t = Temp::new("renombrar");
        let a = t.file("a.txt", b"uno");
        t.file("b.txt", b"dos");
        assert!(rename(&a, "b.txt").unwrap_err().contains("Ya existe"));
        assert_eq!(fs::read(t.path().join("b.txt")).unwrap(), b"dos");
        assert_eq!(fs::read(&a).unwrap(), b"uno");
        assert!(rename(&a, "x/y").is_err());
        assert_eq!(rename(&a, "a.txt").unwrap(), a);
        let c = rename(&a, "c con espacios.txt").unwrap();
        assert_eq!(fs::read(&c).unwrap(), b"uno");
        assert!(!a.exists());
        assert!(rename(&t.path().join("fantasma"), "z").is_err());
        // Un enlace se renombra él, no aquello a lo que apunta.
        symlink("b.txt", t.path().join("enlace")).unwrap();
        let moved = rename(&t.path().join("enlace"), "otro enlace").unwrap();
        assert!(fs::symlink_metadata(&moved).unwrap().file_type().is_symlink());
        assert!(t.path().join("b.txt").exists());
    }

    // ----- Preparación -----

    #[test]
    fn plan_measures_and_finds_conflicts() {
        let t = Temp::new("plan");
        t.file("origen/a.txt", b"12345");
        t.file("origen/sub/b.bin", &[7u8; 1000]);
        symlink("a.txt", t.path().join("origen/enlace")).unwrap();
        let single = t.file("suelto.txt", b"123");
        let dest = t.dir("destino");
        t.file("destino/suelto.txt", b"viejo");

        let plan = plan_transfer(&[t.path().join("origen"), single.clone()], &dest, false, &AtomicBool::new(false)).unwrap();
        assert_eq!(plan.total_bytes, 1008);
        assert_eq!(plan.total_files, 4);
        assert_eq!(plan.weights, vec![(1005, 3), (3, 1)]);
        assert_eq!(plan.conflicts, vec!["suelto.txt".to_string()]);
        assert_eq!(plan.dest, dest);

        // Dos orígenes con el mismo nombre chocan entre sí.
        let twin = t.file("otra/suelto.txt", b"gemelo");
        let empty = t.dir("vacio");
        let plan = plan_transfer(&[single, twin], &empty, false, &AtomicBool::new(false)).unwrap();
        assert_eq!(plan.conflicts, vec!["suelto.txt".to_string()]);
    }

    #[test]
    fn plan_rejects_impossible_requests() {
        let t = Temp::new("plan-rechazos");
        let folder = t.dir("carpeta");
        let inner = t.dir("carpeta/dentro/mas");
        let file = t.file("archivo.txt", b"x");
        let dest = t.dir("destino");

        assert!(plan_transfer(&[], &dest, false, &AtomicBool::new(false)).unwrap_err().contains("seleccionado"));
        assert!(plan_transfer(&[file.clone()], &t.path().join("nada"), false, &AtomicBool::new(false)).unwrap_err().contains("no existe"));
        assert!(plan_transfer(&[file.clone()], &file, false, &AtomicBool::new(false)).unwrap_err().contains("no es una carpeta"));
        assert!(plan_transfer(&[t.path().join("fantasma")], &dest, false, &AtomicBool::new(false)).unwrap_err().contains("ya no existe"));
        // Una carpeta dentro de sí misma, directamente o más abajo, y también a través
        // de un enlace que lleva dentro.
        assert!(plan_transfer(&[folder.clone()], &folder, false, &AtomicBool::new(false)).unwrap_err().contains("dentro de sí misma"));
        assert!(plan_transfer(&[folder.clone()], &inner, false, &AtomicBool::new(false)).unwrap_err().contains("dentro de sí misma"));
        assert!(plan_transfer(&[folder.clone()], &inner, true, &AtomicBool::new(false)).unwrap_err().contains("dentro de sí misma"));
        symlink(&inner, t.path().join("atajo")).unwrap();
        assert!(plan_transfer(&[folder.clone()], &t.path().join("atajo"), false, &AtomicBool::new(false)).unwrap_err().contains("dentro de sí misma"));
        // Mover a donde ya está no tiene sentido; copiar ahí sí (crea un duplicado).
        assert!(plan_transfer(&[file.clone()], t.path(), true, &AtomicBool::new(false)).unwrap_err().contains("ya está"));
        let plan = plan_transfer(&[file.clone()], t.path(), false, &AtomicBool::new(false)).unwrap();
        assert!(plan.conflicts.is_empty());
        // Una carpeta con un nombre que empieza igual no es «dentro».
        let sibling = t.dir("carpeta2");
        assert!(plan_transfer(&[folder], &sibling, false, &AtomicBool::new(false)).is_ok());

        if !is_root() {
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(plan_transfer(&[file], &dest, false, &AtomicBool::new(false)).unwrap_err().contains("No tienes permiso para escribir"));
        }
    }

    #[test]
    fn plan_checks_free_space() {
        let t = Temp::new("plan-espacio");
        let dest = t.dir("destino");
        let Some(free) = free_space(&dest) else { return };
        // Un archivo disperso: aparenta ser enorme sin ocupar sitio.
        let huge = t.path().join("enorme.bin");
        let Some(len) = free.checked_add(64 * 1024 * 1024) else { return };
        let file = File::create(&huge).unwrap();
        if file.set_len(len).is_err() {
            return;
        }
        drop(file);
        let err = plan_transfer(&[huge.clone()], &dest, false, &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("No hay espacio suficiente"), "{err}");
        // Mover dentro del mismo sistema de archivos no necesita espacio.
        assert!(plan_transfer(&[huge], &dest, true, &AtomicBool::new(false)).is_ok());
    }

    // ----- Copiar -----

    #[test]
    fn copies_nested_trees_with_metadata() {
        let t = Temp::new("copia");
        let a = t.file("origen/a.txt", b"contenido de a");
        t.file("origen/sub/profundo/b.bin", &vec![0xABu8; 3 * BLOCK + 17]);
        t.file("origen/sub/vacio.txt", b"");
        t.dir("origen/carpeta vacia");
        fs::set_permissions(&a, fs::Permissions::from_mode(0o640)).unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
        File::options().write(true).open(&a).unwrap().set_modified(when).unwrap();
        fs::set_permissions(t.path().join("origen/sub"), fs::Permissions::from_mode(0o750)).unwrap();
        let dest = t.dir("destino");

        let p = copy(&[t.path().join("origen")], &dest, Conflict::Skip);
        assert!(p.error.is_none() && !p.cancelled && p.issues.is_empty(), "{p:?}");
        assert_eq!((p.bytes, p.total_bytes), (3 * BLOCK as u64 + 31, 3 * BLOCK as u64 + 31));
        assert_eq!((p.files, p.total_files), (3, 3));
        assert_eq!(p.summary, "Se ha copiado 1 elemento.");
        assert!(p.current.is_empty());

        let copied = dest.join("origen");
        assert_eq!(fs::read(copied.join("a.txt")).unwrap(), b"contenido de a");
        assert_eq!(fs::read(copied.join("sub/profundo/b.bin")).unwrap(), vec![0xABu8; 3 * BLOCK + 17]);
        assert_eq!(fs::read(copied.join("sub/vacio.txt")).unwrap(), b"");
        assert!(copied.join("carpeta vacia").is_dir());
        let meta = fs::metadata(copied.join("a.txt")).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o640);
        assert_eq!(meta.mtime(), 1_500_000_000);
        assert_eq!(fs::metadata(copied.join("sub")).unwrap().mode() & 0o7777, 0o750);
        // El origen sigue intacto.
        assert_eq!(fs::read(&a).unwrap(), b"contenido de a");
        no_parts(&dest);
    }

    #[test]
    fn copies_with_the_manual_method_too() {
        let t = Temp::new("copia-manual");
        let data: Vec<u8> = (0..(2 * BLOCK + 999)).map(|i| (i % 251) as u8).collect();
        let src = t.file("origen/datos.bin", &data);
        let empty = t.file("origen/vacio.bin", b"");
        let dest = t.dir("destino");
        // Como si el sistema no supiera copiar por su cuenta: se lee y se escribe.
        let p = run(&[src, empty], &dest, false, Conflict::Skip, || Env { direct_copy: false, ..test_env() });
        assert!(p.issues.is_empty() && p.error.is_none(), "{p:?}");
        assert_eq!(fs::read(dest.join("datos.bin")).unwrap(), data);
        assert_eq!(fs::read(dest.join("vacio.bin")).unwrap(), b"");
        assert_eq!(p.bytes, data.len() as u64);
        no_parts(&dest);
    }

    #[test]
    fn symlinks_are_copied_as_links() {
        let t = Temp::new("enlaces");
        let outside = t.file("fuera/secreto.txt", b"no se copia");
        t.file("origen/real.txt", b"real");
        t.dir("origen/carpeta");
        symlink("real.txt", t.path().join("origen/relativo")).unwrap();
        symlink("no-existe", t.path().join("origen/roto")).unwrap();
        symlink(&outside, t.path().join("origen/hacia fuera")).unwrap();
        symlink(t.path().join("fuera"), t.path().join("origen/carpeta fuera")).unwrap();
        let dest = t.dir("destino");

        let p = copy(&[t.path().join("origen")], &dest, Conflict::Skip);
        assert!(p.issues.is_empty() && p.error.is_none(), "{p:?}");
        let copied = dest.join("origen");
        assert_eq!(fs::read_link(copied.join("relativo")).unwrap(), Path::new("real.txt"));
        assert_eq!(fs::read_link(copied.join("roto")).unwrap(), Path::new("no-existe"));
        assert_eq!(fs::read_link(copied.join("hacia fuera")).unwrap(), outside);
        assert_eq!(fs::read_link(copied.join("carpeta fuera")).unwrap(), t.path().join("fuera"));
        // No se ha copiado lo de fuera: el enlace a la carpeta sigue siendo un enlace.
        assert!(fs::symlink_metadata(copied.join("carpeta fuera")).unwrap().file_type().is_symlink());
        assert_eq!(names(&copied), vec!["carpeta", "carpeta fuera", "hacia fuera", "real.txt", "relativo", "roto"]);
        // Un enlace suelto como elemento de primer nivel, también.
        let dest2 = t.dir("destino2");
        let p = copy(&[t.path().join("origen/roto")], &dest2, Conflict::Skip);
        assert!(p.issues.is_empty(), "{p:?}");
        assert_eq!(fs::read_link(dest2.join("roto")).unwrap(), Path::new("no-existe"));
    }

    #[test]
    fn replacing_never_writes_through_a_link() {
        let t = Temp::new("reemplazo-enlace");
        let victim = t.file("fuera/victima.txt", b"intacto");
        let src = t.file("origen/dato.txt", b"nuevo");
        let dest = t.dir("destino");
        symlink(&victim, dest.join("dato.txt")).unwrap();
        // En el destino hay un enlace con ese nombre: se sustituye el enlace, no se
        // escribe en el archivo al que apunta.
        let p = copy(&[src], &dest, Conflict::Replace);
        assert!(p.issues.is_empty(), "{p:?}");
        assert_eq!(fs::read(&victim).unwrap(), b"intacto");
        assert!(fs::symlink_metadata(dest.join("dato.txt")).unwrap().is_file());
        assert_eq!(fs::read(dest.join("dato.txt")).unwrap(), b"nuevo");

        // Un enlace a una carpeta en el destino no se usa para fusionar dentro de ella.
        let outside = t.dir("fuera/carpeta");
        t.file("origen2/carpeta/x.txt", b"x");
        let dest2 = t.dir("destino2");
        symlink(&outside, dest2.join("carpeta")).unwrap();
        let p = copy(&[t.path().join("origen2/carpeta")], &dest2, Conflict::Replace);
        assert_eq!(p.issues.len(), 1, "{p:?}");
        assert!(names(&outside).is_empty());
    }

    #[test]
    fn conflict_skip_keeps_the_destination() {
        let t = Temp::new("omitir");
        let a = t.file("origen/a.txt", b"nuevo");
        let b = t.file("origen/b.txt", b"b");
        let dest = t.dir("destino");
        t.file("destino/a.txt", b"viejo");
        let p = copy(&[a, b], &dest, Conflict::Skip);
        assert!(p.issues.is_empty());
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"viejo");
        assert_eq!(fs::read(dest.join("b.txt")).unwrap(), b"b");
        assert_eq!(p.summary, "Se ha copiado 1 elemento. 1 se ha dejado como estaba porque ya existía en el destino.");
        assert_eq!((p.bytes, p.files), (p.total_bytes, p.total_files));
    }

    #[test]
    fn conflict_replace_overwrites_files() {
        let t = Temp::new("reemplazar");
        let a = t.file("origen/a.txt", b"nuevo y mas largo");
        let dest = t.dir("destino");
        t.file("destino/a.txt", b"viejo");
        let p = copy(&[a], &dest, Conflict::Replace);
        assert!(p.issues.is_empty());
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"nuevo y mas largo");
        assert_eq!(names(&dest), vec!["a.txt"]);
    }

    #[test]
    fn conflict_keep_both_numbers_the_copies() {
        let t = Temp::new("ambos");
        let a = t.file("origen/a.txt", b"nuevo");
        t.file("origen/carpeta/x", b"x");
        let dest = t.dir("destino");
        t.file("destino/a.txt", b"viejo");
        t.file("destino/a (2).txt", b"otro");
        t.dir("destino/carpeta");
        let p = copy(&[a.clone(), t.path().join("origen/carpeta")], &dest, Conflict::KeepBoth);
        assert!(p.issues.is_empty(), "{p:?}");
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"viejo");
        assert_eq!(fs::read(dest.join("a (2).txt")).unwrap(), b"otro");
        assert_eq!(fs::read(dest.join("a (3).txt")).unwrap(), b"nuevo");
        assert_eq!(fs::read(dest.join("carpeta (2)/x")).unwrap(), b"x");
        assert!(names(&dest.join("carpeta")).is_empty());

        // Copiar en la misma carpeta duplica, sea cual sea la política elegida.
        let p = copy(&[a.clone()], &t.path().join("origen"), Conflict::Replace);
        assert!(p.issues.is_empty(), "{p:?}");
        assert_eq!(fs::read(&a).unwrap(), b"nuevo");
        assert_eq!(fs::read(t.path().join("origen/a (2).txt")).unwrap(), b"nuevo");
        let p = copy(&[t.path().join("origen/carpeta")], &t.path().join("origen"), Conflict::Skip);
        assert!(p.issues.is_empty(), "{p:?}");
        assert_eq!(fs::read(t.path().join("origen/carpeta (2)/x")).unwrap(), b"x");
    }

    #[test]
    fn replace_merges_folders() {
        let t = Temp::new("fusion");
        t.file("origen/datos/comun.txt", b"nuevo");
        t.file("origen/datos/solo origen.txt", b"o");
        t.file("origen/datos/sub/n.txt", b"n");
        let dest = t.dir("destino");
        t.file("destino/datos/comun.txt", b"viejo");
        t.file("destino/datos/solo destino.txt", b"d");
        t.file("destino/datos/sub/d.txt", b"d");
        fs::set_permissions(dest.join("datos"), fs::Permissions::from_mode(0o711)).unwrap();

        let p = copy(&[t.path().join("origen/datos")], &dest, Conflict::Replace);
        assert!(p.issues.is_empty(), "{p:?}");
        let merged = dest.join("datos");
        assert_eq!(fs::read(merged.join("comun.txt")).unwrap(), b"nuevo");
        assert_eq!(fs::read(merged.join("solo origen.txt")).unwrap(), b"o");
        assert_eq!(fs::read(merged.join("solo destino.txt")).unwrap(), b"d");
        assert_eq!(names(&merged.join("sub")), vec!["d.txt", "n.txt"]);
        // La carpeta que ya existía conserva sus propios permisos.
        assert_eq!(fs::metadata(&merged).unwrap().mode() & 0o7777, 0o711);
    }

    #[test]
    fn folder_and_file_never_replace_each_other() {
        let t = Temp::new("mezcla");
        let file = t.file("origen/cosa", b"archivo");
        t.file("origen2/otra/dentro.txt", b"x");
        t.file("origen3/datos/choque", b"archivo dentro");
        let dest = t.dir("destino");
        t.file("destino/cosa/contenido.txt", b"carpeta");
        t.file("destino/otra", b"archivo en destino");
        t.file("destino/datos/choque/hondo.txt", b"h");

        let p = copy(&[file, t.path().join("origen2/otra"), t.path().join("origen3/datos")], &dest, Conflict::Replace);
        assert_eq!(p.issues.len(), 3, "{p:?}");
        assert!(p.error.is_none());
        assert_eq!(fs::read(dest.join("cosa/contenido.txt")).unwrap(), b"carpeta");
        assert_eq!(fs::read(dest.join("otra")).unwrap(), b"archivo en destino");
        assert_eq!(fs::read(dest.join("datos/choque/hondo.txt")).unwrap(), b"h");
        assert_eq!(p.summary, "No se ha copiado nada. 3 elementos no se han podido tratar.");
        no_parts(&dest);
    }

    #[test]
    fn transfer_refuses_a_folder_inside_itself() {
        let t = Temp::new("dentro");
        let folder = t.dir("carpeta");
        t.file("carpeta/a.txt", b"a");
        let inner = t.dir("carpeta/dentro");
        // Aunque alguien prepare el plan a mano, la tarea tampoco lo hace.
        let plan = Plan { items: vec![folder.clone()], dest: inner.clone(), total_bytes: 1, total_files: 1, conflicts: Vec::new(), weights: vec![(1, 1)] };
        let state = Arc::new(Mutex::new(Progress::default()));
        transfer_with(plan, false, Conflict::Replace, state.clone(), Arc::new(AtomicBool::new(false)), test_env).join().unwrap();
        let p = lock(&state).clone();
        assert!(p.done && p.issues.len() == 1, "{p:?}");
        assert!(p.issues[0].contains("dentro de sí misma"));
        assert!(names(&inner).is_empty());
    }

    #[test]
    fn cancelling_leaves_no_partial_file() {
        let t = Temp::new("cancelar");
        let data = vec![0x5Au8; 6 * BLOCK];
        let src = t.file("origen/grande.bin", &data);
        let later = t.file("origen/z-despues.txt", b"no llega");
        let dest = t.dir("destino");
        t.file("destino/grande.bin", b"version anterior");

        let plan = plan_transfer(&[src.clone(), later], &dest, false, &AtomicBool::new(false)).unwrap();
        let state = Arc::new(Mutex::new(Progress::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let trigger = stop.clone();
        let env = move || Env { on_block: Some(Box::new(move || trigger.store(true, AtomicOrdering::Relaxed))), ..test_env() };
        transfer_with(plan, false, Conflict::Replace, state.clone(), stop, env).join().unwrap();
        let p = lock(&state).clone();
        assert!(p.done && p.cancelled && p.error.is_none(), "{p:?}");
        assert!(p.bytes >= BLOCK as u64 && p.bytes < data.len() as u64, "{p:?}");
        assert!(p.summary.starts_with("Operación cancelada."));
        // Ni archivo a medias ni provisional; lo que había sigue como estaba.
        assert_eq!(names(&dest), vec!["grande.bin"]);
        assert_eq!(fs::read(dest.join("grande.bin")).unwrap(), b"version anterior");
        assert_eq!(fs::read(&src).unwrap(), data);
    }

    #[test]
    fn cancelling_a_move_keeps_the_source() {
        let t = Temp::new("cancelar-mover");
        let data = vec![0x33u8; 4 * BLOCK];
        t.file("origen/lote/a-grande.bin", &data);
        t.file("origen/lote/b.txt", b"b");
        let dest = t.dir("destino");

        let plan = plan_transfer(&[t.path().join("origen/lote")], &dest, true, &AtomicBool::new(false)).unwrap();
        let state = Arc::new(Mutex::new(Progress::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let trigger = stop.clone();
        let env = move || Env { on_block: Some(Box::new(move || trigger.store(true, AtomicOrdering::Relaxed))), ..cross_device_env() };
        transfer_with(plan, true, Conflict::Skip, state.clone(), stop, env).join().unwrap();
        let p = lock(&state).clone();
        assert!(p.done && p.cancelled, "{p:?}");
        assert_eq!(fs::read(t.path().join("origen/lote/a-grande.bin")).unwrap(), data);
        assert_eq!(fs::read(t.path().join("origen/lote/b.txt")).unwrap(), b"b");
        no_parts(&dest);
        assert!(!dest.join("lote/a-grande.bin").exists());
    }

    #[test]
    fn unreadable_file_is_reported_and_the_rest_continues() {
        if is_root() {
            return;
        }
        let t = Temp::new("sin-lectura");
        let locked = t.file("origen/cerrado.txt", b"secreto");
        t.file("origen/libre.txt", b"libre");
        t.file("origen/sub cerrada/x.txt", b"x");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(t.path().join("origen/sub cerrada"), fs::Permissions::from_mode(0o000)).unwrap();
        let dest = t.dir("destino");

        let p = copy(&[t.path().join("origen")], &dest, Conflict::Skip);
        assert!(p.error.is_none() && !p.cancelled);
        assert_eq!(p.issues.len(), 2, "{p:?}");
        assert!(p.issues.iter().any(|i| i.contains("cerrado.txt") && i.contains("no tienes permiso")));
        assert!(p.issues.iter().any(|i| i.contains("sub cerrada")));
        assert_eq!(fs::read(dest.join("origen/libre.txt")).unwrap(), b"libre");
        assert!(!dest.join("origen/cerrado.txt").exists());
        assert_eq!(p.summary, "No se ha copiado nada. 2 elementos no se han podido tratar.");
        no_parts(&dest);

        // Al mover a otro sistema de archivos, lo que no se copió entero no se quita.
        let dest2 = t.dir("destino2");
        let p = run(&[t.path().join("origen")], &dest2, true, Conflict::Skip, cross_device_env);
        assert!(p.issues.iter().any(|i| i.contains("no se ha quitado del origen")), "{p:?}");
        assert!(locked.exists());
        assert!(t.path().join("origen/libre.txt").exists());
        assert_eq!(fs::read(dest2.join("origen/libre.txt")).unwrap(), b"libre");
    }

    #[test]
    fn special_files_are_skipped() {
        let t = Temp::new("especiales");
        t.file("origen/normal.txt", b"n");
        let pipe = t.path().join("origen/tuberia");
        let c = CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c` es una cadena C válida; se crea una tubería dentro de la carpeta
        // temporal de la prueba.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let dest = t.dir("destino");
        let p = copy(&[t.path().join("origen")], &dest, Conflict::Skip);
        assert_eq!(p.issues.len(), 1, "{p:?}");
        assert!(p.issues[0].contains("tubería"));
        assert_eq!(names(&dest.join("origen")), vec!["normal.txt"]);
        assert_eq!((p.files, p.total_files), (2, 2));
    }

    #[test]
    fn odd_names_survive() {
        let t = Temp::new("nombres");
        let src = t.dir("origen");
        let odd: Vec<OsString> = vec![
            OsString::from("con espacios  dobles.txt"),
            OsString::from("acentos áéíóú ñ Ü.txt"),
            OsString::from("salto\nde línea.txt"),
            OsString::from(" empieza con espacio"),
            OsString::from("-guion.txt"),
            OsString::from("日本語.txt"),
            OsString::from_vec(b"no-utf8-\xff\xfe.bin".to_vec()),
            OsString::from_vec([b"largo-".to_vec(), vec![b'x'; 249]].concat()),
        ];
        for (i, name) in odd.iter().enumerate() {
            fs::write(src.join(name), format!("contenido {i}")).unwrap();
        }
        fs::create_dir(src.join(OsStr::from_bytes(b"carpeta \xc3\x28 rara"))).unwrap();
        fs::write(src.join(OsStr::from_bytes(b"carpeta \xc3\x28 rara")).join("dentro"), b"d").unwrap();
        let dest = t.dir("destino");

        let items: Vec<PathBuf> = fs::read_dir(&src).unwrap().map(|e| e.unwrap().path()).collect();
        let p = copy(&items, &dest, Conflict::Skip);
        assert!(p.issues.is_empty() && p.error.is_none(), "{p:?}");
        for (i, name) in odd.iter().enumerate() {
            assert_eq!(fs::read(dest.join(name)).unwrap(), format!("contenido {i}").as_bytes());
        }
        assert_eq!(fs::read(dest.join(OsStr::from_bytes(b"carpeta \xc3\x28 rara")).join("dentro")).unwrap(), b"d");
        no_parts(&dest);

        // Segunda pasada conservando ambos: los nombres con número siguen siendo válidos.
        let p = copy(&items, &dest, Conflict::KeepBoth);
        assert!(p.issues.is_empty(), "{p:?}");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 2 * items.len());
        assert!(dest.join(OsStr::from_bytes(b"no-utf8-\xff\xfe (2).bin")).exists());
        assert_eq!(plan_transfer(&items, &dest, false, &AtomicBool::new(false)).unwrap().conflicts.len(), items.len());

        // Y se eliminan sin problemas.
        let p = remove(vec![dest.clone()], test_env);
        assert!(p.issues.is_empty(), "{p:?}");
        assert!(!dest.exists());
    }

    #[test]
    fn destination_without_write_permission() {
        if is_root() {
            return;
        }
        let t = Temp::new("sin-escritura");
        let src = t.file("origen/a.txt", b"a");
        let dest = t.dir("destino");
        let plan = plan_transfer(&[src.clone()], &dest, false, &AtomicBool::new(false)).unwrap();
        // El permiso desaparece entre la preparación y la copia.
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o555)).unwrap();
        let state = Arc::new(Mutex::new(Progress::default()));
        transfer_with(plan, false, Conflict::Skip, state.clone(), Arc::new(AtomicBool::new(false)), test_env).join().unwrap();
        let p = lock(&state).clone();
        assert!(p.done && p.error.is_none(), "{p:?}");
        assert_eq!(p.issues.len(), 1);
        assert!(p.issues[0].contains("no se ha podido escribir en el destino (no tienes permiso)"), "{p:?}");
        assert!(names(&dest).is_empty());
        assert!(src.exists());

        // Una subcarpeta del destino sin permiso solo afecta a lo que iba dentro.
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();
        t.file("origen2/datos/cerrada/x.txt", b"x");
        t.file("origen2/datos/y.txt", b"y");
        let closed = t.dir("destino/datos/cerrada");
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o555)).unwrap();
        let p = copy(&[t.path().join("origen2/datos")], &dest, Conflict::Replace);
        assert_eq!(p.issues.len(), 1, "{p:?}");
        assert_eq!(fs::read(dest.join("datos/y.txt")).unwrap(), b"y");
    }

    #[test]
    fn vanished_destination_stops_the_task() {
        let t = Temp::new("destino-perdido");
        let a = t.file("origen/a.txt", b"a");
        let b = t.file("origen/b.txt", b"b");
        let dest = t.dir("destino");
        let plan = plan_transfer(&[a.clone(), b], &dest, false, &AtomicBool::new(false)).unwrap();
        fs::remove_dir(&dest).unwrap();
        let state = Arc::new(Mutex::new(Progress::default()));
        transfer_with(plan, false, Conflict::Skip, state.clone(), Arc::new(AtomicBool::new(false)), test_env).join().unwrap();
        let p = lock(&state).clone();
        assert!(p.done && !p.cancelled);
        assert!(p.error.as_deref().unwrap().contains("ya no está disponible"), "{p:?}");
        assert!(p.summary.starts_with("La operación se ha detenido"));
        assert!(a.exists());
    }

    #[test]
    fn fatal_errors_are_recognised() {
        assert!(fatal_reason(&io::Error::from_raw_os_error(libc::ENOSPC)).unwrap().contains("sin espacio"));
        assert!(fatal_reason(&io::Error::from_raw_os_error(libc::EDQUOT)).is_some());
        assert!(fatal_reason(&io::Error::from_raw_os_error(libc::EROFS)).is_some());
        assert!(fatal_reason(&io::Error::from_raw_os_error(libc::EACCES)).is_none());
        assert!(fatal_reason(&io::Error::from_raw_os_error(libc::EFBIG)).is_none());
        assert_eq!(explain(&io::Error::from_raw_os_error(libc::EACCES)), "no tienes permiso");
        assert_eq!(explain(&io::Error::from_raw_os_error(9999)), "error 9999 del sistema");
    }

    #[test]
    fn leftover_part_files_are_not_touched() {
        let t = Temp::new("restos");
        let src = t.file("origen/a.txt", b"nuevo");
        let dest = t.dir("destino");
        // Un archivo del usuario que casualmente se llama como el provisional.
        t.file("destino/.a.txt.disknova-parte", b"del usuario");
        let p = copy(&[src], &dest, Conflict::Skip);
        assert!(p.issues.is_empty(), "{p:?}");
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"nuevo");
        assert_eq!(fs::read(dest.join(".a.txt.disknova-parte")).unwrap(), b"del usuario");
        assert_eq!(names(&dest), vec![".a.txt.disknova-parte", "a.txt"]);
    }

    // ----- Mover -----

    #[test]
    fn moving_on_the_same_filesystem_renames() {
        let t = Temp::new("mover");
        t.file("origen/carpeta/a.txt", b"a");
        t.file("origen/carpeta/sub/b.txt", b"b");
        let single = t.file("origen/suelto.txt", b"s");
        symlink("suelto.txt", t.path().join("origen/enlace")).unwrap();
        let dest = t.dir("destino");
        let p = run(&[t.path().join("origen/carpeta"), single, t.path().join("origen/enlace")], &dest, true, Conflict::Skip, test_env);
        assert!(p.issues.is_empty() && p.error.is_none(), "{p:?}");
        assert_eq!(p.summary, "Se han movido 3 elementos.");
        assert_eq!((p.bytes, p.files), (p.total_bytes, p.total_files));
        assert!(names(&t.path().join("origen")).is_empty());
        assert_eq!(fs::read(dest.join("carpeta/sub/b.txt")).unwrap(), b"b");
        assert_eq!(fs::read(dest.join("suelto.txt")).unwrap(), b"s");
        assert_eq!(fs::read_link(dest.join("enlace")).unwrap(), Path::new("suelto.txt"));
    }

    #[test]
    fn moving_across_filesystems_copies_then_removes() {
        let t = Temp::new("mover-exdev");
        let outside = t.file("fuera/intacto.txt", b"intacto");
        t.file("origen/carpeta/a.txt", b"a");
        t.file("origen/carpeta/sub/b.bin", &vec![9u8; BLOCK + 5]);
        symlink(t.path().join("fuera"), t.path().join("origen/carpeta/enlace fuera")).unwrap();
        let single = t.file("origen/suelto.txt", b"s");
        fs::set_permissions(&single, fs::Permissions::from_mode(0o600)).unwrap();
        let dest = t.dir("destino");

        let p = run(&[t.path().join("origen/carpeta"), single], &dest, true, Conflict::Skip, cross_device_env);
        assert!(p.issues.is_empty() && p.error.is_none(), "{p:?}");
        assert_eq!(p.summary, "Se han movido 2 elementos.");
        assert!(names(&t.path().join("origen")).is_empty());
        assert_eq!(fs::read(dest.join("carpeta/a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(dest.join("carpeta/sub/b.bin")).unwrap(), vec![9u8; BLOCK + 5]);
        assert_eq!(fs::read_link(dest.join("carpeta/enlace fuera")).unwrap(), t.path().join("fuera"));
        assert_eq!(fs::metadata(dest.join("suelto.txt")).unwrap().mode() & 0o7777, 0o600);
        // Al quitar el origen no se ha seguido el enlace que apuntaba fuera.
        assert_eq!(fs::read(&outside).unwrap(), b"intacto");
        no_parts(&dest);
    }

    #[test]
    fn moving_merges_and_respects_policies() {
        for env in [test_env as fn() -> Env, cross_device_env as fn() -> Env] {
            let t = Temp::new("mover-fusion");
            t.file("origen/datos/comun.txt", b"nuevo");
            t.file("origen/datos/solo origen.txt", b"o");
            t.file("origen/datos/sub/n.txt", b"n");
            let dest = t.dir("destino");
            t.file("destino/datos/comun.txt", b"viejo");
            t.file("destino/datos/solo destino.txt", b"d");

            // Omitir: no se toca nada, ni en el origen ni en el destino.
            let p = run(&[t.path().join("origen/datos")], &dest, true, Conflict::Skip, env);
            assert!(p.issues.is_empty(), "{p:?}");
            assert_eq!(fs::read(t.path().join("origen/datos/comun.txt")).unwrap(), b"nuevo");
            assert_eq!(fs::read(dest.join("datos/comun.txt")).unwrap(), b"viejo");

            // Reemplazar: se fusiona y el origen desaparece.
            let p = run(&[t.path().join("origen/datos")], &dest, true, Conflict::Replace, env);
            assert!(p.issues.is_empty(), "{p:?}");
            assert!(names(&t.path().join("origen")).is_empty());
            assert_eq!(fs::read(dest.join("datos/comun.txt")).unwrap(), b"nuevo");
            assert_eq!(fs::read(dest.join("datos/solo destino.txt")).unwrap(), b"d");
            assert_eq!(fs::read(dest.join("datos/sub/n.txt")).unwrap(), b"n");

            // Conservar ambos: llega con otro nombre.
            t.file("origen/datos/z.txt", b"z");
            let p = run(&[t.path().join("origen/datos")], &dest, true, Conflict::KeepBoth, env);
            assert!(p.issues.is_empty(), "{p:?}");
            assert_eq!(fs::read(dest.join("datos (2)/z.txt")).unwrap(), b"z");
            assert!(names(&t.path().join("origen")).is_empty());

            // Carpeta contra archivo: se anota y el origen se queda.
            t.file("origen/datos/comun.txt/dentro", b"carpeta en origen");
            let p = run(&[t.path().join("origen/datos")], &dest, true, Conflict::Replace, env);
            assert_eq!(p.issues.len(), 1, "{p:?}");
            assert_eq!(fs::read(t.path().join("origen/datos/comun.txt/dentro")).unwrap(), b"carpeta en origen");
            assert_eq!(fs::read(dest.join("datos/comun.txt")).unwrap(), b"nuevo");
        }
    }

    // ----- Eliminar -----

    #[test]
    fn deleting_removes_trees_but_not_link_targets() {
        let t = Temp::new("eliminar");
        let kept = t.file("fuera/conservar.txt", b"sigue aqui");
        t.file("borrar/a.txt", b"a");
        t.file("borrar/sub/profundo/b.txt", b"b");
        symlink(t.path().join("fuera"), t.path().join("borrar/enlace a carpeta")).unwrap();
        symlink(&kept, t.path().join("borrar/sub/enlace a archivo")).unwrap();
        symlink("no-existe", t.path().join("borrar/roto")).unwrap();
        symlink(t.path().join("fuera"), t.path().join("enlace suelto")).unwrap();
        let single = t.file("suelto.txt", b"s");

        let p = remove(vec![t.path().join("borrar"), t.path().join("enlace suelto"), single.clone()], test_env);
        assert!(p.issues.is_empty() && p.error.is_none() && !p.cancelled, "{p:?}");
        assert_eq!(p.summary, "Se han eliminado 3 elementos.");
        assert_eq!((p.files, p.total_files), (10, 10));
        assert!(!t.path().join("borrar").exists());
        assert!(fs::symlink_metadata(t.path().join("enlace suelto")).is_err());
        assert!(!single.exists());
        assert_eq!(fs::read(&kept).unwrap(), b"sigue aqui");
        assert_eq!(names(&t.path().join("fuera")), vec!["conservar.txt"]);
    }

    #[test]
    fn deleting_refuses_protected_places() {
        let none = HashSet::new();
        assert!(refusal(Path::new("/"), None, &none).is_some());
        assert!(refusal(Path::new("/home/ana"), Some(Path::new("/home/ana")), &none).unwrap().contains("carpeta personal"));
        assert!(refusal(Path::new("/home"), Some(Path::new("/home/ana")), &none).unwrap().contains("contiene tu carpeta personal"));
        assert!(refusal(Path::new("/home/ana/Documentos"), Some(Path::new("/home/ana")), &none).is_none());
        assert!(refusal(Path::new("/home/anabel"), Some(Path::new("/home/ana")), &none).is_none());
        let mounts: HashSet<PathBuf> = [PathBuf::from("/mnt/usb")].into_iter().collect();
        assert!(refusal(Path::new("/mnt/usb"), None, &mounts).unwrap().contains("punto de montaje"));
        assert!(refusal(Path::new("/mnt/usb/fotos"), None, &mounts).is_none());
        assert!(locate(Path::new("/")).is_err());
        assert!(locate(Path::new("/tmp/..")).is_err());
        assert!(locate(Path::new("/tmp/.")).is_err());
        // La tabla real de montajes incluye la raíz.
        assert!(Env::real().mounts.contains(Path::new("/")));

        // Con una carpeta personal y un punto de montaje simulados dentro de la carpeta
        // de pruebas, la tarea completa se niega y no borra nada.
        let t = Temp::new("protegidos");
        let home = t.dir("casa/ana");
        t.file("casa/ana/documento.txt", b"d");
        let mounted = t.dir("volumen");
        t.file("volumen/dato.txt", b"v");
        let (home_env, mount_env) = (home.clone(), mounted.clone());
        let env = move || Env { home: Some(home_env), mounts: [mount_env].into_iter().collect(), ..test_env() };
        let p = remove(vec![home.clone(), t.path().join("casa"), mounted.clone(), home.join("..")], env);
        assert_eq!(p.issues.len(), 4, "{p:?}");
        assert_eq!(p.summary, "No se ha eliminado nada. 4 elementos no se han podido tratar.");
        assert_eq!(fs::read(home.join("documento.txt")).unwrap(), b"d");
        assert_eq!(fs::read(mounted.join("dato.txt")).unwrap(), b"v");
    }

    #[test]
    fn deleting_does_not_cross_into_mounted_volumes() {
        let t = Temp::new("montado-dentro");
        t.file("zona/a.txt", b"a");
        t.file("zona/sub/b.txt", b"b");
        let mounted = t.dir("zona/sub/volumen");
        t.file("zona/sub/volumen/valioso.txt", b"valioso");
        let mount_env = mounted.clone();
        let env = move || Env { mounts: [mount_env].into_iter().collect(), ..test_env() };
        let p = remove(vec![t.path().join("zona")], env);
        assert_eq!(p.issues.len(), 1, "{p:?}");
        assert!(p.issues[0].contains("otro sistema de archivos"));
        // Lo demás se ha borrado; el volumen y el camino hasta él siguen en su sitio.
        assert_eq!(fs::read(mounted.join("valioso.txt")).unwrap(), b"valioso");
        assert!(!t.path().join("zona/a.txt").exists());
        assert!(!t.path().join("zona/sub/b.txt").exists());
        assert_eq!(p.summary, "No se ha eliminado nada. 1 elemento no se ha podido tratar.");
    }

    #[test]
    fn deleting_reports_what_it_cannot_remove() {
        if is_root() {
            return;
        }
        let t = Temp::new("eliminar-permisos");
        t.file("zona/libre.txt", b"l");
        t.file("zona/protegida/x.txt", b"x");
        fs::set_permissions(t.path().join("zona/protegida"), fs::Permissions::from_mode(0o555)).unwrap();
        let p = remove(vec![t.path().join("zona"), t.path().join("fantasma")], test_env);
        assert_eq!(p.issues.len(), 2, "{p:?}");
        assert!(p.issues.iter().any(|i| i.contains("x.txt") && i.contains("no tienes permiso")));
        assert!(p.issues.iter().any(|i| i.contains("fantasma") && i.contains("ya no existe")));
        assert!(t.path().join("zona/protegida/x.txt").exists());
        assert!(!t.path().join("zona/libre.txt").exists());
    }

    #[test]
    fn deleting_can_be_cancelled() {
        let t = Temp::new("eliminar-cancelar");
        t.file("zona/a.txt", b"a");
        let state = Arc::new(Mutex::new(Progress::default()));
        let stop = Arc::new(AtomicBool::new(true));
        delete_with(vec![t.path().join("zona")], state.clone(), stop, test_env).join().unwrap();
        let p = lock(&state).clone();
        assert!(p.done && p.cancelled, "{p:?}");
        assert!(t.path().join("zona/a.txt").exists());
        assert_eq!(p.summary, "Operación cancelada. No se ha eliminado nada.");
    }

    // ----- Origen y destino que se pisan -----

    #[test]
    fn planning_can_be_cancelled() {
        let t = Temp::new("plan-cancelar");
        t.file("origen/a.txt", b"a");
        let dest = t.dir("destino");
        let err = plan_transfer(&[t.path().join("origen")], &dest, false, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(err, "Operación cancelada.");
        assert!(plan_transfer(&[t.path().join("origen")], &dest, false, &AtomicBool::new(false)).is_ok());
    }

    #[test]
    fn the_same_element_is_never_moved_or_copied_onto_itself() {
        for env in [test_env as fn() -> Env, cross_device_env as fn() -> Env] {
            // Un enlace duro: dos nombres del mismo archivo en carpetas distintas.
            let t = Temp::new("mismo-elemento");
            let original = t.file("a/f.txt", b"unico");
            let dest = t.dir("b");
            fs::hard_link(&original, dest.join("f.txt")).unwrap();

            let p = run(&[original.clone()], &dest, true, Conflict::Replace, env);
            assert_eq!(p.issues.len(), 1, "{p:?}");
            assert!(p.issues[0].contains("son el mismo elemento"), "{p:?}");
            assert_eq!(p.summary, "No se ha movido nada. 1 elemento no se ha podido tratar.");
            assert_eq!(fs::read(&original).unwrap(), b"unico");
            assert_eq!(fs::read(dest.join("f.txt")).unwrap(), b"unico");

            let p = run(&[original.clone()], &dest, false, Conflict::Replace, env);
            assert_eq!(p.issues.len(), 1, "{p:?}");
            assert_eq!(p.summary, "No se ha copiado nada. 1 elemento no se ha podido tratar.");
            assert_eq!(fs::read(&original).unwrap(), b"unico");
            assert_eq!(fs::read(dest.join("f.txt")).unwrap(), b"unico");
            no_parts(&dest);

            // Con «Conservar ambos» no hay nada que pisar y el traslado se hace.
            let p = run(&[original.clone()], &dest, true, Conflict::KeepBoth, env);
            assert!(p.issues.is_empty(), "{p:?}");
            assert!(!original.exists());
            assert_eq!(fs::read(dest.join("f (2).txt")).unwrap(), b"unico");
        }
    }

    #[test]
    fn merging_never_writes_into_the_folder_being_walked() {
        for moving in [false, true] {
            for env in [test_env as fn() -> Env, cross_device_env as fn() -> Env] {
                // Llevar «d/d» a la carpeta que contiene a «d», con otro «d» más adentro.
                let t = Temp::new("fusion-propia");
                t.file("d/d/x", b"NIVEL2");
                t.file("d/d/y", b"y2");
                t.file("d/d/d/x", b"NIVEL3");
                t.file("d/d/d/y", b"y3");
                let p = run(&[t.path().join("d/d")], t.path(), moving, Conflict::Replace, env);
                assert!(p.error.is_none(), "{p:?}");
                assert!(p.issues.iter().any(|i| i.contains("d/d/d") && i.contains("su destino es la propia carpeta de origen")), "{p:?}");
                // Los dos niveles conservan su contenido: nada se ha pisado.
                assert_eq!(fs::read(t.path().join("d/x")).unwrap(), b"NIVEL2");
                assert_eq!(fs::read(t.path().join("d/y")).unwrap(), b"y2");
                assert_eq!(fs::read(t.path().join("d/d/d/x")).unwrap(), b"NIVEL3");
                assert_eq!(fs::read(t.path().join("d/d/d/y")).unwrap(), b"y3");
                // Una copia no modifica el origen.
                if !moving {
                    assert_eq!(fs::read(t.path().join("d/d/x")).unwrap(), b"NIVEL2");
                    assert_eq!(fs::read(t.path().join("d/d/y")).unwrap(), b"y2");
                }
                no_parts(t.path());

                // Aplanar solo dos niveles sigue funcionando sin incidencias.
                let t = Temp::new("aplanar");
                t.file("d/d/x", b"x");
                t.file("d/d/sub/z", b"z");
                t.file("d/otro", b"o");
                let p = run(&[t.path().join("d/d")], t.path(), moving, Conflict::Replace, env);
                assert!(p.issues.is_empty() && p.error.is_none(), "{p:?}");
                assert_eq!(fs::read(t.path().join("d/x")).unwrap(), b"x");
                assert_eq!(fs::read(t.path().join("d/sub/z")).unwrap(), b"z");
                assert_eq!(fs::read(t.path().join("d/otro")).unwrap(), b"o");
                assert_eq!(t.path().join("d/d").exists(), !moving);
            }
        }
    }

    #[test]
    fn replace_never_overwrites_what_the_task_just_brought() {
        for moving in [false, true] {
            for env in [test_env as fn() -> Env, cross_device_env as fn() -> Env] {
                let t = Temp::new("gemelos");
                let a = t.file("a/f.txt", b"A");
                let b = t.file("b/f.txt", b"B");
                t.file("a/carpeta/de a", b"1");
                t.file("b/carpeta/de b", b"2");
                let dest = t.dir("destino");
                t.file("destino/previo.txt", b"viejo");
                let previous = t.file("c/previo.txt", b"nuevo");
                let items = [a, b, t.path().join("a/carpeta"), t.path().join("b/carpeta"), previous];
                let p = run(&items, &dest, moving, Conflict::Replace, env);
                assert!(p.issues.is_empty() && p.error.is_none(), "{p:?}");
                assert_eq!(fs::read(dest.join("f.txt")).unwrap(), b"A");
                assert_eq!(fs::read(dest.join("f (2).txt")).unwrap(), b"B");
                assert_eq!(names(&dest.join("carpeta")), vec!["de a"]);
                assert_eq!(names(&dest.join("carpeta (2)")), vec!["de b"]);
                // Lo que ya estaba en el destino sí se reemplaza.
                assert_eq!(fs::read(dest.join("previo.txt")).unwrap(), b"nuevo");
                assert_eq!(names(&dest).len(), 5);
            }
        }
    }

    /// Variable con la que la prueba del montaje doble se reconoce a sí misma cuando se
    /// vuelve a ejecutar dentro de su propio espacio de nombres.
    const DOUBLE_MOUNT: &str = "DISKNOVA_PRUEBA_MONTAJE_DOBLE";
    const DOUBLE_MOUNT_DONE: &str = "montaje doble comprobado";
    /// Código de salida que significa «aquí no se pueden crear espacios de nombres».
    const UNAVAILABLE: i32 = 77;

    /// Un mismo volumen montado en dos sitios. Para no tocar el sistema, la prueba se
    /// ejecuta de nuevo a sí misma en un espacio de nombres propio (sin privilegios),
    /// donde monta un volumen en memoria dentro de su carpeta temporal. Si el sistema no
    /// lo permite, la prueba se omite.
    #[test]
    fn same_volume_on_two_mount_points() {
        use std::os::unix::process::CommandExt;
        if let Some(root) = std::env::var_os(DOUBLE_MOUNT) {
            double_mount_checks(Path::new(&root));
            println!("{DOUBLE_MOUNT_DONE}");
            return;
        }
        let t = Temp::new("montaje-doble");
        // SAFETY: llamadas sin argumentos que no pueden fallar.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let maps = [(c"/proc/self/setgroups", "deny".to_string()), (c"/proc/self/uid_map", format!("0 {uid} 1")), (c"/proc/self/gid_map", format!("0 {gid} 1"))];
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "files::tests::same_volume_on_two_mount_points", "--nocapture", "--test-threads=1"]).env(DOUBLE_MOUNT, t.path());
        // SAFETY: entre la bifurcación y la ejecución solo se hacen llamadas directas al
        // sistema con datos preparados de antemano.
        unsafe {
            command.pre_exec(move || {
                if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) != 0 {
                    libc::_exit(UNAVAILABLE);
                }
                for (path, text) in &maps {
                    let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                    if fd < 0 {
                        libc::_exit(UNAVAILABLE);
                    }
                    let written = libc::write(fd, text.as_ptr().cast(), text.len());
                    libc::close(fd);
                    if written != text.len() as isize {
                        libc::_exit(UNAVAILABLE);
                    }
                }
                Ok(())
            });
        }
        let out = command.output().unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if out.status.code() == Some(UNAVAILABLE) {
            eprintln!("montaje doble: el sistema no permite espacios de nombres propios; prueba omitida");
            return;
        }
        assert!(out.status.success() && text.contains(DOUBLE_MOUNT_DONE), "{text}");
    }

    /// Monta un volumen en memoria en `root/vol` y lo deja visible también en
    /// `root/otra`. Solo se llama dentro del espacio de nombres propio de la prueba.
    fn mount_twice(root: &Path) -> (PathBuf, PathBuf) {
        let (vol, other) = (root.join("vol"), root.join("otra"));
        fs::create_dir_all(&vol).unwrap();
        fs::create_dir_all(&other).unwrap();
        let c_vol = CString::new(vol.as_os_str().as_bytes()).unwrap();
        let c_other = CString::new(other.as_os_str().as_bytes()).unwrap();
        // SAFETY: cadenas terminadas en cero que viven durante las llamadas; los montajes
        // solo existen en el espacio de nombres de este proceso.
        unsafe {
            if libc::mount(c"tmpfs".as_ptr(), c_vol.as_ptr(), c"tmpfs".as_ptr(), 0, std::ptr::null()) != 0 {
                eprintln!("montaje doble: {}", io::Error::last_os_error());
                libc::_exit(UNAVAILABLE);
            }
            assert_eq!(libc::mount(c_vol.as_ptr(), c_other.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()), 0, "{}", io::Error::last_os_error());
        }
        (vol, other)
    }

    fn double_mount_checks(root: &Path) {
        let (vol, other) = mount_twice(root);
        let fill = || {
            fs::create_dir_all(vol.join("d/sub")).unwrap();
            fs::write(vol.join("f.txt"), b"unico").unwrap();
            fs::write(vol.join("d/uno"), b"1").unwrap();
            fs::write(vol.join("d/sub/dos"), b"2").unwrap();
        };
        let intact = || {
            assert_eq!(names(&vol), vec!["d", "f.txt"]);
            assert_eq!(names(&other), vec!["d", "f.txt"]);
            assert_eq!(names(&vol.join("d")), vec!["sub", "uno"]);
            assert_eq!(names(&vol.join("d/sub")), vec!["dos"]);
            assert_eq!(fs::read(other.join("f.txt")).unwrap(), b"unico");
            assert_eq!(fs::read(other.join("d/uno")).unwrap(), b"1");
            assert_eq!(fs::read(other.join("d/sub/dos")).unwrap(), b"2");
        };
        fill();
        let never = AtomicBool::new(false);
        let items = vec![vol.join("f.txt"), vol.join("d")];
        // Entre los dos montajes el sistema se niega a cambiar nombres, como entre dos
        // volúmenes distintos: es la situación en la que se copiaba y luego se borraba.
        assert_eq!(fs::rename(vol.join("f.txt"), other.join("f.txt")).unwrap_err().raw_os_error(), Some(libc::EXDEV));

        // La otra ruta es la misma carpeta: mover ahí no tiene sentido y copiar duplica.
        assert!(plan_transfer(&items, &other, true, &never).unwrap_err().contains("ya está en la carpeta de destino"));
        assert!(plan_transfer(&items, &other, false, &never).unwrap().conflicts.is_empty());

        // Aunque alguien prepare el plan a mano, mover con «Reemplazar» no destruye nada.
        let plan = Plan { items: items.clone(), dest: other.clone(), total_bytes: 7, total_files: 3, conflicts: Vec::new(), weights: vec![(5, 1), (2, 2)] };
        let state = Arc::new(Mutex::new(Progress::default()));
        transfer_with(plan, true, Conflict::Replace, state.clone(), Arc::new(AtomicBool::new(false)), test_env).join().unwrap();
        let p = lock(&state).clone();
        assert_eq!(p.summary, "No se ha movido nada. 2 elementos no se han podido tratar.", "{p:?}");
        intact();

        // Y por debajo, elemento a elemento, tampoco: ni al mover ni al copiar.
        let state = Mutex::new(Progress::default());
        let mut job = Job::new(&state, &never, test_env(), Kind::Move);
        assert!(matches!(job.move_entry(&vol.join("f.txt"), &other.join("f.txt")), Ok(false)));
        assert!(matches!(job.move_entry(&vol.join("d"), &other.join("d")), Ok(false)));
        assert!(matches!(job.copy_entry(&vol.join("f.txt"), &other.join("f.txt")), Ok(false)));
        assert!(matches!(job.copy_entry(&vol.join("d"), &other.join("d")), Ok(false)));
        assert!(matches!(job.move_entry(&vol.join("d/sub"), &other.join("d/sub")), Ok(false)));
        let issues = lock(&state).issues.clone();
        assert_eq!(issues.len(), 5, "{issues:?}");
        assert!(issues.iter().all(|i| i.contains("son el mismo elemento")), "{issues:?}");
        intact();
        no_parts(&vol);

        // Una carpeta dentro de sí misma, llegando al interior por el otro montaje.
        let inside = other.join("d/sub");
        for moving in [false, true] {
            assert!(plan_transfer(&[vol.join("d")], &inside, moving, &never).unwrap_err().contains("dentro de sí misma"));
            let plan = Plan { items: vec![vol.join("d")], dest: inside.clone(), total_bytes: 2, total_files: 2, conflicts: Vec::new(), weights: vec![(2, 2)] };
            let state = Arc::new(Mutex::new(Progress::default()));
            transfer_with(plan, moving, Conflict::Replace, state.clone(), Arc::new(AtomicBool::new(false)), test_env).join().unwrap();
            let p = lock(&state).clone();
            assert!(p.issues.len() == 1 && p.issues[0].contains("dentro de sí misma"), "{p:?}");
            intact();
        }

        // Entre carpetas distintas del mismo volumen, por rutas distintas, todo funciona.
        fs::create_dir(vol.join("destino")).unwrap();
        let p = run(&[vol.join("f.txt"), vol.join("d")], &other.join("destino"), true, Conflict::Replace, test_env);
        assert!(p.issues.is_empty() && p.error.is_none(), "{p:?}");
        assert_eq!(p.summary, "Se han movido 2 elementos.");
        assert_eq!(names(&vol), vec!["destino"]);
        assert_eq!(fs::read(vol.join("destino/f.txt")).unwrap(), b"unico");
        assert_eq!(fs::read(vol.join("destino/d/sub/dos")).unwrap(), b"2");
    }

    #[test]
    fn deleting_does_not_measure_what_it_refuses() {
        let t = Temp::new("eliminar-medida");
        let home = t.dir("casa/ana");
        for i in 0..20 {
            t.file(&format!("casa/ana/documento {i}.txt"), b"d");
        }
        let mounted = t.dir("volumen");
        t.file("volumen/dato.txt", b"v");
        t.file("borrar/a.txt", b"a");
        let (home_env, mount_env) = (home.clone(), mounted.clone());
        let env = move || Env { home: Some(home_env), mounts: [mount_env].into_iter().collect(), ..test_env() };
        let p = remove(vec![PathBuf::from("/"), home.clone(), t.path().join("casa"), mounted.clone(), t.path().join("borrar")], env);
        assert_eq!(p.issues.len(), 4, "{p:?}");
        assert_eq!(p.summary, "Se ha eliminado 1 elemento. 4 elementos no se han podido tratar.");
        // Solo se ha contado lo que de verdad se iba a eliminar: la carpeta y su archivo.
        assert_eq!((p.files, p.total_files), (2, 2));
        assert_eq!(names(&home).len(), 20);
        assert_eq!(fs::read(mounted.join("dato.txt")).unwrap(), b"v");
        assert!(!t.path().join("borrar").exists());
    }

    #[test]
    fn deep_trees_are_handled() {
        let t = Temp::new("profundo");
        let mut path = t.path().join("raiz");
        for _ in 0..400 {
            path.push("n");
        }
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("fondo.txt"), b"fondo").unwrap();
        let dest = t.dir("destino");
        let p = copy(&[t.path().join("raiz")], &dest, Conflict::Skip);
        assert!(p.issues.is_empty(), "{p:?}");
        let mut copied = dest.join("raiz");
        for _ in 0..400 {
            copied.push("n");
        }
        assert_eq!(fs::read(copied.join("fondo.txt")).unwrap(), b"fondo");
        let p = remove(vec![dest.join("raiz"), t.path().join("raiz")], test_env);
        assert!(p.issues.is_empty(), "{p:?}");
        assert!(names(&dest).is_empty());
    }

    // ----- Robustez de la tarea -----

    #[test]
    fn done_is_published_even_after_an_internal_failure() {
        let state = Arc::new(Mutex::new(Progress::default()));
        let env = || -> Env { panic!("fallo provocado por la prueba") };
        let handle = delete_with(vec![PathBuf::from("no-importa")], state.clone(), Arc::new(AtomicBool::new(false)), env);
        handle.join().unwrap();
        let p = lock(&state).clone();
        assert!(p.done);
        assert_eq!(p.error.as_deref(), Some(INTERNAL_ERROR));
    }

    #[test]
    fn poisoned_state_is_recovered() {
        let t = Temp::new("envenenado");
        let src = t.file("a.txt", b"a");
        let dest = t.dir("destino");
        let state = Arc::new(Mutex::new(Progress::default()));
        let poison = state.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison.lock().unwrap();
            panic!("fallo provocado por la prueba");
        })
        .join();
        assert!(state.is_poisoned());
        let plan = plan_transfer(&[src], &dest, false, &AtomicBool::new(false)).unwrap();
        transfer_with(plan, false, Conflict::Skip, state.clone(), Arc::new(AtomicBool::new(false)), test_env).join().unwrap();
        let p = lock(&state).clone();
        assert!(p.done && p.issues.is_empty());
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"a");
    }

    #[test]
    fn issues_are_capped() {
        let state = Mutex::new(Progress::default());
        let stop = AtomicBool::new(false);
        let mut job = Job::new(&state, &stop, test_env(), Kind::Copy);
        for i in 0..(MAX_ISSUES + 50) {
            job.issue(Path::new(&format!("/x/{i}")), "motivo");
        }
        job.finish(Ok(()));
        let p = lock(&state).clone();
        assert_eq!(p.issues.len(), MAX_ISSUES);
        assert!(p.summary.contains("250 elementos no se han podido tratar"));
        assert_eq!(p.issues[0], "«/x/0»: motivo");
    }
}
