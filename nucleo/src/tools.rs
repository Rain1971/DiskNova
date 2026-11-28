//! Diagnóstico y recuperación: prueba de velocidad de lectura, exploración de la
//! superficie, recuperación de archivos por firmas, lectura de sectores para el visor
//! hexadecimal e interpretación del estado SMART.
//!
//! Nada de este módulo escribe en el dispositivo analizado: todo son lecturas. Las tareas
//! largas se ejecutan en un hilo propio, publican su avance en un estado compartido y se
//! detienen con un indicador atómico.

use crate::model::Disk;
use crate::{t, tkey, tr, trn};
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Alineación de búferes, posiciones y longitudes para leer sin caché (O_DIRECT). Vale
/// tanto para sectores de 512 bytes como de 4096.
const ALIGN: usize = 4096;
/// Cada cuánto se publica el avance en el estado compartido.
const REFRESH: Duration = Duration::from_millis(50);

// ───────────────────────────── utilidades comunes ─────────────────────────────

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn round_up(v: u64, to: u64) -> u64 {
    v.div_ceil(to) * to
}

/// Búfer cuya dirección de memoria es múltiplo de `ALIGN`, como exige O_DIRECT.
struct Aligned {
    raw: Vec<u8>,
    off: usize,
    len: usize,
}

impl Aligned {
    fn new(len: usize) -> Aligned {
        let raw = vec![0u8; len + ALIGN];
        let off = match raw.as_ptr().align_offset(ALIGN) {
            o if o < ALIGN => o,
            _ => 0,
        };
        Aligned { raw, off, len }
    }
}

impl Deref for Aligned {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.raw[self.off..self.off + self.len]
    }
}

impl DerefMut for Aligned {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.raw[self.off..self.off + self.len]
    }
}

/// Indica si el descriptor lee sin pasar por la caché del sistema.
fn is_direct(file: &File) -> bool {
    // SAFETY: `fcntl(F_GETFL)` solo consulta un descriptor que sigue abierto mientras
    // exista `file`; no toca memoria del proceso.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    flags >= 0 && flags & libc::O_DIRECT != 0
}

/// Activa o desactiva la lectura sin caché. Devuelve si quedó como se pedía.
fn set_direct(file: &File, on: bool) -> bool {
    let fd = file.as_raw_fd();
    // SAFETY: `fcntl` con F_GETFL/F_SETFL sobre un descriptor válido; solo cambia
    // indicadores del propio descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return false;
        }
        let wanted = if on { flags | libc::O_DIRECT } else { flags & !libc::O_DIRECT };
        wanted == flags || libc::fcntl(fd, libc::F_SETFL, wanted) == 0
    }
}

/// Pide al sistema que olvide lo que tenga en caché de este archivo, para que las
/// lecturas siguientes lleguen de verdad al dispositivo.
fn drop_cache(file: &File) {
    // SAFETY: `posix_fadvise` es solo una recomendación sobre un descriptor válido.
    unsafe {
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}

/// Una lectura posicionada. Reintenta si la interrumpe una señal y, si el sistema de
/// archivos rechaza la lectura sin caché, la repite con caché.
fn pread(file: &File, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match file.read_at(buf, off) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) && is_direct(file) && set_direct(file, false) => continue,
            r => return r,
        }
    }
}

/// Origen de datos de solo lectura. Lo normal es un dispositivo o un archivo de imagen;
/// las pruebas usan uno en memoria que simula sectores dañados.
trait Source {
    fn read(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize>;

    /// Indica si el dispositivo sigue presente en el sistema. Sirve para distinguir un
    /// disco con una zona dañada de uno que se ha desconectado a media tarea.
    fn alive(&mut self) -> bool {
        true
    }
}

impl Source for File {
    fn read(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        pread(self, off, buf)
    }
    fn alive(&mut self) -> bool {
        device_alive(self)
    }
}

impl Source for &File {
    fn read(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        pread(self, off, buf)
    }
    fn alive(&mut self) -> bool {
        device_alive(self)
    }
}

/// Para un dispositivo de bloques, comprueba que el sistema lo sigue teniendo: al
/// retirar un disco desaparece su entrada de `/sys/dev/block` aunque el descriptor siga
/// abierto, y un disco que el sistema ha dado por perdido figura como desconectado. Los
/// archivos normales siempre se dan por presentes.
fn device_alive(file: &File) -> bool {
    use std::os::unix::fs::FileTypeExt;
    let Ok(meta) = file.metadata() else { return true };
    if !meta.file_type().is_block_device() || !Path::new("/sys/dev/block").is_dir() {
        return true;
    }
    let dir = format!("/sys/dev/block/{}", dev_id(meta.rdev()));
    if !Path::new(&dir).exists() {
        return false;
    }
    // El estado lo publica el disco; una partición lo hereda del suyo.
    let lost = |state: String| matches!(state.trim(), "offline" | "transport-offline" | "deleted");
    ![format!("{dir}/device/state"), format!("{dir}/../device/state")].iter().filter_map(|p| std::fs::read_to_string(p).ok()).any(lost)
}

/// Lee hasta llenar `buf` o llegar al final. Devuelve los bytes leídos.
fn read_full<S: Source>(src: &mut S, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match src.read(off + done as u64, &mut buf[done..])? {
            0 => break,
            n => done += n,
        }
    }
    Ok(done)
}

/// Errores que no son del medio: seguir leyendo no tiene sentido.
fn fatal(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENODEV) | Some(libc::ENXIO) | Some(libc::ENOMEDIUM) | Some(libc::EBADF) | Some(libc::EACCES) | Some(libc::EPERM) | Some(libc::EINVAL) | Some(libc::ENOMEM) | Some(libc::EFAULT)
    )
}

/// Explica un error de lectura del dispositivo.
fn read_error(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::EIO) => tr!("Error de lectura: el dispositivo no responde o tiene sectores dañados."),
        Some(libc::ENODEV) | Some(libc::ENXIO) => tr!("El dispositivo se ha desconectado."),
        Some(libc::ENOMEDIUM) => tr!("No hay ningún medio en la unidad."),
        Some(libc::EACCES) | Some(libc::EPERM) => tr!("No hay permiso para leer el dispositivo."),
        Some(libc::ETIMEDOUT) => tr!("El dispositivo ha tardado demasiado en responder."),
        Some(libc::ENOMEM) => tr!("No hay memoria suficiente para leer el dispositivo."),
        _ => tr!("No se pudo leer el dispositivo: {error}", error = e),
    }
}

/// Un disco retirado no siempre avisa: lo habitual es que todas las lecturas pasen a
/// fallar como si estuviera dañado. Este es el error cuando se detecta esa situación.
const GONE: &str = tkey("El dispositivo ha dejado de responder (puede haberse desconectado). Se conserva lo analizado hasta ese punto.");
/// Bloques de 4 KiB ilegibles seguidos (4 MiB) tras los que se comprueba si el
/// dispositivo sigue ahí.
const STREAK_CHECK: u64 = 1024;
/// Bloques de 4 KiB ilegibles seguidos (1 MiB) a partir de los que se deja de releer
/// cada trozo fallido bloque a bloque.
const STREAK_QUICK: u64 = 256;
/// Número máximo de posiciones de bloques ilegibles que se apuntan.
const MAX_ERROR_LOG: usize = 1 << 20;

/// Indica si el dispositivo sigue respondiendo: debe seguir presente en el sistema y,
/// si se conoce un bloque que antes se leyó bien, debe poder leerse otra vez.
fn still_there<S: Source>(src: &mut S, good: Option<u64>) -> bool {
    if !src.alive() {
        return false;
    }
    match good {
        Some(off) => read_full(src, off, &mut Aligned::new(ALIGN)).is_ok(),
        None => true,
    }
}

/// Seguimiento de los errores de lectura de un origen.
#[derive(Default)]
struct Health {
    /// Bloques de 4 KiB que no se han podido leer.
    errors: u64,
    /// Bloques ilegibles seguidos, sin ninguna lectura correcta entre medias.
    streak: u64,
    /// Posición de un bloque que se leyó bien.
    good: Option<u64>,
    /// Si se pide, posiciones de los bloques ilegibles (para no contarlos dos veces
    /// cuando una misma zona se lee por dos caminos).
    log: Option<Vec<u64>>,
}

impl Health {
    /// Apunta como ilegible el tramo `[off, off + len)`. Cuando la racha de bloques
    /// ilegibles se alarga, comprueba que el dispositivo sigue ahí; si no, lo fallado
    /// en la racha no se cuenta como daño y se devuelve el error.
    fn failed<S: Source>(&mut self, src: &mut S, off: u64, len: usize) -> Result<(), String> {
        let blocks = len.div_ceil(ALIGN).max(1) as u64;
        if let Some(log) = self.log.as_mut() {
            let room = MAX_ERROR_LOG.saturating_sub(log.len()) as u64;
            log.extend((0..blocks.min(room)).map(|i| off + i * ALIGN as u64));
        }
        let before = self.streak;
        self.errors += blocks;
        self.streak += blocks;
        if before / STREAK_CHECK != self.streak / STREAK_CHECK && !still_there(src, self.good) {
            self.errors = self.errors.saturating_sub(self.streak);
            return Err(t(GONE).into());
        }
        Ok(())
    }
}

/// Lee tolerando sectores dañados: si la lectura falla se repite en trozos cada vez más
/// pequeños y lo que siga sin poder leerse se rellena con ceros y se cuenta en `health`
/// (un error por cada bloque de 4 KiB ilegible). Solo devuelve `Err` si el dispositivo
/// deja de estar disponible o de responder.
fn read_tolerant<S: Source>(src: &mut S, off: u64, out: &mut [u8], health: &mut Health) -> Result<usize, String> {
    read_level(src, off, out, health, &[64 * 1024, ALIGN])
}

fn read_level<S: Source>(src: &mut S, off: u64, out: &mut [u8], health: &mut Health, pieces: &[usize]) -> Result<usize, String> {
    match read_full(src, off, out) {
        Ok(n) => {
            if n > 0 {
                health.streak = 0;
                if health.good.is_none() && off % ALIGN as u64 == 0 {
                    health.good = Some(off);
                }
            }
            return Ok(n);
        }
        Err(e) if fatal(&e) => return Err(read_error(&e)),
        Err(_) => {}
    }
    let smaller = pieces.iter().position(|&p| p < out.len());
    let Some(i) = smaller else {
        out.fill(0);
        health.failed(src, off, out.len())?;
        return Ok(out.len());
    };
    // En mitad de una zona ilegible extensa no se relee cada trozo bloque a bloque:
    // si tampoco responden su principio ni su final, se da entero por ilegible.
    if health.streak >= STREAK_QUICK && out.len() <= 64 * 1024 && out.len() % ALIGN == 0 && both_ends_fail(src, off, out)? {
        out.fill(0);
        health.failed(src, off, out.len())?;
        return Ok(out.len());
    }
    let (piece, rest) = (pieces[i], &pieces[i + 1..]);
    let mut done = 0;
    while done < out.len() {
        let end = (done + piece).min(out.len());
        let n = read_level(src, off + done as u64, &mut out[done..end], health, rest)?;
        done += n;
        if done < end {
            break;
        }
    }
    Ok(done)
}

/// Indica si fallan tanto el primer bloque de 4 KiB del tramo como el último.
fn both_ends_fail<S: Source>(src: &mut S, off: u64, out: &mut [u8]) -> Result<bool, String> {
    let last = out.len() - ALIGN;
    for at in [0, last] {
        match read_full(src, off + at as u64, &mut out[at..at + ALIGN]) {
            Ok(_) => return Ok(false),
            Err(e) if fatal(&e) => return Err(read_error(&e)),
            Err(_) => {}
        }
    }
    Ok(true)
}

/// Estado compartido de una tarea en segundo plano.
trait TaskState: Send + 'static {
    fn finish(&mut self, error: Option<String>);
}

/// Lanza `body` en un hilo. Pase lo que pase (también si el hilo sufre un fallo interno)
/// el estado acaba con `done` y, en su caso, con el error.
fn spawn_task<T: TaskState>(state: Arc<Mutex<T>>, body: impl FnOnce(&Mutex<T>) -> Result<(), String> + Send + 'static) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&state)));
        let error = match result {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(_) => Some(tr!("Se ha producido un error interno y la tarea no ha podido terminar.")),
        };
        lock(&state).finish(error);
    })
}

/// Velocidad media de los últimos segundos, en MB/s (millones de bytes por segundo).
struct Rate {
    samples: VecDeque<(Instant, u64)>,
}

impl Rate {
    const WINDOW: Duration = Duration::from_secs(2);

    fn new() -> Rate {
        Rate { samples: VecDeque::new() }
    }

    fn update(&mut self, total_bytes: u64) -> f64 {
        let now = Instant::now();
        self.samples.push_back((now, total_bytes));
        while self.samples.len() > 2 && self.samples.front().is_some_and(|(t, _)| now.duration_since(*t) > Self::WINDOW) {
            self.samples.pop_front();
        }
        match self.samples.front() {
            Some(&(t0, b0)) => {
                let secs = now.duration_since(t0).as_secs_f64();
                if secs > 0.0 {
                    total_bytes.saturating_sub(b0) as f64 / 1e6 / secs
                } else {
                    0.0
                }
            }
            None => 0.0,
        }
    }
}

/// Generador de números pseudoaleatorios pequeño y rápido (xorshift64).
struct Rng(u64);

impl Rng {
    fn from_clock() -> Rng {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
        Rng(nanos | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

// ───────────────────────────── prueba de velocidad ─────────────────────────────

/// Avance y resultado de la prueba de velocidad de lectura. Las velocidades van en MB/s
/// (millones de bytes por segundo, como las anuncian los fabricantes).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpeedState {
    /// Qué se está midiendo, para mostrar al usuario.
    pub phase: String,
    /// De 0 a 1.
    pub progress: f32,
    /// Lectura secuencial en bloques de 1 MiB.
    pub seq_mbs: Option<f64>,
    /// Lectura aleatoria en bloques de 4 KiB: operaciones por segundo y MB/s.
    pub rnd_iops: Option<f64>,
    pub rnd_mbs: Option<f64>,
    /// No se pudo evitar la caché del sistema: las cifras pueden salir optimistas.
    pub cached: bool,
    pub done: bool,
    pub error: Option<String>,
}

impl TaskState for SpeedState {
    fn finish(&mut self, error: Option<String>) {
        if self.error.is_none() {
            self.error = error;
        }
        self.done = true;
    }
}

const SEQ_BLOCK: usize = 1024 * 1024;
const RND_BLOCK: usize = 4096;
const SEQ_TIME: Duration = Duration::from_secs(4);
const RND_TIME: Duration = Duration::from_secs(4);
/// La lectura secuencial no pasa de esta cantidad aunque sobre tiempo.
const SEQ_MAX: u64 = 8 * crate::GIB;

/// Mide la velocidad de LECTURA del dispositivo (no escribe nada): primero secuencial en
/// bloques de 1 MiB y después aleatoria en bloques de 4 KiB, sin caché del sistema.
/// `size` es el tamaño del dispositivo en bytes.
pub fn speed_test(dev: File, size: u64, state: Arc<Mutex<SpeedState>>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    spawn_task(state, move |st| speed_run(&dev, size, st, &stop, SEQ_TIME, RND_TIME))
}

fn speed_run(dev: &File, size: u64, st: &Mutex<SpeedState>, stop: &AtomicBool, seq_time: Duration, rnd_time: Duration) -> Result<(), String> {
    let direct = set_direct(dev, true);
    *lock(st) = SpeedState { phase: tr!("Lectura secuencial (bloques de 1 MB)"), cached: !direct, ..Default::default() };
    if size < RND_BLOCK as u64 {
        return Err(tr!("El dispositivo es demasiado pequeño para medir su velocidad."));
    }
    if !direct {
        drop_cache(dev);
    }
    let stopped = |st: &Mutex<SpeedState>| {
        lock(st).phase = tr!("Prueba detenida");
        Ok(())
    };
    let mut src = dev;

    // Secuencial: desde el principio; en dispositivos pequeños se dan varias vueltas.
    let mut buf = Aligned::new(SEQ_BLOCK);
    let (mut pos, mut bytes, mut wrapped) = (0u64, 0u64, false);
    let start = Instant::now();
    let mut shown = start;
    let seq_secs = loop {
        if stop.load(Ordering::Relaxed) {
            return stopped(st);
        }
        let want = (size - pos).min(SEQ_BLOCK as u64);
        let rlen = round_up(want, ALIGN as u64) as usize;
        let n = read_full(&mut src, pos, &mut buf[..rlen]).map_err(|e| read_error(&e))? as u64;
        let n = n.min(want);
        if n == 0 && pos == 0 {
            return Err(tr!("No se ha podido leer nada del dispositivo."));
        }
        bytes += n;
        pos += n;
        if n < want || pos >= size {
            pos = 0;
            wrapped = true;
            if !direct {
                drop_cache(dev);
            }
        }
        let elapsed = start.elapsed();
        if elapsed >= seq_time || bytes >= SEQ_MAX || (wrapped && elapsed >= seq_time / 4) {
            break elapsed.as_secs_f64();
        }
        if shown.elapsed() >= REFRESH {
            shown = Instant::now();
            let by_time = elapsed.as_secs_f32() / seq_time.as_secs_f32();
            let by_size = bytes as f32 / SEQ_MAX as f32;
            lock(st).progress = 0.5 * by_time.max(by_size).min(1.0);
        }
    };
    {
        let mut s = lock(st);
        s.seq_mbs = Some(bytes as f64 / 1e6 / seq_secs.max(1e-9));
        s.progress = 0.5;
        s.phase = tr!("Lectura aleatoria (bloques de 4 KB)");
    }

    // Aleatoria: posiciones repartidas por todo el dispositivo.
    if !direct {
        drop_cache(dev);
    }
    let blocks = (size / RND_BLOCK as u64).max(1);
    let mut rng = Rng::from_clock();
    let mut count = 0u64;
    let start = Instant::now();
    let mut shown = start;
    let rnd_secs = loop {
        if stop.load(Ordering::Relaxed) {
            return stopped(st);
        }
        let off = (rng.next() % blocks) * RND_BLOCK as u64;
        let n = read_full(&mut src, off, &mut buf[..RND_BLOCK]).map_err(|e| read_error(&e))?;
        if n == 0 {
            return Err(tr!("El dispositivo es más pequeño de lo esperado; actualiza la lista de discos y repite la prueba."));
        }
        count += 1;
        let elapsed = start.elapsed();
        if elapsed >= rnd_time {
            break elapsed.as_secs_f64();
        }
        if shown.elapsed() >= REFRESH {
            shown = Instant::now();
            lock(st).progress = 0.5 + 0.5 * (elapsed.as_secs_f32() / rnd_time.as_secs_f32()).min(1.0);
        }
    };
    let iops = count as f64 / rnd_secs.max(1e-9);
    let mut s = lock(st);
    s.rnd_iops = Some(iops);
    s.rnd_mbs = Some(iops * RND_BLOCK as f64 / 1e6);
    s.progress = 1.0;
    s.phase = tr!("Prueba completada");
    Ok(())
}

// ───────────────────────────── exploración de superficie ─────────────────────────────

/// Niveles de respuesta de cada bloque explorado: nombre y tiempo máximo de lectura en
/// milisegundos (umbrales orientativos para bloques de 256 KiB). El último nivel no
/// depende del tiempo: es el de los bloques con sectores que no se han podido leer.
pub const LEVELS: [(&str, u32); 6] = [(tkey("Excelente"), 5), (tkey("Bueno"), 20), (tkey("Normal"), 50), (tkey("Lento"), 150), (tkey("Muy lento"), u32::MAX), (tkey("Ilegible"), u32::MAX)];
/// Índice en `LEVELS` del nivel «Ilegible».
pub const UNREADABLE: u8 = 5;
/// Valor de las celdas del mapa que todavía no se han explorado.
pub const UNSCANNED: u8 = 255;
/// Número máximo de celdas del mapa de superficie.
pub const MAP_CELLS: usize = 4096;
/// Número máximo de sectores ilegibles que se guardan con su posición.
pub const MAX_BAD: usize = 10_000;

const SURFACE_BLOCK: usize = 256 * 1024;
/// Primer nivel que cuenta como bloque lento.
const SLOW_LEVEL: u8 = 3;

/// Nivel de `LEVELS` que corresponde a un bloque leído en `ms` milisegundos, o
/// «Ilegible» si `unreadable`.
pub fn level_of(ms: u32, unreadable: bool) -> u8 {
    if unreadable {
        return UNREADABLE;
    }
    LEVELS[..UNREADABLE as usize].iter().position(|&(_, limit)| ms < limit).unwrap_or(UNREADABLE as usize - 1) as u8
}

/// Avance y resultado de la exploración de superficie.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SurfaceState {
    /// Mapa del disco: como mucho `MAP_CELLS` celdas, cada una con el peor nivel
    /// (índice en `LEVELS`) de los bloques que representa, o `UNSCANNED`.
    pub blocks: Vec<u8>,
    /// Bytes explorados y totales.
    pub scanned: u64,
    pub total: u64,
    /// Sectores ilegibles (número de sector), como mucho `MAX_BAD`.
    pub bad: Vec<u64>,
    /// Total de sectores ilegibles, aunque no quepan en `bad`.
    pub bad_total: u64,
    /// Bloques de respuesta lenta o muy lenta.
    pub slow: u64,
    /// Velocidad reciente en MB/s.
    pub mbs: f64,
    pub done: bool,
    pub error: Option<String>,
}

impl TaskState for SurfaceState {
    fn finish(&mut self, error: Option<String>) {
        if self.error.is_none() {
            self.error = error;
        }
        self.done = true;
    }
}

/// Lee el dispositivo entero, sin escribir nada, para localizar bloques lentos y sectores
/// ilegibles. `size` es el tamaño en bytes y `sector` el tamaño de sector lógico. Si se
/// detiene, el estado conserva lo explorado hasta ese momento (`scanned` < `total`).
pub fn surface_scan(dev: File, size: u64, sector: u64, state: Arc<Mutex<SurfaceState>>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    spawn_task(state, move |st| {
        if !set_direct(&dev, true) {
            drop_cache(&dev);
        }
        surface_run(dev, size, sector, st, &stop)
    })
}

/// Bloques ilegibles de principio a fin seguidos (4 MiB) tras los que se comprueba si
/// el dispositivo sigue ahí.
const DEAD_CHECK: u64 = 16;

fn note_cell(cells: &mut Vec<(usize, u8)>, cell: usize, level: u8) {
    match cells.last_mut() {
        Some((c, l)) if *c == cell => *l = (*l).max(level),
        _ => cells.push((cell, level)),
    }
}

fn surface_run<S: Source>(mut src: S, size: u64, sector: u64, st: &Mutex<SurfaceState>, stop: &AtomicBool) -> Result<(), String> {
    let sector = if sector.is_power_of_two() && (512..=ALIGN as u64).contains(&sector) { sector } else { 512 };
    let block = SURFACE_BLOCK as u64;
    let total_blocks = size.div_ceil(block);
    let cells = total_blocks.min(MAP_CELLS as u64);
    *lock(st) = SurfaceState { blocks: vec![UNSCANNED; cells as usize], total: size, ..Default::default() };
    if size == 0 {
        return Err(tr!("El dispositivo está vacío: no hay nada que explorar."));
    }

    let mut buf = Aligned::new(SURFACE_BLOCK);
    let mut rate = Rate::new();
    // Cambios acumulados que aún no se han publicado.
    let mut cell_updates: Vec<(usize, u8)> = Vec::new();
    let mut new_bad: Vec<u64> = Vec::new();
    let (mut new_slow, mut scanned) = (0u64, 0u64);
    // Bloques ilegibles de principio a fin que todavía no se dan por dañados: si el
    // disco se ha desconectado todas las lecturas fallan igual, así que se retienen
    // hasta comprobar que el dispositivo sigue respondiendo.
    let mut held_cells: Vec<(usize, u8)> = Vec::new();
    let mut held_bad: Vec<u64> = Vec::new();
    let (mut held_end, mut dead_run) = (0u64, 0u64);
    // Un bloque que se leyó bien, para volver a probarlo.
    let mut good: Option<u64> = None;
    let mut shown = Instant::now();
    let mut outcome = Ok(());

    for index in 0..total_blocks {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let off = index * block;
        let want = (size - off).min(block);
        let rlen = round_up(want, ALIGN as u64) as usize;
        let timer = Instant::now();
        let result = read_full(&mut src, off, &mut buf[..rlen]);
        let ms = timer.elapsed().as_millis().min(u32::MAX as u128) as u32;
        let mut lost: Vec<u64> = Vec::new();
        let mut dead = false;
        let level = match result {
            Ok(n) if n as u64 >= want => {
                good.get_or_insert(off);
                level_of(ms, false)
            }
            Ok(_) => {
                outcome = Err(tr!("El dispositivo es más pequeño de lo esperado; actualiza la lista de discos y repite la exploración."));
                break;
            }
            Err(e) if fatal(&e) => {
                outcome = Err(read_error(&e));
                break;
            }
            Err(_) => {
                let len = round_up(want, sector);
                if let Err(e) = probe_block(&mut src, &mut buf, off, len, sector, &mut lost, stop, dead_run >= 2) {
                    outcome = Err(e);
                    break;
                }
                dead = lost.len() as u64 == len / sector;
                // Si al releer sector a sector todo responde, el fallo fue pasajero.
                if lost.is_empty() {
                    UNREADABLE - 1
                } else {
                    UNREADABLE
                }
            }
        };
        let cell = (index * cells / total_blocks) as usize;
        if dead {
            dead_run += 1;
            held_bad.append(&mut lost);
            note_cell(&mut held_cells, cell, level);
            held_end = off + want;
            if dead_run % DEAD_CHECK == 0 {
                if !still_there(&mut src, good) {
                    held_cells.clear();
                    held_bad.clear();
                    outcome = Err(t(GONE).into());
                    break;
                }
                new_bad.append(&mut held_bad);
                held_cells.drain(..).for_each(|(c, l)| note_cell(&mut cell_updates, c, l));
                scanned = held_end;
            }
        } else {
            dead_run = 0;
            new_bad.append(&mut held_bad);
            held_cells.drain(..).for_each(|(c, l)| note_cell(&mut cell_updates, c, l));
            new_bad.append(&mut lost);
            note_cell(&mut cell_updates, cell, level);
            if (SLOW_LEVEL..UNREADABLE).contains(&level) {
                new_slow += 1;
            }
            scanned = off + want;
        }
        if shown.elapsed() >= REFRESH {
            shown = Instant::now();
            publish_surface(st, &mut cell_updates, &mut new_bad, &mut new_slow, scanned, rate.update(scanned));
        }
    }
    if outcome.is_ok() && !held_cells.is_empty() {
        if still_there(&mut src, good) {
            new_bad.append(&mut held_bad);
            held_cells.drain(..).for_each(|(c, l)| note_cell(&mut cell_updates, c, l));
            scanned = held_end;
        } else {
            outcome = Err(t(GONE).into());
        }
    }
    publish_surface(st, &mut cell_updates, &mut new_bad, &mut new_slow, scanned, rate.update(scanned));
    outcome
}

fn publish_surface(st: &Mutex<SurfaceState>, cells: &mut Vec<(usize, u8)>, bad: &mut Vec<u64>, slow: &mut u64, scanned: u64, mbs: f64) {
    let mut s = lock(st);
    for (cell, level) in cells.drain(..) {
        if let Some(slot) = s.blocks.get_mut(cell) {
            if *slot == UNSCANNED || level > *slot {
                *slot = level;
            }
        }
    }
    s.bad_total += bad.len() as u64;
    let room = MAX_BAD.saturating_sub(s.bad.len());
    s.bad.extend(bad.drain(..).take(room));
    s.slow += std::mem::take(slow);
    s.scanned = scanned;
    s.mbs = mbs;
}

/// Un bloque ha fallado: lo relee por mitades, hasta llegar a sectores sueltos, para
/// saber exactamente cuáles no se pueden leer. Con `quick` (el bloque está dentro de una
/// zona ilegible extensa) basta con que fallen también su primer sector, el último y
/// las dos mitades para darlo entero por ilegible sin leer cada sector.
#[allow(clippy::too_many_arguments)]
fn probe_block<S: Source>(src: &mut S, buf: &mut [u8], off: u64, len: u64, sector: u64, bad: &mut Vec<u64>, stop: &AtomicBool, quick: bool) -> Result<(), String> {
    if quick && len > 2 * sector {
        let half = round_up(len / 2, sector);
        let mut all_fail = true;
        for (o, l) in [(off, sector), (off + len - sector, sector), (off, half), (off + half, len - half)] {
            match read_full(src, o, &mut buf[..l as usize]) {
                Ok(_) => {
                    all_fail = false;
                    break;
                }
                Err(e) if fatal(&e) => return Err(read_error(&e)),
                Err(_) => {}
            }
        }
        if all_fail {
            bad.extend((0..len / sector).map(|i| off / sector + i));
            return Ok(());
        }
    }
    let mut pending = vec![(off, len)];
    let mut first = true;
    while let Some((o, l)) = pending.pop() {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        // El bloque entero ya ha fallado: no hace falta repetir esa lectura.
        let failed = if std::mem::take(&mut first) {
            true
        } else {
            match read_full(src, o, &mut buf[..l as usize]) {
                Ok(_) => false,
                Err(e) if fatal(&e) => return Err(read_error(&e)),
                Err(_) => true,
            }
        };
        if !failed {
            continue;
        }
        if l <= sector {
            bad.push(o / sector);
        } else {
            let half = round_up(l / 2, sector);
            pending.push((o + half, l - half));
            pending.push((o, half));
        }
    }
    Ok(())
}

// ───────────────────────────── lectura de sectores ─────────────────────────────

/// Lee `len` bytes a partir de `offset` para el visor hexadecimal. Funciona también con
/// descriptores abiertos sin caché.
///
/// Devuelve menos bytes de los pedidos (o ninguno) en dos casos: al llegar al final del
/// dispositivo, o cuando el tramo tropieza con un sector ilegible, y entonces se entrega
/// todo lo anterior a ese sector. Para distinguirlos basta comparar con el tamaño del
/// dispositivo: si `offset` + bytes devueltos queda antes del final, lo que sigue es un
/// sector que no se puede leer. Solo falla si no se puede leer ni el primer byte pedido.
pub fn read_at(dev: &File, offset: u64, len: usize) -> Result<Vec<u8>, String> {
    let mut src = dev;
    read_span(&mut src, offset, len)
}

fn read_span<S: Source>(src: &mut S, offset: u64, len: usize) -> Result<Vec<u8>, String> {
    if len == 0 {
        return Ok(Vec::new());
    }
    // Primero de una vez, en bloques de 4 KiB.
    let base = offset / ALIGN as u64 * ALIGN as u64;
    let lead = (offset - base) as usize;
    let mut buf = Aligned::new(round_up((lead + len) as u64, ALIGN as u64) as usize);
    if let Ok(done) = read_full(src, base, &mut buf) {
        let end = done.min(lead + len);
        return Ok(if end > lead { buf[lead..end].to_vec() } else { Vec::new() });
    }
    // Algo ha fallado: sector a sector, hasta el primero que no se pueda leer.
    const SECTOR: usize = 512;
    let base = offset / SECTOR as u64 * SECTOR as u64;
    let lead = (offset - base) as usize;
    let total = round_up((lead + len) as u64, SECTOR as u64) as usize;
    let mut done = 0;
    let mut error = None;
    while done < total {
        match read_full(src, base + done as u64, &mut buf[done..done + SECTOR]) {
            Ok(n) => {
                done += n;
                if n < SECTOR {
                    break;
                }
            }
            Err(e) => {
                error = Some(read_error(&e));
                break;
            }
        }
    }
    let end = done.min(lead + len);
    match error {
        Some(e) if end <= lead => Err(e),
        _ => Ok(if end > lead { buf[lead..end].to_vec() } else { Vec::new() }),
    }
}

// ───────────────────────────── recuperación de archivos ─────────────────────────────

/// Archivo localizado por su firma.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    /// Posición en el dispositivo y tamaño, en bytes.
    pub offset: u64,
    pub size: u64,
    /// Extensión del archivo («jpg», «docx»…). `kind_name` da su nombre legible.
    pub kind: &'static str,
    pub selected: bool,
}

/// Avance y resultado de la búsqueda de archivos recuperables.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CarveState {
    /// Bytes analizados y totales.
    pub scanned: u64,
    pub total: u64,
    pub found: Vec<Found>,
    pub done: bool,
    pub error: Option<String>,
    /// Bloques de 4 KiB que no se han podido leer (se tratan como vacíos). Cada bloque
    /// se cuenta una sola vez.
    pub read_errors: u64,
    /// Situación actual o resumen final, para mostrar al usuario.
    pub status: String,
}

impl TaskState for CarveState {
    fn finish(&mut self, error: Option<String>) {
        if self.error.is_none() {
            self.error = error;
        }
        self.done = true;
    }
}

/// Tipos de archivo que se saben recuperar: identificador (el que se pasa a
/// `carve_scan`) y nombre para el usuario. Un mismo tipo puede dar varias extensiones
/// (por ejemplo «zip» también encuentra DOCX, XLSX u ODT).
pub const KINDS: [(&str, &str); 14] = [
    ("jpg", tkey("Fotos JPEG")),
    ("png", tkey("Imágenes PNG")),
    ("gif", tkey("Imágenes GIF")),
    ("bmp", tkey("Imágenes BMP")),
    ("webp", tkey("Imágenes WebP")),
    ("pdf", tkey("Documentos PDF")),
    ("zip", tkey("Archivos ZIP y documentos de ofimática (DOCX, XLSX, PPTX, ODT…)")),
    ("7z", tkey("Archivos 7z")),
    ("rar", tkey("Archivos RAR")),
    ("mp4", tkey("Vídeos y audio MP4/MOV, fotos HEIC")),
    ("mp3", tkey("Música MP3")),
    ("wav", tkey("Audio WAV")),
    ("avi", tkey("Vídeos AVI")),
    ("sqlite", tkey("Bases de datos SQLite")),
];

/// Nombre legible del tipo de un archivo encontrado a partir de su extensión.
pub fn kind_name(ext: &str) -> &'static str {
    match ext {
        "jpg" => t("Foto JPEG"),
        "png" => t("Imagen PNG"),
        "gif" => t("Imagen GIF"),
        "bmp" => t("Imagen BMP"),
        "webp" => t("Imagen WebP"),
        "pdf" => t("Documento PDF"),
        "zip" => t("Archivo ZIP"),
        "docx" => t("Documento de texto (DOCX)"),
        "xlsx" => t("Hoja de cálculo (XLSX)"),
        "pptx" => t("Presentación (PPTX)"),
        "odt" => t("Documento de texto (ODT)"),
        "ods" => t("Hoja de cálculo (ODS)"),
        "odp" => t("Presentación (ODP)"),
        "odg" => t("Dibujo (ODG)"),
        "epub" => t("Libro electrónico (EPUB)"),
        "jar" => t("Archivo Java (JAR)"),
        "apk" => t("Aplicación de Android (APK)"),
        "7z" => t("Archivo 7z"),
        "rar" => t("Archivo RAR"),
        "mp4" => t("Vídeo MP4"),
        "m4v" => t("Vídeo M4V"),
        "mov" => t("Vídeo MOV"),
        "3gp" => t("Vídeo 3GP"),
        "m4a" => t("Audio M4A"),
        "heic" => t("Foto HEIC"),
        "avif" => t("Imagen AVIF"),
        "mp3" => t("Música MP3"),
        "wav" => t("Audio WAV"),
        "avi" => t("Vídeo AVI"),
        "sqlite" => t("Base de datos SQLite"),
        _ => t("Archivo"),
    }
}

/// Número máximo de archivos que se guardan en la lista de resultados.
pub const MAX_FOUND: usize = 200_000;

const SCAN_CHUNK: usize = 4 * 1024 * 1024;
const CUR_BUF: usize = 1024 * 1024;
const JUMP_BUF: usize = 64 * 1024;
/// Las cabeceras se buscan al principio de cada sector de 512 bytes, que es donde los
/// sistemas de archivos colocan el comienzo de cada archivo.
const STEP: usize = 512;

// Tamaños máximos razonables por tipo, para acotar el coste de una cabecera falsa.
const MAX_JPEG: u64 = 256 * crate::MIB;
const MAX_PNG: u64 = crate::GIB;
const MAX_GIF: u64 = 512 * crate::MIB;
const MAX_PDF: u64 = 2 * crate::GIB;
/// Tramo máximo de un PDF sin ningún final «%%EOF»: más allá se da por incompleto.
const PDF_NO_EOF: u64 = 256 * crate::MIB;
/// Distancia máxima entre dos finales «%%EOF» de un mismo PDF con revisiones.
const PDF_GAP: u64 = 64 * crate::MIB;
const MAX_MP3: u64 = 2 * crate::GIB;
/// Tamaño máximo de una entrada de ZIP que no declara su tamaño en la cabecera.
const MAX_ZIP_ENTRY: u64 = 4 * crate::GIB;
/// Tamaño máximo de la cabecera final de un 7z y del bloque de firma de una aplicación
/// de Android.
const MAX_7Z_HEADER: u64 = 64 * crate::MIB;
const MAX_APK_SIGNATURE: u64 = 64 * crate::MIB;
/// Bytes de relleno 0xFF seguidos que se admiten dentro de un JPEG.
const JPEG_FILL: u32 = 1024;
/// Cada cuánto se avisa en el estado de que la medida de un candidato va para largo.
const LONG_MEASURE: u64 = 64 * crate::MIB;
const SEARCHING: &str = tkey("Buscando archivos…");

/// Busca archivos recuperables en el dispositivo (o en un archivo de imagen) por sus
/// firmas, en una sola pasada. `kinds` son identificadores de `KINDS`; vacío equivale a
/// todos. Los hallazgos se publican según aparecen, así que al detener la búsqueda se
/// conserva lo encontrado. Solo se reconocen archivos guardados de forma contigua: los
/// fragmentados pueden no aparecer o salir dañados.
///
/// Si el dispositivo deja de responder a media búsqueda, o resulta más pequeño que
/// `size`, `scanned` se queda en lo analizado de verdad y `status` lo explica; en el
/// primer caso, además, la tarea termina con `error`. Los hallazgos se conservan. Las
/// imágenes BMP y las bases de datos SQLite, cuyo tamaño solo consta en la cabecera,
/// pueden solaparse con otros archivos encontrados dentro de ellas.
pub fn carve_scan(dev: File, size: u64, kinds: Vec<&'static str>, state: Arc<Mutex<CarveState>>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    spawn_task(state, move |st| carve_run(dev, size, &kinds, st, &stop))
}

/// Tipos activados para una búsqueda.
struct Enabled {
    jpg: bool,
    png: bool,
    gif: bool,
    bmp: bool,
    webp: bool,
    pdf: bool,
    zip: bool,
    sevenz: bool,
    rar: bool,
    mp4: bool,
    mp3: bool,
    wav: bool,
    avi: bool,
    sqlite: bool,
}

impl Enabled {
    fn new(kinds: &[&str]) -> Enabled {
        let on = |id: &str| kinds.is_empty() || kinds.iter().any(|k| k.eq_ignore_ascii_case(id));
        Enabled {
            jpg: on("jpg"),
            png: on("png"),
            gif: on("gif"),
            bmp: on("bmp"),
            webp: on("webp"),
            pdf: on("pdf"),
            zip: on("zip"),
            sevenz: on("7z"),
            rar: on("rar"),
            mp4: on("mp4"),
            mp3: on("mp3"),
            wav: on("wav"),
            avi: on("avi"),
            sqlite: on("sqlite"),
        }
    }
}

/// Firma reconocida al principio de un sector.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sig {
    Jpeg,
    Png,
    Gif,
    Bmp,
    Riff,
    Pdf,
    Zip,
    SevenZ,
    Rar,
    Mp4,
    Mp3,
    Sqlite,
}

/// Comprobación rápida de los primeros 16 bytes de un sector.
fn candidate(h: &[u8; 16], on: &Enabled) -> Option<Sig> {
    match h[0] {
        0xFF if on.jpg && h[1] == 0xD8 && h[2] == 0xFF => Some(Sig::Jpeg),
        0x89 if on.png && h[..8] == *b"\x89PNG\r\n\x1a\n" => Some(Sig::Png),
        b'G' if on.gif && (h[..6] == *b"GIF87a" || h[..6] == *b"GIF89a") => Some(Sig::Gif),
        b'B' if on.bmp && h[1] == b'M' && h[6..10] == [0, 0, 0, 0] => Some(Sig::Bmp),
        b'R' if h[..4] == *b"RIFF" && (on.webp || on.wav || on.avi) => Some(Sig::Riff),
        b'R' if on.rar && h[..6] == *b"Rar!\x1a\x07" => Some(Sig::Rar),
        b'%' if on.pdf && h[..5] == *b"%PDF-" => Some(Sig::Pdf),
        b'P' if on.zip && h[..4] == *b"PK\x03\x04" => Some(Sig::Zip),
        b'7' if on.sevenz && h[..6] == *b"7z\xBC\xAF\x27\x1C" => Some(Sig::SevenZ),
        b'I' if on.mp3 && h[..3] == *b"ID3" => Some(Sig::Mp3),
        b'S' if on.sqlite && h[..16] == *b"SQLite format 3\0" => Some(Sig::Sqlite),
        _ if on.mp4 && h[4..8] == *b"ftyp" && h[0] == 0 => Some(Sig::Mp4),
        _ => None,
    }
}

fn carve_run<S: Source>(src: S, size: u64, kinds: &[&str], st: &Mutex<CarveState>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    *lock(st) = CarveState { total: size, status: t(SEARCHING).into(), ..Default::default() };
    let on = Enabled::new(kinds);
    let mut cur = Cursor::new(src, size, stop.clone());
    cur.watch = Some(st);
    let mut chunk = Aligned::new(SCAN_CHUNK);
    // Errores del barrido, y de los tramos que no pasan por él porque se saltan al
    // pertenecer a un archivo encontrado.
    let mut scan = Health::default();
    let mut skipped_errors = 0u64;
    // Siguiente sector por examinar (múltiplo de 512).
    let mut pos = 0u64;
    let (mut count, mut discarded) = (0usize, 0u64);
    let (mut stopped, mut full, mut short) = (false, false, false);
    let mut failure: Option<String> = None;

    'scan: while pos < size {
        if stop.load(Ordering::Relaxed) {
            stopped = true;
            break;
        }
        let base = pos / ALIGN as u64 * ALIGN as u64;
        let rlen = round_up(size - base, ALIGN as u64).min(SCAN_CHUNK as u64) as usize;
        let n = match read_tolerant(&mut cur.src, base, &mut chunk[..rlen], &mut scan) {
            Ok(n) => n,
            Err(e) => {
                failure = Some(e);
                break;
            }
        };
        let valid = (n as u64).min(size - base) as usize;
        if valid as u64 <= pos - base {
            // El dispositivo termina antes de lo declarado.
            short = true;
            break;
        }
        let chunk_end = base + valid as u64;
        let mut next = round_up(chunk_end, STEP as u64);
        let mut off = (pos - base) as usize;
        while off < valid {
            let at = base + off as u64;
            let mut head = [0u8; 16];
            let m = (valid - off).min(16);
            head[..m].copy_from_slice(&chunk[off..off + m]);
            if let Some(sig) = candidate(&head, &on) {
                cur.begin();
                let measured = measure(&mut cur, at, sig, &on);
                cur.settle();
                match measured {
                    Some((len, kind)) if len > 0 && at + len <= size => {
                        lock(st).found.push(Found { offset: at, size: len, kind, selected: true });
                        count += 1;
                        let end = round_up(at + len, STEP as u64);
                        if count >= MAX_FOUND {
                            full = true;
                            pos = end.min(size);
                            break 'scan;
                        }
                        // Solo se salta el contenido cuando se ha comprobado hasta el
                        // final. Si el tamaño sale de la cabecera sin más, el archivo
                        // puede estar a medio sobrescribir: se sigue mirando dentro.
                        if !end_is_checked(kind) {
                            off += STEP;
                            continue;
                        }
                        if end >= chunk_end {
                            // El resto del archivo no pasa por el barrido: sus bloques
                            // ilegibles se toman de la medida.
                            skipped_errors += cur.errors_between(chunk_end, end / ALIGN as u64 * ALIGN as u64);
                            next = end;
                            break;
                        }
                        off = (end - base) as usize;
                        continue;
                    }
                    _ => {
                        if let Some(e) = cur.fatal.take() {
                            failure = Some(e);
                            pos = at;
                            break 'scan;
                        }
                        if stop.load(Ordering::Relaxed) {
                            stopped = true;
                            pos = at;
                            break 'scan;
                        }
                        if cur.strong {
                            discarded += 1;
                        }
                    }
                }
            }
            off += STEP;
        }
        pos = next;
        let mut s = lock(st);
        s.scanned = pos.min(size);
        s.read_errors = scan.errors + skipped_errors;
    }

    let errors = scan.errors + skipped_errors;
    let complete = !(stopped || full || short || failure.is_some());
    let mut s = lock(st);
    s.read_errors = errors;
    s.scanned = if complete { size } else { pos.min(size) };
    let files = match count {
        0 => tr!("no se ha encontrado ningún archivo"),
        n => trn!(n, "se ha encontrado {n} archivo", "se han encontrado {n} archivos"),
    };
    let (done, all) = (crate::fmt_size(s.scanned), crate::fmt_size(size));
    let mut status = if failure.is_some() {
        tr!("Búsqueda interrumpida tras analizar {done} de {all}: {files}.", done = done, all = all, files = files)
    } else if full {
        tr!("Búsqueda interrumpida: se ha alcanzado el máximo de {max} archivos tras analizar {done} de {all}. Recupera estos archivos y repite la búsqueda por tipos para ver el resto.", max = MAX_FOUND, done = done, all = all)
    } else if stopped {
        tr!("Búsqueda detenida tras analizar {done} de {all}: {files}.", done = done, all = all, files = files)
    } else if short {
        tr!("El dispositivo es más pequeño de lo esperado: solo se han podido analizar {done} de {all}; {files}. Actualiza la lista de discos y repite la búsqueda.", done = done, all = all, files = files)
    } else {
        tr!("Búsqueda completada: {files}.", files = files)
    };
    // Los datos adicionales son frases completas que se añaden detrás.
    if discarded > 0 {
        status.push(' ');
        status.push_str(&trn!(discarded, "Se ha ignorado {n} cabecera sin un archivo completo detrás (archivo incompleto o fragmentado).", "Se han ignorado {n} cabeceras sin un archivo completo detrás (archivos incompletos o fragmentados)."));
    }
    if errors > 0 {
        status.push(' ');
        status.push_str(&trn!(errors, "No se ha podido leer {n} bloque del disco.", "No se han podido leer {n} bloques del disco."));
    }
    s.status = status;
    match failure {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Indica si la medida de este tipo de archivo comprueba su contenido hasta el final.
/// En BMP y SQLite el tamaño sale solo de la cabecera.
fn end_is_checked(kind: &str) -> bool {
    !matches!(kind, "bmp" | "sqlite")
}

/// Lector con memoria intermedia para medir los candidatos: da acceso por posición,
/// tolera sectores dañados (los entrega como ceros) y solo lee las zonas que se piden.
struct Cursor<'a, S: Source> {
    src: S,
    size: u64,
    buf: Aligned,
    start: u64,
    len: usize,
    /// Errores de lectura de la medida en curso, con sus posiciones.
    health: Health,
    fatal: Option<String>,
    stop: Arc<AtomicBool>,
    /// La medida en curso ha reconocido una cabecera válida de verdad: si al final no
    /// sale un archivo, es que está incompleto, no que la firma fuera casual.
    strong: bool,
    /// Bytes leídos del dispositivo en la medida en curso y umbral del próximo aviso.
    work: u64,
    next_note: u64,
    noted: bool,
    /// Estado donde avisar si una medida va para largo.
    watch: Option<&'a Mutex<CarveState>>,
    /// Zona ya recorrida sin éxito buscando el cierre de una entrada de ZIP, y cuánto
    /// más se permite leer a las búsquedas que empiecen dentro de ella.
    zip_dead_until: u64,
    zip_budget: u64,
}

impl<S: Source> Cursor<'_, S> {
    fn new(src: S, size: u64, stop: Arc<AtomicBool>) -> Self {
        Cursor {
            src,
            size,
            buf: Aligned::new(CUR_BUF),
            start: 0,
            len: 0,
            health: Health { log: Some(Vec::new()), ..Default::default() },
            fatal: None,
            stop,
            strong: false,
            work: 0,
            next_note: LONG_MEASURE,
            noted: false,
            watch: None,
            zip_dead_until: 0,
            zip_budget: 0,
        }
    }

    /// Prepara la medida de un candidato nuevo.
    fn begin(&mut self) {
        self.strong = false;
        self.work = 0;
        self.next_note = LONG_MEASURE;
        if let Some(log) = self.health.log.as_mut() {
            log.clear();
        }
    }

    /// Termina la medida: si se avisó de que iba para largo, se retira el aviso.
    fn settle(&mut self) {
        if std::mem::take(&mut self.noted) {
            if let Some(st) = self.watch {
                lock(st).status = t(SEARCHING).into();
            }
        }
    }

    /// Bloques ilegibles distintos que la medida en curso ha encontrado en `[from, to)`.
    fn errors_between(&mut self, from: u64, to: u64) -> u64 {
        let Some(log) = self.health.log.as_mut() else { return 0 };
        log.sort_unstable();
        log.dedup();
        log.iter().filter(|&&p| p >= from && p < to).count() as u64
    }

    /// Datos disponibles a partir de `off`: al menos `min` bytes salvo que se acabe el
    /// dispositivo, se cancele la búsqueda o el dispositivo deje de responder.
    fn window(&mut self, off: u64, min: usize) -> &[u8] {
        let buffered = self.start + self.len as u64;
        if off < self.start || off + min as u64 > buffered {
            if off >= self.size || min > CUR_BUF - ALIGN || self.fatal.is_some() || self.stop.load(Ordering::Relaxed) {
                return &[];
            }
            let base = off / ALIGN as u64 * ALIGN as u64;
            let lead = (off - base) as usize;
            // Leyendo seguido se llena el búfer; tras un salto basta con un trozo pequeño.
            let sequential = off >= self.start && off <= buffered;
            let want = if sequential { CUR_BUF } else { (round_up((lead + min) as u64, ALIGN as u64) as usize).max(JUMP_BUF) };
            let avail = self.size - base;
            let rlen = round_up(avail, ALIGN as u64).min(want as u64) as usize;
            self.start = base;
            match read_tolerant(&mut self.src, base, &mut self.buf[..rlen], &mut self.health) {
                Ok(n) => self.len = (n as u64).min(avail) as usize,
                Err(e) => {
                    self.fatal = Some(e);
                    self.len = 0;
                    return &[];
                }
            }
            self.work += rlen as u64;
            if self.work >= self.next_note {
                self.next_note = self.work + LONG_MEASURE;
                if let Some(st) = self.watch {
                    lock(st).status = tr!("Comprobando un posible archivo grande ({size} leídos)…", size = crate::fmt_size(self.work));
                    self.noted = true;
                }
            }
        }
        let a = (off - self.start) as usize;
        if a >= self.len {
            &[]
        } else {
            &self.buf[a..self.len]
        }
    }

    /// CRC-32 del tramo `[off, off + len)`, o nada si no se puede leer entero.
    fn crc32(&mut self, mut off: u64, mut len: u64) -> Option<u32> {
        let mut crc = !0u32;
        while len > 0 {
            let w = self.window(off, 1);
            if w.is_empty() {
                return None;
            }
            let n = (w.len() as u64).min(len) as usize;
            crc = crc32_update(crc, &w[..n]);
            off += n as u64;
            len -= n as u64;
        }
        Some(!crc)
    }

    /// Exactamente `n` bytes en `off`, o nada si no los hay.
    fn at(&mut self, off: u64, n: usize) -> Option<&[u8]> {
        let w = self.window(off, n);
        if w.len() >= n {
            Some(&w[..n])
        } else {
            None
        }
    }

    fn u8(&mut self, off: u64) -> Option<u8> {
        self.window(off, 1).first().copied()
    }
    fn le16(&mut self, off: u64) -> Option<u16> {
        self.at(off, 2).map(le16)
    }
    fn be16(&mut self, off: u64) -> Option<u16> {
        self.at(off, 2).map(be16)
    }
    fn le32(&mut self, off: u64) -> Option<u32> {
        self.at(off, 4).map(le32)
    }
    fn le64(&mut self, off: u64) -> Option<u64> {
        self.at(off, 8).map(le64)
    }
}

fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}
fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}
fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}
fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// Posición de la primera aparición de `needle` en `hay`.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let first = *needle.first()?;
    if hay.len() < needle.len() {
        return None;
    }
    let last = hay.len() - needle.len();
    let mut i = 0;
    while i <= last {
        let p = i + hay[i..=last].iter().position(|&b| b == first)?;
        if &hay[p..p + needle.len()] == needle {
            return Some(p);
        }
        i = p + 1;
    }
    None
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut k = 0;
        while k < 8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            k += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Añade `data` a un CRC-32 en curso (sin las inversiones inicial y final).
fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = CRC_TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// CRC-32 (el de ZIP, PNG y 7z).
fn crc32(data: &[u8]) -> u32 {
    !crc32_update(!0, data)
}

/// Mide el archivo que empieza en `at`. Devuelve su tamaño exacto y su extensión, o
/// nada si la cabecera era casual o el archivo está incompleto.
fn measure<S: Source>(c: &mut Cursor<S>, at: u64, sig: Sig, on: &Enabled) -> Option<(u64, &'static str)> {
    match sig {
        Sig::Jpeg => measure_jpeg(c, at).map(|n| (n, "jpg")),
        Sig::Png => measure_png(c, at).map(|n| (n, "png")),
        Sig::Gif => measure_gif(c, at).map(|n| (n, "gif")),
        Sig::Bmp => measure_bmp(c, at).map(|n| (n, "bmp")),
        Sig::Riff => measure_riff(c, at, on),
        Sig::Pdf => measure_pdf(c, at).map(|n| (n, "pdf")),
        Sig::Zip => measure_zip(c, at),
        Sig::SevenZ => measure_7z(c, at).map(|n| (n, "7z")),
        Sig::Rar => measure_rar(c, at).map(|n| (n, "rar")),
        Sig::Mp4 => measure_mp4(c, at),
        Sig::Mp3 => measure_mp3(c, at).map(|n| (n, "mp3")),
        Sig::Sqlite => measure_sqlite(c, at).map(|n| (n, "sqlite")),
    }
}

/// JPEG: se recorren los segmentos (así se salta la miniatura que llevan dentro las
/// fotos de cámara) hasta los datos de imagen, y en ellos se busca el marcador de fin
/// respetando los marcadores intercalados.
fn measure_jpeg<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let limit = (start + MAX_JPEG).min(c.size);
    let mut pos = start + 2;
    let (mut first, mut frame, mut scans) = (true, false, 0u32);
    loop {
        if pos >= limit {
            return None;
        }
        if c.u8(pos)? != 0xFF {
            return None;
        }
        let mut code = c.u8(pos + 1)?;
        // Entre segmentos puede haber algo de relleno, pero no una zona entera de
        // memoria borrada.
        let mut fill = 0;
        while code == 0xFF {
            fill += 1;
            if fill > JPEG_FILL {
                return None;
            }
            pos += 1;
            code = c.u8(pos + 1)?;
        }
        pos += 2;
        match code {
            0xD9 => return if scans > 0 { Some(pos - start) } else { None },
            0xDA => {
                if !frame {
                    return None;
                }
                let len = c.be16(pos)? as u64;
                if len < 2 {
                    return None;
                }
                scans += 1;
                pos = jpeg_entropy(c, pos + len, limit)?;
            }
            0xC0..=0xCF | 0xDB..=0xDF | 0xE0..=0xEF | 0xFE => {
                if first && !matches!(code, 0xE0..=0xEF | 0xDB | 0xFE) {
                    return None;
                }
                let len = c.be16(pos)? as u64;
                if len < 2 {
                    return None;
                }
                let is_frame = !matches!(code, 0xC4 | 0xC8 | 0xCC) && (0xC0..=0xCF).contains(&code);
                if is_frame {
                    // Precisión, alto, ancho y número de componentes.
                    let f = c.at(pos + 2, 6)?;
                    let (precision, width, components) = (f[0], be16(&f[3..]), f[5]);
                    if !matches!(precision, 8 | 12 | 16) || width == 0 || !(1..=4).contains(&components) || len != 8 + 3 * components as u64 {
                        return None;
                    }
                    frame = true;
                    c.strong = true;
                }
                pos += len;
            }
            _ => return None,
        }
        first = false;
    }
}

/// Avanza por los datos comprimidos de un JPEG hasta el siguiente marcador de verdad
/// (ni byte de relleno ni marcador de reinicio) y devuelve su posición.
fn jpeg_entropy<S: Source>(c: &mut Cursor<S>, mut pos: u64, limit: u64) -> Option<u64> {
    let mut fill = 0;
    loop {
        if pos >= limit {
            return None;
        }
        let w = c.window(pos, 2);
        let n = w.len();
        if n < 2 {
            return None;
        }
        let mut i = 0;
        while i < n - 1 {
            match w[i..n - 1].iter().position(|&b| b == 0xFF) {
                None => i = n - 1,
                Some(k) => {
                    let j = i + k;
                    if k > 0 {
                        fill = 0;
                    }
                    match w[j + 1] {
                        0x00 | 0xD0..=0xD7 => {
                            i = j + 2;
                            fill = 0;
                        }
                        0xFF => {
                            fill += 1;
                            if fill > JPEG_FILL {
                                return None;
                            }
                            i = j + 1;
                        }
                        _ => return Some(pos + j as u64),
                    }
                }
            }
        }
        pos += i as u64;
    }
}

/// PNG: cabecera comprobada con su CRC y recorrido de trozos hasta IEND.
fn measure_png<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let limit = (start + MAX_PNG).min(c.size);
    let h = c.at(start + 8, 25)?;
    if be32(h) != 13 || &h[4..8] != b"IHDR" || be32(&h[8..]) == 0 || be32(&h[12..]) == 0 {
        return None;
    }
    if !matches!(h[16], 1 | 2 | 4 | 8 | 16) || !matches!(h[17], 0 | 2 | 3 | 4 | 6) || crc32(&h[4..21]) != be32(&h[21..]) {
        return None;
    }
    c.strong = true;
    let mut pos = start + 33;
    loop {
        let h = c.at(pos, 8)?;
        let len = be32(h) as u64;
        let end_chunk = &h[4..8] == b"IEND";
        if !h[4..8].iter().all(u8::is_ascii_alphabetic) || len > 0x7FFF_FFFF {
            return None;
        }
        pos += 12 + len;
        if pos > limit {
            return None;
        }
        if end_chunk {
            return (len == 0).then_some(pos - start);
        }
    }
}

/// GIF: bloque a bloque hasta el indicador de fin.
fn measure_gif<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let limit = (start + MAX_GIF).min(c.size);
    let h = c.at(start, 13)?;
    let packed = h[10];
    if le16(&h[6..]) == 0 || le16(&h[8..]) == 0 {
        return None;
    }
    let mut pos = start + 13;
    if packed & 0x80 != 0 {
        pos += 3 << ((packed & 7) + 1);
    }
    let mut images = 0u32;
    loop {
        if pos >= limit {
            return None;
        }
        match c.u8(pos)? {
            0x3B => return (images > 0).then_some(pos + 1 - start),
            0x2C => {
                let local = c.at(pos, 10)?[9];
                pos += 10;
                if local & 0x80 != 0 {
                    pos += 3 << ((local & 7) + 1);
                }
                if !(2..=8).contains(&c.u8(pos)?) {
                    return None;
                }
                pos = gif_blocks(c, pos + 1, limit)?;
                images += 1;
                c.strong = true;
            }
            0x21 => pos = gif_blocks(c, pos + 2, limit)?,
            _ => return None,
        }
    }
}

/// Salta una cadena de subbloques de GIF (longitud + datos, hasta longitud 0).
fn gif_blocks<S: Source>(c: &mut Cursor<S>, mut pos: u64, limit: u64) -> Option<u64> {
    loop {
        let n = c.u8(pos)? as u64;
        pos += 1 + n;
        if n == 0 {
            return Some(pos);
        }
        if pos >= limit {
            return None;
        }
    }
}

/// BMP: el tamaño está en la cabecera; como la firma es muy corta se comprueba que el
/// resto de la cabecera sea coherente.
fn measure_bmp<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let h: [u8; 30] = c.at(start, 30)?.try_into().ok()?;
    let (size, data, dib) = (le32(&h[2..]) as u64, le32(&h[10..]) as u64, le32(&h[14..]) as u64);
    if !matches!(dib, 12 | 40 | 52 | 56 | 108 | 124) || data < 14 + dib || size <= data || start + size > c.size {
        return None;
    }
    if dib == 12 {
        let (w, hgt, planes, bpp) = (le16(&h[18..]), le16(&h[20..]), le16(&h[22..]), le16(&h[24..]));
        return (w > 0 && hgt > 0 && planes == 1 && matches!(bpp, 1 | 4 | 8 | 24)).then_some(size);
    }
    let w = le32(&h[18..]) as i32;
    let hgt = (le32(&h[22..]) as i32).unsigned_abs() as u64;
    let (planes, bpp) = (le16(&h[26..]), le16(&h[28..]));
    if w <= 0 || hgt == 0 || w > 100_000 || hgt > 100_000 || planes != 1 || !matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) {
        return None;
    }
    let compression = c.le32(start + 30)?;
    if compression > 6 {
        return None;
    }
    if matches!(compression, 0 | 3) {
        // Sin compresión se sabe cuánto ocupan los píxeles.
        let row = (w as u64 * bpp as u64).div_ceil(32) * 4;
        let pixels = data + row * hgt;
        // Las cabeceras modernas pueden llevar detrás un perfil de color.
        let slack = if dib == 40 { 1024 } else { 4 * crate::MIB };
        if size < pixels || size > pixels + slack {
            return None;
        }
    }
    Some(size)
}

/// Contenedores RIFF (WebP, WAV, AVI): el tamaño está en la cabecera, pero solo se da
/// por bueno si los trozos de dentro encajan justo hasta ese final. Así no se toma por
/// entero un audio o un vídeo fragmentado o a medio sobrescribir.
fn measure_riff<S: Source>(c: &mut Cursor<S>, start: u64, on: &Enabled) -> Option<(u64, &'static str)> {
    let h = c.at(start, 16)?;
    let size = le32(&h[4..]) as u64;
    let sub: &[u8] = &h[12..16];
    let kind = match &h[8..12] {
        b"WEBP" if on.webp && matches!(sub, b"VP8 " | b"VP8L" | b"VP8X") => "webp",
        b"WAVE" if on.wav && matches!(sub, b"fmt " | b"JUNK" | b"junk" | b"bext" | b"LIST" | b"fact" | b"PAD ") => "wav",
        b"AVI " if on.avi && sub == b"LIST" => "avi",
        _ => return None,
    };
    c.strong = true;
    if size < 12 || size == u32::MAX as u64 {
        return None;
    }
    let mut end = start + 8 + size;
    if end > c.size || !riff_chunks(c, start + 12, end) {
        return None;
    }
    if kind == "avi" {
        // Los AVI de más de 1 GiB continúan en trozos «AVIX» consecutivos.
        loop {
            let Some(n) = c.at(end, 12) else { break };
            let more = 8 + le32(&n[4..]) as u64;
            if &n[..4] != b"RIFF" || &n[8..12] != b"AVIX" || more < 12 || end + more > c.size || !riff_chunks(c, end + 12, end + more) {
                break;
            }
            end += more;
        }
    }
    Some((end - start, kind))
}

/// Recorre los trozos de un contenedor RIFF (identificador de cuatro letras, longitud
/// y datos, con relleno a longitud par) y comprueba que terminan justo en `end`.
fn riff_chunks<S: Source>(c: &mut Cursor<S>, mut pos: u64, end: u64) -> bool {
    let mut chunks = 0u32;
    while pos + 8 <= end {
        let Some(h) = c.at(pos, 8) else { return false };
        if !h[..4].iter().all(|b| (0x20..0x7F).contains(b)) {
            return false;
        }
        let len = le32(&h[4..]) as u64;
        pos += 8 + len;
        if pos > end {
            return false;
        }
        // El relleno del último trozo puede no estar contado.
        pos += len & 1;
        chunks += 1;
    }
    chunks > 0 && pos + 1 >= end
}

fn pdf_header(h: &[u8]) -> bool {
    h.len() >= 8 && h.starts_with(b"%PDF-") && h[5].is_ascii_digit() && h[6] == b'.' && h[7].is_ascii_digit()
}

/// PDF: si es «linealizado» declara su longitud; si no, termina en el último «%%EOF»
/// (los documentos guardados varias veces tienen uno por revisión).
fn measure_pdf<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let limit = (start + MAX_PDF).min(c.size);
    let head = {
        let w = c.window(start, 4096);
        w[..w.len().min(4096)].to_vec()
    };
    if !pdf_header(&head) || find(&head, b"obj").is_none() {
        return None;
    }
    c.strong = true;
    if let Some(len) = pdf_linearized_length(&head[..head.len().min(1024)]) {
        if len >= 64 && start + len <= c.size {
            let tail = len.min(1024);
            if c.at(start + len - tail, tail as usize).is_some_and(|w| find(w, b"%%EOF").is_some()) {
                return Some(len);
            }
        }
    }
    let mut pos = start + 8;
    let mut last: Option<u64> = None;
    loop {
        if pos + 5 > limit || last.is_some_and(|e| pos - e > PDF_GAP) || (last.is_none() && pos - start > PDF_NO_EOF) {
            break;
        }
        let w = c.window(pos, 5);
        if w.len() < 5 {
            break;
        }
        let hit = find(w, b"%%EOF");
        let examined = hit.unwrap_or(w.len() - 4);
        // Otra cabecera de PDF al comienzo de un sector: ahí empieza otro documento.
        let mut k = (round_up(pos, STEP as u64) - pos) as usize;
        let mut other = false;
        while k < examined && k + 8 <= w.len() {
            if pdf_header(&w[k..k + 8]) {
                other = true;
                break;
            }
            k += STEP;
        }
        if other {
            break;
        }
        match hit {
            None => pos += examined as u64,
            Some(k) => {
                let mut end = pos + k as u64 + 5;
                let eol = {
                    let next = c.window(end, 2);
                    match (next.first(), next.get(1)) {
                        (Some(b'\r'), Some(b'\n')) => 2,
                        (Some(b'\r'), _) | (Some(b'\n'), _) => 1,
                        _ => 0,
                    }
                };
                end = (end + eol).min(c.size);
                last = Some(end);
                if !pdf_continues(c, end) {
                    break;
                }
                pos = end;
            }
        }
    }
    last.map(|e| e - start)
}

/// Valor de «/L» en el diccionario de linealización, si lo hay.
fn pdf_linearized_length(head: &[u8]) -> Option<u64> {
    let dict = &head[find(head, b"/Linearized")? + 11..];
    let dict = &dict[..find(dict, b">>").unwrap_or(dict.len())];
    let mut i = 0;
    while let Some(k) = find(&dict[i..], b"/L") {
        let rest = &dict[i + k + 2..];
        let digits: Vec<u8> = rest.iter().copied().skip_while(|b| b.is_ascii_whitespace()).take_while(u8::is_ascii_digit).collect();
        let separated = rest.first().is_some_and(|b| b.is_ascii_whitespace() || b.is_ascii_digit());
        if separated && !digits.is_empty() && digits.len() <= 15 {
            return std::str::from_utf8(&digits).ok()?.parse().ok();
        }
        i += k + 2;
    }
    None
}

/// Tras un «%%EOF», indica si lo que sigue es otra revisión del mismo documento.
fn pdf_continues<S: Source>(c: &mut Cursor<S>, end: u64) -> bool {
    let w = c.window(end, 64);
    let w = &w[..w.len().min(64)];
    let skip = w.iter().take_while(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C)).count();
    let rest = &w[skip..];
    if rest.starts_with(b"xref") || rest.starts_with(b"trailer") || rest.starts_with(b"startxref") {
        return true;
    }
    // «12 0 obj»
    let d1 = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if d1 == 0 || rest.get(d1) != Some(&b' ') {
        return false;
    }
    let rest = &rest[d1 + 1..];
    let d2 = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    d2 > 0 && rest[d2..].starts_with(b" obj")
}

const ZIP_LOCAL: u32 = 0x0403_4b50;
const ZIP_CENTRAL: u32 = 0x0201_4b50;
const ZIP_END: u32 = 0x0605_4b50;
const ZIP_END64: u32 = 0x0606_4b50;
const ZIP_LOCATOR64: u32 = 0x0706_4b50;
const ZIP_SIGNATURE: u32 = 0x0505_4b50;
const ZIP_DESCRIPTOR: u32 = 0x0807_4b50;

/// Pistas para distinguir un ZIP corriente de un documento de ofimática.
#[derive(Default)]
struct ZipHints {
    content_types: bool,
    word: bool,
    sheet: bool,
    slides: bool,
    manifest: bool,
    android: bool,
    mime: Vec<u8>,
}

impl ZipHints {
    fn note(&mut self, name: &[u8]) {
        match name {
            b"[Content_Types].xml" => self.content_types = true,
            b"META-INF/MANIFEST.MF" => self.manifest = true,
            b"AndroidManifest.xml" => self.android = true,
            n if n.starts_with(b"word/") => self.word = true,
            n if n.starts_with(b"xl/") => self.sheet = true,
            n if n.starts_with(b"ppt/") => self.slides = true,
            _ => {}
        }
    }

    fn kind(&self) -> &'static str {
        let mime = |m: &[u8]| self.mime.starts_with(m);
        if mime(b"application/vnd.oasis.opendocument.text") {
            "odt"
        } else if mime(b"application/vnd.oasis.opendocument.spreadsheet") {
            "ods"
        } else if mime(b"application/vnd.oasis.opendocument.presentation") {
            "odp"
        } else if mime(b"application/vnd.oasis.opendocument.graphics") {
            "odg"
        } else if mime(b"application/epub+zip") {
            "epub"
        } else if self.content_types && self.word {
            "docx"
        } else if self.content_types && self.sheet {
            "xlsx"
        } else if self.content_types && self.slides {
            "pptx"
        } else if self.android {
            "apk"
        } else if self.manifest {
            "jar"
        } else {
            "zip"
        }
    }
}

/// ZIP y derivados: se recorren las entradas, el directorio central y el registro de
/// fin, y se comprueba que el directorio está donde el registro dice. Así un ZIP dentro
/// de otro no corta el archivo y las entradas sueltas de un ZIP roto no dan falsos
/// positivos.
fn measure_zip<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<(u64, &'static str)> {
    let mut pos = start;
    let (mut locals, mut centrals) = (0u64, 0u64);
    let mut first_central: Option<u64> = None;
    let mut central64: Option<u64> = None;
    let mut hints = ZipHints::default();
    loop {
        if pos >= c.size {
            return None;
        }
        match c.le32(pos)? {
            ZIP_LOCAL => {
                if first_central.is_some() {
                    return None;
                }
                let h = c.at(pos, 30)?;
                let (version, flags, method) = (le16(&h[4..]), le16(&h[6..]), le16(&h[8..]));
                let (packed32, plain32) = (le32(&h[18..]), le32(&h[22..]));
                let (name_len, extra_len) = (le16(&h[26..]) as u64, le16(&h[28..]) as u64);
                if version & 0xFF > 63 || name_len == 0 || !matches!(method, 0 | 1 | 6 | 8 | 9 | 12 | 14 | 19 | 93 | 95 | 96 | 97 | 98 | 99) {
                    return None;
                }
                let name = c.at(pos + 30, name_len as usize)?;
                if name.contains(&0) {
                    return None;
                }
                hints.note(name);
                let is_mimetype = locals == 0 && name == b"mimetype";
                let data = pos + 30 + name_len + extra_len;
                let mut packed = packed32 as u64;
                if packed32 == u32::MAX {
                    packed = zip64_packed(c.at(pos + 30 + name_len, extra_len as usize)?, plain32 == u32::MAX)?;
                }
                if is_mimetype && method == 0 && (1..=128).contains(&packed) {
                    hints.mime = c.at(data, packed as usize)?.to_vec();
                }
                pos = if flags & 8 != 0 && packed == 0 {
                    zip_find_descriptor(c, data, method != 0)?
                } else {
                    let end = data.checked_add(packed)?;
                    if flags & 8 != 0 {
                        zip_skip_descriptor(c, end, packed)
                    } else {
                        end
                    }
                };
                locals += 1;
                c.strong = true;
            }
            ZIP_CENTRAL => {
                let h = c.at(pos, 46)?;
                let (n, m, k) = (le16(&h[28..]) as u64, le16(&h[30..]) as u64, le16(&h[32..]) as u64);
                hints.note(c.at(pos + 46, n as usize)?);
                first_central.get_or_insert(pos);
                centrals += 1;
                pos += 46 + n + m + k;
            }
            ZIP_END64 => {
                let len = c.le64(pos + 4)?;
                central64 = Some(c.le64(pos + 48)?);
                pos = pos.checked_add(12)?.checked_add(len)?;
            }
            ZIP_LOCATOR64 => pos += 20,
            ZIP_SIGNATURE => pos += 6 + c.le16(pos + 4)? as u64,
            ZIP_END => {
                let h = c.at(pos, 22)?;
                let (declared32, comment) = (le32(&h[16..]), le16(&h[20..]) as u64);
                let declared = if declared32 == u32::MAX { central64? } else { declared32 as u64 };
                let end = pos + 22 + comment;
                if locals == 0 || centrals == 0 || first_central != start.checked_add(declared) || end > c.size {
                    return None;
                }
                return Some((end - start, hints.kind()));
            }
            _ => {
                // Las aplicaciones de Android firmadas llevan, entre la última entrada
                // y el directorio central, un bloque de firma: longitud, contenido, la
                // longitud repetida y una marca fija.
                if locals == 0 || first_central.is_some() {
                    return None;
                }
                let n = c.le64(pos)?;
                if !(24..=MAX_APK_SIGNATURE).contains(&n) {
                    return None;
                }
                let tail = c.at(pos + 8 + n - 24, 24)?;
                if le64(tail) != n || &tail[8..] != b"APK Sig Block 42" {
                    return None;
                }
                pos += 8 + n;
            }
        }
    }
}

/// Tamaño comprimido guardado en el campo extra ZIP64 de una entrada.
fn zip64_packed(extra: &[u8], has_plain: bool) -> Option<u64> {
    let mut i = 0;
    while i + 4 <= extra.len() {
        let (id, len) = (le16(&extra[i..]), le16(&extra[i + 2..]) as usize);
        let body = extra.get(i + 4..i + 4 + len)?;
        if id == 1 {
            let at = if has_plain { 8 } else { 0 };
            return body.get(at..at + 8).map(le64);
        }
        i += 4 + len;
    }
    None
}

/// Cabecera inconfundible, al comienzo de un sector, de un archivo que no es un ZIP.
fn foreign_header(h: &[u8]) -> bool {
    if h.len() < 16 {
        return false;
    }
    let jpeg = h.starts_with(b"\xFF\xD8\xFF") && (matches!((h[3], &h[6..10]), (0xE0, b"JFIF") | (0xE1, b"Exif")) || (h[3] == 0xDB && h[4] == 0));
    let riff = h.starts_with(b"RIFF") && matches!(&h[8..12], b"WEBP" | b"WAVE" | b"AVI ");
    jpeg || riff
        || h.starts_with(b"\x89PNG\r\n\x1a\n")
        || pdf_header(h)
        || h.starts_with(b"7z\xBC\xAF\x27\x1C")
        || h.starts_with(b"Rar!\x1a\x07")
        || h.starts_with(b"SQLite format 3\0")
        || h.starts_with(b"GIF87a")
        || h.starts_with(b"GIF89a")
        || (h[0] == 0 && &h[4..8] == b"ftyp")
}

/// Entrada de ZIP cuyo tamaño no figura en su cabecera: busca el registro que la cierra
/// (con o sin firma) comprobando que el tamaño que declara coincide con lo recorrido.
/// Devuelve dónde empieza lo siguiente.
///
/// Si el ZIP está roto el cierre puede no existir, así que la búsqueda está acotada, y
/// se recuerda la zona recorrida en vano: las búsquedas que empiecen dentro de ella
/// se reparten, entre todas, otro tanto como mucho. Así un ZIP roto con muchas entradas
/// no obliga a releer el dispositivo una vez por entrada.
fn zip_find_descriptor<S: Source>(c: &mut Cursor<S>, data: u64, compressed: bool) -> Option<u64> {
    let mut limit = data.saturating_add(MAX_ZIP_ENTRY).min(c.size);
    let inside = data < c.zip_dead_until;
    if inside {
        if c.zip_budget == 0 {
            return None;
        }
        limit = limit.min(data.saturating_add(c.zip_budget));
    }
    let (found, reached) = zip_descriptor_search(c, data, limit, compressed);
    if found.is_none() && c.fatal.is_none() && !c.stop.load(Ordering::Relaxed) {
        let spent = reached.saturating_sub(data);
        if inside {
            c.zip_budget = c.zip_budget.saturating_sub(spent);
            if reached > c.zip_dead_until {
                c.zip_budget += reached - c.zip_dead_until;
                c.zip_dead_until = reached;
            }
        } else {
            c.zip_dead_until = reached;
            c.zip_budget = spent;
        }
    }
    found
}

/// Busca desde `data` hasta `limit` el cierre de una entrada de ZIP. Devuelve dónde
/// empieza lo siguiente (si lo encuentra) y hasta dónde ha mirado.
///
/// Con datos comprimidos (`compressed`) se abandona además al topar, al comienzo de un
/// sector, con la cabecera de otro archivo: los datos comprimidos no contienen algo así
/// salvo por una casualidad remota, de modo que ahí empieza otra cosa y la entrada está
/// truncada. Con datos sin comprimir no se puede hacer, porque lo guardado puede ser
/// precisamente otro archivo.
fn zip_descriptor_search<S: Source>(c: &mut Cursor<S>, data: u64, limit: u64, compressed: bool) -> (Option<u64>, u64) {
    enum Step {
        Hit(u64),
        Cut(u64),
        Next(u64),
    }
    let is_header = |v: Option<u32>| matches!(v, Some(ZIP_LOCAL) | Some(ZIP_CENTRAL));
    let mut pos = data;
    loop {
        if pos >= limit {
            return (None, pos);
        }
        let step = {
            let w = c.window(pos, 4);
            if w.len() < 4 {
                return (None, pos);
            }
            let mut i = 0;
            let mut hit = None;
            while let Some(k) = find(&w[i..], b"PK") {
                let p = i + k;
                match w.get(p + 2..p + 4) {
                    Some([7, 8]) | Some([3, 4]) | Some([1, 2]) => {
                        hit = Some(p);
                        break;
                    }
                    Some(_) => i = p + 1,
                    // La firma queda partida al final del búfer: se vuelve a mirar.
                    None => break,
                }
            }
            let mut cut = None;
            if compressed {
                let mut k = (round_up(pos, STEP as u64) - pos) as usize;
                while k < hit.unwrap_or(w.len()) && k + 16 <= w.len() {
                    if pos + k as u64 > data && foreign_header(&w[k..k + 16]) {
                        cut = Some(k);
                        break;
                    }
                    k += STEP;
                }
            }
            // Se conserva el final del búfer para no partir ni una firma ni una cabecera.
            let keep = if w.len() >= 16 { 15 } else { 3 };
            match (cut, hit) {
                (Some(k), _) => Step::Cut(pos + k as u64),
                (None, Some(p)) => Step::Hit(pos + p as u64),
                (None, None) => Step::Next(pos + (w.len() - keep) as u64),
            }
        };
        let p = match step {
            Step::Hit(p) => p,
            Step::Cut(p) => return (None, p),
            Step::Next(next) => {
                pos = next;
                continue;
            }
        };
        let packed = p - data;
        let Some(sig) = c.le32(p) else { return (None, p) };
        if sig == ZIP_DESCRIPTOR {
            // El registro puede llevar los tamaños en 32 o en 64 bits, y en los dos
            // casos los 32 bits bajos coinciden: decide lo que venga detrás.
            let narrow = c.le32(p + 8).map(u64::from) == Some(packed);
            let wide = c.le64(p + 8) == Some(packed);
            if narrow && is_header(c.le32(p + 16)) {
                return (Some(p + 16), p);
            }
            if wide && is_header(c.le32(p + 24)) {
                return (Some(p + 24), p);
            }
            // Detrás no hay otra entrada ni el directorio (puede haber un bloque de
            // firma): se toma la anchura que cuadra y `measure_zip` decide.
            if narrow || wide {
                return (Some(p + if wide { 24 } else { 16 }), p);
            }
        } else {
            if packed >= 12 && c.le32(p - 8).map(u64::from) == Some(packed - 12) {
                return (Some(p), p);
            }
            if packed >= 20 && c.le64(p - 16) == Some(packed - 20) {
                return (Some(p), p);
            }
            // Otro ZIP que empieza en un sector: esta entrada se quedó sin cierre.
            if compressed && sig == ZIP_LOCAL && p % STEP as u64 == 0 {
                return (None, p);
            }
        }
        pos = p + 1;
    }
}

/// Salta el registro opcional que sigue a los datos de una entrada cuando su tamaño ya
/// se conocía por la cabecera.
fn zip_skip_descriptor<S: Source>(c: &mut Cursor<S>, pos: u64, packed: u64) -> u64 {
    let is_header = |v: Option<u32>| matches!(v, Some(ZIP_LOCAL) | Some(ZIP_CENTRAL));
    match c.le32(pos) {
        Some(ZIP_DESCRIPTOR) => {
            if c.le32(pos + 8).map(u64::from) == Some(packed) && is_header(c.le32(pos + 16)) {
                pos + 16
            } else if c.le64(pos + 8) == Some(packed) && is_header(c.le32(pos + 24)) {
                pos + 24
            } else {
                pos
            }
        }
        v if is_header(v) => pos,
        _ => {
            if c.le32(pos + 4).map(u64::from) == Some(packed) && is_header(c.le32(pos + 12)) {
                pos + 12
            } else {
                pos
            }
        }
    }
}

/// 7z: la cabecera inicial, protegida con CRC, dice dónde está la cabecera final, que
/// cierra el archivo y lleva su propio CRC. Se comprueban las dos, de modo que un
/// archivo truncado o a medio sobrescribir no se da por bueno.
fn measure_7z<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let h: [u8; 32] = c.at(start, 32)?.try_into().ok()?;
    if h[6] != 0 || crc32(&h[12..32]) != le32(&h[8..]) {
        return None;
    }
    c.strong = true;
    let (offset, len, crc) = (le64(&h[12..]), le64(&h[20..]), le32(&h[28..]));
    if len == 0 || len > MAX_7Z_HEADER {
        return None;
    }
    let tail = (start + 32).checked_add(offset)?;
    let end = tail.checked_add(len)?;
    if end > c.size {
        return None;
    }
    (c.crc32(tail, len)? == crc).then_some(end - start)
}

/// RAR, en sus dos formatos: se recorren los bloques hasta el de fin de archivo.
fn measure_rar<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let h = c.at(start, 8)?;
    match (h[6], h[7]) {
        (0, _) => measure_rar4(c, start),
        (1, 0) => measure_rar5(c, start),
        _ => None,
    }
}

fn measure_rar4<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let mut pos = start + 7;
    let (mut first, mut files) = (true, 0u64);
    loop {
        let Some(h) = c.at(pos, 7) else { break };
        let (kind, flags, head) = (h[2], le16(&h[3..]), le16(&h[5..]) as u64);
        if first {
            if kind != 0x73 || head < 13 {
                return None;
            }
            c.strong = true;
        } else if !(0x74..=0x7B).contains(&kind) || head < 7 {
            // Los archivos antiguos no llevan bloque de fin: terminan aquí.
            break;
        }
        let mut extra = 0u64;
        let with_data = matches!(kind, 0x74 | 0x7A);
        if with_data || flags & 0x8000 != 0 {
            extra = c.le32(pos + 7)? as u64;
            if with_data && flags & 0x100 != 0 {
                extra |= (c.le32(pos + 32)? as u64) << 32;
            }
        }
        let next = pos.checked_add(head)?.checked_add(extra)?;
        if next > c.size {
            return None;
        }
        pos = next;
        if kind == 0x74 {
            files += 1;
        }
        if kind == 0x7B {
            return Some(pos - start);
        }
        first = false;
    }
    (files > 0).then_some(pos - start)
}

/// Entero de longitud variable de RAR 5: valor y bytes que ocupa.
fn rar_vint<S: Source>(c: &mut Cursor<S>, pos: u64) -> Option<(u64, u64)> {
    let mut value = 0u64;
    for i in 0..10u64 {
        let b = c.u8(pos + i)?;
        value |= ((b & 0x7F) as u64) << (7 * i);
        if b & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

fn measure_rar5<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let mut pos = start + 8;
    let mut first = true;
    loop {
        let crc = c.le32(pos)?;
        let (head, n1) = rar_vint(c, pos + 4)?;
        if head == 0 || head > 2 * crate::MIB {
            return None;
        }
        let body = pos + 4 + n1;
        let (kind, n2) = rar_vint(c, body)?;
        let (flags, n3) = rar_vint(c, body + n2)?;
        let mut p = body + n2 + n3;
        if flags & 1 != 0 {
            p += rar_vint(c, p)?.1;
        }
        let data = if flags & 2 != 0 { rar_vint(c, p)?.0 } else { 0 };
        if !(1..=5).contains(&kind) {
            return None;
        }
        if first {
            // El primer bloque debe ser la cabecera principal, con su CRC correcto.
            if kind != 1 || head > 64 * 1024 || crc32(c.at(pos + 4, (n1 + head) as usize)?) != crc {
                return None;
            }
            first = false;
            c.strong = true;
        }
        pos = body.checked_add(head)?.checked_add(data)?;
        if pos > c.size {
            return None;
        }
        if kind == 5 {
            return Some(pos - start);
        }
    }
}

/// MP4, MOV y parientes: se recorren las cajas de primer nivel.
fn measure_mp4<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<(u64, &'static str)> {
    let h = c.at(start, 12)?;
    let first = be32(h) as u64;
    let brand = [h[8], h[9], h[10], h[11]];
    if !(12..=4096).contains(&first) || first % 4 != 0 || !brand.iter().all(|b| b.is_ascii_alphanumeric() || *b == b' ') {
        return None;
    }
    let kind = match &brand {
        b"qt  " => "mov",
        b"M4A " | b"M4B " | b"M4P " => "m4a",
        b"M4V " => "m4v",
        b"heic" | b"heix" | b"hevc" | b"heim" | b"heis" | b"mif1" | b"msf1" => "heic",
        b"avif" | b"avis" => "avif",
        b if b.starts_with(b"3g") => "3gp",
        _ => "mp4",
    };
    let mut pos = start + first;
    let (mut movie, mut meta) = (false, false);
    while let Some(h) = c.at(pos, 8) {
        let (len32, name) = (be32(h), [h[4], h[5], h[6], h[7]]);
        if !matches!(&name, b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"uuid" | b"meta" | b"moof" | b"mfra" | b"sidx" | b"styp" | b"pnot" | b"udta" | b"emsg" | b"ssix" | b"pdin" | b"prft") {
            break;
        }
        let len = match len32 {
            // Caja «hasta el final del archivo»: no se puede saber dónde acaba.
            0 => return None,
            1 => c.at(pos + 8, 8).map(be64).filter(|&n| n >= 16)?,
            n => n as u64,
        };
        if len < 8 || pos.checked_add(len)? > c.size {
            return None;
        }
        c.strong = true;
        movie |= &name == b"moov";
        meta |= &name == b"meta";
        pos += len;
    }
    (movie || (meta && matches!(kind, "heic" | "avif"))).then_some((pos - start, kind))
}

/// Longitud de una trama de audio MPEG capa III a partir de su cabecera.
fn mp3_frame_len(h: &[u8]) -> Option<u64> {
    const V1: [u64; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const V2: [u64; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    if h[0] != 0xFF || h[1] & 0xE0 != 0xE0 {
        return None;
    }
    let (version, layer) = ((h[1] >> 3) & 3, (h[1] >> 1) & 3);
    let (rate_bits, freq_bits) = ((h[2] >> 4) as usize, ((h[2] >> 2) & 3) as usize);
    if version == 1 || layer != 1 || rate_bits == 0 || rate_bits == 15 || freq_bits == 3 {
        return None;
    }
    let (kbps, hz, factor) = match version {
        3 => (V1[rate_bits], [44100, 48000, 32000][freq_bits], 144),
        2 => (V2[rate_bits], [22050, 24000, 16000][freq_bits], 72),
        _ => (V2[rate_bits], [11025, 12000, 8000][freq_bits], 72),
    };
    Some(factor * kbps * 1000 / hz + ((h[2] >> 1) & 1) as u64)
}

/// MP3 con etiqueta ID3: tras la etiqueta se siguen las tramas de audio una a una.
fn measure_mp3<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let limit = (start + MAX_MP3).min(c.size);
    let h = c.at(start, 10)?;
    if !(2..=4).contains(&h[3]) || h[4] == 0xFF || h[6..10].iter().any(|b| b & 0x80 != 0) {
        return None;
    }
    let tag = h[6..10].iter().fold(0u64, |v, &b| (v << 7) | b as u64);
    let mut pos = start + 10 + tag + if h[5] & 0x10 != 0 { 10 } else { 0 };
    // Algunas etiquetas dejan relleno a ceros antes del audio.
    let mut padding = 0;
    while c.u8(pos)? == 0 {
        pos += 1;
        padding += 1;
        if padding > 4096 {
            return None;
        }
    }
    let mut frames = 0u32;
    while let Some(len) = c.at(pos, 4).and_then(mp3_frame_len) {
        if pos + len > limit {
            break;
        }
        pos += len;
        frames += 1;
        c.strong = true;
    }
    if frames < 8 {
        return None;
    }
    if pos + 128 <= c.size && c.at(pos, 3).is_some_and(|tag| tag == b"TAG") {
        pos += 128;
    }
    Some(pos - start)
}

/// SQLite: páginas × tamaño de página, según la cabecera. Se comprueba además que la
/// primera página empieza como debe. El resto del contenido no se puede validar.
fn measure_sqlite<S: Source>(c: &mut Cursor<S>, start: u64) -> Option<u64> {
    let h = c.at(start, 101)?;
    let page = match be16(&h[16..]) {
        1 => 65536u64,
        n if n >= 512 && n.is_power_of_two() => n as u64,
        _ => return None,
    };
    let pages = be32(&h[28..]) as u64;
    let formats_ok = matches!(h[18], 1 | 2) && matches!(h[19], 1 | 2) && h[21..24] == [64, 32, 32];
    // Tras la cabecera va el tipo de la primera página del árbol.
    let tree_ok = matches!(h[100], 2 | 5 | 10 | 13);
    // El número de páginas solo es fiable si lo escribió la misma versión que hizo el
    // último cambio.
    if !formats_ok || !tree_ok || pages == 0 || be32(&h[24..]) != be32(&h[92..]) {
        return None;
    }
    c.strong = true;
    let size = pages * page;
    (start + size <= c.size).then_some(size)
}

/// Guarda en la carpeta `dest` los archivos marcados (`selected`) de `items`, leyéndolos
/// de `dev`. Nunca sobrescribe: si un nombre ya existe se usa otro. Devuelve cuántos se
/// han guardado y la lista de incidencias (archivos que no se pudieron guardar o que
/// contienen zonas ilegibles). `on_progress` recibe (archivos tratados, total). Si se
/// cancela con `stop`, devuelve lo guardado hasta ese momento.
pub fn carve_save(dev: &File, items: &[Found], dest: &Path, on_progress: &mut dyn FnMut(usize, usize), stop: &AtomicBool) -> Result<(usize, Vec<String>), String> {
    let mut src = dev;
    save_items(&mut src, items, dest, on_progress, stop)
}

fn saved_summary(saved: usize) -> String {
    match saved {
        0 => tr!("No se ha guardado ningún archivo."),
        n => trn!(n, "Antes se ha guardado {n} archivo.", "Antes se han guardado {n} archivos."),
    }
}

/// Crea un archivo nuevo sin pisar ninguno: «recuperado_00012.jpg», y si ya existe,
/// «recuperado_00012_2.jpg», etc.
fn create_unique(dest: &Path, number: usize, ext: &str) -> io::Result<(File, PathBuf)> {
    let mut attempt = 1u32;
    loop {
        let name = if attempt == 1 { format!("recuperado_{number:05}.{ext}") } else { format!("recuperado_{number:05}_{attempt}.{ext}") };
        let path = dest.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((f, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 100_000 => attempt += 1,
            Err(e) => return Err(e),
        }
    }
}

fn save_items<S: Source>(src: &mut S, items: &[Found], dest: &Path, on_progress: &mut dyn FnMut(usize, usize), stop: &AtomicBool) -> Result<(usize, Vec<String>), String> {
    use std::io::Write;
    let shown = dest.display();
    std::fs::create_dir_all(dest).map_err(|e| match e.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => tr!("No tienes permiso para escribir en «{dest}». Elige otra carpeta.", dest = shown),
        Some(libc::EROFS) => tr!("«{dest}» está en un volumen de solo lectura. Elige otra carpeta.", dest = shown),
        _ => tr!("No se pudo crear la carpeta «{dest}»: {error}", dest = shown, error = e),
    })?;
    let total = items.iter().filter(|f| f.selected).count();
    let mut saved = 0usize;
    let mut problems: Vec<String> = Vec::new();
    let mut buf = Aligned::new(CUR_BUF);
    let mut handled = 0usize;
    on_progress(0, total);

    for (index, item) in items.iter().enumerate().filter(|(_, f)| f.selected) {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let (mut file, path) = create_unique(dest, index + 1, item.kind).map_err(|e| match e.raw_os_error() {
            Some(libc::ENOSPC) | Some(libc::EDQUOT) => format!("{} {}", tr!("No queda espacio en «{dest}».", dest = shown), saved_summary(saved)),
            Some(libc::EACCES) | Some(libc::EPERM) => format!("{} {}", tr!("No tienes permiso para escribir en «{dest}».", dest = shown), saved_summary(saved)),
            Some(libc::EROFS) => format!("{} {}", tr!("«{dest}» está en un volumen de solo lectura.", dest = shown), saved_summary(saved)),
            _ => format!("{} {}", tr!("No se pudo crear un archivo en «{dest}»: {error}.", dest = shown, error = e), saved_summary(saved)),
        })?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut health = Health::default();
        let mut pos = item.offset;
        let end = item.offset.saturating_add(item.size);
        // Ok(true): completo; Ok(false): cancelado; Err: el archivo queda fuera del dispositivo.
        let mut outcome: Result<bool, ()> = Ok(true);
        while pos < end {
            if stop.load(Ordering::Relaxed) {
                outcome = Ok(false);
                break;
            }
            let base = pos / ALIGN as u64 * ALIGN as u64;
            let lead = (pos - base) as usize;
            let rlen = round_up(lead as u64 + (end - pos), ALIGN as u64).min(CUR_BUF as u64) as usize;
            let n = match read_tolerant(src, base, &mut buf[..rlen], &mut health) {
                Ok(n) => n,
                Err(e) => {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(format!("{e} {}", saved_summary(saved)));
                }
            };
            if n <= lead {
                outcome = Err(());
                break;
            }
            let take = ((n - lead) as u64).min(end - pos) as usize;
            if let Err(e) = file.write_all(&buf[lead..lead + take]) {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return match e.raw_os_error() {
                    Some(libc::ENOSPC) | Some(libc::EDQUOT) => Err(format!("{} {}", tr!("No queda espacio en «{dest}».", dest = shown), saved_summary(saved))),
                    Some(libc::EROFS) => Err(format!("{} {}", tr!("«{dest}» está en un volumen de solo lectura.", dest = shown), saved_summary(saved))),
                    _ => Err(format!("{} {}", tr!("No se pudo escribir «{name}»: {error}.", name = name, error = e), saved_summary(saved))),
                };
            }
            pos += take as u64;
        }
        drop(file);
        match outcome {
            Ok(true) => {
                saved += 1;
                if health.errors > 0 {
                    problems.push(trn!(health.errors, "{name}: contiene {n} bloque ilegible, rellenado con ceros.", "{name}: contiene {n} bloques ilegibles, rellenados con ceros.", name = name));
                }
            }
            Ok(false) => {
                let _ = std::fs::remove_file(&path);
                break;
            }
            Err(()) => {
                let _ = std::fs::remove_file(&path);
                problems.push(tr!("Archivo {index} ({kind}): no se ha guardado porque queda fuera del dispositivo.", index = index + 1, kind = kind_name(item.kind)));
            }
        }
        handled += 1;
        on_progress(handled, total);
    }
    Ok((saved, problems))
}

/// Una línea de `/proc/self/mountinfo`.
#[derive(Clone, Debug, PartialEq)]
struct MountEntry {
    /// «mayor:menor» del dispositivo montado.
    dev: String,
    point: String,
    source: String,
}

fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    // Los espacios y otros caracteres especiales vienen como «\040».
    fn unescape(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            let octal = b.get(i + 1..i + 4).filter(|d| b[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
            match octal {
                Some(d) => {
                    out.push(d.iter().fold(0u32, |v, c| v * 8 + (c - b'0') as u32) as u8);
                    i += 4;
                }
                None => {
                    out.push(b[i]);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let mut l = left.split(' ');
            let dev = l.nth(2)?.to_string();
            let point = unescape(l.nth(1)?);
            let source = unescape(right.split(' ').nth(1)?);
            Some(MountEntry { dev, point, source })
        })
        .collect()
}

/// Montaje que contiene a `path`: el de punto de montaje más largo; a igualdad, el último.
fn mount_for<'a>(mounts: &'a [MountEntry], path: &Path) -> Option<&'a MountEntry> {
    mounts.iter().filter(|m| path.starts_with(&m.point)).max_by_key(|m| Path::new(&m.point).components().count())
}

/// Todos los puntos de montaje de los volúmenes de un disco.
fn disk_mountpoints(disk: &Disk) -> impl Iterator<Item = &str> + '_ {
    std::iter::once(&disk.vol)
        .chain(disk.partitions.iter().map(|p| &p.vol))
        .flat_map(|v| v.mountpoints.iter().chain(v.holders.iter().flat_map(|h| h.mountpoints.iter())))
        .map(String::as_str)
        .filter(|m| m.starts_with('/'))
}

fn dev_id(dev: u64) -> String {
    let major = ((dev >> 32) & 0xFFFF_F000) | ((dev >> 8) & 0xFFF);
    let minor = ((dev >> 12) & 0xFFFF_FF00) | (dev & 0xFF);
    format!("{major}:{minor}")
}

/// Indica si el dispositivo de bloques «mayor:menor» es el disco `disk_name`, una de sus
/// particiones o algo construido sobre ellas (cifrado, volumen lógico, RAID).
fn block_on_disk(id: &str, disk_name: &str, depth: u32) -> bool {
    let Ok(real) = std::fs::canonicalize(format!("/sys/dev/block/{id}")) else { return false };
    if real.components().any(|c| c.as_os_str() == disk_name) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    let Ok(slaves) = std::fs::read_dir(real.join("slaves")) else { return false };
    slaves.flatten().any(|s| std::fs::read_to_string(s.path().join("dev")).is_ok_and(|id| block_on_disk(id.trim(), disk_name, depth - 1)))
}

/// Comprueba que la carpeta `dest` donde se van a guardar los archivos recuperados NO
/// está en el disco que se analiza: escribir en él podría sobrescribir justo los datos
/// borrados que se quieren recuperar.
pub fn check_recover_dest(disk: &Disk, dest: &Path) -> Result<(), String> {
    if disk.demo {
        return Ok(());
    }
    let absolute = if dest.is_absolute() { dest.to_path_buf() } else { std::env::current_dir().map(|d| d.join(dest)).unwrap_or_else(|_| dest.to_path_buf()) };
    // La carpeta puede no existir todavía: se mira la primera que exista hacia arriba.
    let existing = absolute.ancestors().find_map(|a| std::fs::canonicalize(a).ok()).unwrap_or(absolute);
    let mounts = parse_mountinfo(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
    let mount = mount_for(&mounts, &existing);
    if same_disk(disk, mount, std::fs::metadata(&existing).ok().map(|m| m.dev())) {
        return Err(tr!(
            "La carpeta de destino está en «{disk}», el mismo disco que se está analizando. Elige una carpeta de otro disco: si guardas aquí, podrías sobrescribir los archivos que quieres recuperar.",
            disk = disk.display_name()
        ));
    }
    Ok(())
}

fn same_disk(disk: &Disk, mount: Option<&MountEntry>, dest_dev: Option<u64>) -> bool {
    let mut ids: Vec<String> = dest_dev.map(dev_id).into_iter().collect();
    if let Some(m) = mount {
        if disk_mountpoints(disk).any(|p| p == m.point) {
            return true;
        }
        ids.push(m.dev.clone());
        // En sistemas como btrfs el identificador del montaje no es el del dispositivo.
        if m.source.starts_with('/') {
            if let Ok(md) = std::fs::metadata(&m.source) {
                ids.push(dev_id(md.rdev()));
            }
        }
    }
    !disk.name.is_empty() && ids.iter().any(|id| block_on_disk(id, &disk.name, 8))
}

// ───────────────────────────── SMART ─────────────────────────────

/// Estado de salud del disco según su propio autodiagnóstico (SMART).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Smart {
    /// El disco ofrece información SMART y se ha podido leer.
    pub available: bool,
    /// Resultado de la autoevaluación del disco, si lo da.
    pub healthy: Option<bool>,
    /// Temperatura en grados Celsius.
    pub temperature: Option<i64>,
    pub power_on_hours: Option<u64>,
    pub power_cycles: Option<u64>,
    /// Desgaste de la memoria flash en porcentaje de su vida prevista (puede pasar de 100).
    pub wear_percent: Option<u64>,
    /// Datos escritos y leídos a lo largo de la vida del disco.
    pub written_bytes: Option<u64>,
    pub read_bytes: Option<u64>,
    /// Sectores reasignados y sectores pendientes de reasignar.
    pub reallocated: Option<u64>,
    pub pending: Option<u64>,
    /// Detalle para mostrar: nombre legible y valor.
    pub attributes: Vec<(String, String)>,
    /// Resumen en una o dos frases, o el motivo de que no haya datos.
    pub message: String,
}

type Json = serde_json::Value;

fn json_u64(v: &Json) -> Option<u64> {
    v.as_u64().or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn field_u64(v: &Json, path: &[&str]) -> Option<u64> {
    json_u64(path.iter().try_fold(v, |v, key| v.get(key))?)
}

/// Número con separador de miles: «12 345».
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push('\u{a0}');
        }
        out.push(ch);
    }
    out
}

fn hours_text(h: u64) -> String {
    if h >= 48 {
        tr!("{hours} h ({days} días)", hours = thousands(h), days = thousands(h / 24))
    } else {
        format!("{h} h")
    }
}

/// Nombre en español de los atributos SMART más habituales de discos SATA.
fn ata_attribute_name(id: u64, original: &str) -> String {
    let known = match id {
        1 => t("Errores de lectura"),
        2 => t("Rendimiento de transferencia"),
        3 => t("Tiempo de arranque del motor"),
        4 => t("Arranques y paradas del motor"),
        5 => t("Sectores reasignados"),
        7 => t("Errores de posicionamiento"),
        8 => t("Rendimiento de posicionamiento"),
        9 => t("Tiempo encendido"),
        10 => t("Reintentos de arranque del motor"),
        11 => t("Reintentos de calibración"),
        12 => t("Ciclos de encendido"),
        170 | 180 | 232 => t("Reserva de bloques disponible"),
        171 | 181 => t("Fallos de programación"),
        172 | 182 => t("Fallos de borrado"),
        173 | 177 => t("Nivelación de desgaste"),
        174 | 192 => t("Apagados inesperados"),
        175 => t("Fallos de protección ante cortes de luz"),
        179 => t("Bloques de reserva usados"),
        183 => t("Errores de conexión SATA"),
        184 => t("Errores de extremo a extremo"),
        187 => t("Errores no corregibles notificados"),
        188 => t("Órdenes sin respuesta a tiempo"),
        189 => t("Escrituras a altura incorrecta"),
        190 | 194 => t("Temperatura"),
        191 => t("Errores por golpes o vibración"),
        193 => t("Ciclos de aparcado de cabezales"),
        195 => t("Errores corregidos por hardware"),
        196 => t("Operaciones de reasignación"),
        197 => t("Sectores pendientes de reasignar"),
        198 => t("Sectores no corregibles"),
        199 => t("Errores de comunicación con el cable"),
        200 => t("Errores de escritura"),
        202 | 231 | 233 | 169 => t("Vida útil restante"),
        235 => t("Bloques válidos y defectuosos"),
        240 => t("Tiempo de cabezales en movimiento"),
        241 | 246 => t("Total escrito"),
        242 => t("Total leído"),
        _ => "",
    };
    if !known.is_empty() {
        known.to_string()
    } else if original.is_empty() || original.starts_with("Unknown") {
        tr!("Atributo {id}", id = id)
    } else {
        original.replace('_', " ")
    }
}

/// Bytes que representa el valor bruto de un atributo de datos escritos o leídos, según
/// la unidad que indica su nombre.
fn ata_data_bytes(name: &str, raw: u64, block: u64) -> u64 {
    let unit = if name.contains("32MiB") {
        32 * crate::MIB
    } else if name.contains("GiB") || name.contains("GB") {
        crate::GIB
    } else if name.contains("MiB") || name.contains("MB") {
        crate::MIB
    } else {
        block
    };
    raw.saturating_mul(unit)
}

/// Motivo, en español, de que `smartctl` no haya dado datos.
fn smart_failure(root: &Json) -> String {
    let messages: Vec<&str> = root
        .pointer("/smartctl/messages")
        .and_then(Json::as_array)
        .map(|list| list.iter().filter_map(|m| m.get("string").and_then(Json::as_str)).collect())
        .unwrap_or_default();
    let has = |needle: &str| messages.iter().any(|m| m.to_ascii_lowercase().contains(needle));
    if has("permission denied") || has("operation not permitted") {
        tr!("Hace falta autorización de administrador para consultar el estado del disco.")
    } else if has("unknown usb bridge") || has("please specify device type") || has("unsupported usb") {
        tr!("El adaptador USB de este disco no permite consultar su estado SMART.")
    } else if has("no such device") || has("no such file") {
        tr!("El disco ya no está conectado.")
    } else if has("standby") || has("sleep mode") {
        tr!("El disco está en reposo. Accede a él y vuelve a intentarlo.")
    } else if root.pointer("/smart_support/available").and_then(Json::as_bool) == Some(false) || has("smart support is: unavailable") || has("lacks smart capability") {
        tr!("Este disco no ofrece información SMART.")
    } else if root.pointer("/smart_support/enabled").and_then(Json::as_bool) == Some(false) {
        tr!("SMART está desactivado en este disco.")
    } else {
        match messages.first() {
            Some(m) => tr!("No se ha podido leer el estado SMART de este disco ({detail}).", detail = m.trim().trim_end_matches('.')),
            None => tr!("No se ha podido leer el estado SMART de este disco."),
        }
    }
}

/// Interpreta la salida de `smartctl -j -a <disco>` (discos SATA, NVMe y SAS). Nunca
/// falla: si no hay datos, `available` es falso y `message` explica el motivo.
pub fn parse_smart(json: &str) -> Smart {
    let mut s = Smart::default();
    if json.trim().is_empty() {
        s.message = tr!("No se ha recibido información SMART. Comprueba que el paquete «smartmontools» está instalado.");
        return s;
    }
    let root: Json = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => {
            s.message = tr!("No se ha podido interpretar la información SMART del disco.");
            return s;
        }
    };
    let passed = root.pointer("/smart_status/passed").and_then(Json::as_bool);
    let nvme = root.get("nvme_smart_health_information_log").filter(|v| v.is_object());
    let table = root.pointer("/ata_smart_attributes/table").and_then(Json::as_array);
    let scsi = root.get("scsi_grown_defect_list").is_some() || root.get("scsi_error_counter_log").is_some();
    s.available = passed.is_some() || nvme.is_some() || table.is_some() || scsi;
    if !s.available {
        s.message = smart_failure(&root);
        return s;
    }

    s.healthy = passed;
    s.temperature = root.pointer("/temperature/current").and_then(Json::as_i64);
    s.power_on_hours = field_u64(&root, &["power_on_time", "hours"]);
    s.power_cycles = field_u64(&root, &["power_cycle_count"]);
    s.wear_percent = field_u64(&root, &["endurance_used", "current_percent"]);
    let block = field_u64(&root, &["logical_block_size"]).filter(|b| *b > 0).unwrap_or(512);
    let mut media_errors = 0u64;

    if let Some(log) = nvme {
        let get = |key: &str| field_u64(log, &[key]);
        if s.temperature.is_none() {
            s.temperature = log.get("temperature").and_then(Json::as_i64);
        }
        s.power_on_hours = s.power_on_hours.or(get("power_on_hours"));
        s.power_cycles = s.power_cycles.or(get("power_cycles"));
        s.wear_percent = get("percentage_used").or(s.wear_percent);
        // Las unidades de datos de NVMe son de 1000 sectores de 512 bytes.
        s.written_bytes = get("data_units_written").map(|u| u.saturating_mul(512_000));
        s.read_bytes = get("data_units_read").map(|u| u.saturating_mul(512_000));
        media_errors = get("media_errors").unwrap_or(0);
        let warning = get("critical_warning").unwrap_or(0);
        if warning != 0 {
            s.healthy = Some(false);
        }

        let mut add = |name: &str, value: Option<String>| {
            if let Some(v) = value {
                s.attributes.push((name.to_string(), v));
            }
        };
        add(t("Temperatura"), s.temperature.map(|c| format!("{c} °C")));
        add(t("Desgaste"), s.wear_percent.map(|p| format!("{p} %")));
        add(t("Reserva disponible"), get("available_spare").map(|p| format!("{p} %")));
        add(t("Umbral mínimo de reserva"), get("available_spare_threshold").map(|p| format!("{p} %")));
        add(t("Datos escritos"), s.written_bytes.map(crate::fmt_size));
        add(t("Datos leídos"), s.read_bytes.map(crate::fmt_size));
        add(t("Tiempo encendido"), s.power_on_hours.map(hours_text));
        add(t("Ciclos de encendido"), s.power_cycles.map(thousands));
        add(t("Apagados inesperados"), get("unsafe_shutdowns").map(thousands));
        add(t("Errores de integridad de datos"), get("media_errors").map(thousands));
        add(t("Entradas en el registro de errores"), get("num_err_log_entries").map(thousands));
        add(t("Tiempo por encima de la temperatura de aviso"), get("warning_temp_time").map(|m| format!("{} min", thousands(m))));
        add(t("Tiempo a temperatura crítica"), get("critical_comp_time").map(|m| format!("{} min", thousands(m))));
        if warning != 0 {
            let reasons: Vec<&str> = [
                (1, t("queda poca reserva de bloques")),
                (2, t("temperatura fuera de los límites")),
                (4, t("la fiabilidad se ha degradado")),
                (8, t("el disco ha pasado a solo lectura")),
                (16, t("ha fallado la protección de la memoria volátil")),
                (32, t("la memoria persistente no es fiable")),
            ]
            .iter()
            .filter(|(bit, _)| warning & bit != 0)
            .map(|(_, text)| *text)
            .collect();
            add(t("Avisos críticos"), Some(if reasons.is_empty() { tr!("código {code}", code = warning) } else { reasons.join("; ") }));
        }
    }

    if let Some(rows) = table {
        for row in rows {
            let Some(id) = field_u64(row, &["id"]) else { continue };
            let name = row.get("name").and_then(Json::as_str).unwrap_or("");
            let raw = field_u64(row, &["raw", "value"]);
            let raw_text = row.pointer("/raw/string").and_then(Json::as_str).map(str::trim).unwrap_or("");
            let normalized = field_u64(row, &["value"]);
            let mut value = match (id, raw) {
                (190 | 194, Some(r)) => {
                    let celsius = (r & 0xFF) as i64;
                    if s.temperature.is_none() {
                        s.temperature = Some(celsius);
                    }
                    format!("{celsius} °C")
                }
                (9, Some(r)) => {
                    // Algunos discos guardan también minutos en los bits altos.
                    let hours = s.power_on_hours.unwrap_or(r & 0xFFFF_FFFF);
                    s.power_on_hours = Some(hours);
                    hours_text(hours)
                }
                (241 | 246, Some(r)) => {
                    let bytes = ata_data_bytes(name, r, block);
                    s.written_bytes = Some(s.written_bytes.map_or(bytes, |b| b.max(bytes)));
                    crate::fmt_size(bytes)
                }
                (242, Some(r)) => {
                    let bytes = ata_data_bytes(name, r, block);
                    s.read_bytes = Some(bytes);
                    crate::fmt_size(bytes)
                }
                (169 | 177 | 202 | 231 | 233, _) if normalized.is_some_and(|v| (1..=100).contains(&v)) => {
                    let left = normalized.unwrap_or(100);
                    if s.wear_percent.is_none() {
                        s.wear_percent = Some(100 - left);
                    }
                    format!("{left} %")
                }
                (_, Some(r)) if raw_text.is_empty() || raw_text.chars().all(|c| c.is_ascii_digit()) => thousands(r),
                _ => raw_text.to_string(),
            };
            match id {
                5 => s.reallocated = raw,
                12 if s.power_cycles.is_none() => s.power_cycles = raw,
                197 => s.pending = raw,
                _ => {}
            }
            match row.get("when_failed").and_then(Json::as_str) {
                Some("now") => value = tr!("{value} — por debajo del umbral de fallo", value = value),
                Some("past") => value = tr!("{value} — estuvo por debajo del umbral de fallo", value = value),
                _ => {}
            }
            s.attributes.push((ata_attribute_name(id, name), value));
        }
    }

    if nvme.is_none() && table.is_none() {
        // Discos SAS/SCSI: dan pocos datos, pero útiles.
        s.reallocated = field_u64(&root, &["scsi_grown_defect_list"]);
        let mut add = |name: &str, value: Option<String>| {
            if let Some(v) = value {
                s.attributes.push((name.to_string(), v));
            }
        };
        add(t("Temperatura"), s.temperature.map(|c| format!("{c} °C")));
        add(t("Tiempo encendido"), s.power_on_hours.map(hours_text));
        add(t("Ciclos de encendido"), s.power_cycles.map(thousands));
        add(t("Sectores defectuosos reasignados"), s.reallocated.map(thousands));
    }

    let mut concerns: Vec<String> = Vec::new();
    if let Some(n) = s.reallocated.filter(|n| *n > 0) {
        concerns.push(trn!(n, "{count} sector reasignado", "{count} sectores reasignados", count = thousands(n)));
    }
    if let Some(n) = s.pending.filter(|n| *n > 0) {
        concerns.push(trn!(n, "{count} sector pendiente de reasignar", "{count} sectores pendientes de reasignar", count = thousands(n)));
    }
    if media_errors > 0 {
        concerns.push(trn!(media_errors, "{count} error de integridad de datos", "{count} errores de integridad de datos", count = thousands(media_errors)));
    }
    if let Some(p) = s.wear_percent.filter(|p| *p >= 90) {
        concerns.push(tr!("desgaste del {percent} %", percent = p));
    }
    if let Some(hot) = s.temperature.filter(|v| *v >= 70) {
        concerns.push(tr!("temperatura alta ({degrees} °C)", degrees = hot));
    }
    s.message = match (s.healthy, concerns.is_empty()) {
        (Some(false), true) => tr!("El disco avisa de un fallo. Haz una copia de seguridad de tus datos cuanto antes y sustitúyelo."),
        (Some(false), false) => tr!("El disco avisa de un fallo ({concerns}). Haz una copia de seguridad de tus datos cuanto antes y sustitúyelo.", concerns = concerns.join(", ")),
        (Some(true), true) => tr!("El disco funciona correctamente."),
        (None, true) => tr!("El disco no indica su estado general, pero no se aprecian problemas."),
        (_, false) => tr!("El disco funciona, pero conviene vigilarlo: {concerns}. Mantén una copia de seguridad al día.", concerns = concerns.join(", ")),
    };
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Holder, Partition, Table, Volume};
    use crate::runner::{open_with, OpenMode};
    use std::sync::atomic::AtomicUsize;

    // ── utilidades de prueba ──

    /// Origen en memoria: los datos reales van en `data`; hasta `size` se leen ceros.
    /// Las lecturas que tocan un sector de `bad` fallan como un disco dañado.
    struct Mem {
        data: Vec<u8>,
        size: u64,
        bad: Vec<u64>,
        gone: bool,
    }

    impl Mem {
        fn new(data: Vec<u8>) -> Mem {
            let size = data.len() as u64;
            Mem { data, size, bad: Vec::new(), gone: false }
        }
    }

    impl Source for Mem {
        fn read(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
            if self.gone {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            if off >= self.size {
                return Ok(0);
            }
            let n = (buf.len() as u64).min(self.size - off) as usize;
            if self.bad.iter().any(|&s| s * 512 < off + n as u64 && (s + 1) * 512 > off) {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            let have = (self.data.len() as u64).saturating_sub(off).min(n as u64) as usize;
            if have > 0 {
                buf[..have].copy_from_slice(&self.data[off as usize..off as usize + have]);
            }
            buf[have..n].fill(0);
            Ok(n)
        }
    }

    fn noise(seed: u64, n: usize) -> Vec<u8> {
        let mut rng = Rng(seed | 1);
        (0..n).map(|_| (rng.next() >> 24) as u8).collect()
    }

    fn work_dir(name: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("disknova-tools-{}-{}-{name}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn no_stop() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    // ── generadores de archivos mínimos pero válidos ──

    fn jpeg(thumbnail: bool, two_scans: bool, body: usize) -> Vec<u8> {
        let scan = |seed: u64, n: usize| {
            let mut out = Vec::new();
            for (i, b) in noise(seed, n).into_iter().enumerate() {
                out.push(b);
                if b == 0xFF {
                    out.push(0);
                }
                if i == n / 2 {
                    out.extend_from_slice(&[0xFF, 0xD0]);
                }
            }
            out
        };
        let mut v = vec![0xFF, 0xD8];
        v.extend_from_slice(b"\xFF\xE0\x00\x10JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        if thumbnail {
            // Bloque Exif con una miniatura completa dentro (con su propio fin FF D9).
            let mut exif = b"Exif\0\0".to_vec();
            exif.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xDB, 0, 4, 1, 2, 0xFF, 0xDA, 0, 2, 9, 9, 0xFF, 0xD9]);
            exif.extend_from_slice(&noise(3, 40));
            v.extend_from_slice(&[0xFF, 0xE1]);
            v.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
            v.extend_from_slice(&exif);
        }
        v.extend_from_slice(&[0xFF, 0xDB, 0, 67, 0]);
        v.extend_from_slice(&[16u8; 64]);
        v.extend_from_slice(&[0xFF, 0xC0, 0, 11, 8, 0, 16, 0, 16, 1, 1, 0x11, 0]);
        v.extend_from_slice(&[0xFF, 0xC4, 0, 20, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5]);
        v.extend_from_slice(&[0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 63, 0]);
        v.extend_from_slice(&scan(11, body));
        if two_scans {
            v.extend_from_slice(&[0xFF, 0xC4, 0, 20, 0x10, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7]);
            v.extend_from_slice(&[0xFF, 0xDA, 0, 8, 1, 1, 0, 1, 63, 0]);
            v.extend_from_slice(&scan(12, body / 2 + 1));
        }
        v.extend_from_slice(&[0xFF, 0xD9]);
        v
    }

    fn png(body: usize) -> Vec<u8> {
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut c = (data.len() as u32).to_be_bytes().to_vec();
            c.extend_from_slice(kind);
            c.extend_from_slice(data);
            let crc = crc32(&c[4..]);
            c.extend_from_slice(&crc.to_be_bytes());
            c
        }
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        v.extend(chunk(b"IHDR", &[0, 0, 0, 16, 0, 0, 0, 16, 8, 6, 0, 0, 0]));
        v.extend(chunk(b"tEXt", b"Comment\0con IEND dentro"));
        v.extend(chunk(b"IDAT", &noise(21, body)));
        v.extend(chunk(b"IEND", &[]));
        v
    }

    fn gif() -> Vec<u8> {
        let mut v = b"GIF89a".to_vec();
        v.extend_from_slice(&[2, 0, 2, 0, 0x80, 0, 0]);
        v.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        v.extend_from_slice(&[0x21, 0xF9, 4, 0, 0, 0, 0, 0]);
        v.extend_from_slice(&[0x2C, 0, 0, 0, 0, 2, 0, 2, 0, 0]);
        // Datos con «00 3B» dentro, que no es el final.
        v.extend_from_slice(&[2, 4, 0x00, 0x3B, 0x4C, 0x01, 0]);
        v.push(0x3B);
        v
    }

    fn bmp() -> Vec<u8> {
        let pixels = 32 * 10;
        let mut v = b"BM".to_vec();
        v.extend_from_slice(&(54u32 + pixels).to_le_bytes());
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&54u32.to_le_bytes());
        v.extend_from_slice(&40u32.to_le_bytes());
        v.extend_from_slice(&10i32.to_le_bytes());
        v.extend_from_slice(&10i32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&24u16.to_le_bytes());
        v.extend_from_slice(&[0; 24]);
        v.extend_from_slice(&noise(31, pixels as usize));
        v
    }

    fn riff(form: &[u8; 4], first: &[u8; 4], payload: usize) -> Vec<u8> {
        let mut body = form.to_vec();
        body.extend_from_slice(first);
        body.extend_from_slice(&(payload as u32).to_le_bytes());
        body.extend_from_slice(&noise(41, payload));
        let mut v = b"RIFF".to_vec();
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend(body);
        v
    }

    fn pdf(revisions: usize) -> Vec<u8> {
        let mut v = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n1 0 obj\n<< /Type /Catalog >>\nendobj\n2 0 obj\n<< /Length 300 >>\nstream\n".to_vec();
        v.extend_from_slice(&noise(51, 300));
        v.extend_from_slice(b"\nendstream\nendobj\nxref\n0 3\ntrailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n420\n%%EOF\n");
        for i in 0..revisions {
            v.extend_from_slice(format!("{} 0 obj\n<< /Note (revision) >>\nendobj\nxref\n0 1\ntrailer\n<< /Prev 420 >>\nstartxref\n{}\n%%EOF\r\n", i + 3, 900 + i).as_bytes());
        }
        v
    }

    fn pdf_linearized() -> Vec<u8> {
        let build = |len: usize| {
            let mut v = format!("%PDF-1.5\n%\u{e9}\u{e9}\n1 0 obj\n<< /Linearized 1 /L {len:08} /H [ 700 150 ] /O 4 /E 1000 /N 1 /T 3000 >>\nendobj\n").into_bytes();
            v.extend_from_slice(b"xref\n1 2\ntrailer\n<< /Size 9 >>\nstartxref\n0\n%%EOF\n");
            // Tras el primer «%%EOF» sigue contenido binario, no otra revisión.
            v.extend_from_slice(&[0x80, 0x81, 0x82]);
            v.extend_from_slice(&noise(61, 2500));
            v.extend_from_slice(b"\nxref\n0 1\ntrailer\n<< /Size 9 >>\nstartxref\n2600\n%%EOF\n");
            v
        };
        let len = build(0).len();
        build(len)
    }

    fn zip(entries: &[(&str, &[u8])], descriptor: bool, comment: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = v.len() as u32;
            let crc = crc32(data);
            let flags: u16 = if descriptor { 8 } else { 0 };
            let sizes = if descriptor { 0u32 } else { data.len() as u32 };
            v.extend_from_slice(&ZIP_LOCAL.to_le_bytes());
            v.extend_from_slice(&20u16.to_le_bytes());
            v.extend_from_slice(&flags.to_le_bytes());
            v.extend_from_slice(&[0; 6]);
            v.extend_from_slice(&(if descriptor { 0 } else { crc }).to_le_bytes());
            v.extend_from_slice(&sizes.to_le_bytes());
            v.extend_from_slice(&sizes.to_le_bytes());
            v.extend_from_slice(&(name.len() as u16).to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
            v.extend_from_slice(name.as_bytes());
            v.extend_from_slice(data);
            if descriptor {
                v.extend_from_slice(&ZIP_DESCRIPTOR.to_le_bytes());
                v.extend_from_slice(&crc.to_le_bytes());
                v.extend_from_slice(&(data.len() as u32).to_le_bytes());
                v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            }
            central.extend_from_slice(&ZIP_CENTRAL.to_le_bytes());
            central.extend_from_slice(&[20, 0, 20, 0]);
            central.extend_from_slice(&flags.to_le_bytes());
            central.extend_from_slice(&[0; 6]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0; 12]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = v.len() as u32;
        v.extend_from_slice(&central);
        v.extend_from_slice(&ZIP_END.to_le_bytes());
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        v.extend_from_slice(&(central.len() as u32).to_le_bytes());
        v.extend_from_slice(&cd_offset.to_le_bytes());
        v.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        v.extend_from_slice(comment);
        v
    }

    fn seven_zip(payload: usize) -> Vec<u8> {
        seven_zip_with_tail(payload, 20)
    }

    /// 7z con `payload` bytes de datos y una cabecera final de `last` bytes; delante va
    /// la cabecera inicial, que dice dónde está la final y cuál es su CRC.
    fn seven_zip_with_tail(payload: usize, last: usize) -> Vec<u8> {
        let body = noise(71, payload + last);
        let mut tail = (payload as u64).to_le_bytes().to_vec();
        tail.extend_from_slice(&(last as u64).to_le_bytes());
        tail.extend_from_slice(&crc32(&body[payload..]).to_le_bytes());
        let mut v = b"7z\xBC\xAF\x27\x1C\0\x04".to_vec();
        v.extend_from_slice(&crc32(&tail).to_le_bytes());
        v.extend(tail);
        v.extend(body);
        v
    }

    fn rar4(with_end: bool) -> Vec<u8> {
        let mut v = b"Rar!\x1a\x07\0".to_vec();
        v.extend_from_slice(&[0x11, 0x22, 0x73, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0]);
        let data = noise(81, 700);
        let name = b"foto.raw";
        v.extend_from_slice(&[0x33, 0x44, 0x74, 0x00, 0x80]);
        v.extend_from_slice(&(32 + name.len() as u16).to_le_bytes());
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(&[0; 11]);
        v.extend_from_slice(&(name.len() as u16).to_le_bytes());
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(name);
        v.extend(data);
        if with_end {
            v.extend_from_slice(&[0xC4, 0x3D, 0x7B, 0x00, 0x40, 7, 0]);
        }
        v
    }

    fn rar5() -> Vec<u8> {
        fn block(content: &[u8]) -> Vec<u8> {
            let mut sized = vec![content.len() as u8];
            sized.extend_from_slice(content);
            let mut b = crc32(&sized).to_le_bytes().to_vec();
            b.extend(sized);
            b
        }
        let mut v = b"Rar!\x1a\x07\x01\0".to_vec();
        v.extend(block(&[1, 0, 0]));
        // Cabecera de archivo con 300 bytes de datos (300 = AC 02 como entero variable).
        v.extend(block(&[2, 2, 0xAC, 0x02, 0, 0, 0, 0, 0, 0, 4, b'a', b'.', b'b']));
        v.extend_from_slice(&noise(91, 300));
        v.extend(block(&[5, 0, 0]));
        v
    }

    fn mp4(brand: &[u8; 4], big_mdat: bool) -> Vec<u8> {
        let boxed = |name: &[u8; 4], len: usize| {
            let mut b = ((len + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(name);
            b.extend_from_slice(&noise(101, len));
            b
        };
        let mut v = 24u32.to_be_bytes().to_vec();
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(brand);
        v.extend_from_slice(&[0, 0, 2, 0]);
        v.extend_from_slice(b"isommp41");
        v.extend(boxed(b"free", 8));
        if big_mdat {
            v.extend_from_slice(&1u32.to_be_bytes());
            v.extend_from_slice(b"mdat");
            v.extend_from_slice(&(16u64 + 900).to_be_bytes());
            v.extend_from_slice(&noise(102, 900));
        } else {
            v.extend(boxed(b"mdat", 900));
        }
        v.extend(boxed(b"moov", 120));
        v
    }

    fn mp3(frames: usize) -> Vec<u8> {
        let mut v = b"ID3\x03\0\0\0\0\x02\x01".to_vec();
        v.extend_from_slice(&[0u8; 257]);
        for i in 0..frames {
            // MPEG-1 capa III, 128 kbit/s, 44,1 kHz: 417 bytes por trama.
            v.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            v.extend_from_slice(&noise(110 + i as u64, 413));
        }
        v.extend_from_slice(b"TAG");
        v.extend_from_slice(&[b' '; 125]);
        v
    }

    fn sqlite(pages: u32) -> Vec<u8> {
        let mut v = noise(121, pages as usize * 4096);
        v[..16].copy_from_slice(b"SQLite format 3\0");
        v[16..18].copy_from_slice(&4096u16.to_be_bytes());
        v[18..24].copy_from_slice(&[1, 1, 0, 64, 32, 32]);
        v[24..28].copy_from_slice(&7u32.to_be_bytes());
        v[28..32].copy_from_slice(&pages.to_be_bytes());
        v[92..96].copy_from_slice(&7u32.to_be_bytes());
        v[100] = 13;
        v
    }

    /// Imagen de disco sintética: ruido de fondo con archivos colocados en sectores.
    struct Image {
        data: Vec<u8>,
        expect: Vec<(u64, u64, &'static str)>,
        next: usize,
    }

    impl Image {
        fn new(size: usize) -> Image {
            Image { data: noise(999, size), expect: Vec::new(), next: 8 }
        }
        /// Coloca un archivo en el siguiente sector libre, dejando ruido entre medias.
        fn put(&mut self, bytes: &[u8], kind: &'static str) -> u64 {
            let off = self.next * 512;
            self.data[off..off + bytes.len()].copy_from_slice(bytes);
            self.expect.push((off as u64, bytes.len() as u64, kind));
            self.next += bytes.len().div_ceil(512) + 3;
            off as u64
        }
        /// Coloca datos que NO deben reconocerse como archivo.
        fn decoy(&mut self, bytes: &[u8]) {
            let off = self.next * 512;
            self.data[off..off + bytes.len()].copy_from_slice(bytes);
            self.next += bytes.len().div_ceil(512) + 2;
        }
    }

    fn scan_mem(src: Mem, kinds: &[&str]) -> CarveState {
        let st = Mutex::new(CarveState::default());
        let size = src.size;
        carve_run(src, size, kinds, &st, &no_stop()).unwrap();
        let s = lock(&st).clone();
        s
    }

    fn found(s: &CarveState) -> Vec<(u64, u64, &'static str)> {
        s.found.iter().map(|f| (f.offset, f.size, f.kind)).collect()
    }

    fn full_image() -> Image {
        let mut img = Image::new(3 * 1024 * 1024);
        img.put(&jpeg(true, false, 9000), "jpg");
        img.put(&png(5000), "png");
        img.decoy(b"\xFF\xD8\xFF\xE0\x00\x10JFIF\0 pero el resto no es una foto");
        img.put(&pdf(0), "pdf");
        img.put(&zip(&[("uno.txt", b"hola"), ("dos/tres.bin", &noise(1, 3000))], false, b""), "zip");
        img.put(&gif(), "gif");
        img.decoy(b"BM\x10\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0 nada");
        img.put(&bmp(), "bmp");
        img.put(&riff(b"WEBP", b"VP8 ", 1234), "webp");
        img.put(&riff(b"WAVE", b"fmt ", 4000), "wav");
        img.put(&riff(b"AVI ", b"LIST", 2000), "avi");
        img.decoy(b"PK\x03\x04\x14\0\0\0\0\0 entrada suelta sin directorio");
        img.put(&seven_zip(1500), "7z");
        img.put(&rar4(true), "rar");
        img.put(&rar5(), "rar");
        img.decoy(b"%PDF-1.7\n1 0 obj\n<< un documento que nunca termina >>\n");
        img.put(&mp4(b"isom", false), "mp4");
        img.put(&mp4(b"qt  ", true), "mov");
        img.put(&mp3(12), "mp3");
        img.put(&sqlite(3), "sqlite");
        img.put(&jpeg(false, true, 70_000), "jpg");
        img.put(&pdf(2), "pdf");
        img.put(&pdf_linearized(), "pdf");
        img.put(&zip(&[("[Content_Types].xml", b"<Types/>"), ("word/document.xml", b"<w/>")], true, b"comentario final"), "docx");
        img.put(&zip(&[("mimetype", b"application/vnd.oasis.opendocument.text"), ("content.xml", b"<x/>")], false, b""), "odt");
        assert!(img.next * 512 < img.data.len(), "la imagen de prueba se queda pequeña");
        img
    }

    // ── utilidades comunes ──

    #[test]
    fn aligned_buffers_are_aligned() {
        for len in [1, 512, 4096, 100_000] {
            let b = Aligned::new(len);
            assert_eq!(b.len(), len);
            assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        }
    }

    #[test]
    fn tolerant_read_zero_fills_only_the_bad_blocks() {
        let mut src = Mem::new(vec![7u8; 256 * 1024]);
        src.bad = vec![40, 300];
        let mut out = vec![1u8; 256 * 1024];
        let mut health = Health::default();
        assert_eq!(read_tolerant(&mut src, 0, &mut out, &mut health).unwrap(), out.len());
        assert_eq!(health.errors, 2);
        for (i, b) in out.iter().enumerate() {
            let block = i / 4096;
            let expected = if block == 40 * 512 / 4096 || block == 300 * 512 / 4096 { 0 } else { 7 };
            assert_eq!(*b, expected, "byte {i}");
        }
        // Final del dispositivo: lectura corta, sin error.
        let mut health = Health::default();
        assert_eq!(read_tolerant(&mut src, 252 * 1024, &mut out[..8192], &mut health).unwrap(), 4096);
        assert_eq!(health.errors, 0);
        // Dispositivo desconectado: error claro.
        src.gone = true;
        assert!(read_tolerant(&mut src, 0, &mut out, &mut health).unwrap_err().contains("desconectado"));
    }

    #[test]
    fn a_crashed_task_still_finishes_with_an_error() {
        let st = Arc::new(Mutex::new(SpeedState::default()));
        spawn_task(st.clone(), |_| -> Result<(), String> { panic!("fallo de prueba") }).join().unwrap();
        let s = lock(&st);
        assert!(s.done);
        assert!(s.error.as_deref().unwrap().contains("error interno"));
    }

    // ── velocidad ──

    #[test]
    fn speed_test_measures_reads() {
        let dir = work_dir("velocidad");
        let path = dir.join("disco.img");
        std::fs::write(&path, noise(5, 3 * 1024 * 1024 + 700)).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        let st = Mutex::new(SpeedState::default());
        let dev = File::open(&path).unwrap();
        speed_run(&dev, size, &st, &AtomicBool::new(false), Duration::from_millis(120), Duration::from_millis(120)).unwrap();
        let s = lock(&st).clone();
        assert!(s.seq_mbs.unwrap() > 0.0 && s.rnd_iops.unwrap() > 0.0 && s.rnd_mbs.unwrap() > 0.0);
        assert_eq!(s.progress, 1.0);
        assert_eq!(s.phase, "Prueba completada");

        // Detenida antes de empezar: sin resultados y sin error.
        speed_run(&dev, size, &st, &AtomicBool::new(true), Duration::from_secs(9), Duration::from_secs(9)).unwrap();
        let s = lock(&st).clone();
        assert!(s.seq_mbs.is_none() && s.rnd_iops.is_none());
        assert_eq!(s.phase, "Prueba detenida");

        // Demasiado pequeño.
        assert!(speed_run(&dev, 100, &st, &AtomicBool::new(false), Duration::from_millis(10), Duration::from_millis(10)).unwrap_err().contains("pequeño"));

        // El hilo público termina y marca `done`.
        let shared = Arc::new(Mutex::new(SpeedState::default()));
        let stop = Arc::new(AtomicBool::new(true));
        speed_test(File::open(&path).unwrap(), size, shared.clone(), stop).join().unwrap();
        assert!(lock(&shared).done && lock(&shared).error.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ── superficie ──

    #[test]
    fn levels_by_time() {
        assert_eq!(LEVELS[level_of(0, false) as usize].0, "Excelente");
        assert_eq!(LEVELS[level_of(5, false) as usize].0, "Bueno");
        assert_eq!(LEVELS[level_of(49, false) as usize].0, "Normal");
        assert_eq!(LEVELS[level_of(149, false) as usize].0, "Lento");
        assert_eq!(LEVELS[level_of(150, false) as usize].0, "Muy lento");
        assert_eq!(LEVELS[level_of(u32::MAX, false) as usize].0, "Muy lento");
        assert_eq!(LEVELS[level_of(1, true) as usize].0, "Ilegible");
    }

    #[test]
    fn surface_finds_exact_bad_sectors_and_reads_the_tail() {
        // Tres bloques completos y un resto de 1000 bytes.
        let size = 3 * SURFACE_BLOCK + 1000;
        let mut src = Mem::new(vec![0u8; size]);
        src.bad = vec![700, 701, 1500, (size as u64 - 1) / 512];
        let st = Mutex::new(SurfaceState::default());
        surface_run(src, size as u64, 512, &st, &AtomicBool::new(false)).unwrap();
        let s = lock(&st).clone();
        assert_eq!(s.bad, vec![700, 701, 1500, (size as u64 - 1) / 512]);
        assert_eq!(s.bad_total, 4);
        assert_eq!(s.scanned, size as u64);
        assert_eq!(s.total, size as u64);
        assert_eq!(s.blocks.len(), 4);
        assert!(s.blocks[0] < UNREADABLE);
        assert_eq!(&s.blocks[1..], &[UNREADABLE, UNREADABLE, UNREADABLE]);
    }

    #[test]
    fn surface_map_and_bad_list_are_bounded() {
        // 2 GiB virtuales: 8192 bloques en 4096 celdas.
        let size = 2 * crate::GIB;
        let mut src = Mem::new(Vec::new());
        src.size = size;
        // Una zona entera dañada: más sectores de los que caben en la lista.
        src.bad = (1_000_000..1_012_000).collect();
        let st = Mutex::new(SurfaceState::default());
        surface_run(src, size, 512, &st, &AtomicBool::new(false)).unwrap();
        let s = lock(&st).clone();
        assert_eq!(s.blocks.len(), MAP_CELLS);
        assert!(s.blocks.iter().all(|&b| b != UNSCANNED));
        assert_eq!(s.bad.len(), MAX_BAD);
        assert_eq!(s.bad_total, 12_000);
        assert_eq!(s.bad[0], 1_000_000);
        // Bloques 1953 a 1976, dos por celda: celdas 976 a 988.
        let unreadable: Vec<usize> = (0..MAP_CELLS).filter(|&i| s.blocks[i] == UNREADABLE).collect();
        assert_eq!(unreadable, (976..=988).collect::<Vec<_>>());
        assert_eq!(s.scanned, size);
    }

    #[test]
    fn surface_stops_and_reports_errors() {
        let st = Mutex::new(SurfaceState::default());
        surface_run(Mem::new(vec![0u8; SURFACE_BLOCK * 2]), 2 * SURFACE_BLOCK as u64, 512, &st, &AtomicBool::new(true)).unwrap();
        assert_eq!(lock(&st).scanned, 0);
        assert_eq!(lock(&st).blocks, vec![UNSCANNED; 2]);

        let mut gone = Mem::new(vec![0u8; SURFACE_BLOCK]);
        gone.gone = true;
        assert!(surface_run(gone, SURFACE_BLOCK as u64, 512, &st, &AtomicBool::new(false)).unwrap_err().contains("desconectado"));
        // Más pequeño de lo declarado.
        assert!(surface_run(Mem::new(vec![0u8; SURFACE_BLOCK]), 3 * SURFACE_BLOCK as u64, 512, &st, &AtomicBool::new(false)).unwrap_err().contains("más pequeño"));
        assert!(surface_run(Mem::new(Vec::new()), 0, 512, &st, &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn surface_scan_on_a_real_file() {
        let dir = work_dir("superficie");
        let path = dir.join("disco.img");
        std::fs::write(&path, noise(6, 1024 * 1024 + 100)).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        let st = Arc::new(Mutex::new(SurfaceState::default()));
        surface_scan(open_with(path.to_str().unwrap(), OpenMode::READ_DIRECT).unwrap(), size, 512, st.clone(), no_stop()).join().unwrap();
        let s = lock(&st).clone();
        assert!(s.done, "{:?}", s.error);
        assert_eq!(s.error, None);
        assert_eq!(s.scanned, size);
        assert_eq!(s.blocks.len(), 5);
        assert!(s.bad.is_empty() && s.blocks.iter().all(|&b| b < UNREADABLE));
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ── lectura de sectores ──

    #[test]
    fn read_at_handles_offsets_and_the_end() {
        let dir = work_dir("sectores");
        let path = dir.join("disco.img");
        let data = noise(8, 20_000);
        std::fs::write(&path, &data).unwrap();
        for dev in [File::open(&path).unwrap(), open_with(path.to_str().unwrap(), OpenMode::READ_DIRECT).unwrap()] {
            assert_eq!(read_at(&dev, 0, 512).unwrap(), &data[..512]);
            assert_eq!(read_at(&dev, 5000, 100).unwrap(), &data[5000..5100]);
            assert_eq!(read_at(&dev, 4095, 9000).unwrap(), &data[4095..13095]);
            assert_eq!(read_at(&dev, 19_900, 512).unwrap(), &data[19_900..]);
            assert!(read_at(&dev, 20_000, 512).unwrap().is_empty());
            assert!(read_at(&dev, 1 << 40, 512).unwrap().is_empty());
            assert!(read_at(&dev, 100, 0).unwrap().is_empty());
        }
        // Un descriptor que no permite leer da un error legible.
        let write_only = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert!(read_at(&write_only, 0, 512).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ── recuperación ──

    #[test]
    fn carve_recovers_every_kind_with_exact_sizes() {
        let img = full_image();
        let s = scan_mem(Mem::new(img.data.clone()), &[]);
        assert_eq!(found(&s), img.expect);
        assert_eq!(s.scanned, img.data.len() as u64);
        assert_eq!(s.read_errors, 0);
        assert!(s.found.iter().all(|f| f.selected));
        assert!(s.status.starts_with("Búsqueda completada: se han encontrado 21 archivos."), "{}", s.status);
        // De los señuelos solo cuenta el que era un documento de verdad, sin terminar;
        // las firmas casuales no se mencionan.
        assert!(s.status.ends_with("archivos. Se ha ignorado 1 cabecera sin un archivo completo detrás (archivo incompleto o fragmentado)."), "{}", s.status);
    }

    #[test]
    fn carve_filters_by_kind() {
        let img = full_image();
        let s = scan_mem(Mem::new(img.data.clone()), &["png", "zip"]);
        let wanted: Vec<_> = img.expect.iter().copied().filter(|e| matches!(e.2, "png" | "zip" | "docx" | "odt")).collect();
        assert_eq!(found(&s), wanted);
        let s = scan_mem(Mem::new(img.data.clone()), &["wav"]);
        assert_eq!(found(&s).iter().map(|f| f.2).collect::<Vec<_>>(), ["wav"]);
        // Todos los identificadores de KINDS están reconocidos.
        for (id, name) in KINDS {
            assert!(!name.is_empty());
            let on = Enabled::new(&[id]);
            let flags = [on.jpg, on.png, on.gif, on.bmp, on.webp, on.pdf, on.zip, on.sevenz, on.rar, on.mp4, on.mp3, on.wav, on.avi, on.sqlite];
            assert_eq!(flags.iter().filter(|f| **f).count(), 1, "{id}");
        }
        for e in img.expect {
            assert_ne!(kind_name(e.2), "Archivo");
        }
    }

    #[test]
    fn carve_finds_nothing_in_noise() {
        let s = scan_mem(Mem::new(noise(4242, 2 * 1024 * 1024)), &[]);
        assert!(s.found.is_empty(), "{:?}", s.found);
        assert_eq!(s.status, "Búsqueda completada: no se ha encontrado ningún archivo.");
    }

    #[test]
    fn jpeg_end_is_not_the_thumbnail() {
        let file = jpeg(true, true, 30_000);
        // La miniatura termina mucho antes: el primer FF D9 no es el final.
        let first_eoi = find(&file, &[0xFF, 0xD9]).unwrap();
        assert!(first_eoi < 200);
        let mut data = file.clone();
        data.extend_from_slice(&noise(1, 3000));
        let mut c = Cursor::new(Mem::new(data), file.len() as u64 + 3000, no_stop());
        assert_eq!(measure_jpeg(&mut c, 0), Some(file.len() as u64));
        // Cortado antes del final: no se da por bueno.
        let cut = file[..file.len() - 500].to_vec();
        let n = cut.len() as u64;
        assert_eq!(measure_jpeg(&mut Cursor::new(Mem::new(cut), n, no_stop()), 0), None);
    }

    #[test]
    fn pdf_ends_at_the_last_eof() {
        for (file, label) in [(pdf(0), "simple"), (pdf(3), "con revisiones"), (pdf_linearized(), "linealizado")] {
            let mut data = file.clone();
            // Detrás hay ceros (hueco del clúster) y luego otro documento distinto.
            data.resize(file.len().div_ceil(512) * 512, 0);
            data.extend_from_slice(&pdf(1));
            let n = data.len() as u64;
            let mut c = Cursor::new(Mem::new(data), n, no_stop());
            assert_eq!(measure_pdf(&mut c, 0), Some(file.len() as u64), "{label}");
        }
        // El fin de línea tras «%%EOF» solo se cuenta si existe.
        let mut bare = pdf(0);
        bare.pop();
        let n = bare.len() as u64;
        assert_eq!(measure_pdf(&mut Cursor::new(Mem::new(bare), n, no_stop()), 0), Some(n));
        assert_eq!(pdf_linearized_length(b"<< /Linearized 1 /L 12345 /H [1 2] >>"), Some(12345));
        assert_eq!(pdf_linearized_length(b"<< /Linearized 1 /Length 9 >>"), None);
    }

    #[test]
    fn zip_variants() {
        let measure = |data: Vec<u8>, at: u64| {
            let n = data.len() as u64;
            measure_zip(&mut Cursor::new(Mem::new(data), n, no_stop()), at)
        };
        let inner = zip(&[("dentro.txt", b"contenido")], false, b"");
        for descriptor in [false, true] {
            // Un ZIP guardado dentro de otro no corta el exterior.
            let outer = zip(&[("a.txt", b"x"), ("interior.zip", &inner), ("vacio", b"")], descriptor, b"nota");
            let mut data = outer.clone();
            data.extend_from_slice(&noise(2, 2000));
            assert_eq!(measure(data, 0), Some((outer.len() as u64, "zip")), "descriptor: {descriptor}");
            // Truncado: no se recupera.
            assert_eq!(measure(outer[..outer.len() - 30].to_vec(), 0), None);
        }
        // Una entrada interior no se toma por el comienzo de otro ZIP.
        let two = zip(&[("uno", &[1u8; 479]), ("dos", &[2u8; 100])], false, b"");
        assert_eq!(&two[512..516], b"PK\x03\x04");
        assert_eq!(measure(two.clone(), 512), None);
        assert_eq!(measure(two.clone(), 0), Some((two.len() as u64, "zip")));
        let s = scan_mem(Mem::new(two.clone()), &[]);
        assert_eq!(found(&s), vec![(0, two.len() as u64, "zip")]);
        // Tipos de documento.
        let kind = |entries: &[(&str, &[u8])]| measure(zip(entries, false, b""), 0).unwrap().1;
        assert_eq!(kind(&[("[Content_Types].xml", b"x"), ("xl/workbook.xml", b"x")]), "xlsx");
        assert_eq!(kind(&[("[Content_Types].xml", b"x"), ("ppt/slides/slide1.xml", b"x")]), "pptx");
        assert_eq!(kind(&[("mimetype", b"application/vnd.oasis.opendocument.spreadsheet"), ("c", b"x")]), "ods");
        assert_eq!(kind(&[("mimetype", b"application/epub+zip"), ("c", b"x")]), "epub");
        assert_eq!(kind(&[("META-INF/MANIFEST.MF", b"x"), ("A.class", b"x")]), "jar");
        assert_eq!(zip64_packed(&[1, 0, 16, 0, 9, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1, 0, 0, 0], true), Some(5 + (1 << 32)));
    }

    #[test]
    fn other_formats_reject_damage() {
        fn cur(data: Vec<u8>) -> Cursor<'static, Mem> {
            let n = data.len() as u64;
            Cursor::new(Mem::new(data), n, Arc::new(AtomicBool::new(false)))
        }
        // PNG con la cabecera alterada (CRC incorrecto).
        let mut bad = png(100);
        bad[19] ^= 1;
        assert_eq!(measure_png(&mut cur(bad), 0), None);
        assert_eq!(measure_png(&mut cur(png(100)[..120].to_vec()), 0), None);
        // 7z con la cabecera inicial alterada, con la final alterada y truncado.
        let whole = seven_zip(100);
        assert_eq!(measure_7z(&mut cur(whole.clone()), 0), Some(whole.len() as u64));
        for at in [13, whole.len() - 1] {
            let mut bad = whole.clone();
            bad[at] ^= 1;
            assert_eq!(measure_7z(&mut cur(bad), 0), None);
        }
        assert_eq!(measure_7z(&mut cur(whole[..whole.len() - 1].to_vec()), 0), None);
        // 7z con una cabecera final que no cabe en una sola lectura.
        let big = seven_zip_with_tail(1000, 3 * 1024 * 1024 + 77);
        let n = big.len() as u64;
        let mut padded = big;
        padded.extend_from_slice(&noise(2, 5000));
        assert_eq!(measure_7z(&mut cur(padded), 0), Some(n));
        // RAR sin bloque de fin: termina tras el último archivo.
        let old = rar4(false);
        let n = old.len() as u64;
        let mut padded = old;
        padded.extend_from_slice(&[0u8; 300]);
        assert_eq!(measure_rar(&mut cur(padded), 0), Some(n));
        let mut bad = rar5();
        bad[13] ^= 1;
        assert_eq!(measure_rar(&mut cur(bad), 0), None);
        // MP4 cortado en mitad de los datos, o sin índice.
        let whole = mp4(b"isom", false);
        assert_eq!(measure_mp4(&mut cur(whole[..500].to_vec()), 0), None);
        assert_eq!(measure_mp4(&mut cur(whole[..whole.len() - 128].to_vec()), 0), None);
        assert_eq!(measure_mp4(&mut cur(mp4(b"heic", true)), 0).map(|r| r.1), Some("heic"));
        // MP3 con muy pocas tramas.
        assert_eq!(measure_mp3(&mut cur(mp3(3)), 0), None);
        // SQLite que dice tener más páginas de las que caben, o cuya primera página no
        // empieza como debe.
        assert_eq!(measure_sqlite(&mut cur(sqlite(3)), 0), Some(3 * 4096));
        assert_eq!(measure_sqlite(&mut cur(sqlite(3)[..8192].to_vec()), 0), None);
        let mut bad = sqlite(3);
        bad[100] = 0;
        assert_eq!(measure_sqlite(&mut cur(bad), 0), None);
        // GIF sin final y BMP con tamaño incoherente.
        let g = gif();
        assert_eq!(measure_gif(&mut cur(g[..g.len() - 1].to_vec()), 0), None);
        let mut b = bmp();
        b[3] = 0x10;
        b.resize(70_000, 0);
        assert_eq!(measure_bmp(&mut cur(b), 0), None);
        // AVI grande en varios trozos.
        let mut avi = riff(b"AVI ", b"LIST", 500);
        avi.extend(riff(b"AVIX", b"LIST", 300));
        let n = avi.len() as u64;
        avi.extend_from_slice(&noise(1, 100));
        assert_eq!(measure_riff(&mut cur(avi), 0, &Enabled::new(&[])), Some((n, "avi")));
        // Audio con varios trozos, uno de longitud impar (lleva un byte de relleno).
        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        wav.extend_from_slice(&[1; 16]);
        wav.extend_from_slice(b"LIST\x05\0\0\0INFOx\0data\x64\0\0\0");
        wav.extend_from_slice(&noise(3, 100));
        let n = wav.len();
        wav[4..8].copy_from_slice(&(n as u32 - 8).to_le_bytes());
        let mut padded = wav.clone();
        padded.extend_from_slice(&noise(4, 300));
        assert_eq!(measure_riff(&mut cur(padded.clone()), 0, &Enabled::new(&[])), Some((n as u64, "wav")));
        // El mismo audio con un trozo que no encaja con el tamaño declarado.
        padded[40] ^= 0x10;
        assert_eq!(measure_riff(&mut cur(padded), 0, &Enabled::new(&[])), None);
        // CRC-32 de referencia.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn carve_survives_read_errors() {
        let img = full_image();
        let mut src = Mem::new(img.data.clone());
        // Un sector dañado en el ruido del principio y otro al final.
        let last = img.data.len() as u64 / 512 - 1;
        src.bad = vec![2, last];
        let s = scan_mem(src, &[]);
        assert_eq!(found(&s), img.expect);
        assert_eq!(s.read_errors, 2);
        assert!(s.status.contains("No se han podido leer 2 bloques"), "{}", s.status);

        // Si el disco desaparece, la búsqueda termina con un error claro.
        let mut gone = Mem::new(img.data);
        gone.gone = true;
        let st = Mutex::new(CarveState::default());
        let size = gone.size;
        assert!(carve_run(gone, size, &[], &st, &no_stop()).unwrap_err().contains("desconectado"));
    }

    #[test]
    fn carve_keeps_results_when_stopped() {
        /// Origen que pide parar al llegar a cierta posición.
        struct Stopper {
            inner: Mem,
            at: u64,
            stop: Arc<AtomicBool>,
        }
        impl Source for Stopper {
            fn read(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
                if off >= self.at {
                    self.stop.store(true, Ordering::Relaxed);
                }
                self.inner.read(off, buf)
            }
        }
        let img = full_image();
        let mut data = img.data.clone();
        data.resize(16 * 1024 * 1024, 0);
        let size = data.len() as u64;
        let stop = no_stop();
        let st = Mutex::new(CarveState::default());
        carve_run(Stopper { inner: Mem::new(data), at: 8 * 1024 * 1024, stop: stop.clone() }, size, &[], &st, &stop).unwrap();
        let s = lock(&st).clone();
        assert_eq!(found(&s), img.expect);
        assert_eq!(s.scanned, 12 * 1024 * 1024);
        assert!(s.status.starts_with("Búsqueda detenida tras analizar"), "{}", s.status);

        // Detenida desde el principio.
        let st = Mutex::new(CarveState::default());
        carve_run(Mem::new(img.data), 100, &[], &st, &Arc::new(AtomicBool::new(true))).unwrap();
        assert!(lock(&st).found.is_empty());
        assert_eq!(lock(&st).scanned, 0);
    }

    #[test]
    fn carve_and_save_round_trip_on_a_real_file() {
        let dir = work_dir("recuperar");
        let img = full_image();
        let path = dir.join("disco.img");
        // Tamaño que no es múltiplo de 4096 ni de 512.
        let mut data = img.data.clone();
        data.truncate(data.len() - 1234);
        std::fs::write(&path, &data).unwrap();
        let size = data.len() as u64;

        let st = Arc::new(Mutex::new(CarveState::default()));
        carve_scan(open_with(path.to_str().unwrap(), OpenMode::READ_DIRECT).unwrap(), size, Vec::new(), st.clone(), no_stop()).join().unwrap();
        let mut s = lock(&st).clone();
        assert!(s.done && s.error.is_none(), "{:?}", s.error);
        assert_eq!(found(&s), img.expect);

        // Se guardan solo los marcados; uno imposible se notifica sin abortar.
        s.found[1].selected = false;
        s.found.push(Found { offset: size + 4096, size: 100, kind: "png", selected: true });
        let dest = dir.join("salida/nueva");
        let dev = File::open(&path).unwrap();
        let mut steps = Vec::new();
        let (saved, problems) = carve_save(&dev, &s.found, &dest, &mut |a, b| steps.push((a, b)), &AtomicBool::new(false)).unwrap();
        let wanted = img.expect.len() - 1;
        assert_eq!(saved, wanted);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("fuera del dispositivo"));
        assert_eq!(steps.first(), Some(&(0, wanted + 1)));
        assert_eq!(steps.last(), Some(&(wanted + 1, wanted + 1)));
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), wanted);
        for (i, (off, len, kind)) in img.expect.iter().enumerate() {
            let file = dest.join(format!("recuperado_{:05}.{kind}", i + 1));
            if i == 1 {
                assert!(!file.exists());
            } else {
                assert_eq!(std::fs::read(&file).unwrap(), &data[*off as usize..(*off + *len) as usize], "{file:?}");
            }
        }

        // Guardar otra vez en la misma carpeta no sobrescribe nada.
        let only_first = &s.found[..1];
        let before = std::fs::read(dest.join("recuperado_00001.jpg")).unwrap();
        std::fs::write(dest.join("recuperado_00001.jpg"), b"mio").unwrap();
        assert_eq!(carve_save(&dev, only_first, &dest, &mut |_, _| {}, &AtomicBool::new(false)).unwrap(), (1, Vec::new()));
        assert_eq!(std::fs::read(dest.join("recuperado_00001.jpg")).unwrap(), b"mio");
        assert_eq!(std::fs::read(dest.join("recuperado_00001_2.jpg")).unwrap(), before);

        // Cancelado: no deja archivos a medias.
        let other = dir.join("cancelado");
        assert_eq!(carve_save(&dev, &s.found, &other, &mut |_, _| {}, &AtomicBool::new(true)).unwrap(), (0, Vec::new()));
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);

        // Destino imposible: error legible.
        let blocked = dir.join("disco.img/sub");
        assert!(carve_save(&dev, only_first, &blocked, &mut |_, _| {}, &AtomicBool::new(false)).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saving_marks_files_with_unreadable_blocks() {
        let dir = work_dir("ilegibles");
        let mut src = Mem::new(vec![9u8; 64 * 1024]);
        src.bad = vec![20];
        let items = [Found { offset: 1000, size: 20_000, kind: "pdf", selected: true }];
        let (saved, problems) = save_items(&mut src, &items, &dir, &mut |_, _| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(saved, 1);
        assert!(problems[0].contains("1 bloque ilegible"), "{problems:?}");
        let out = std::fs::read(dir.join("recuperado_00001.pdf")).unwrap();
        assert_eq!(out.len(), 20_000);
        // El bloque de 4 KiB del sector 20 (bytes 8192..12288) sale a ceros.
        assert!(out[..8192 - 1000].iter().all(|&b| b == 9));
        assert!(out[8192 - 1000..12288 - 1000].iter().all(|&b| b == 0));
        assert!(out[12288 - 1000..].iter().all(|&b| b == 9));
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ── destino de la recuperación ──

    const MOUNTINFO: &str = "\
23 29 0:21 / /sys rw,nosuid shared:7 - sysfs sysfs rw
29 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
98 29 259:1 / /boot/efi rw,relatime shared:40 - vfat /dev/nvme0n1p1 rw,fmask=0077
310 29 8:17 / /media/ana/Mis\\040fotos rw,nosuid,nodev shared:200 - exfat /dev/sdb1 rw
311 29 0:55 /@home /home rw shared:201 - btrfs /dev/mapper/datos rw
312 310 8:33 / /media/ana/Mis\\040fotos/dentro rw - ext4 /dev/sdc1 rw
";

    #[test]
    fn mountinfo_is_parsed_and_matched() {
        let mounts = parse_mountinfo(MOUNTINFO);
        assert_eq!(mounts.len(), 6);
        assert_eq!(mounts[3], MountEntry { dev: "8:17".into(), point: "/media/ana/Mis fotos".into(), source: "/dev/sdb1".into() });
        let at = |p: &str| mount_for(&mounts, Path::new(p)).map(|m| m.point.as_str());
        assert_eq!(at("/media/ana/Mis fotos/2024/verano"), Some("/media/ana/Mis fotos"));
        assert_eq!(at("/media/ana/Mis fotos/dentro/x"), Some("/media/ana/Mis fotos/dentro"));
        assert_eq!(at("/media/ana/Mis fotosx"), Some("/"));
        assert_eq!(at("/home/ana"), Some("/home"));
        assert_eq!(at("/boot/efi"), Some("/boot/efi"));
        assert_eq!(dev_id(libc::makedev(259, 2)), "259:2");
        assert_eq!(dev_id(libc::makedev(8, 300)), "8:300");
    }

    #[test]
    fn recovery_destination_on_the_same_disk_is_rejected() {
        let mounts = parse_mountinfo(MOUNTINFO);
        let usb = Disk {
            name: "sdb".into(),
            model: "Memoria".into(),
            table: Table::Mbr,
            partitions: vec![Partition { name: "sdb1".into(), vol: Volume { mountpoints: vec!["/media/ana/Mis fotos".into()], ..Default::default() }, ..Default::default() }],
            ..Default::default()
        };
        let on = |disk: &Disk, p: &str| same_disk(disk, mount_for(&mounts, Path::new(p)), None);
        assert!(on(&usb, "/media/ana/Mis fotos/recuperados"));
        assert!(!on(&usb, "/home/ana/recuperados"));
        assert!(!on(&usb, "/media/ana/Mis fotos/dentro/recuperados"));
        // Volumen cifrado abierto sobre una partición del disco.
        let luks = Disk {
            name: "zz-no-existe".into(),
            partitions: vec![Partition { vol: Volume { holders: vec![Holder { mountpoints: vec!["/home".into()], ..Default::default() }], ..Default::default() }, ..Default::default() }],
            ..Default::default()
        };
        assert!(on(&luks, "/home/ana/recuperados"));
        // Disco sin tabla montado entero.
        let whole = Disk { name: "zz-no-existe".into(), vol: Volume { mountpoints: vec!["/".into()], ..Default::default() }, ..Default::default() };
        assert!(on(&whole, "/tmp/x"));
    }

    #[test]
    fn recovery_destination_against_the_real_system() {
        let dir = work_dir("destino");
        let dest = dir.join("aun/no/existe");
        // Un disco que no existe en este equipo nunca coincide.
        let other = Disk { name: "zz-no-existe".into(), ..Default::default() };
        assert_eq!(check_recover_dest(&other, &dest), Ok(()));
        assert_eq!(check_recover_dest(&other, Path::new("relativa/sin/crear")), Ok(()));
        // El disco donde está de verdad la carpeta se rechaza por su punto de montaje.
        let mounts = parse_mountinfo(&std::fs::read_to_string("/proc/self/mountinfo").unwrap());
        let real = std::fs::canonicalize(&dir).unwrap();
        let point = mount_for(&mounts, &real).unwrap().point.clone();
        let mut here = Disk { name: "zz-no-existe".into(), model: "Disco de pruebas".into(), vol: Volume { mountpoints: vec![point], ..Default::default() }, ..Default::default() };
        let msg = check_recover_dest(&here, &dest).unwrap_err();
        assert!(msg.contains("Disco de pruebas") && msg.contains("otro disco"), "{msg}");
        // Los discos de demostración no se comprueban.
        here.demo = true;
        assert_eq!(check_recover_dest(&here, &dest), Ok(()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ── SMART ──

    const SMART_HDD: &str = r#"{
      "json_format_version": [1, 0],
      "smartctl": {"version": [7, 4], "argv": ["smartctl", "-j", "-a", "/dev/sda"], "exit_status": 0},
      "device": {"name": "/dev/sda", "info_name": "/dev/sda [SAT]", "type": "sat", "protocol": "ATA"},
      "model_name": "DISCO EJEMPLO 2TB", "serial_number": "ABC123", "firmware_version": "1.0",
      "user_capacity": {"blocks": 3907029168, "bytes": 2000398934016},
      "logical_block_size": 512, "physical_block_size": 4096, "rotation_rate": 7200,
      "smart_support": {"available": true, "enabled": true},
      "smart_status": {"passed": true},
      "ata_smart_attributes": {"revision": 16, "table": [
        {"id": 1, "name": "Raw_Read_Error_Rate", "value": 200, "worst": 200, "thresh": 51, "when_failed": "", "flags": {"value": 47, "string": "POSR-K ", "prefailure": true}, "raw": {"value": 0, "string": "0"}},
        {"id": 5, "name": "Reallocated_Sector_Ct", "value": 200, "worst": 200, "thresh": 140, "when_failed": "", "raw": {"value": 0, "string": "0"}},
        {"id": 9, "name": "Power_On_Hours", "value": 71, "worst": 71, "thresh": 0, "when_failed": "", "raw": {"value": 21543, "string": "21543"}},
        {"id": 12, "name": "Power_Cycle_Count", "value": 99, "worst": 99, "thresh": 0, "when_failed": "", "raw": {"value": 1830, "string": "1830"}},
        {"id": 194, "name": "Temperature_Celsius", "value": 114, "worst": 98, "thresh": 0, "when_failed": "", "raw": {"value": 85900656676, "string": "36 (Min/Max 20/52)"}},
        {"id": 197, "name": "Current_Pending_Sector", "value": 200, "worst": 200, "thresh": 0, "when_failed": "", "raw": {"value": 0, "string": "0"}},
        {"id": 199, "name": "UDMA_CRC_Error_Count", "value": 200, "worst": 200, "thresh": 0, "when_failed": "", "raw": {"value": 3, "string": "3"}},
        {"id": 250, "name": "Vendor_Specific_Thing", "value": 100, "worst": 100, "thresh": 0, "when_failed": "", "raw": {"value": 77, "string": "77"}}
      ]},
      "power_on_time": {"hours": 21543},
      "power_cycle_count": 1830,
      "temperature": {"current": 36}
    }"#;

    const SMART_SSD_FAILING: &str = r#"{
      "smartctl": {"version": [7, 2], "exit_status": 24},
      "device": {"name": "/dev/sdb", "type": "sat", "protocol": "ATA"},
      "logical_block_size": 512,
      "smart_status": {"passed": false},
      "ata_smart_attributes": {"table": [
        {"id": 5, "name": "Reallocated_Sector_Ct", "value": 1, "worst": 1, "thresh": 10, "when_failed": "now", "raw": {"value": 1920, "string": "1920"}},
        {"id": 9, "name": "Power_On_Hours", "value": 95, "worst": 95, "thresh": 0, "when_failed": "", "raw": {"value": 281474976730000, "string": "19344h+12m+01.230s"}},
        {"id": 177, "name": "Wear_Leveling_Count", "value": 7, "worst": 7, "thresh": 0, "when_failed": "", "raw": {"value": 1890, "string": "1890"}},
        {"id": 190, "name": "Airflow_Temperature_Cel", "value": 61, "worst": 40, "thresh": 0, "when_failed": "", "raw": {"value": 39, "string": "39"}},
        {"id": 197, "name": "Current_Pending_Sector", "value": 100, "worst": 100, "thresh": 0, "when_failed": "", "raw": {"value": 1, "string": "1"}},
        {"id": 241, "name": "Total_LBAs_Written", "value": 99, "worst": 99, "thresh": 0, "when_failed": "", "raw": {"value": 200000000000, "string": "200000000000"}},
        {"id": 242, "name": "Host_Reads_32MiB", "value": 99, "worst": 99, "thresh": 0, "when_failed": "", "raw": {"value": 1000, "string": "1000"}}
      ]}
    }"#;

    const SMART_NVME: &str = r#"{
      "json_format_version": [1, 0],
      "smartctl": {"version": [7, 4], "exit_status": 0},
      "device": {"name": "/dev/nvme0", "info_name": "/dev/nvme0", "type": "nvme", "protocol": "NVMe"},
      "model_name": "NVME EJEMPLO 1TB",
      "smart_status": {"passed": true, "nvme": {"value": 0}},
      "nvme_smart_health_information_log": {
        "critical_warning": 0, "temperature": 41, "available_spare": 100, "available_spare_threshold": 10,
        "percentage_used": 3, "data_units_read": 21000000, "data_units_written": 15000000,
        "host_reads": 250000000, "host_writes": 180000000, "controller_busy_time": 900,
        "power_cycles": 1204, "power_on_hours": 5321, "unsafe_shutdowns": 45, "media_errors": 0,
        "num_err_log_entries": 12, "warning_temp_time": 0, "critical_comp_time": 0,
        "temperature_sensors": [41, 48]
      },
      "temperature": {"current": 41},
      "power_cycle_count": 1204,
      "power_on_time": {"hours": 5321}
    }"#;

    const SMART_USB: &str = r#"{
      "smartctl": {"version": [7, 4], "exit_status": 1, "messages": [
        {"string": "/dev/sdc: Unknown USB bridge [0x0781:0x5581 (0x100)]", "severity": "error"},
        {"string": "Please specify device type with the -d option.", "severity": "error"}]},
      "local_time": {"time_t": 1700000000}
    }"#;

    #[test]
    fn smart_hard_disk() {
        let s = parse_smart(SMART_HDD);
        assert!(s.available);
        assert_eq!(s.healthy, Some(true));
        assert_eq!(s.temperature, Some(36));
        assert_eq!(s.power_on_hours, Some(21543));
        assert_eq!(s.power_cycles, Some(1830));
        assert_eq!((s.reallocated, s.pending), (Some(0), Some(0)));
        assert_eq!(s.wear_percent, None);
        assert_eq!(s.message, "El disco funciona correctamente.");
        let attr = |name: &str| s.attributes.iter().find(|a| a.0 == name).map(|a| a.1.as_str());
        assert_eq!(attr("Temperatura"), Some("36 °C"));
        assert_eq!(attr("Tiempo encendido"), Some("21\u{a0}543 h (897 días)"));
        assert_eq!(attr("Errores de comunicación con el cable"), Some("3"));
        assert_eq!(attr("Vendor Specific Thing"), Some("77"));
        assert_eq!(s.attributes.len(), 8);
    }

    #[test]
    fn smart_failing_ssd() {
        let s = parse_smart(SMART_SSD_FAILING);
        assert!(s.available);
        assert_eq!(s.healthy, Some(false));
        assert_eq!(s.reallocated, Some(1920));
        assert_eq!(s.pending, Some(1));
        assert_eq!(s.wear_percent, Some(93));
        assert_eq!(s.temperature, Some(39));
        assert_eq!(s.power_on_hours, Some(281474976730000 & 0xFFFF_FFFF));
        assert_eq!(s.written_bytes, Some(200_000_000_000 * 512));
        assert_eq!(s.read_bytes, Some(1000 * 32 * crate::MIB));
        assert!(s.message.starts_with("El disco avisa de un fallo (1\u{a0}920 sectores reasignados, 1 sector pendiente de reasignar, desgaste del 93 %)"), "{}", s.message);
        assert!(s.message.contains("copia de seguridad"));
        let attr = |name: &str| s.attributes.iter().find(|a| a.0 == name).map(|a| a.1.as_str());
        assert_eq!(attr("Sectores reasignados"), Some("1\u{a0}920 — por debajo del umbral de fallo"));
        assert_eq!(attr("Nivelación de desgaste"), Some("7 %"));
        assert_eq!(attr("Total leído"), Some("31,2 GB"));
    }

    #[test]
    fn smart_nvme() {
        let s = parse_smart(SMART_NVME);
        assert!(s.available);
        assert_eq!(s.healthy, Some(true));
        assert_eq!(s.temperature, Some(41));
        assert_eq!(s.power_on_hours, Some(5321));
        assert_eq!(s.power_cycles, Some(1204));
        assert_eq!(s.wear_percent, Some(3));
        assert_eq!(s.written_bytes, Some(15_000_000 * 512_000));
        assert_eq!(s.read_bytes, Some(21_000_000 * 512_000));
        assert_eq!((s.reallocated, s.pending), (None, None));
        assert_eq!(s.message, "El disco funciona correctamente.");
        let attr = |name: &str| s.attributes.iter().find(|a| a.0 == name).map(|a| a.1.as_str());
        assert_eq!(attr("Desgaste"), Some("3 %"));
        assert_eq!(attr("Reserva disponible"), Some("100 %"));
        assert_eq!(attr("Datos escritos"), Some("6,98 TB"));
        assert_eq!(attr("Apagados inesperados"), Some("45"));
        assert_eq!(attr("Avisos críticos"), None);

        // Aviso crítico y errores de integridad: deja de considerarse sano.
        let bad = SMART_NVME.replace("\"critical_warning\": 0", "\"critical_warning\": 5").replace("\"media_errors\": 0", "\"media_errors\": 8");
        let s = parse_smart(&bad);
        assert_eq!(s.healthy, Some(false));
        assert!(s.message.contains("8 errores de integridad de datos"), "{}", s.message);
        let attr = |name: &str| s.attributes.iter().find(|a| a.0 == name).map(|a| a.1.as_str());
        assert_eq!(attr("Avisos críticos"), Some("queda poca reserva de bloques; la fiabilidad se ha degradado"));
    }

    #[test]
    fn smart_unavailable() {
        let s = parse_smart(SMART_USB);
        assert!(!s.available);
        assert_eq!(s.healthy, None);
        assert!(s.attributes.is_empty());
        assert_eq!(s.message, "El adaptador USB de este disco no permite consultar su estado SMART.");

        let denied = r#"{"smartctl": {"exit_status": 2, "messages": [{"string": "Smartctl open device: /dev/sda failed: Permission denied", "severity": "error"}]}}"#;
        assert!(parse_smart(denied).message.contains("autorización de administrador"));
        let none = r#"{"smartctl": {"exit_status": 4}, "smart_support": {"available": false}}"#;
        assert_eq!(parse_smart(none).message, "Este disco no ofrece información SMART.");
        let off = r#"{"smartctl": {"exit_status": 4}, "smart_support": {"available": true, "enabled": false}}"#;
        assert_eq!(parse_smart(off).message, "SMART está desactivado en este disco.");
        let odd = r#"{"smartctl": {"exit_status": 2, "messages": [{"string": "Algo raro.", "severity": "error"}]}}"#;
        assert_eq!(parse_smart(odd).message, "No se ha podido leer el estado SMART de este disco (Algo raro).");
        assert!(parse_smart("").message.contains("smartmontools"));
        assert!(!parse_smart("esto no es JSON").available);
        assert!(!parse_smart("[1, 2, 3]").available);
        // Disco que supera la prueba pero tiene sectores reasignados.
        let worn = SMART_HDD.replace(r#""raw": {"value": 0, "string": "0"}},
        {"id": 9"#, r#""raw": {"value": 16, "string": "16"}},
        {"id": 9"#);
        let s = parse_smart(&worn);
        assert_eq!(s.reallocated, Some(16));
        assert_eq!(s.message, "El disco funciona, pero conviene vigilarlo: 16 sectores reasignados. Mantén una copia de seguridad al día.");
    }
}

/// Casos difíciles de discos reales: archivos rotos, zonas ilegibles extensas, discos
/// que desaparecen a media tarea y variantes poco corrientes de los formatos.
#[cfg(test)]
mod hard_cases {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// Origen sintético: `data` al principio y `fill` hasta `size`. Cuenta lo que se le
    /// pide, tiene tramos ilegibles y puede «desconectarse» al tocar cierta posición
    /// (desde entonces todas las lecturas fallan con error de entrada/salida, que es
    /// lo que devuelve un disco retirado).
    struct Syn {
        data: Vec<u8>,
        size: u64,
        fill: u8,
        /// Tramos ilegibles: (primer byte, primero legible de después).
        bad: Vec<(u64, u64)>,
        dies_at: u64,
        dead: bool,
        /// Lo que responde a «¿sigue el dispositivo en el sistema?».
        present: bool,
        bytes: Arc<AtomicU64>,
        calls: Arc<AtomicU64>,
    }

    impl Syn {
        fn new(data: Vec<u8>, size: u64, fill: u8) -> Syn {
            Syn { data, size, fill, bad: Vec::new(), dies_at: u64::MAX, dead: false, present: true, bytes: Default::default(), calls: Default::default() }
        }
    }

    impl Source for Syn {
        fn read(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if off >= self.size {
                return Ok(0);
            }
            let n = (buf.len() as u64).min(self.size - off) as usize;
            let end = off + n as u64;
            if end > self.dies_at {
                self.dead = true;
            }
            if self.dead || self.bad.iter().any(|&(a, b)| a < end && b > off) {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            self.bytes.fetch_add(n as u64, Ordering::Relaxed);
            let have = (self.data.len() as u64).saturating_sub(off).min(n as u64) as usize;
            if have > 0 {
                buf[..have].copy_from_slice(&self.data[off as usize..off as usize + have]);
            }
            buf[have..n].fill(self.fill);
            Ok(n)
        }
        fn alive(&mut self) -> bool {
            self.present
        }
    }

    fn carve(src: Syn, kinds: &[&str]) -> (Result<(), String>, CarveState) {
        let st = Mutex::new(CarveState::default());
        let size = src.size;
        let r = carve_run(src, size, kinds, &st, &Arc::new(AtomicBool::new(false)));
        let s = lock(&st).clone();
        (r, s)
    }

    fn list(s: &CarveState) -> Vec<(u64, u64, &'static str)> {
        s.found.iter().map(|f| (f.offset, f.size, f.kind)).collect()
    }

    fn cursor(data: Vec<u8>) -> Cursor<'static, Syn> {
        let n = data.len() as u64;
        Cursor::new(Syn::new(data, n, 0), n, Arc::new(AtomicBool::new(false)))
    }

    /// Foto JPEG mínima con `body` bytes de datos de imagen.
    fn photo(body: usize) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8];
        v.extend_from_slice(b"\xFF\xE0\x00\x10JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        v.extend_from_slice(&[0xFF, 0xDB, 0, 67, 0]);
        v.extend_from_slice(&[16u8; 64]);
        v.extend_from_slice(&[0xFF, 0xC0, 0, 11, 8, 0, 16, 0, 16, 1, 1, 0x11, 0]);
        v.extend_from_slice(&[0xFF, 0xC4, 0, 20, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5]);
        v.extend_from_slice(&[0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 63, 0]);
        v.extend(std::iter::repeat_n(0x42, body));
        v.extend_from_slice(&[0xFF, 0xD9]);
        v
    }

    /// Cómo cierra cada entrada el ZIP de prueba.
    #[derive(Clone, Copy, PartialEq)]
    enum Close {
        /// Tamaños en la cabecera.
        Sized,
        /// Tamaños a cero en la cabecera y registro de cierre de 16 bytes.
        Stream,
        /// Lo mismo con registro de cierre de 24 bytes (tamaños de 64 bits).
        Stream64,
    }

    /// Cabecera local de una entrada de ZIP.
    fn zip_local(name: &str, method: u16, close: Close, crc: u32, len: u32) -> Vec<u8> {
        let streamed = close != Close::Sized;
        let mut v = ZIP_LOCAL.to_le_bytes().to_vec();
        v.extend_from_slice(&(if close == Close::Stream64 { 45u16 } else { 20 }).to_le_bytes());
        v.extend_from_slice(&(if streamed { 8u16 } else { 0 }).to_le_bytes());
        v.extend_from_slice(&method.to_le_bytes());
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&(if streamed { 0 } else { crc }).to_le_bytes());
        v.extend_from_slice(&(if streamed { 0 } else { len }).to_le_bytes());
        v.extend_from_slice(&(if streamed { 0 } else { len }).to_le_bytes());
        v.extend_from_slice(&(name.len() as u16).to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(name.as_bytes());
        v
    }

    /// ZIP completo. `sig_block` intercala, antes del directorio central, un bloque de
    /// firma como el de las aplicaciones de Android.
    fn zip(entries: &[(&str, &[u8])], method: u16, close: Close, sig_block: bool) -> Vec<u8> {
        let mut v = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = v.len() as u32;
            let (crc, len) = (crc32(data), data.len() as u32);
            v.extend(zip_local(name, method, close, crc, len));
            v.extend_from_slice(data);
            match close {
                Close::Sized => {}
                Close::Stream => {
                    v.extend_from_slice(&ZIP_DESCRIPTOR.to_le_bytes());
                    v.extend_from_slice(&crc.to_le_bytes());
                    v.extend_from_slice(&len.to_le_bytes());
                    v.extend_from_slice(&len.to_le_bytes());
                }
                Close::Stream64 => {
                    v.extend_from_slice(&ZIP_DESCRIPTOR.to_le_bytes());
                    v.extend_from_slice(&crc.to_le_bytes());
                    v.extend_from_slice(&(len as u64).to_le_bytes());
                    v.extend_from_slice(&(len as u64).to_le_bytes());
                }
            }
            central.extend_from_slice(&ZIP_CENTRAL.to_le_bytes());
            central.extend_from_slice(&[20, 0, 20, 0]);
            central.extend_from_slice(&(if close == Close::Sized { 0u16 } else { 8 }).to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0; 12]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        if sig_block {
            let pairs = noise(77, 500);
            let n = (pairs.len() + 24) as u64;
            v.extend_from_slice(&n.to_le_bytes());
            v.extend_from_slice(&pairs);
            v.extend_from_slice(&n.to_le_bytes());
            v.extend_from_slice(b"APK Sig Block 42");
        }
        let cd_offset = v.len() as u32;
        v.extend_from_slice(&central);
        v.extend_from_slice(&ZIP_END.to_le_bytes());
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        v.extend_from_slice(&(central.len() as u32).to_le_bytes());
        v.extend_from_slice(&cd_offset.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v
    }

    fn noise(seed: u64, n: usize) -> Vec<u8> {
        let mut rng = Rng(seed | 1);
        (0..n).map(|_| (rng.next() >> 24) as u8).collect()
    }

    const M: u64 = crate::MIB;

    // ── entradas de ZIP sin tamaño en la cabecera ──

    #[test]
    fn loose_zip_entries_do_not_reread_the_device() {
        for (method, passes) in [(8u16, 2), (0u16, 3)] {
            // Ocho cabeceras sueltas, una por sector, y nada detrás que las cierre.
            let mut data = vec![0u8; 8 * 512];
            for i in 0..8 {
                let h = zip_local("content.xml", method, Close::Stream, 0, 0);
                data[i * 512..i * 512 + h.len()].copy_from_slice(&h);
            }
            let size = 48 * M;
            let src = Syn::new(data, size, 0x55);
            let bytes = src.bytes.clone();
            let (r, s) = carve(src, &["zip"]);
            assert_eq!(r, Ok(()));
            assert_eq!(s.scanned, size);
            // Entradas sueltas sin nada reconocible detrás: ni archivos ni avisos.
            assert_eq!(s.status, "Búsqueda completada: no se ha encontrado ningún archivo.");
            let read = bytes.load(Ordering::Relaxed);
            assert!(read <= passes * size + 2 * M, "método {method}: leídos {} MiB de un dispositivo de {} MiB", read / M, size / M);
        }
    }

    #[test]
    fn a_real_zip_after_a_loose_entry_is_still_found() {
        for method in [8u16, 0] {
            let body = noise(5, 3 * M as usize);
            let good = zip(&[("uno.bin", &body), ("dos.txt", b"hola")], method, Close::Stream, false);
            let mut data = vec![0x55u8; 8 * M as usize];
            let h = zip_local("perdida.xml", method, Close::Stream, 0, 0);
            data[4096..4096 + h.len()].copy_from_slice(&h);
            let at = M as usize;
            data[at..at + good.len()].copy_from_slice(&good);
            let size = data.len() as u64;
            let (r, s) = carve(Syn::new(data, size, 0x55), &["zip"]);
            assert_eq!(r, Ok(()));
            assert_eq!(list(&s), vec![(at as u64, good.len() as u64, "zip")], "método {method}");
        }
    }

    #[test]
    fn zip_closing_records_of_both_widths() {
        for close in [Close::Sized, Close::Stream, Close::Stream64] {
            for method in [0u16, 8] {
                let file = zip(&[("a.txt", b"contenido de prueba"), ("b.bin", &noise(3, 5000)), ("vacio", b"")], method, close, false);
                let mut data = file.clone();
                data.extend_from_slice(&noise(9, 3000));
                assert_eq!(measure_zip(&mut cursor(data), 0), Some((file.len() as u64, "zip")), "método {method}");
            }
        }
    }

    #[test]
    fn signed_android_packages_are_recognised() {
        let entries: [(&str, &[u8]); 2] = [("AndroidManifest.xml", b"<manifest/>"), ("classes.dex", &noise(4, 2000))];
        for close in [Close::Sized, Close::Stream] {
            let file = zip(&entries, 8, close, true);
            let mut data = file.clone();
            data.extend_from_slice(&noise(9, 3000));
            assert_eq!(measure_zip(&mut cursor(data), 0), Some((file.len() as u64, "apk")));
            // Con el bloque de firma dañado no se da por bueno.
            let mut bad = file.clone();
            let magic = find(&bad, b"APK Sig Block 42").unwrap();
            bad[magic] ^= 1;
            assert_eq!(measure_zip(&mut cursor(bad), 0), None);
        }
    }

    // ── cabeceras que declaran un tamaño ──

    #[test]
    fn declared_sizes_are_checked_before_skipping_content() {
        let mut data = vec![0u8; 16 * M as usize];
        // Audio que declara 8 MiB, pero sobre su contenido se grabó después una foto.
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(8 * M as u32 - 8).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        data[4096..4096 + wav.len()].copy_from_slice(&wav);
        let jpg = photo(50_000);
        let first = M as usize;
        data[first..first + jpg.len()].copy_from_slice(&jpg);
        // 7z con la cabecera inicial correcta que declara 4 MiB sin nada válido detrás.
        let mut tail = (4 * M).to_le_bytes().to_vec();
        tail.extend_from_slice(&100u64.to_le_bytes());
        tail.extend_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let mut z = b"7z\xBC\xAF\x27\x1C\0\x04".to_vec();
        z.extend_from_slice(&crc32(&tail).to_le_bytes());
        z.extend_from_slice(&tail);
        let base = 9 * M as usize;
        data[base..base + z.len()].copy_from_slice(&z);
        let second = base + M as usize;
        data[second..second + jpg.len()].copy_from_slice(&jpg);
        let size = data.len() as u64;
        let (r, s) = carve(Syn::new(data, size, 0), &[]);
        assert_eq!(r, Ok(()));
        assert_eq!(list(&s), vec![(first as u64, jpg.len() as u64, "jpg"), (second as u64, jpg.len() as u64, "jpg")]);
    }

    // ── fotos truncadas ──

    #[test]
    fn jpeg_padding_does_not_run_through_erased_flash() {
        // Cabecera de foto seguida de memoria borrada (todo 0xFF).
        let mut data = vec![0xFF, 0xD8];
        data.extend_from_slice(b"\xFF\xE0\x00\x10JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        let size = 32 * M;
        let src = Syn::new(data, size, 0xFF);
        let bytes = src.bytes.clone();
        let (r, s) = carve(src, &["jpg"]);
        assert_eq!(r, Ok(()));
        assert!(s.found.is_empty());
        let read = bytes.load(Ordering::Relaxed);
        assert!(read <= size + 2 * M, "leídos {} MiB de {} MiB", read / M, size / M);
    }

    // ── errores de lectura ──

    #[test]
    fn unreadable_blocks_are_counted_once() {
        // Una foto con un único sector dañado dentro.
        let jpg = photo(100_000);
        let mut data = vec![0u8; M as usize];
        data[4096..4096 + jpg.len()].copy_from_slice(&jpg);
        let mut src = Syn::new(data, M, 0);
        src.bad = vec![(100 * 512, 101 * 512)];
        let (r, s) = carve(src, &[]);
        assert_eq!(r, Ok(()));
        assert_eq!(list(&s), vec![(4096, jpg.len() as u64, "jpg")]);
        assert_eq!(s.read_errors, 1);
        assert!(s.status.contains("No se ha podido leer 1 bloque del disco."), "{}", s.status);

        // Una foto grande: un sector dañado en el tramo ya explorado y otro en el que
        // se salta por pertenecer a la foto.
        let jpg = photo(6 * M as usize);
        let mut data = vec![0u8; 12 * M as usize];
        data[M as usize..M as usize + jpg.len()].copy_from_slice(&jpg);
        let mut src = Syn::new(data, 12 * M, 0);
        src.bad = vec![(3 * M, 3 * M + 512), (5 * M, 5 * M + 512)];
        let (r, s) = carve(src, &[]);
        assert_eq!(r, Ok(()));
        assert_eq!(list(&s), vec![(M, jpg.len() as u64, "jpg")]);
        assert_eq!(s.read_errors, 2);
    }

    #[test]
    fn a_device_that_stops_answering_ends_the_surface_scan() {
        let size = 64 * M;
        let mut src = Syn::new(Vec::new(), size, 0);
        src.dies_at = 4 * M;
        let calls = src.calls.clone();
        let st = Mutex::new(SurfaceState::default());
        let r = surface_run(src, size, 512, &st, &AtomicBool::new(false));
        let s = lock(&st).clone();
        assert!(r.as_ref().is_err_and(|e| e.contains("ha dejado de responder")), "{r:?}");
        // Lo que falló al desaparecer el disco no se apunta como sectores dañados.
        assert_eq!(s.bad_total, 0);
        assert_eq!(s.scanned, 4 * M);
        assert!(s.blocks.iter().all(|&b| b != UNREADABLE));
        assert!(calls.load(Ordering::Relaxed) < 3000, "{} lecturas", calls.load(Ordering::Relaxed));
    }

    #[test]
    fn a_large_damaged_area_is_mapped_without_reading_every_sector() {
        // 8 MiB ilegibles en un disco que sigue respondiendo.
        let size = 32 * M;
        let mut src = Syn::new(Vec::new(), size, 0);
        src.bad = vec![(4 * M, 12 * M)];
        let calls = src.calls.clone();
        let st = Mutex::new(SurfaceState::default());
        assert_eq!(surface_run(src, size, 512, &st, &AtomicBool::new(false)), Ok(()));
        let s = lock(&st).clone();
        assert_eq!(s.bad_total, 8 * M / 512);
        assert_eq!(s.bad.first(), Some(&(4 * M / 512)));
        assert_eq!(s.scanned, size);
        assert_eq!(s.blocks.iter().filter(|&&b| b == UNREADABLE).count(), 32);
        assert!(calls.load(Ordering::Relaxed) < 4000, "{} lecturas", calls.load(Ordering::Relaxed));
    }

    #[test]
    fn a_device_that_stops_answering_ends_the_file_search() {
        let size = 64 * M;
        let jpg = photo(20_000);
        let mut data = vec![0u8; M as usize];
        data[8192..8192 + jpg.len()].copy_from_slice(&jpg);
        let mut src = Syn::new(data, size, 0);
        src.dies_at = 8 * M;
        let calls = src.calls.clone();
        let (r, s) = carve(src, &[]);
        assert!(r.as_ref().is_err_and(|e| e.contains("ha dejado de responder")), "{r:?}");
        // Se conserva lo encontrado y no se inventan bloques dañados.
        assert_eq!(list(&s), vec![(8192, jpg.len() as u64, "jpg")]);
        assert_eq!(s.read_errors, 0);
        assert_eq!(s.scanned, 8 * M);
        assert!(s.status.starts_with("Búsqueda interrumpida"), "{}", s.status);
        assert!(calls.load(Ordering::Relaxed) < 3000, "{} lecturas", calls.load(Ordering::Relaxed));
    }

    #[test]
    fn the_search_goes_on_after_a_large_damaged_area() {
        let size = 24 * M;
        let jpg = photo(20_000);
        let mut data = vec![0u8; size as usize];
        let at = 20 * M as usize;
        data[at..at + jpg.len()].copy_from_slice(&jpg);
        let mut src = Syn::new(data, size, 0);
        src.bad = vec![(4 * M, 12 * M)];
        let calls = src.calls.clone();
        let (r, s) = carve(src, &[]);
        assert_eq!(r, Ok(()));
        assert_eq!(list(&s), vec![(at as u64, jpg.len() as u64, "jpg")]);
        assert_eq!(s.read_errors, 8 * M / 4096);
        assert_eq!(s.scanned, size);
        assert!(calls.load(Ordering::Relaxed) < 1200, "{} lecturas", calls.load(Ordering::Relaxed));

        // La misma zona, pero el sistema dice que el disco ya no está: aunque algún
        // bloque siga saliendo de la memoria, se termina con el error.
        let mut src = Syn::new(Vec::new(), size, 0);
        src.bad = vec![(4 * M, 12 * M)];
        src.present = false;
        let (r, s) = carve(src, &[]);
        assert!(r.is_err_and(|e| e.contains("ha dejado de responder")));
        assert_eq!(s.read_errors, 0);
        let mut src = Syn::new(Vec::new(), size, 0);
        src.bad = vec![(4 * M, 12 * M)];
        src.present = false;
        let st = Mutex::new(SurfaceState::default());
        assert!(surface_run(src, size, 512, &st, &AtomicBool::new(false)).is_err_and(|e| e.contains("ha dejado de responder")));
        assert_eq!(lock(&st).bad_total, 0);
    }

    // ── dispositivo más corto de lo declarado ──

    #[test]
    fn a_shorter_device_is_not_reported_as_fully_searched() {
        let jpg = photo(20_000);
        let mut data = vec![0u8; M as usize];
        data[8192..8192 + jpg.len()].copy_from_slice(&jpg);
        let src = Syn::new(data, M, 0);
        let st = Mutex::new(CarveState::default());
        let r = carve_run(src, 64 * M, &[], &st, &Arc::new(AtomicBool::new(false)));
        let s = lock(&st).clone();
        assert_eq!(r, Ok(()));
        assert_eq!(s.scanned, M);
        assert_eq!(s.total, 64 * M);
        assert_eq!(s.found.len(), 1);
        assert!(s.status.contains("más pequeño de lo esperado") && !s.status.contains("completada"), "{}", s.status);
    }

    // ── documentos sin final ──

    /// Origen que apunta los textos de estado que se van publicando mientras se lee.
    struct Spy {
        inner: Syn,
        state: Arc<Mutex<CarveState>>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Source for Spy {
        fn read(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
            let now = lock(&self.state).status.clone();
            let mut seen = lock(&self.seen);
            if seen.last() != Some(&now) {
                seen.push(now);
            }
            self.inner.read(off, buf)
        }
    }

    #[test]
    fn a_pdf_without_an_end_has_a_bounded_cost() {
        let mut data = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        data.resize(4096, b' ');
        let size = 400 * M;
        let src = Syn::new(data, size, b' ');
        let bytes = src.bytes.clone();
        // Se apunta lo que dice el estado mientras se comprueba el candidato.
        let st = Arc::new(Mutex::new(CarveState::default()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let spy = Spy { inner: src, state: st.clone(), seen: seen.clone() };
        let r = carve_run(spy, size, &["pdf"], &st, &Arc::new(AtomicBool::new(false)));
        let s = lock(&st).clone();
        assert_eq!(r, Ok(()));
        assert!(s.found.is_empty());
        let seen = lock(&seen).clone();
        assert!(seen.iter().any(|t| t.starts_with("Comprobando un posible archivo grande (")), "{seen:?}");
        assert_eq!(seen.last().map(String::as_str), Some("Buscando archivos…"));
        let read = bytes.load(Ordering::Relaxed);
        assert!(read <= size + 258 * M, "leídos {} MiB de {} MiB", read / M, size / M);
        // Sí era un documento de verdad, solo que incompleto: se dice.
        assert!(s.status.contains("Se ha ignorado 1 cabecera"), "{}", s.status);
    }

    // ── búsqueda del cierre de una entrada de ZIP ──

    #[test]
    fn the_zip_closing_record_search_respects_its_limit() {
        let mut data = zip_local("a.bin", 8, Close::Stream, 0, 0);
        let start = data.len() as u64;
        data.resize(8 * M as usize, 0x55);
        let mut c = cursor(data);
        let (found, reached) = zip_descriptor_search(&mut c, start, 2 * M, true);
        assert_eq!(found, None);
        assert!((2 * M..=3 * M).contains(&reached), "{reached}");
        // Al topar con la cabecera de otro archivo al comienzo de un sector, se deja.
        let mut data = zip_local("a.bin", 8, Close::Stream, 0, 0);
        data.resize(8 * M as usize, 0x55);
        let jpg = photo(1000);
        data[3 * 512..3 * 512 + jpg.len()].copy_from_slice(&jpg);
        let mut c = cursor(data.clone());
        assert_eq!(zip_descriptor_search(&mut c, start, 8 * M, true), (None, 3 * 512));
        // Sin comprimir puede ser contenido de la propia entrada: se sigue buscando.
        let mut c = cursor(data);
        assert!(zip_descriptor_search(&mut c, start, 8 * M, false).1 >= 8 * M - 16);
        assert!(foreign_header(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"));
        assert!(!foreign_header(b"PK\x03\x04\x14\0\x08\0\x08\0\0\0\0\0\0\0"));
        assert!(!foreign_header(&[0xFF; 16]));
    }

    // ── tipos cuyo final no se puede comprobar ──

    #[test]
    fn files_inside_an_unchecked_size_are_still_found() {
        // Imagen BMP cuya cabecera declara 1 MiB; dentro, al comienzo de un sector,
        // hay una foto (lo que queda de otro archivo).
        let (w, h) = (512u32, 682u32);
        let total = 54 + w * h * 3;
        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&total.to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&w.to_le_bytes());
        bmp.extend_from_slice(&h.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&[0; 24]);
        let jpg = photo(30_000);
        let mut data = vec![0u8; 2 * M as usize];
        data[4096..4096 + bmp.len()].copy_from_slice(&bmp);
        let inner = 4096 + 300 * 512;
        data[inner..inner + jpg.len()].copy_from_slice(&jpg);
        let (r, s) = carve(Syn::new(data, 2 * M, 0), &[]);
        assert_eq!(r, Ok(()));
        assert_eq!(list(&s), vec![(4096, total as u64, "bmp"), (inner as u64, jpg.len() as u64, "jpg")]);
        assert!(end_is_checked("jpg") && end_is_checked("zip") && !end_is_checked("sqlite"));
    }

    // ── visor hexadecimal ──

    #[test]
    fn reading_sectors_stops_at_the_first_unreadable_one() {
        let data = noise(8, 64 * 1024);
        let mut src = Syn::new(data.clone(), 64 * 1024, 0);
        // Sector 20 dañado (bytes 10240 a 10751).
        src.bad = vec![(20 * 512, 21 * 512)];
        // Lejos del sector dañado, todo normal.
        assert_eq!(read_span(&mut src, 100, 1000).unwrap(), &data[100..1100]);
        assert_eq!(read_span(&mut src, 16_384, 4096).unwrap(), &data[16_384..20_480]);
        // Tramo que tropieza con él: se entrega lo anterior, hasta el último byte.
        assert_eq!(read_span(&mut src, 8192, 4096).unwrap(), &data[8192..10_240]);
        assert_eq!(read_span(&mut src, 9000, 8000).unwrap(), &data[9000..10_240]);
        // Vecino del mismo bloque de 4 KiB, pero legible.
        assert_eq!(read_span(&mut src, 10_752, 512).unwrap(), &data[10_752..11_264]);
        // Si empieza en el sector dañado no hay nada que entregar: error.
        assert!(read_span(&mut src, 10_240, 512).unwrap_err().contains("sectores dañados"));
        assert!(read_span(&mut src, 10_500, 3000).unwrap_err().contains("sectores dañados"));
        // Final del dispositivo: respuesta corta o vacía, sin error.
        assert_eq!(read_span(&mut src, 65_000, 4096).unwrap(), &data[65_000..]);
        assert!(read_span(&mut src, 65_536, 512).unwrap().is_empty());
    }

    #[test]
    fn files_and_other_devices_count_as_present() {
        let dir = std::env::temp_dir().join(format!("disknova-tools-presente-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disco.img");
        std::fs::write(&path, [0u8; 4096]).unwrap();
        let mut file = File::open(&path).unwrap();
        assert!(device_alive(&file));
        assert!(still_there(&mut file, Some(0)));
        assert!(device_alive(&File::open("/dev/null").unwrap()));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
