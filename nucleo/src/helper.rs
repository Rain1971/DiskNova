//! Proceso auxiliar con privilegios. La interfaz pide autorización una sola vez por
//! sesión: lanza `pkexec <exe> --helper - <id> <idioma>` y, a partir de ahí, le encarga
//! las órdenes que necesitan permisos de administrador. El idioma (un código de dos
//! letras) va como argumento porque el auxiliar arranca con el entorno limpio; con él
//! sus mensajes salen en el idioma del usuario.
//!
//! El canal es un par de sockets Unix sin nombre: la interfaz crea el par y entrega un
//! extremo al auxiliar como entrada estándar. No hay ningún archivo de socket ni nada
//! en la línea de órdenes que permita a otro proceso colarse en la conversación.
//!
//! Protocolo: cada mensaje es una longitud (u32, little-endian) seguida de un objeto JSON.
//!
//! * Al arrancar, el auxiliar envía `{"hello": "<id>"}` y la interfaz contesta
//!   `{"ok": true}` o `{"error": "..."}`.
//! * `{"ping": true}` → `{"pong": true}`.
//! * `{"lang": "<código>"}` → `{"ok": true}` o `{"error": "..."}`: el usuario ha cambiado
//!   de idioma con el auxiliar ya en marcha.
//! * `{"run": {"program", "args", "stdin"}}` → cero o más `{"line": "..."}` y, al final,
//!   `{"done": código, "stdout": "...", "stderr": "..."}` o `{"error": "..."}`.
//! * `{"open": {"path", "write", "direct", "exclusive"}}` → `{"ok": true}` acompañado del
//!   descriptor abierto (SCM_RIGHTS) o `{"error": "..."}`.

use crate::i18n::{self, Lang};
use crate::runner::{self, OpenMode, Output, Runner};
use crate::{t, tkey, tr};
use serde_json::{json, Value};
use std::cell::Cell;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Programas que el auxiliar acepta que se le pidan; cualquier otro nombre se rechaza.
/// De cada uno solo se admiten las formas de uso de `usage`. «xfs_admin» es un guion de
/// shell y no llega a ejecutarse: su única petición admitida la atiende «xfs_db».
pub const ALLOWED: &[&str] = &[
    "sfdisk", "partx", "partprobe", "blockdev", "udevadm", "wipefs",
    "mkfs.ext4", "mkfs.vfat", "mkfs.exfat", "mkfs.ntfs", "mkfs.btrfs", "mkfs.xfs",
    "mkswap", "swapoff", "umount",
    "e2fsck", "resize2fs", "e2label", "tune2fs",
    "fsck.fat", "fatlabel", "fsck.exfat", "exfatlabel",
    "ntfsresize", "ntfsfix", "ntfslabel",
    "btrfs", "xfs_repair", "xfs_admin", "xfs_db", "xfs_growfs",
    "swaplabel", "smartctl",
];

/// Consultas que no necesitan privilegios: no se piden al auxiliar, las ejecuta la propia
/// aplicación como el usuario. «lsblk» dice qué hay montado en un disco.
pub const UNPRIVILEGED: &[&str] = &["lsblk"];

/// Argumento con el que el ejecutable principal arranca en modo auxiliar:
/// `<exe> --helper - <id> <idioma>`.
pub const HELPER_ARG: &str = "--helper";

/// Valor del primer argumento de `serve`: el canal es el socket heredado como entrada
/// estándar. Es el único canal admitido.
pub const INHERITED: &str = "-";

/// Tiempo máximo que se espera a que el usuario se autentique.
pub const START_TIMEOUT: Duration = Duration::from_secs(300);

/// Tamaño máximo de un mensaje.
const MAX_FRAME: usize = 64 * 1024 * 1024;
/// Parte final de la salida de un programa que se devuelve entera al terminar.
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
/// Plazo para las respuestas a `ping` y para la respuesta de la interfaz al saludo.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Plazo para recibir entero el saludo del auxiliar una vez que ha empezado a llegar.
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);
/// Cada cuánto se comprueba, mientras un programa no escribe nada, si la interfaz sigue ahí.
const WATCH_INTERVAL: Duration = Duration::from_millis(200);
/// Cuánto se guarda de lo que el auxiliar escribe por su salida de errores.
const MAX_DIAGNOSTIC: usize = 8 * 1024;
const TOKEN_LEN: usize = 32;
/// Solo en las pruebas: carpeta cuyos archivos normales hacen de «discos», para poder
/// ejercitar el auxiliar sin privilegios y sin tocar ningún dispositivo real.
#[cfg(test)]
const TEST_DEVICES_ENV: &str = "DISKNOVA_TEST_DEVICES";

const LOST: &str = tkey("Se ha perdido la conexión con el proceso auxiliar. Vuelve a intentarlo; se pedirá de nuevo la autorización.");

// ───────────────────────────── Mensajes y descriptores ─────────────────────────────

/// Envía `data` junto con el descriptor `fd` (SCM_RIGHTS). Devuelve los bytes enviados.
fn send_with_fd(stream: &UnixStream, data: &[u8], fd: RawFd) -> io::Result<usize> {
    // Búfer de control alineado como exige `cmsghdr`.
    let mut control = [0u64; 8];
    let fd_len = std::mem::size_of::<libc::c_int>() as libc::c_uint;
    // SAFETY: `msg` apunta a búferes locales que viven durante toda la llamada y el
    // búfer de control es mayor que CMSG_SPACE de un descriptor (24 bytes en 64 bits).
    unsafe {
        let space = libc::CMSG_SPACE(fd_len) as usize;
        if space > std::mem::size_of_val(&control) {
            return Err(io::Error::new(io::ErrorKind::Other, t("búfer de control insuficiente")));
        }
        let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut libc::c_void, iov_len: data.len() };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = space as _;
        let header = libc::CMSG_FIRSTHDR(&msg);
        if header.is_null() {
            return Err(io::Error::new(io::ErrorKind::Other, t("búfer de control insuficiente")));
        }
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(fd_len) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(header) as *mut libc::c_int, fd);
        loop {
            let n = libc::sendmsg(stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

/// Lee lo que haya disponible (al menos un byte, o 0 al cerrarse la conexión) y recoge
/// en `fds` los descriptores que lleguen con los datos.
fn recv_some(stream: &UnixStream, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<usize> {
    let mut control = [0u64; 8];
    // SAFETY: los búferes son locales y sus tamaños son los declarados en `msg`; los
    // descriptores recibidos pasan de inmediato a `OwnedFd`, que los cierra al soltarse.
    unsafe {
        let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut libc::c_void, iov_len: buf.len() };
        let (n, msg) = loop {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = std::mem::size_of_val(&control) as _;
            let n = libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
            if n >= 0 {
                break (n as usize, msg);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        };
        let mut header = libc::CMSG_FIRSTHDR(&msg);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let payload = ((*header).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
                let data = libc::CMSG_DATA(header) as *const libc::c_int;
                for i in 0..payload / std::mem::size_of::<libc::c_int>() {
                    let fd = std::ptr::read_unaligned(data.add(i));
                    if fd >= 0 {
                        fds.push(OwnedFd::from_raw_fd(fd));
                    }
                }
            }
            header = libc::CMSG_NXTHDR(&msg, header);
        }
        Ok(n)
    }
}

/// Llena `buf` entero. Devuelve `false` si la conexión se cerró antes del primer byte.
fn recv_exact(stream: &UnixStream, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = recv_some(stream, &mut buf[filled..], fds)?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, t("mensaje incompleto")));
        }
        filled += n;
    }
    Ok(true)
}

/// Envía un mensaje; si se indica `fd`, el descriptor viaja con él.
fn send_frame(stream: &UnixStream, msg: &Value, fd: Option<RawFd>) -> io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, t("mensaje demasiado grande")));
    }
    let mut buf = Vec::with_capacity(body.len() + 4);
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    let mut sent = 0;
    if let Some(fd) = fd {
        sent = send_with_fd(stream, &buf, fd)?;
    }
    let mut writer = stream;
    writer.write_all(&buf[sent..])
}

/// Recibe un mensaje y, si lo acompaña, un descriptor. `None` si la conexión se cerró
/// limpiamente entre mensajes. Un mensaje mal formado da un error `InvalidData`.
fn recv_frame(stream: &UnixStream) -> io::Result<Option<(Value, Option<OwnedFd>)>> {
    let mut fds = Vec::new();
    let mut header = [0u8; 4];
    if !recv_exact(stream, &mut header, &mut fds)? {
        return Ok(None);
    }
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, t("mensaje demasiado grande")));
    }
    let mut body = vec![0u8; len];
    if len > 0 && !recv_exact(stream, &mut body, &mut fds)? {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, t("mensaje incompleto")));
    }
    let value: Value = serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    // Solo se espera un descriptor por mensaje; los demás se cierran al soltar `fds`.
    let fd = if fds.is_empty() { None } else { Some(fds.swap_remove(0)) };
    Ok(Some((value, fd)))
}

/// Usuario del proceso que está al otro lado del socket.
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    // SAFETY: `cred` y `len` son locales y `len` indica el tamaño real de `cred`.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let r = libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut libc::ucred as *mut libc::c_void, &mut len);
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.uid)
    }
}

fn real_uid() -> u32 {
    // SAFETY: getuid no tiene condiciones previas ni puede fallar.
    unsafe { libc::getuid() }
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid no tiene condiciones previas ni puede fallar.
    unsafe { libc::geteuid() }
}

fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| tr!("No se pudieron generar datos aleatorios (/dev/urandom): {error}", error = e))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn valid_token(token: &str) -> bool {
    token.len() == TOKEN_LEN && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Comparación sin atajos, para que el tiempo no dependa de cuántos caracteres coinciden.
fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Últimos `max` bytes de un texto, cortando en un límite de carácter.
fn tail(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut cut = text.len() - max;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    // La marca va en su propia línea, delante de la salida literal del programa.
    format!("{}\n{}", t("[…salida anterior omitida…]"), &text[cut..])
}


// ───────────────────────────── Lado del auxiliar (administrador) ─────────────────────────────

/// Fija el idioma del proceso auxiliar y entra en su bucle ([`serve`]); lo llama `main()`
/// con `--helper <canal> <id> <idioma>`. `lang` es el código del idioma del usuario, que
/// la interfaz pasa como argumento; si falta o no es uno de los conocidos, el idioma no
/// se toca (el argumento llega de fuera: solo se acepta un código exacto).
pub fn serve_in(channel: &str, token: &str, lang: Option<&str>) -> i32 {
    if let Some(lang) = lang.and_then(Lang::from_code) {
        i18n::set_lang(lang);
    }
    serve(channel, token)
}

/// Bucle del proceso auxiliar, con el idioma que ya tenga el proceso. `channel`
/// debe ser [`INHERITED`]: el socket que la interfaz deja como entrada estándar. `token`
/// es el identificador de este arranque, que el auxiliar repite en su saludo; no es un
/// secreto (la seguridad está en que el canal se hereda y no se puede suplantar).
///
/// Atiende peticiones hasta que la interfaz cierra la conexión. Devuelve el código de
/// salida del proceso: 0 si termina con normalidad, 1 si no pudo usar el canal o se cortó
/// la comunicación y 2 si los argumentos o un mensaje no eran válidos.
pub fn serve(channel: &str, token: &str) -> i32 {
    // SAFETY: cambiar la disposición de SIGPIPE a «ignorar» es seguro en cualquier momento.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    if channel != INHERITED || !valid_token(token) {
        diagnostic(t("Argumentos del proceso auxiliar no válidos."));
        return 2;
    }
    let ready = inherited_channel().and_then(|stream| {
        isolate()?;
        say_hello(&stream, token)?;
        Ok(stream)
    });
    match ready {
        Ok(stream) => serve_loop(&stream),
        Err(msg) => {
            diagnostic(&msg);
            1
        }
    }
}

/// Escribe un aviso por la salida de errores sin provocar un pánico si está cerrada.
fn diagnostic(text: &str) {
    let _ = writeln!(io::stderr(), "{text}");
}

/// Usuario que pidió la autorización: `PKEXEC_UID` si existe; si no, el usuario real.
fn invoker_uid() -> Result<u32, String> {
    match std::env::var("PKEXEC_UID") {
        Ok(text) => text.trim().parse::<u32>().map_err(|_| t("La variable PKEXEC_UID no contiene un usuario válido.").to_string()),
        Err(_) => Ok(real_uid()),
    }
}

/// El otro extremo del canal debe ser el usuario que pidió la autorización.
fn check_identity(peer: u32, invoker: u32) -> Result<(), String> {
    if peer == invoker {
        Ok(())
    } else {
        Err(t("El otro extremo del canal no es el usuario que ha pedido la autorización.").into())
    }
}

/// Toma el socket heredado como entrada estándar, comprueba que lo es de verdad y quién
/// está al otro lado, y deja la entrada estándar apuntando a /dev/null.
fn inherited_channel() -> Result<UnixStream, String> {
    let not_ours = || t("La entrada del proceso auxiliar no es el canal de la aplicación. Este modo solo lo usa la propia aplicación.").to_string();
    let copy = io::stdin().as_fd().try_clone_to_owned().map_err(|_| not_ours())?;
    let file = File::from(copy);
    if !file.metadata().map(|m| m.file_type().is_socket()).unwrap_or(false) {
        return Err(not_ours());
    }
    let stream = UnixStream::from(OwnedFd::from(file));
    let peer = peer_uid(&stream).map_err(|e| tr!("No se pudo comprobar quién está al otro lado del canal: {error}", error = e))?;
    check_identity(peer, invoker_uid()?)?;
    let null = File::open("/dev/null").map_err(|e| tr!("No se pudo abrir /dev/null: {error}", error = e))?;
    // SAFETY: los dos descriptores son válidos; dup2 sustituye la entrada estándar por
    // /dev/null, de modo que el canal solo queda en `stream` (que no se hereda).
    if unsafe { libc::dup2(null.as_raw_fd(), 0) } < 0 {
        return Err(tr!("No se pudo cerrar la entrada estándar: {error}", error = io::Error::last_os_error()));
    }
    Ok(stream)
}

/// Deja al auxiliar en una carpeta vacía y ya borrada, con permisos restrictivos para lo
/// que se cree. Así ninguna ruta relativa de los argumentos puede nombrar un archivo del
/// sistema: solo valen las rutas absolutas, que se validan una a una.
fn isolate() -> Result<(), String> {
    // SAFETY: umask no puede fallar.
    unsafe {
        libc::umask(0o077);
    }
    let name = format!("disknova-aux-{}", random_hex(8)?);
    let mut last = String::new();
    for base in [PathBuf::from("/run"), std::env::temp_dir()] {
        let dir = base.join(&name);
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                let entered = std::env::set_current_dir(&dir);
                let _ = std::fs::remove_dir(&dir);
                match entered {
                    Ok(()) => return Ok(()),
                    Err(e) => last = e.to_string(),
                }
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(tr!("No se pudo preparar una carpeta de trabajo vacía para el proceso auxiliar: {error}", error = last))
}

/// Saluda a la interfaz con el identificador del arranque y espera su visto bueno.
fn say_hello(stream: &UnixStream, token: &str) -> Result<(), String> {
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    send_frame(stream, &json!({ "hello": token }), None).map_err(|e| tr!("No se pudo saludar a la aplicación: {error}", error = e))?;
    match recv_frame(stream) {
        Ok(Some((reply, _))) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {}
        Ok(Some((reply, _))) => {
            let why = reply.get("error").and_then(Value::as_str).unwrap_or_else(|| t("respuesta inesperada"));
            return Err(tr!("La aplicación ha rechazado la conexión: {reason}", reason = why));
        }
        Ok(None) => return Err(t("La aplicación ha cerrado la conexión.").into()),
        Err(e) => return Err(tr!("La aplicación no ha respondido al saludo: {error}", error = e)),
    }
    let _ = stream.set_read_timeout(None);
    Ok(())
}

fn serve_loop(stream: &UnixStream) -> i32 {
    loop {
        let request = match recv_frame(stream) {
            Ok(Some((value, _))) => value,
            Ok(None) => return 0,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                // Tras un mensaje ilegible no se puede saber dónde empieza el siguiente.
                let _ = send_frame(stream, &json!({ "error": t("Petición ilegible.") }), None);
                return 2;
            }
            Err(_) => return 1,
        };
        let sent = if let Some(params) = request.get("run") {
            serve_run(stream, params)
        } else if let Some(params) = request.get("open") {
            serve_open(stream, params)
        } else if request.get("ping").is_some() {
            send_frame(stream, &json!({ "pong": true }), None)
        } else if let Some(code) = request.get("lang") {
            match code.as_str().and_then(Lang::from_code) {
                Some(lang) => {
                    i18n::set_lang(lang);
                    send_frame(stream, &json!({ "ok": true }), None)
                }
                None => send_frame(stream, &json!({ "error": t("Idioma desconocido.") }), None),
            }
        } else {
            send_frame(stream, &json!({ "error": t("Petición desconocida.") }), None)
        };
        if sent.is_err() {
            return 1;
        }
    }
}

/// Ruta absoluta del programa pedido si está en la lista, está instalado y es un
/// ejecutable binario.
fn resolve_program(name: &str) -> Result<String, String> {
    if !ALLOWED.contains(&name) {
        return Err(tr!("El programa «{name}» no está permitido.", name = name));
    }
    let path = runner::find_program(name).ok_or_else(|| tr!("El programa «{name}» no está instalado.", name = name))?;
    if !is_native_binary(&path) {
        return Err(tr!("«{name}» no es un programa binario, así que no se puede ejecutar con privilegios.", name = name));
    }
    Ok(path)
}

// ── Argumentos de los programas ──
//
// La comprobación es positiva: de cada programa solo se aceptan las formas exactas que
// la aplicación usa de verdad. Todo lo demás (otras opciones, otras subórdenes, más o
// menos argumentos) se rechaza sin llegar a ejecutar nada.

/// Longitud máxima, en bytes, de un texto libre (un nombre de volumen o de partición).
const MAX_TEXT: usize = 1024;
/// Longitud máxima de la etiqueta de un volumen XFS.
const XFS_LABEL_MAX: usize = 12;

/// Qué puede ir en un hueco de una orden.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Disco o partición de /dev.
    Device,
    /// Disco de /dev o punto de montaje.
    Place,
    /// Disco de /dev o punto de montaje que no sea la raíz del sistema.
    Unmountable,
    /// Texto que acompaña a una opción (un nombre de volumen).
    Text,
    /// Texto suelto: no puede empezar por guion, para que no se tome por una opción.
    Word,
    /// Número de partición.
    Number,
    /// Tamaño en bytes.
    Bytes,
    /// Tamaño en kibibytes, con su sufijo: «1048576K».
    Kibibytes,
    /// Tipo de partición (código hexadecimal de MBR o identificador de GPT) o UUID.
    Id,
    /// «--timeout=N».
    Timeout,
    /// Etiqueta de XFS, o «--» para quitarla.
    XfsLabel,
    /// Orden «label <etiqueta>» de xfs_db.
    XfsCommand,
}

/// Pieza de una forma de uso.
enum Tok {
    /// Palabra fija.
    Lit(&'static str),
    /// Palabra fija que puede faltar.
    Opt(&'static str),
    /// Una de varias palabras fijas.
    Any(&'static [&'static str]),
    /// Valor obligatorio.
    Val(Kind),
    /// Opción con su valor; puede faltar.
    Flag(&'static str, Kind),
    /// Uno o más valores, hasta el final.
    Rest(Kind),
}

/// Orden ya comprobada: el programa que se ejecuta de verdad y sus argumentos, con las
/// rutas sustituidas por las rutas reales que se han comprobado.
#[derive(Debug, PartialEq, Eq)]
struct Order {
    program: &'static str,
    args: Vec<String>,
}

/// Formas de uso admitidas de cada programa: opciones iniciales que pueden faltar y,
/// después, las formas alternativas. `None` si el programa no admite ninguna.
fn usage(program: &str) -> Option<(&'static [Tok], &'static [&'static [Tok]])> {
    use Kind::*;
    use Tok::*;
    const NONE: &[Tok] = &[];
    const MKFS_LABELLED: &[&[Tok]] = &[&[Lit("-f"), Lit("-q"), Flag("-L", Text), Val(Device)]];
    let forms: &'static [&'static [Tok]] = match program {
        "sfdisk" => {
            return Some((
                &[Opt("--quiet"), Opt("--no-reread"), Opt("--no-tell-kernel")],
                &[
                    // Con la tabla nueva por la entrada estándar.
                    &[Val(Device)],
                    &[Lit("--wipe-partitions"), Lit("always"), Lit("--append"), Val(Device)],
                    &[Lit("-N"), Val(Number), Val(Device)],
                    &[Lit("--delete"), Val(Device), Val(Number)],
                    &[Lit("--part-label"), Val(Device), Val(Number), Val(Word)],
                    &[Lit("--part-type"), Val(Device), Val(Number), Val(Id)],
                    &[Lit("--activate"), Val(Device), Lit("-")],
                    &[Lit("--activate"), Val(Device), Rest(Number)],
                    &[Any(&["--json", "--dump"]), Val(Device)],
                ],
            ))
        }
        "partx" => &[&[Any(&["-u", "-d"]), Val(Device)]],
        "partprobe" => &[&[Val(Device)]],
        "blockdev" => &[&[Any(&["--getsize64", "--rereadpt"]), Val(Device)]],
        "udevadm" => &[&[Lit("settle")], &[Lit("settle"), Val(Timeout)]],
        "wipefs" => &[&[Lit("-a"), Val(Device)]],
        "mkfs.ext4" => &[&[Lit("-F"), Lit("-q"), Flag("-L", Text), Val(Device)]],
        "mkfs.vfat" => &[&[Opt("-I"), Lit("-F"), Lit("32"), Flag("-n", Text), Val(Device)]],
        "mkfs.exfat" => &[&[Lit("-q"), Flag("-L", Text), Val(Device)]],
        "mkfs.ntfs" => &[&[Opt("-F"), Lit("-f"), Lit("-q"), Flag("-L", Text), Val(Device)]],
        "mkfs.btrfs" | "mkfs.xfs" => MKFS_LABELLED,
        "mkswap" => &[&[Flag("-L", Text), Flag("-U", Id), Val(Device)]],
        "swapoff" => &[&[Val(Device)]],
        "umount" => &[&[Val(Unmountable)]],
        "e2fsck" => &[&[Lit("-f"), Any(&["-p", "-n", "-y"]), Val(Device)]],
        "resize2fs" => &[&[Lit("-P"), Val(Device)], &[Val(Device), Val(Kibibytes)]],
        "e2label" | "exfatlabel" => &[&[Val(Device), Val(Word)]],
        "tune2fs" => &[&[Lit("-l"), Val(Device)]],
        "fsck.fat" => &[&[Any(&["-a", "-n"]), Val(Device)]],
        "fatlabel" => &[&[Val(Device), Lit("-r")], &[Val(Device), Val(Word)]],
        "fsck.exfat" => &[&[Any(&["-p", "-n", "-y"]), Val(Device)]],
        "ntfsresize" => &[
            &[Lit("--info"), Lit("-f"), Lit("-f"), Val(Device)],
            &[Lit("-f"), Lit("-f"), Val(Device)],
            &[Lit("-f"), Lit("-f"), Opt("--no-action"), Lit("-s"), Val(Bytes), Val(Device)],
        ],
        "ntfsfix" => &[&[Any(&["-d", "-n"]), Val(Device)]],
        "ntfslabel" => &[&[Lit("-f"), Val(Device), Val(Word)]],
        "btrfs" => &[
            &[Lit("check"), Lit("--readonly"), Opt("--force"), Val(Device)],
            &[Lit("filesystem"), Lit("label"), Val(Place)],
            &[Lit("filesystem"), Lit("label"), Val(Place), Val(Word)],
            &[Lit("filesystem"), Lit("resize"), Lit("max"), Val(Place)],
        ],
        "xfs_repair" => &[&[Opt("-n"), Val(Device)]],
        "xfs_growfs" => &[&[Opt("-n"), Val(Place)]],
        "xfs_db" => &[&[Lit("-x"), Lit("-p"), Lit("xfs_admin"), Lit("-c"), Val(XfsCommand), Val(Device)], &[Lit("-x"), Lit("-c"), Val(XfsCommand), Val(Device)]],
        // Solo se acepta la petición: lo que se ejecuta es xfs_db (véase `check_arguments_with`).
        "xfs_admin" => &[&[Lit("-L"), Val(XfsLabel), Val(Device)]],
        "swaplabel" => &[&[Lit("-L"), Val(Text), Val(Device)]],
        "smartctl" => &[&[Lit("-j"), Lit("-a"), Val(Device)]],
        _ => return None,
    };
    Some((NONE, forms))
}

/// Etiqueta de XFS que xfs_db recibe dentro de una orden suya («label <etiqueta>»): sin
/// espacios, comillas ni barras invertidas, que son lo que su intérprete trata aparte.
fn xfs_label_ok(label: &str) -> bool {
    !label.is_empty() && label.len() <= XFS_LABEL_MAX && !label.starts_with('-') && !label.chars().any(|c| c.is_whitespace() || c.is_control() || "\"'\\".contains(c))
}

/// ¿Tiene `arg` la forma que exige `kind`? De las rutas solo se mira aquí que sean
/// absolutas; a dónde llevan se comprueba después, al resolverlas.
fn fits(kind: Kind, arg: &str) -> bool {
    let digits = |text: &str, max: usize| !text.is_empty() && text.len() <= max && text.bytes().all(|b| b.is_ascii_digit());
    let plain = arg.len() <= MAX_TEXT && !arg.chars().any(char::is_control);
    match kind {
        Kind::Device | Kind::Place | Kind::Unmountable => plain && arg.starts_with('/'),
        Kind::Text => plain,
        Kind::Word => plain && !arg.starts_with('-'),
        Kind::Number => digits(arg, 3),
        Kind::Bytes => digits(arg, 20),
        Kind::Kibibytes => arg.strip_suffix('K').is_some_and(|n| digits(n, 20)),
        Kind::Id => !arg.is_empty() && arg.len() <= 36 && !arg.starts_with('-') && arg.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
        Kind::Timeout => arg.strip_prefix("--timeout=").is_some_and(|n| digits(n, 4)),
        Kind::XfsLabel => arg == "--" || xfs_label_ok(arg),
        Kind::XfsCommand => arg.strip_prefix("label ").is_some_and(|label| label == "--" || xfs_label_ok(label)),
    }
}

/// Compara los argumentos, a partir de `start`, con una forma de uso. Si encajan todos,
/// devuelve la posición y la clase de los que son rutas.
fn match_form(form: &[Tok], args: &[String], start: usize) -> Option<Vec<(usize, Kind)>> {
    let mut paths = Vec::new();
    let mut i = start;
    let word = |i: usize| args.get(i).map(String::as_str);
    let mut value = |kind: Kind, i: usize| -> Option<()> {
        if !fits(kind, word(i)?) {
            return None;
        }
        if matches!(kind, Kind::Device | Kind::Place | Kind::Unmountable) {
            paths.push((i, kind));
        }
        Some(())
    };
    for tok in form {
        match *tok {
            Tok::Lit(text) => {
                if word(i)? != text {
                    return None;
                }
                i += 1;
            }
            Tok::Opt(text) => {
                if word(i) == Some(text) {
                    i += 1;
                }
            }
            Tok::Any(options) => {
                if !options.contains(&word(i)?) {
                    return None;
                }
                i += 1;
            }
            Tok::Val(kind) => {
                value(kind, i)?;
                i += 1;
            }
            Tok::Flag(flag, kind) => {
                if word(i) == Some(flag) {
                    value(kind, i + 1)?;
                    i += 2;
                }
            }
            Tok::Rest(kind) => {
                value(kind, i)?;
                i += 1;
                while i < args.len() {
                    value(kind, i)?;
                    i += 1;
                }
            }
        }
    }
    (i == args.len()).then_some(paths)
}

/// Ruta real de `path` si es un punto de montaje del sistema.
fn mount_point(path: &str) -> Option<PathBuf> {
    let real = std::fs::canonicalize(path).ok()?;
    crate::sys::mounts().iter().any(|m| Path::new(&m.mountpoint) == real).then_some(real)
}

fn not_allowed(program: &str) -> String {
    tr!("Esa forma de usar «{program}» no está permitida.", program = program)
}

/// Comprueba a dónde lleva una ruta y devuelve la ruta real, que es la que recibirá el
/// programa: así lo comprobado y lo usado son lo mismo, aunque la ruta pedida fuese un
/// enlace que alguien pudiera cambiar entre tanto.
fn real_path(program: &str, kind: Kind, path: &str) -> Result<String, String> {
    let mounted = if kind == Kind::Device { None } else { mount_point(path) };
    let real = match mounted {
        Some(real) if kind == Kind::Unmountable && real == Path::new("/") => return Err(not_allowed(program)),
        Some(real) => real,
        None => {
            if let Err(e) = std::fs::symlink_metadata(path) {
                return Err(runner::open_error(path, &e));
            }
            check_device(path).map_err(|_| tr!("«{path}» no es un disco de /dev, así que no se puede usar con «{program}».", path = path, program = program))?
        }
    };
    real.into_os_string().into_string().map_err(|_| tr!("La ruta «{path}» no es válida.", path = path))
}

/// Comprueba los argumentos antes de ejecutar un programa como administrador: solo las
/// formas de uso previstas y ninguna ruta que no sea un disco de /dev (o, donde el
/// programa lo exige, un punto de montaje). Devuelve la orden que hay que ejecutar.
fn check_arguments(program: &str, args: &[String]) -> Result<Order, String> {
    check_arguments_with(program, args, &mut |kind, path| real_path(program, kind, path))
}

/// Como `check_arguments`, con la comprobación de las rutas aparte: `resolve` recibe cada
/// ruta y devuelve la que debe pasarse al programa.
fn check_arguments_with(program: &str, args: &[String], resolve: &mut dyn FnMut(Kind, &str) -> Result<String, String>) -> Result<Order, String> {
    let Some(name) = ALLOWED.iter().copied().find(|allowed| *allowed == program) else {
        return Err(tr!("El programa «{name}» no está permitido.", name = program));
    };
    if let Some(arg) = args.iter().find(|a| a.split(['/', '=', ',']).any(|piece| piece == "..")) {
        return Err(tr!("El argumento «{arg}» no es válido: no se admiten rutas con «..».", arg = arg));
    }
    let (prefix, forms) = usage(name).ok_or_else(|| not_allowed(name))?;
    // Las opciones iniciales son todas palabras fijas que pueden faltar: encajan siempre.
    let start = prefix.iter().fold(0, |i, tok| match tok {
        Tok::Opt(text) if args.get(i).map(String::as_str) == Some(*text) => i + 1,
        _ => i,
    });
    let paths = forms.iter().find_map(|form| match_form(form, args, start)).ok_or_else(|| not_allowed(name))?;
    let mut checked = args.to_vec();
    for (i, kind) in paths {
        checked[i] = resolve(kind, &args[i])?;
    }
    if name == "xfs_admin" {
        // xfs_admin es un guion de shell que vuelve a pasar sus argumentos por `eval`:
        // nunca se ejecuta. Lo único que se le pide, poner o quitar la etiqueta, lo hace
        // xfs_db, que es a quien llamaría el guion; aquí se le llama directamente.
        let [_, label, device] = checked.try_into().map_err(|_| not_allowed(name))?;
        return Ok(Order { program: "xfs_db", args: vec!["-x".into(), "-p".into(), "xfs_admin".into(), "-c".into(), format!("label {label}"), device] });
    }
    Ok(Order { program: name, args: checked })
}

/// ¿Es `path` un ejecutable binario (ELF)? Con privilegios no se ejecutan guiones: un
/// intérprete volvería a interpretar los argumentos por su cuenta.
fn is_native_binary(path: &str) -> bool {
    let mut magic = [0u8; 4];
    File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && magic == *b"\x7fELF"
}

/// Programas (o usos) que solo consultan: si la interfaz desaparece, se cortan.
fn is_query(program: &str, args: &[String], stdin: Option<&str>) -> bool {
    match program {
        "smartctl" | "udevadm" => true,
        "sfdisk" => stdin.is_none() && args.iter().any(|a| matches!(a.as_str(), "--json" | "-J" | "--dump" | "-d" | "--list" | "-l")),
        _ => false,
    }
}

/// ¿Ha cerrado la interfaz su extremo del canal?
fn hung_up(stream: &UnixStream) -> bool {
    let mut fds = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLRDHUP, revents: 0 };
    // SAFETY: `fds` es una única estructura local válida durante la llamada.
    let n = unsafe { libc::poll(&mut fds, 1, 0) };
    n > 0 && fds.revents & (libc::POLLHUP | libc::POLLRDHUP | libc::POLLERR) != 0
}

/// Lee un flujo partiéndolo por «\n» y «\r», sin exigir UTF-8 válido.
fn read_lines(pipe: impl Read, mut f: impl FnMut(&str)) {
    let mut reader = BufReader::new(pipe);
    let mut line: Vec<u8> = Vec::new();
    loop {
        let chunk = match reader.fill_buf() {
            Ok(c) if !c.is_empty() => c.to_vec(),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        reader.consume(chunk.len());
        for byte in chunk {
            if byte == b'\n' || byte == b'\r' {
                if !line.is_empty() {
                    f(String::from_utf8_lossy(&line).trim_end());
                    line.clear();
                }
            } else {
                line.push(byte);
            }
        }
    }
    if !line.is_empty() {
        f(String::from_utf8_lossy(&line).trim_end());
    }
}

/// Como `runner::run_process` (mismo entorno limpio y mismo reparto en líneas), pero
/// conserva el control del programa: `abandon` se consulta tras cada línea y cada
/// [`WATCH_INTERVAL`] sin salida, y si devuelve `true` el programa se termina.
fn run_watched(path: &str, args: &[String], stdin: Option<&str>, on_line: &mut dyn FnMut(&str), abandon: &mut dyn FnMut() -> bool) -> Result<Output, String> {
    let mut child = Command::new(path)
        .args(args)
        .env_clear()
        .env("PATH", runner::BIN_DIRS.join(":"))
        .env("LC_ALL", "C")
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| tr!("No se pudo ejecutar {program}: {error}", program = path, error = e))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let text = text.to_string();
        std::thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }
    let (tx, rx) = std::sync::mpsc::channel::<(bool, String)>();
    let mut readers = Vec::new();
    if let Some(pipe) = child.stderr.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            read_lines(pipe, |l| {
                let _ = tx.send((true, l.to_string()));
            })
        }));
    }
    if let Some(pipe) = child.stdout.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            read_lines(pipe, |l| {
                let _ = tx.send((false, l.to_string()));
            })
        }));
    }
    drop(tx);
    let mut out = Output::default();
    let mut killed = false;
    loop {
        match rx.recv_timeout(WATCH_INTERVAL) {
            Ok((is_err, line)) => {
                on_line(&line);
                let dst = if is_err { &mut out.stderr } else { &mut out.stdout };
                dst.push_str(&line);
                dst.push('\n');
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if !killed && abandon() {
            let _ = child.kill();
            killed = true;
        }
    }
    for reader in readers {
        let _ = reader.join();
    }
    let status = child.wait().map_err(|e| tr!("No se pudo esperar a {program}: {error}", program = path, error = e))?;
    out.code = status.code().unwrap_or(-1);
    Ok(out)
}

fn serve_run(stream: &UnixStream, params: &Value) -> io::Result<()> {
    let fail = |msg: String| send_frame(stream, &json!({ "error": msg }), None);
    let Some(program) = params.get("program").and_then(Value::as_str) else {
        return fail(t("Falta el nombre del programa.").into());
    };
    if !ALLOWED.contains(&program) {
        return fail(tr!("El programa «{name}» no está permitido.", name = program));
    }
    let mut args: Vec<String> = Vec::new();
    match params.get("args") {
        None | Some(Value::Null) => {}
        Some(Value::Array(list)) => {
            for item in list {
                match item.as_str() {
                    Some(text) if !text.contains('\0') => args.push(text.to_string()),
                    _ => return fail(t("Los argumentos del programa no son válidos.").into()),
                }
            }
        }
        Some(_) => return fail(t("Los argumentos del programa no son válidos.").into()),
    }
    let stdin = match params.get("stdin") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.as_str()),
        Some(_) => return fail(t("La entrada del programa no es válida.").into()),
    };
    // Primero se decide si la orden es aceptable; después, si el programa está instalado.
    // A partir de aquí solo se usa lo comprobado: el programa y las rutas reales.
    let Order { program, args } = match check_arguments(program, &args) {
        Ok(order) => order,
        Err(msg) => return fail(msg),
    };
    let path = match resolve_program(program) {
        Ok(p) => p,
        Err(msg) => return fail(msg),
    };
    // Si la interfaz desaparece a media orden, un programa que modifica el disco se deja
    // terminar (cortar una herramienta de particiones a la mitad sería peor); uno que
    // solo consulta se corta, para que el auxiliar no se quede en marcha sin dueño.
    let query = is_query(program, &args, stdin);
    let broken = Cell::new(false);
    let result = run_watched(
        &path,
        &args,
        stdin,
        &mut |line| {
            if !broken.get() && send_frame(stream, &json!({ "line": line }), None).is_err() {
                broken.set(true);
            }
        },
        &mut || {
            if !broken.get() && hung_up(stream) {
                broken.set(true);
            }
            query && broken.get()
        },
    );
    if broken.get() {
        return Err(io::Error::new(io::ErrorKind::BrokenPipe, t("La aplicación ha cerrado la conexión.")));
    }
    match result {
        Ok(out) => send_frame(stream, &json!({ "done": out.code, "stdout": tail(out.stdout, MAX_OUTPUT), "stderr": tail(out.stderr, MAX_OUTPUT) }), None),
        Err(msg) => fail(msg),
    }
}

/// Carpeta bajo la que deben estar los dispositivos.
fn device_root() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = std::env::var_os(TEST_DEVICES_ENV) {
        return PathBuf::from(dir);
    }
    PathBuf::from("/dev")
}

fn is_device(meta: &std::fs::Metadata) -> bool {
    #[cfg(test)]
    if std::env::var_os(TEST_DEVICES_ENV).is_some() && (meta.is_file() || meta.file_type().is_fifo()) {
        return true;
    }
    meta.file_type().is_block_device()
}

/// Comprueba que `path` es un dispositivo de bloques de /dev y devuelve su ruta real.
fn check_device(path: &str) -> Result<PathBuf, String> {
    let real = std::fs::canonicalize(path).map_err(|e| runner::open_error(path, &e))?;
    let refuse = || tr!("Solo se pueden abrir con privilegios los discos de /dev, y «{path}» no lo es.", path = path);
    let root = device_root();
    if !real.starts_with(&root) || real == root {
        return Err(refuse());
    }
    let meta = std::fs::metadata(&real).map_err(|e| runner::open_error(path, &e))?;
    if !is_device(&meta) {
        return Err(refuse());
    }
    Ok(real)
}

/// Abre un dispositivo de bloques con el modo pedido, comprobando también el descriptor
/// ya abierto por si la ruta hubiera cambiado entre la comprobación y la apertura.
fn open_device(path: &str, mode: OpenMode) -> Result<File, String> {
    let real = check_device(path)?;
    let real = real.to_str().ok_or_else(|| tr!("La ruta «{path}» no es válida.", path = path))?;
    let file = runner::open_with(real, mode)?;
    let is_block = file.metadata().map(|m| is_device(&m)).unwrap_or(false);
    if !is_block {
        return Err(tr!("Solo se pueden abrir con privilegios los discos de /dev, y «{path}» no lo es.", path = path));
    }
    Ok(file)
}

fn serve_open(stream: &UnixStream, params: &Value) -> io::Result<()> {
    let fail = |msg: String| send_frame(stream, &json!({ "error": msg }), None);
    let Some(path) = params.get("path").and_then(Value::as_str) else {
        return fail(t("Falta la ruta del dispositivo.").into());
    };
    let flag = |name: &str| params.get(name).and_then(Value::as_bool).unwrap_or(false);
    let mode = OpenMode { write: flag("write"), direct: flag("direct"), exclusive: flag("exclusive") };
    match open_device(path, mode) {
        Ok(file) => send_frame(stream, &json!({ "ok": true }), Some(file.as_raw_fd())),
        Err(msg) => fail(msg),
    }
}

// ───────────────────────────── Lado de la interfaz (usuario) ─────────────────────────────

/// Conexión con el proceso auxiliar. Mientras exista, las órdenes con privilegios no
/// vuelven a pedir la contraseña; al soltarla, el auxiliar termina.
pub struct Helper {
    stream: UnixStream,
    child: Option<Child>,
    broken: bool,
    /// Idioma en el que está escribiendo sus mensajes el auxiliar.
    lang: Lang,
}

/// Explica por qué el auxiliar terminó sin llegar a identificarse.
fn start_error(code: Option<i32>, stderr: &str) -> String {
    let detail: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let detail = detail[detail.len().saturating_sub(3)..].join(" ");
    let lower = detail.to_lowercase();
    match code {
        Some(126) => t("Has cancelado la autorización. Sin ella no se pueden hacer cambios en los discos.").into(),
        Some(127) if lower.contains("authentication agent") => t("No hay ningún agente de autenticación en esta sesión, así que no se puede pedir la contraseña de administrador. Inicia sesión en un escritorio gráfico o instala un agente de polkit y vuelve a intentarlo.").into(),
        Some(127) if lower.contains("not authorized") || detail.is_empty() => t("No se ha concedido la autorización: la contraseña no es correcta o tu usuario no tiene permisos de administrador.").into(),
        Some(127) => tr!("No se ha concedido la autorización de administrador. Detalle: {detail}", detail = detail),
        // Una frase entera por cada caso: con código o por una señal, con detalle o sin él.
        _ => match (code, detail.is_empty()) {
            (Some(c), true) => tr!("El proceso auxiliar no se ha podido iniciar (código {code}).", code = c),
            (Some(c), false) => tr!("El proceso auxiliar no se ha podido iniciar (código {code}). Detalle: {detail}", code = c, detail = detail),
            (None, true) => tr!("El proceso auxiliar no se ha podido iniciar (interrumpido por una señal)."),
            (None, false) => tr!("El proceso auxiliar no se ha podido iniciar (interrumpido por una señal). Detalle: {detail}", detail = detail),
        },
    }
}

/// Recoge en segundo plano lo que el auxiliar escriba por su salida de errores, para
/// poder explicar un fallo de arranque y para que nunca se quede bloqueado escribiendo.
fn collect_stderr(child: &mut Child) -> (Arc<Mutex<String>>, Option<std::thread::JoinHandle<()>>) {
    let text = Arc::new(Mutex::new(String::new()));
    let Some(mut pipe) = child.stderr.take() else {
        return (text, None);
    };
    let shared = Arc::clone(&text);
    let thread = std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut kept = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if kept.len() < MAX_DIAGNOSTIC {
                        kept.push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    (text, Some(thread))
}

/// Espera, como mucho `timeout`, a que llegue algo por el canal (o a que se cierre).
fn wait_readable(stream: &UnixStream, timeout: Duration) -> bool {
    let mut fds = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: `fds` es una única estructura local válida durante la llamada.
    let n = unsafe { libc::poll(&mut fds, 1, timeout.as_millis().min(1000) as libc::c_int) };
    n > 0 && fds.revents != 0
}

/// Termina un auxiliar que no ha llegado a identificarse. Si corre como administrador
/// no se le puede enviar la señal, pero acaba solo al cerrarse el canal.
fn discard(mut child: Child) {
    let _ = child.kill();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// Espera a que el proceso termine, como mucho `wait`. Si no lo hace a tiempo, se deja
/// un hilo esperándolo para que no quede como proceso zombi.
fn reap(mut child: Child, wait: Duration) -> Option<i32> {
    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return None;
            }
            Err(_) => return None,
        }
    }
}

/// Orden que pide la autorización y lanza `exe` como administrador. Se desactiva el
/// agente de texto de pkexec: sin un agente gráfico pediría la contraseña en una consola
/// que el usuario quizá no ve; así termina enseguida y se puede explicar el motivo.
fn pkexec_command(pkexec: &str, exe: &Path) -> Command {
    let mut command = Command::new(pkexec);
    command.arg("--disable-internal-agent").arg(exe);
    command
}

/// Por qué no se ha podido completar el saludo inicial.
enum Greeting {
    /// El canal se cerró sin que llegara nada: el proceso terminó (o no era el auxiliar).
    Closed,
    Failed(String),
}

impl Helper {
    /// Pide autorización de administrador y arranca el auxiliar: `pkexec <exe> --helper
    /// - <id> <idioma>`, con el idioma actual. Espera hasta cinco minutos a que el usuario se autentique. Si el
    /// programa ya se ejecuta como administrador, no se pide nada.
    pub fn start(exe: &Path) -> Result<Helper, String> {
        let exe = exe.canonicalize().map_err(|e| tr!("No se encuentra el ejecutable de la aplicación ({path}): {error}", path = exe.display(), error = e))?;
        let mut command = if effective_uid() == 0 {
            Command::new(&exe)
        } else {
            let pkexec = runner::find_program("pkexec").ok_or_else(|| {
                t("No se puede pedir la autorización de administrador porque falta el programa «pkexec». Instala el paquete «pkexec» (o «policykit-1») y vuelve a intentarlo.").to_string()
            })?;
            pkexec_command(&pkexec, &exe)
        };
        Helper::start_with(&mut command, START_TIMEOUT)
    }

    /// Arranca el auxiliar con la orden indicada, a la que se añaden los argumentos
    /// `--helper - <id> <idioma>` (el idioma actual, para que sus mensajes salgan en el
    /// del usuario) y, como entrada estándar, un extremo del canal. Espera su saludo
    /// como mucho `timeout`. Sirve para lanzarlo sin pedir autorización (como el usuario
    /// actual), por ejemplo en pruebas.
    pub fn start_with(command: &mut Command, timeout: Duration) -> Result<Helper, String> {
        let token = random_hex(TOKEN_LEN / 2)?;
        let lang = i18n::lang();
        let (stream, theirs) = UnixStream::pair().map_err(|e| tr!("No se pudo preparar la comunicación con el proceso auxiliar: {error}", error = e))?;
        let program = command.get_program().to_string_lossy().into_owned();
        let spawned = command
            .arg(HELPER_ARG)
            .arg(INHERITED)
            .arg(&token)
            .arg(lang.code())
            // Una PKEXEC_UID heredada (aplicación abierta ya como administrador) haría que
            // el auxiliar esperase a otro usuario; pkexec fija la suya al lanzarlo.
            .env_remove("PKEXEC_UID")
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn();
        // La orden guarda el extremo del auxiliar; se suelta para que el canal se cierre
        // de verdad cuando el proceso termine.
        command.stdin(Stdio::null());
        let mut child = spawned.map_err(|e| tr!("No se pudo ejecutar {program}: {error}", program = program, error = e))?;
        let (stderr, stderr_thread) = collect_stderr(&mut child);
        // Texto de error cuando el proceso ha terminado sin identificarse.
        let ended = |code: Option<i32>| {
            // Se da un momento a que llegue todo lo que escribió antes de terminar.
            if let Some(thread) = &stderr_thread {
                let until = Instant::now() + Duration::from_millis(500);
                while !thread.is_finished() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let text = stderr.lock().unwrap_or_else(|e| e.into_inner()).clone();
            start_error(code, &text)
        };
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            let ready = wait_readable(&stream, deadline.saturating_duration_since(now).min(Duration::from_millis(100)));
            if ready {
                return match greet(&stream, &token) {
                    Ok(()) => Ok(Helper { stream, child: Some(child), broken: false, lang }),
                    Err(Greeting::Failed(msg)) => {
                        drop(stream);
                        discard(child);
                        Err(msg)
                    }
                    Err(Greeting::Closed) => {
                        drop(stream);
                        // Sin canal, el proceso está terminando; se espera su código.
                        let until = Instant::now() + Duration::from_secs(3);
                        loop {
                            match child.try_wait() {
                                Ok(Some(status)) => break Err(ended(status.code())),
                                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
                                _ => {
                                    discard(child);
                                    break Err(t("El proceso auxiliar ha cerrado la comunicación sin identificarse. Vuelve a intentarlo.").into());
                                }
                            }
                        }
                    }
                };
            }
            match child.try_wait() {
                // Si ya había saludado antes de terminar, el canal se ve legible en la
                // siguiente vuelta; aquí solo se llega sin nada que leer.
                Ok(Some(status)) if !wait_readable(&stream, Duration::ZERO) => return Err(ended(status.code())),
                Ok(_) => {}
                Err(e) => {
                    discard(child);
                    return Err(tr!("No se pudo comprobar el estado del proceso auxiliar: {error}", error = e));
                }
            }
            if Instant::now() >= deadline {
                discard(child);
                return Err(t("No se ha recibido la autorización a tiempo. Vuelve a intentarlo.").into());
            }
        }
    }

    /// Idioma en el que escribe sus mensajes el auxiliar.
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// Cambia el idioma del auxiliar ya en marcha. Devuelve si lo ha aceptado.
    pub fn set_lang(&mut self, lang: Lang) -> bool {
        if self.broken {
            return false;
        }
        let _ = self.stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
        let reply = self.send(&json!({ "lang": lang.code() })).and_then(|_| self.receive());
        let _ = self.stream.set_read_timeout(None);
        match reply {
            Ok((reply, _)) if reply.get("ok").is_some() => {
                self.lang = lang;
                true
            }
            Ok(_) => false,
            Err(_) => {
                self.broken = true;
                false
            }
        }
    }

    /// Indica si el auxiliar sigue en marcha y responde.
    pub fn alive(&mut self) -> bool {
        if self.broken {
            return false;
        }
        if let Some(child) = self.child.as_mut() {
            if !matches!(child.try_wait(), Ok(None)) {
                self.broken = true;
                return false;
            }
        }
        let _ = self.stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
        let pong = self.send(&json!({ "ping": true })).and_then(|_| self.receive());
        let _ = self.stream.set_read_timeout(None);
        match pong {
            Ok((reply, _)) if reply.get("pong").is_some() => true,
            _ => {
                self.broken = true;
                false
            }
        }
    }

    /// Cierra la conexión y espera unos segundos a que el auxiliar termine. Devuelve su
    /// código de salida si ha terminado en ese plazo.
    pub fn close(mut self) -> Option<i32> {
        self.shutdown(Duration::from_secs(5))
    }

    fn shutdown(&mut self, wait: Duration) -> Option<i32> {
        self.broken = true;
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        reap(self.child.take()?, wait)
    }

    fn send(&mut self, msg: &Value) -> Result<(), String> {
        if self.broken {
            return Err(t(LOST).into());
        }
        send_frame(&self.stream, msg, None).map_err(|_| {
            self.broken = true;
            t(LOST).to_string()
        })
    }

    fn receive(&mut self) -> Result<(Value, Option<OwnedFd>), String> {
        match recv_frame(&self.stream) {
            Ok(Some(frame)) => Ok(frame),
            _ => {
                self.broken = true;
                Err(t(LOST).into())
            }
        }
    }

    /// Respuesta que no encaja con el protocolo: la conexión deja de ser fiable.
    fn unexpected(&mut self) -> String {
        self.broken = true;
        t("El proceso auxiliar ha dado una respuesta inesperada. Vuelve a intentarlo; se pedirá de nuevo la autorización.").into()
    }

    /// Pide al auxiliar que abra un dispositivo y recibe el descriptor ya abierto.
    fn open_remote(&mut self, path: &str, mode: OpenMode) -> Result<File, String> {
        self.send(&json!({ "open": { "path": path, "write": mode.write, "direct": mode.direct, "exclusive": mode.exclusive } }))?;
        let (reply, fd) = self.receive()?;
        if let Some(error) = reply.get("error").and_then(Value::as_str) {
            return Err(error.to_string());
        }
        match fd {
            Some(fd) if reply.get("ok").and_then(Value::as_bool) == Some(true) => Ok(File::from(fd)),
            _ => Err(self.unexpected()),
        }
    }
}

/// Lee el saludo del auxiliar y comprueba que repite el identificador de este arranque.
fn greet(stream: &UnixStream, token: &str) -> Result<(), Greeting> {
    let failed = |e: io::Error| {
        Greeting::Failed(match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => t("El proceso auxiliar no ha respondido. Vuelve a intentarlo.").to_string(),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => t("El proceso auxiliar ha respondido algo que no se entiende, así que se ha descartado. Vuelve a intentarlo.").to_string(),
            _ => tr!("No se pudo establecer la comunicación con el proceso auxiliar: {error}", error = e),
        })
    };
    stream.set_read_timeout(Some(HELLO_TIMEOUT)).map_err(failed)?;
    let hello = match recv_frame(stream) {
        Ok(Some((value, _))) => value,
        Ok(None) => return Err(Greeting::Closed),
        Err(e) => return Err(failed(e)),
    };
    let matches = hello.get("hello").and_then(Value::as_str).map(|theirs| same_token(theirs, token)).unwrap_or(false);
    if !matches {
        let msg = t("El proceso auxiliar no se ha identificado correctamente, así que se ha descartado por seguridad. Vuelve a intentarlo.");
        let _ = send_frame(stream, &json!({ "error": t("identificación incorrecta") }), None);
        return Err(Greeting::Failed(msg.into()));
    }
    send_frame(stream, &json!({ "ok": true }), None).map_err(failed)?;
    stream.set_read_timeout(None).map_err(failed)
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.shutdown(Duration::from_millis(500));
    }
}

/// ¿Hay que pedir al auxiliar que abra `path`? Solo lo que está bajo /dev; el resto
/// (archivos de imagen) lo abre la propia aplicación, como el usuario.
fn needs_privileges(path: &str) -> bool {
    match std::fs::canonicalize(path) {
        Ok(real) => real.starts_with("/dev"),
        Err(_) => Path::new(path).starts_with("/dev"),
    }
}

impl Runner for Helper {
    fn run(&mut self, program: &str, args: &[String], stdin: Option<&str>, on_line: &mut dyn FnMut(&str)) -> Result<Output, String> {
        if UNPRIVILEGED.contains(&program) {
            return runner::Local.run(program, args, stdin, on_line);
        }
        self.send(&json!({ "run": { "program": program, "args": args, "stdin": stdin } }))?;
        loop {
            let (reply, _) = self.receive()?;
            if let Some(line) = reply.get("line").and_then(Value::as_str) {
                on_line(line);
            } else if let Some(code) = reply.get("done").and_then(Value::as_i64) {
                let text = |key: &str| reply.get(key).and_then(Value::as_str).unwrap_or("").to_string();
                return Ok(Output { code: code as i32, stdout: text("stdout"), stderr: text("stderr") });
            } else if let Some(error) = reply.get("error").and_then(Value::as_str) {
                return Err(error.to_string());
            } else {
                return Err(self.unexpected());
            }
        }
    }

    fn open(&mut self, path: &str, mode: OpenMode) -> Result<File, String> {
        if needs_privileges(path) {
            self.open_remote(path, mode)
        } else {
            runner::open_with(path, mode)
        }
    }
}

/// Para las pruebas del resto del motor: falla si la aplicación envía una orden que el
/// auxiliar rechazaría por su forma. Las rutas se dan por buenas tal cual.
#[cfg(test)]
pub(crate) fn assert_sendable(program: &str, args: &[String]) {
    if UNPRIVILEGED.contains(&program) {
        return;
    }
    if let Err(e) = check_arguments_with(program, args, &mut |_, path| Ok(path.to_string())) {
        panic!("el auxiliar rechazaría «{program} {}»: {e}", args.join(" "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::ExitStatusExt;

    /// Nombre completo de la prueba que hace de proceso auxiliar.
    const CHILD_TEST: &str = "helper::tests::helper_child";
    const BAD_TOKEN_ENV: &str = "DISKNOVA_TEST_BAD_TOKEN";

    /// No es una prueba en sí: cuando el binario de pruebas se lanza con `--helper -
    /// <id> <idioma>` se convierte en el proceso auxiliar (sin privilegios).
    #[test]
    fn helper_child() {
        let args: Vec<String> = std::env::args().collect();
        let Some(pos) = args.iter().position(|a| a == HELPER_ARG) else {
            return;
        };
        let (Some(channel), Some(token)) = (args.get(pos + 1), args.get(pos + 2)) else {
            std::process::exit(2);
        };
        let token = if std::env::var_os(BAD_TOKEN_ENV).is_some() { "0".repeat(TOKEN_LEN) } else { token.clone() };
        std::process::exit(serve_in(channel, &token, args.get(pos + 3).map(String::as_str)));
    }

    /// Orden que relanza este mismo binario de pruebas como auxiliar.
    fn child_command() -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1", "--"]);
        c
    }

    fn start() -> Helper {
        Helper::start_with(&mut child_command(), Duration::from_secs(30)).expect("el auxiliar de pruebas debe arrancar")
    }

    /// Auxiliar para el que los archivos normales de `dir` hacen de discos.
    fn start_in(dir: &TempDir) -> Helper {
        let mut command = child_command();
        command.env(TEST_DEVICES_ENV, &dir.0);
        Helper::start_with(&mut command, Duration::from_secs(30)).expect("el auxiliar de pruebas debe arrancar")
    }

    /// Lanza el auxiliar a mano, sin `start_with`, con el canal como entrada estándar y
    /// los ajustes que haga `configure`. Devuelve nuestro extremo, el proceso y lo que
    /// escribió por su salida de errores cuando termine.
    fn spawn_raw(configure: impl FnOnce(&mut Command)) -> (UnixStream, Child) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut command = child_command();
        command.args([HELPER_ARG, INHERITED, &random_hex(TOKEN_LEN / 2).unwrap()]);
        command.stdin(Stdio::from(OwnedFd::from(theirs))).stdout(Stdio::null()).stderr(Stdio::piped());
        configure(&mut command);
        let child = command.spawn().unwrap();
        (ours, child)
    }

    /// Espera al proceso y devuelve su código y su salida de errores.
    fn finish(child: Child) -> (Option<i32>, String) {
        let out = child.wait_with_output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    }

    /// Primer dispositivo de bloques de /dev, si hay alguno. Solo se usa su nombre y
    /// sus metadatos: nunca se abre.
    fn some_block_device() -> Option<String> {
        let mut names: Vec<String> = std::fs::read_dir("/dev")
            .ok()?
            .flatten()
            .filter(|e| e.metadata().map(|m| m.file_type().is_block_device()).unwrap_or(false))
            .filter_map(|e| e.path().to_str().map(str::to_string))
            .collect();
        names.sort();
        names.into_iter().next()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// Disco de mentira para las pruebas en las que solo importa la forma de la orden.
    const DISK: &str = "/dev/disco-de-prueba";

    /// Comprueba solo la forma de una orden: las rutas se dan por buenas tal cual.
    fn shape(program: &str, args: &[&str]) -> Result<Order, String> {
        check_arguments_with(program, &strings(args), &mut |_, path| Ok(path.to_string()))
    }

    /// Imagen vacía que hace de disco dentro de `dir`.
    fn blank_disk(dir: &TempDir, name: &str) -> String {
        let image = dir.file(name);
        File::create(&image).unwrap().set_len(64 * 1024 * 1024).unwrap();
        image
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("disknova-helper-{tag}-{}", random_hex(6).unwrap()));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn file(&self, name: &str) -> String {
            self.0.join(name).to_str().unwrap().to_string()
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn allowed_list_is_sane() {
        for (i, name) in ALLOWED.iter().enumerate() {
            assert!(!name.is_empty() && !name.contains('/') && !name.starts_with('.'), "{name}");
            assert!(!ALLOWED[..i].contains(name), "repetido: {name}");
            // Ningún programa sin formas de uso declaradas: sin ellas no hay nada que aceptar.
            assert!(usage(name).is_some_and(|(_, forms)| !forms.is_empty()), "sin formas de uso: {name}");
        }
        for name in ["sfdisk", "wipefs", "mkfs.ext4", "mkfs.vfat", "e2fsck", "resize2fs", "ntfsresize", "btrfs", "smartctl", "umount", "swapoff"] {
            assert!(ALLOWED.contains(&name), "falta {name}");
        }
        // Ni intérpretes, ni programas generales, ni los que la aplicación no usa.
        for name in ["sh", "bash", "rm", "dd", "cat", "mount", "chmod", "pkexec", "swapon", "sgdisk", "lsblk", "blkid", "sync", "xfs_io"] {
            assert!(!ALLOWED.contains(&name), "sobra {name}");
            assert!(usage(name).is_none(), "{name}");
        }
    }

    #[test]
    fn program_resolution() {
        if runner::find_program("sfdisk").is_some() {
            assert!(resolve_program("sfdisk").unwrap().ends_with("/sfdisk"));
        }
        for bad in ["rm", "sh", "lsblk", "/usr/bin/sfdisk", "../bin/sfdisk", "./sfdisk", "sfdisk ", "", "SFDISK"] {
            let e = resolve_program(bad).unwrap_err();
            assert!(e.contains("no está permitido"), "{bad}: {e}");
        }
    }

    #[test]
    fn only_native_binaries_are_run() {
        assert!(is_native_binary(std::env::current_exe().unwrap().to_str().unwrap()));
        let dir = TempDir::new("guion");
        let script = dir.file("xfs_admin");
        std::fs::write(&script, "#!/bin/sh\neval echo \"$@\"\n").unwrap();
        let empty = dir.file("vacio");
        std::fs::write(&empty, "").unwrap();
        for path in [script.as_str(), empty.as_str(), dir.0.to_str().unwrap(), &dir.file("no-existe")] {
            assert!(!is_native_binary(path), "{path}");
        }
        // Todo lo instalado de la lista que llega a ejecutarse es un binario; el único
        // guion conocido, xfs_admin, se rechaza al resolverlo si alguien lo intentara.
        for name in ALLOWED {
            match (runner::find_program(name), *name) {
                (None, _) => {}
                (Some(_), "xfs_admin") => assert!(resolve_program(name).unwrap_err().contains("no es un programa binario")),
                (Some(path), _) => assert!(is_native_binary(&path), "{path} no es un binario"),
            }
        }
    }

    #[test]
    fn tokens() {
        let a = random_hex(TOKEN_LEN / 2).unwrap();
        let b = random_hex(TOKEN_LEN / 2).unwrap();
        assert!(valid_token(&a) && valid_token(&b));
        assert_ne!(a, b);
        assert!(same_token(&a, &a) && !same_token(&a, &b) && !same_token(&a, &a[1..]));
        assert!(!valid_token("abc") && !valid_token(&"g".repeat(32)) && !valid_token(&"a".repeat(33)));
    }

    #[test]
    fn tail_keeps_the_end() {
        assert_eq!(tail("corto".into(), 10), "corto");
        let t = tail("aaaa€fin".into(), 5);
        assert!(t.ends_with("\nfin"), "{t}");
        let t = tail("0123456789".into(), 4);
        assert!(t.ends_with("\n6789"));
    }

    #[test]
    fn frames_round_trip() {
        let (a, b) = UnixStream::pair().unwrap();
        let big = "ñ".repeat(300_000);
        let writer = {
            let big = big.clone();
            std::thread::spawn(move || {
                send_frame(&a, &json!({ "n": 1 }), None).unwrap();
                send_frame(&a, &json!({ "texto": big }), None).unwrap();
                send_frame(&a, &json!({ "n": 3 }), None).unwrap();
            })
        };
        let (v, fd) = recv_frame(&b).unwrap().unwrap();
        assert_eq!(v["n"], 1);
        assert!(fd.is_none());
        assert_eq!(recv_frame(&b).unwrap().unwrap().0["texto"].as_str().unwrap(), big);
        assert_eq!(recv_frame(&b).unwrap().unwrap().0["n"], 3);
        writer.join().unwrap();
        // Con el otro extremo cerrado, el final es limpio.
        assert!(recv_frame(&b).unwrap().is_none());
    }

    #[test]
    fn bad_frames_are_errors() {
        // Longitud absurda.
        let (mut a, b) = UnixStream::pair().unwrap();
        a.write_all(&u32::MAX.to_le_bytes()).unwrap();
        assert_eq!(recv_frame(&b).unwrap_err().kind(), io::ErrorKind::InvalidData);
        // JSON incorrecto.
        let (mut a, b) = UnixStream::pair().unwrap();
        a.write_all(&3u32.to_le_bytes()).unwrap();
        a.write_all(b"{no").unwrap();
        assert_eq!(recv_frame(&b).unwrap_err().kind(), io::ErrorKind::InvalidData);
        // Mensaje cortado a la mitad.
        let (mut a, b) = UnixStream::pair().unwrap();
        a.write_all(&10u32.to_le_bytes()).unwrap();
        a.write_all(b"{\"a\"").unwrap();
        drop(a);
        assert_eq!(recv_frame(&b).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn descriptor_travels_with_frame() {
        let dir = TempDir::new("fd");
        let path = dir.file("dato.txt");
        std::fs::write(&path, "contenido de prueba").unwrap();
        let (a, b) = UnixStream::pair().unwrap();
        send_frame(&a, &json!({ "antes": true }), None).unwrap();
        {
            let file = File::open(&path).unwrap();
            send_frame(&a, &json!({ "ok": true }), Some(file.as_raw_fd())).unwrap();
            // Este descriptor se cierra aquí; el receptor conserva su copia.
        }
        send_frame(&a, &json!({ "despues": true }), None).unwrap();

        let (v, fd) = recv_frame(&b).unwrap().unwrap();
        assert!(v["antes"].as_bool().unwrap() && fd.is_none());
        let (v, fd) = recv_frame(&b).unwrap().unwrap();
        assert_eq!(v["ok"], true);
        let mut file = File::from(fd.expect("debe llegar el descriptor"));
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "contenido de prueba");
        // Es el mismo archivo abierto: se puede volver al principio y releer.
        file.seek(SeekFrom::Start(0)).unwrap();
        text.clear();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "contenido de prueba");
        // El descriptor recibido no se hereda en los programas que se lancen.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags & libc::FD_CLOEXEC != 0);
        let (v, fd) = recv_frame(&b).unwrap().unwrap();
        assert!(v["despues"].as_bool().unwrap() && fd.is_none());
    }

    #[test]
    fn peer_is_ourselves() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert_eq!(peer_uid(&a).unwrap(), effective_uid());
    }

    #[test]
    fn only_block_devices_are_opened() {
        let dir = TempDir::new("dev");
        let plain = dir.file("normal.img");
        std::fs::write(&plain, vec![0u8; 4096]).unwrap();
        let link = dir.file("enlace");
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        for path in [plain.as_str(), link.as_str(), "/dev/null", "/dev", "/dev/", "/dev/../etc/hostname", "/etc/hostname", "/dev/shm", "/proc/self/mem"] {
            let e = check_device(path).unwrap_err();
            assert!(e.contains("Solo se pueden abrir"), "{path}: {e}");
            assert!(open_device(path, OpenMode::READ).is_err());
        }
        let e = check_device("/dev/no-existe-disknova").unwrap_err();
        assert!(e.contains("ya no está conectado"), "{e}");
    }

    #[test]
    fn start_errors_are_explained() {
        assert!(start_error(Some(126), "").contains("cancelado"));
        assert!(start_error(Some(126), "Error executing command as another user: Request dismissed").contains("cancelado"));
        assert!(start_error(Some(127), "Error executing command as another user: No authentication agent found.").contains("agente de autenticación"));
        assert!(start_error(Some(127), "Error executing command as another user: Not authorized\n\nThis incident has been reported.").contains("No se ha concedido"));
        assert!(start_error(Some(127), "").contains("No se ha concedido"));
        let e = start_error(Some(127), "otra cosa rara");
        assert!(e.contains("otra cosa rara"));
        let e = start_error(Some(1), "uno\ndos\n\ntres\ncuatro\n");
        assert!(e.contains("código 1") && e.contains("dos tres cuatro") && !e.contains("uno"), "{e}");
        assert!(start_error(None, "").contains("señal"));
    }

    #[test]
    fn runs_allowed_program() {
        if runner::find_program("sfdisk").is_none() {
            return;
        }
        let dir = TempDir::new("run");
        let image = blank_disk(&dir, "disco.img");
        let mut h = start_in(&dir);
        assert!(h.alive());
        // Un código de salida distinto de 0 no es un error del auxiliar.
        let out = h.run("sfdisk", &strings(&["--dump", &image]), None, &mut |_| {}).unwrap();
        assert!(!out.ok());
        assert!(!out.stderr.is_empty());
        assert!(h.run("sfdisk", &strings(&["--quiet", &image]), Some("label: gpt\n"), &mut |_| {}).unwrap().ok());
        let mut lines = Vec::new();
        let out = h.run("sfdisk", &strings(&["--dump", &image]), None, &mut |l| lines.push(l.to_string())).unwrap();
        assert!(out.ok(), "{}", out.message());
        assert!(out.stdout.contains("label: gpt"), "{}", out.stdout);
        assert_eq!(lines.join("\n") + "\n", out.stdout);
        assert!(h.alive());
        assert_eq!(h.close(), Some(0));
    }

    #[test]
    fn streams_lines_in_order() {
        if runner::find_program("sfdisk").is_none() {
            return;
        }
        let dir = TempDir::new("lineas");
        let image = blank_disk(&dir, "disco.img");
        let mut h = start_in(&dir);
        let script: String = std::iter::once("label: gpt\n".to_string()).chain((0..12).map(|_| "size=2048\n".to_string())).collect();
        assert!(h.run("sfdisk", &strings(&["--quiet", &image]), Some(&script), &mut |_| {}).unwrap().ok());
        let mut lines = Vec::new();
        let out = h.run("sfdisk", &strings(&["--dump", &image]), None, &mut |l| lines.push(l.to_string())).unwrap();
        assert!(out.ok());
        assert!(lines.len() > 10, "solo {} líneas", lines.len());
        let expected: Vec<&str> = out.stdout.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines, expected);
        // Varias órdenes seguidas por la misma conexión.
        for _ in 0..20 {
            assert!(h.run("sfdisk", &strings(&["--json", &image]), None, &mut |_| {}).unwrap().ok());
        }
    }

    #[test]
    fn rejects_other_programs() {
        let dir = TempDir::new("otros");
        let image = blank_disk(&dir, "disco.img");
        let mut h = start_in(&dir);
        for bad in ["rm", "sh", "dd", "blkid", "sync", "swapon", "/usr/bin/sfdisk", "../../bin/sh", "./sfdisk", "", "sfdisk\0"] {
            let mut called = false;
            let e = h.run(bad, &strings(&["--dump", &image]), None, &mut |_| called = true).unwrap_err();
            assert!(e.contains("no está permitido"), "{bad:?}: {e}");
            assert!(!called);
        }
        // El rechazo no rompe la conexión.
        assert!(h.alive());
        if runner::find_program("sfdisk").is_some() {
            assert!(h.run("sfdisk", &strings(&["--dump", &image]), None, &mut |_| {}).is_ok());
        }
    }

    #[test]
    fn unknown_requests_get_an_error() {
        let mut h = start();
        h.send(&json!({ "format_everything": true })).unwrap();
        let (reply, _) = h.receive().unwrap();
        assert!(reply["error"].as_str().unwrap().contains("desconocida"));
        h.send(&json!({ "run": { "program": "sfdisk", "args": "--version" } })).unwrap();
        let (reply, _) = h.receive().unwrap();
        assert!(reply["error"].as_str().unwrap().contains("argumentos"));
        h.send(&json!({ "open": {} })).unwrap();
        let (reply, _) = h.receive().unwrap();
        assert!(reply["error"].as_str().unwrap().contains("ruta"));
        assert!(h.alive());
    }

    #[test]
    fn garbage_ends_the_helper() {
        let mut h = start();
        let mut raw = &h.stream;
        raw.write_all(&5u32.to_le_bytes()).unwrap();
        raw.write_all(b"basur").unwrap();
        let (reply, _) = h.receive().unwrap();
        assert!(reply["error"].as_str().unwrap().contains("ilegible"));
        assert_eq!(h.close(), Some(2));
    }

    #[test]
    fn wrong_token_is_rejected() {
        let mut command = child_command();
        command.env(BAD_TOKEN_ENV, "1");
        let e = match Helper::start_with(&mut command, Duration::from_secs(30)) {
            Ok(_) => panic!("un auxiliar con el token equivocado no debe aceptarse"),
            Err(e) => e,
        };
        assert!(e.contains("no se ha identificado"), "{e}");
    }

    #[test]
    fn closes_cleanly() {
        let h = start();
        assert_eq!(h.close(), Some(0));
        // También al soltarlo sin más: el proceso termina solo.
        let mut h = start();
        let pid = h.child.as_ref().unwrap().id();
        assert!(h.alive());
        drop(h);
        let until = Instant::now() + Duration::from_secs(5);
        while Path::new(&format!("/proc/{pid}")).exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn detects_dead_helper() {
        let mut h = start();
        assert!(h.alive());
        let child = h.child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!h.alive());
        let e = h.run("sfdisk", &strings(&["--version"]), None, &mut |_| {}).unwrap_err();
        assert!(e.contains("perdido la conexión"), "{e}");
        assert!(h.open("/dev/null", OpenMode::READ).is_err());
    }

    // ── Canal heredado e identidad ──

    #[test]
    fn serve_refuses_bad_arguments() {
        let token = random_hex(TOKEN_LEN / 2).unwrap();
        // Ya no se admite ninguna ruta de socket, ni un identificador mal formado.
        assert_eq!(serve("/tmp/da-igual.sock", &token), 2);
        assert_eq!(serve("relativo.sock", &token), 2);
        assert_eq!(serve("", &token), 2);
        assert_eq!(serve(INHERITED, "corto"), 2);
    }

    #[test]
    fn language_can_change_while_running() {
        let mut h = start();
        // Arranca con el idioma de la aplicación.
        assert_eq!(h.lang(), i18n::lang());
        for lang in [Lang::Ja, Lang::En, Lang::Es] {
            assert!(h.set_lang(lang));
            assert_eq!(h.lang(), lang);
        }
        // Un código que no existe se rechaza y no rompe la conversación.
        h.send(&json!({ "lang": "xx" })).unwrap();
        let (reply, _) = h.receive().unwrap();
        assert!(reply.get("error").is_some(), "{reply}");
        h.send(&json!({ "lang": 7 })).unwrap();
        let (reply, _) = h.receive().unwrap();
        assert!(reply.get("error").is_some(), "{reply}");
        assert_eq!(h.lang(), Lang::Es);
        assert!(h.alive());
        assert_eq!(h.close(), Some(0));
    }

    #[test]
    fn stdin_must_be_the_channel() {
        // Lanzado a mano, sin el socket de la aplicación como entrada, no hace nada.
        for stdin in [Stdio::null(), Stdio::piped()] {
            let (_ours, child) = spawn_raw(|c| {
                c.stdin(stdin);
            });
            let (code, text) = finish(child);
            assert_eq!(code, Some(1), "{text}");
            assert!(text.contains("no es el canal de la aplicación"), "{text}");
        }
        let dir = TempDir::new("stdin-file");
        let plain = dir.file("archivo");
        std::fs::write(&plain, "x").unwrap();
        let (_ours, child) = spawn_raw(|c| {
            c.stdin(File::open(&plain).unwrap());
        });
        assert_eq!(finish(child).0, Some(1));
    }

    #[test]
    fn identity_is_checked() {
        assert!(check_identity(1000, 1000).is_ok());
        assert!(check_identity(0, 0).is_ok());
        for (peer, invoker) in [(1000, 0), (0, 1000), (1000, 1001), (u32::MAX, 0)] {
            let e = check_identity(peer, invoker).unwrap_err();
            assert!(e.contains("no es el usuario"), "{e}");
        }
    }

    #[test]
    fn other_invoker_is_refused() {
        // El canal lo ha creado este usuario, pero la autorización la pidió otro.
        let other = (effective_uid() + 1).to_string();
        let (ours, child) = spawn_raw(|c| {
            c.env("PKEXEC_UID", &other);
        });
        let (code, text) = finish(child);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("no es el usuario que ha pedido la autorización"), "{text}");
        // No ha llegado ni a saludar.
        assert!(recv_frame(&ours).unwrap().is_none());
        // Una variable que no es un número tampoco vale.
        let (_ours, child) = spawn_raw(|c| {
            c.env("PKEXEC_UID", "root");
        });
        let (code, text) = finish(child);
        assert_eq!(code, Some(1));
        assert!(text.contains("PKEXEC_UID"), "{text}");
    }

    #[test]
    fn inherited_pkexec_uid_is_dropped() {
        // Una aplicación abierta ya como administrador hereda PKEXEC_UID del usuario
        // que la abrió; el auxiliar que lanza no debe verla.
        let mut command = child_command();
        command.env("PKEXEC_UID", (effective_uid() + 1).to_string());
        let mut h = Helper::start_with(&mut command, Duration::from_secs(30)).expect("debe arrancar pese a la variable heredada");
        assert!(h.alive());
        assert_eq!(h.close(), Some(0));
    }

    #[test]
    fn nothing_to_hijack() {
        let h = start();
        let pid = h.child.as_ref().unwrap().id();
        // En la línea de órdenes no hay ninguna ruta de socket: solo «--helper - <id>
        // <idioma>».
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let args: Vec<String> = cmdline.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        let pos = args.iter().position(|a| a == HELPER_ARG).unwrap();
        assert_eq!(args[pos + 1], INHERITED);
        assert!(valid_token(&args[pos + 2]));
        assert_eq!(args[pos + 3], i18n::lang().code());
        assert!(args[pos + 4..].iter().all(String::is_empty), "{args:?}");
        assert!(args[pos..].iter().all(|a| !a.contains('/')), "{args:?}");
        // El canal no tiene nombre: nadie más puede conectarse a él.
        assert!(h.stream.local_addr().unwrap().is_unnamed());
        assert!(h.stream.peer_addr().unwrap().is_unnamed());
        // El auxiliar ya no tiene el canal como entrada estándar y trabaja en una
        // carpeta vacía que ya no existe.
        assert_eq!(std::fs::read_link(format!("/proc/{pid}/fd/0")).unwrap(), Path::new("/dev/null"));
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).unwrap();
        assert!(cwd.to_string_lossy().ends_with("(deleted)"), "{cwd:?}");
    }

    #[test]
    fn channel_closes_with_the_helper() {
        // Nuestro proceso no conserva el extremo del auxiliar: si este muere, se nota al
        // instante en vez de esperar para siempre.
        let mut h = start();
        let child = h.child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        h.stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let t = Instant::now();
        match recv_frame(&h.stream) {
            Ok(None) => {}
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::ConnectionReset, "{e}"),
            Ok(Some(frame)) => panic!("no debía llegar nada: {frame:?}"),
        }
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn pkexec_is_asked_without_text_agent() {
        let command = pkexec_command("/usr/bin/pkexec", Path::new("/usr/bin/disknova"));
        assert_eq!(command.get_program(), "/usr/bin/pkexec");
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, ["--disable-internal-agent", "/usr/bin/disknova"]);
    }

    // ── Arranque ──

    #[test]
    fn start_failures() {
        // Un programa que termina sin identificarse.
        let e = Helper::start_with(Command::new("/bin/sh").args(["-c", "echo algo ha fallado >&2; exit 3", "sh"]), Duration::from_secs(30)).err().unwrap();
        assert!(e.contains("código 3") && e.contains("algo ha fallado"), "{e}");
        // Los códigos de pkexec se traducen.
        let e = Helper::start_with(Command::new("/bin/sh").args(["-c", "exit 126", "sh"]), Duration::from_secs(30)).err().unwrap();
        assert!(e.contains("cancelado"), "{e}");
        let e = Helper::start_with(Command::new("/bin/sh").args(["-c", "echo 'Error executing command as another user: No authentication agent found.' >&2; exit 127", "sh"]), Duration::from_secs(30)).err().unwrap();
        assert!(e.contains("agente de autenticación"), "{e}");
        // Un programa que no existe.
        let e = Helper::start_with(&mut Command::new("/no/existe/disknova"), Duration::from_secs(30)).err().unwrap();
        assert!(e.contains("No se pudo ejecutar"), "{e}");
        // Un programa que nunca se identifica agota el plazo.
        let t = Instant::now();
        let e = Helper::start_with(Command::new("/bin/sh").args(["-c", "exec sleep 20", "sh"]), Duration::from_millis(300)).err().unwrap();
        assert!(e.contains("a tiempo"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn bad_greetings_fail_fast_and_clearly() {
        // Algo que no es un mensaje.
        let e = Helper::start_with(Command::new("/bin/sh").args(["-c", "printf '\\377\\377\\377\\377' >&0; exec sleep 20", "sh"]), Duration::from_secs(30)).err().unwrap();
        assert!(e.contains("no se entiende"), "{e}");
        // Un mensaje que empieza y no termina: no se espera más que el plazo del saludo.
        let t = Instant::now();
        let e = Helper::start_with(Command::new("/bin/sh").args(["-c", "printf '\\020\\000\\000\\000ab' >&0; exec sleep 20", "sh"]), Duration::from_secs(30)).err().unwrap();
        assert!(e.contains("no ha respondido"), "{e}");
        assert!(!e.contains("os error"), "{e}");
        assert!(t.elapsed() < HELLO_TIMEOUT + Duration::from_secs(3), "{:?}", t.elapsed());
        // Cierra la entrada sin decir nada y sigue vivo.
        let t = Instant::now();
        let e = Helper::start_with(Command::new("/bin/sh").args(["-c", "exec 0<&-; exec sleep 20", "sh"]), Duration::from_secs(30)).err().unwrap();
        assert!(e.contains("sin identificarse"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    // ── Argumentos ──

    fn refused(program: &str, args: &[&str]) -> String {
        match check_arguments(program, &strings(args)) {
            Ok(order) => panic!("debía rechazarse: {program} {args:?} ({order:?})"),
            Err(e) => e,
        }
    }

    /// Como `refused`, pero dando por buena cualquier ruta: se rechaza por la forma.
    fn bad_shape(program: &str, args: &[&str]) -> String {
        match shape(program, args) {
            Ok(order) => panic!("debía rechazarse: {program} {args:?} ({order:?})"),
            Err(e) => e,
        }
    }

    #[test]
    fn file_options_are_forbidden() {
        // Opciones que harían leer o escribir archivos que no son el disco. Ninguna está
        // entre las formas admitidas, vayan sueltas, agrupadas o pegadas a su valor.
        let cases: &[(&str, &[&str])] = &[
            ("mkfs.ext4", &["-q", "-F", "-d", "carpeta", DISK]),
            ("mkfs.ext4", &["-F", "-q", "-d", "carpeta", DISK]),
            ("mkfs.ext4", &["-qFd", "carpeta", DISK]),
            ("mkfs.ext4", &["-F", "-q", "-dcarpeta", DISK]),
            ("mkfs.ext4", &["-F", "-q", "-l", "lista", DISK]),
            ("mkfs.ext4", &["-F", "-q", "-z", "deshacer", DISK]),
            ("mkfs.vfat", &["-F", "32", "-m", "mensaje", DISK]),
            ("mkfs.btrfs", &["-f", "-q", "--rootdir", "carpeta", DISK]),
            ("mkfs.btrfs", &["-f", "-q", "--rootdir=carpeta", DISK]),
            ("mkfs.btrfs", &["-f", "-q", "-r", "carpeta", DISK]),
            ("mkfs.xfs", &["-f", "-q", "-p", "proto", DISK]),
            ("mkfs.xfs", &["-f", "-q", "-c", "options=archivo", DISK]),
            ("mkfs.xfs", &["-f", "-q", "-d", "name=/etc/shadow", DISK]),
            ("sfdisk", &["-O", "copia", DISK]),
            ("sfdisk", &["--backup-file", "copia", DISK]),
            ("sfdisk", &["--backup", DISK]),
            ("sfdisk", &["--back", DISK]),
            ("sfdisk", &["-b", DISK]),
            ("wipefs", &["-a", "-b", DISK]),
            ("wipefs", &["-ab", DISK]),
            ("wipefs", &["-a", "--backup", DISK]),
            ("e2fsck", &["-f", "-p", "-l", "lista", DISK]),
            ("e2fsck", &["-f", "-L", "lista", DISK]),
            ("e2fsck", &["-fz", "deshacer", DISK]),
            ("tune2fs", &["-l", "-z", "deshacer", DISK]),
            ("resize2fs", &["-z", "deshacer", DISK]),
            ("smartctl", &["-j", "-a", "-B", "base", DISK]),
            ("smartctl", &["-j", "-a", "--drivedb=base", DISK]),
            ("xfs_repair", &["-l", DISK, DISK]),
            ("xfs_repair", &[&format!("-l{DISK}"), DISK]),
        ];
        for (program, args) in cases {
            let e = bad_shape(program, args);
            assert!(e.contains("no está permitida"), "{program} {args:?}: {e}");
        }
    }

    #[test]
    fn subcommands_are_limited() {
        for args in [&["restore", DISK, "b"][..], &["receive", "x"], &["device", "add", DISK, "/"], &["filesystem", "df", "/"], &["-q", "check", DISK], &["check", DISK], &["check", "--repair", DISK], &["filesystem"], &["filesystem", "resize", "1G", "/"], &[]] {
            assert!(bad_shape("btrfs", args).contains("no está permitida"), "{args:?}");
        }
        for args in [&["monitor"][..], &["control", "--exit"], &["info", "-e"], &["--debug", "settle"], &["trigger"], &["trigger", "--action=remove"], &["trigger", "--action=change"], &["settle", "--exit-if-exists=/dev/sda"], &["settle", "--timeout="], &["settle", "--timeout=99999"], &["settle", "-t", "5"], &[]] {
            assert!(bad_shape("udevadm", args).contains("no está permitida"), "{args:?}");
        }
        assert!(shape("btrfs", &["check", "--readonly", DISK]).is_ok());
        assert!(shape("btrfs", &["check", "--readonly", "--force", DISK]).is_ok());
        assert!(check_arguments("btrfs", &strings(&["filesystem", "resize", "max", "/"])).is_ok());
        assert!(check_arguments("btrfs", &strings(&["filesystem", "label", "/", "Datos"])).is_ok());
        assert!(check_arguments("btrfs", &strings(&["filesystem", "label", "/"])).is_ok());
        assert!(check_arguments("udevadm", &strings(&["settle"])).is_ok());
        assert!(check_arguments("udevadm", &strings(&["settle", "--timeout=15"])).is_ok());
    }

    #[test]
    fn global_forms_are_refused() {
        // Usos de alcance global que la aplicación nunca necesita.
        let cases: &[(&str, &[&str])] = &[
            ("umount", &["-a"]),
            ("umount", &["-A", DISK]),
            ("umount", &["-R", "/"]),
            ("umount", &["-l", "/"]),
            ("umount", &["-l", DISK]),
            ("umount", &[DISK, DISK]),
            ("umount", &[]),
            ("swapoff", &["-a"]),
            ("swapoff", &["-a", DISK]),
            ("swapoff", &[]),
        ];
        for (program, args) in cases {
            assert!(bad_shape(program, args).contains("no está permitida"), "{program} {args:?}");
        }
        // La raíz del sistema no se desmonta, se escriba como se escriba.
        for root in ["/", "//", "/.", "/./"] {
            assert!(refused("umount", &[root]).contains("no está permitida"), "{root}");
        }
        for program in ["swapon", "sgdisk", "lsblk", "blkid", "sync"] {
            assert!(bad_shape(program, &[DISK]).contains("no está permitido"), "{program}");
        }
        assert_eq!(shape("umount", &[DISK]).unwrap().args, [DISK]);
        assert_eq!(shape("swapoff", &[DISK]).unwrap().args, [DISK]);
    }

    #[test]
    fn xfs_label_never_reaches_a_shell() {
        // La petición «xfs_admin -L» se atiende con xfs_db directamente, sin el guion.
        let order = shape("xfs_admin", &["-L", "Datos", DISK]).unwrap();
        assert_eq!(order, Order { program: "xfs_db", args: strings(&["-x", "-p", "xfs_admin", "-c", "label Datos", DISK]) });
        assert_eq!(shape("xfs_admin", &["-L", "--", DISK]).unwrap().args[4], "label --");
        assert_eq!(shape("xfs_admin", &["-L", "Años_2024", DISK]).unwrap().args[4], "label Años_2024");
        // Lo que rompía el entrecomillado del guion, y lo que xfs_db trataría aparte.
        for label in ["';reboot;'", "it's", "x';id;'", "a\"b", "a\\b", "dos palabras", "a\tb", "a\nb", "-x", "", "demasiado-larga"] {
            assert!(bad_shape("xfs_admin", &["-L", label, DISK]).contains("no está permitida"), "{label:?}");
            assert!(bad_shape("xfs_db", &["-x", "-c", &format!("label {label}"), DISK]).contains("no está permitida"), "{label:?}");
        }
        // El dispositivo también pasaba por `eval`: ahora tiene que ser una ruta absoluta
        // y, además, un disco de verdad.
        assert!(bad_shape("xfs_admin", &["-L", "ok", "x;touch${IFS}PWNED"]).contains("no está permitida"));
        assert!(refused("xfs_admin", &["-L", "ok", "/etc/hostname;reboot"]).contains("ya no está conectado"));
        assert!(refused("xfs_admin", &["-L", "ok", "/etc/hostname"]).contains("no es un disco de /dev"));
        // Ninguna otra función del guion ni de xfs_db.
        for args in [&["-U", "generate", DISK][..], &["-O", "bigtime=1", DISK], &["-c", "0", DISK], &["-L", "ok", "-U", "nil", DISK], &["-L", "ok"], &["-l", DISK], &[DISK]] {
            assert!(bad_shape("xfs_admin", args).contains("no está permitida"), "{args:?}");
        }
        for args in [&["-x", "-c", "uuid generate", DISK][..], &["-x", "-c", "label ok", "-c", "write core.mode 0", DISK], &["-x", "-c", "label", DISK], &["-x", "-c", "blockget", DISK], &["-c", "label ok", DISK], &["-x", "-f", "-c", "label ok", DISK], &["-x", "-p", "sh", "-c", "label ok", DISK]] {
            assert!(bad_shape("xfs_db", args).contains("no está permitida"), "{args:?}");
        }
        assert!(shape("xfs_db", &["-x", "-p", "xfs_admin", "-c", "label Datos", DISK]).is_ok());
        assert!(shape("xfs_db", &["-x", "-c", "label --", DISK]).is_ok());
    }

    #[test]
    fn paths_must_be_devices() {
        let dir = TempDir::new("args");
        let plain = dir.file("normal.img");
        std::fs::write(&plain, vec![0u8; 4096]).unwrap();
        let folder = dir.0.to_str().unwrap().to_string();
        let cases: &[(&str, &[&str])] = &[
            ("mkfs.ext4", &["-F", "-q", &plain]),
            ("sfdisk", &[&plain]),
            ("sfdisk", &["--delete", "/etc/hostname", "1"]),
            ("wipefs", &["-a", "/etc/hostname"]),
            ("mkswap", &["/dev/null"]),
            ("swapoff", &["/dev"]),
            ("swapoff", &["/dev/shm"]),
            ("smartctl", &["-j", "-a", &folder]),
            // Un punto de montaje solo vale para los programas que trabajan con él.
            ("mkfs.ext4", &["-F", "-q", "/"]),
            ("e2label", &["/", "x"]),
            ("swapoff", &["/"]),
            ("umount", &[&folder]),
            ("xfs_growfs", &[&plain]),
            ("btrfs", &["check", "--readonly", "/"]),
        ];
        for (program, args) in cases {
            let e = refused(program, args);
            assert!(e.contains("no es un disco de /dev"), "{program} {args:?}: {e}");
        }
        assert!(refused("sfdisk", &["/dev/no-existe-disknova"]).contains("ya no está conectado"));
        for args in [&["../etc/shadow"][..], &["x/../../etc/shadow"], &["--opcion=../x"], &[".."], &["-F", "-q", "/dev/../etc/shadow"]] {
            assert!(refused("mkfs.ext4", args).contains("«..»"), "{args:?}");
        }
        // Una ruta solo vale donde la forma de uso espera un disco: ni relativa, ni
        // pegada a una opción, ni como valor de otra, ni donde va un número.
        let option = format!("--opcion={plain}");
        let glued = format!("-l{plain}");
        for (program, args) in [("sfdisk", &["--dump", "etc/hostname"][..]), ("sfdisk", &["--dump", "disco.img"]), ("sfdisk", &[&option]), ("xfs_repair", &[&glued]), ("sfdisk", &["--delete", DISK, "/etc/hostname"]), ("resize2fs", &[DISK, "/etc/hostname"]), ("wipefs", &["-a", DISK, "/etc/hostname"])] {
            assert!(bad_shape(program, args).contains("no está permitida"), "{program} {args:?}");
        }
        // Los puntos de montaje reales valen donde hacen falta.
        assert!(mount_point("/").is_some() && mount_point(&folder).is_none() && mount_point("/no/existe").is_none());
        assert_eq!(check_arguments("xfs_growfs", &strings(&["/"])).unwrap().args, ["/"]);
        assert_eq!(check_arguments("xfs_growfs", &strings(&["-n", "//./"])).unwrap().args, ["-n", "/"]);
        // Con un disco de verdad (solo se consulta su nombre) todo pasa.
        if let Some(disk) = some_block_device() {
            assert!(check_arguments("sfdisk", &strings(&["--json", &disk])).is_ok());
            assert!(check_arguments("umount", &strings(&[&disk])).is_ok());
            assert!(needs_privileges(&disk));
        }
    }

    #[test]
    fn checked_paths_replace_the_requested_ones() {
        // Lo que se ejecuta lleva la ruta que se comprobó, no la que se pidió.
        let order = check_arguments_with("sfdisk", &strings(&["--quiet", "--delete", "/dev/shm/enlace", "2"]), &mut |kind, path| {
            assert_eq!((kind, path), (Kind::Device, "/dev/shm/enlace"));
            Ok("/dev/sdz".to_string())
        })
        .unwrap();
        assert_eq!(order.args, ["--quiet", "--delete", "/dev/sdz", "2"]);
        let mut seen = Vec::new();
        let order = check_arguments_with("btrfs", &strings(&["filesystem", "label", "/mnt/enlace", "Datos"]), &mut |kind, path| {
            seen.push((kind, path.to_string()));
            Ok("/mnt/real".to_string())
        })
        .unwrap();
        assert_eq!(order.args, ["filesystem", "label", "/mnt/real", "Datos"]);
        assert_eq!(seen, [(Kind::Place, "/mnt/enlace".to_string())]);
        // Si la ruta no pasa la comprobación, no hay orden.
        assert_eq!(check_arguments_with("wipefs", &strings(&["-a", DISK]), &mut |_, _| Err("no".into())), Err("no".to_string()));
        // Con un disco de verdad: un enlace que apunta a él se sustituye por su ruta real.
        if let Some(disk) = some_block_device() {
            let dir = TempDir::new("enlace-real");
            let link = dir.file("enlace");
            std::os::unix::fs::symlink(&disk, &link).unwrap();
            let real = std::fs::canonicalize(&disk).unwrap().to_str().unwrap().to_string();
            assert_eq!(check_arguments("sfdisk", &strings(&["--dump", &link])).unwrap().args, ["--dump".to_string(), real]);
        }
    }

    #[test]
    fn runs_with_the_checked_path() {
        if runner::find_program("sfdisk").is_none() {
            return;
        }
        let dir = TempDir::new("toctou");
        let image = blank_disk(&dir, "disco.img");
        let link = dir.file("enlace");
        std::os::unix::fs::symlink(&image, &link).unwrap();
        let mut h = start_in(&dir);
        // Sin tabla, sfdisk se queja nombrando la ruta que ha recibido: la real.
        let out = h.run("sfdisk", &strings(&["--dump", &link]), None, &mut |_| {}).unwrap();
        assert!(!out.ok());
        assert!(out.stderr.contains("disco.img") && !out.stderr.contains("enlace"), "{}", out.stderr);
        // Y escribe en ella, aunque el enlace cambie después de la comprobación.
        assert!(h.run("sfdisk", &strings(&["--quiet", &link]), Some("label: gpt\n"), &mut |_| {}).unwrap().ok());
        let out = h.run("sfdisk", &strings(&["--dump", &link]), None, &mut |_| {}).unwrap();
        assert!(out.ok(), "{}", out.message());
        assert!(out.stdout.contains("disco.img") && !out.stdout.contains("enlace"), "{}", out.stdout);
        // Un enlace que sale de la carpeta de discos se rechaza sin ejecutar nada.
        let outside = TempDir::new("toctou-out");
        let private = outside.file("privado.txt");
        std::fs::write(&private, "no debe tocarse").unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&private, &link).unwrap();
        let e = h.run("sfdisk", &strings(&["--quiet", &link]), Some("label: gpt\n"), &mut |_| {}).unwrap_err();
        assert!(e.contains("no es un disco"), "{e}");
        assert_eq!(std::fs::read_to_string(&private).unwrap(), "no debe tocarse");
    }

    #[test]
    fn used_forms_pass() {
        // Todas las órdenes que la aplicación envía de verdad.
        let cases: &[(&str, &[&str])] = &[
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", DISK]),
            ("sfdisk", &["--quiet", DISK]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "--wipe-partitions", "always", "--append", DISK]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "--delete", DISK, "3"]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "--part-label", DISK, "1", "Mis datos"]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "--part-label", DISK, "1", ""]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "--part-type", DISK, "2", "0FC63DAF-8483-4772-8E79-3D69D8477DE4"]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "--part-type", DISK, "2", "0c"]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "-N", "2", DISK]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "--activate", DISK, "1"]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "--activate", DISK, "1", "3"]),
            ("sfdisk", &["--quiet", "--no-reread", "--no-tell-kernel", "--activate", DISK, "-"]),
            ("sfdisk", &["--json", DISK]),
            ("sfdisk", &["--dump", DISK]),
            ("partx", &["-u", DISK]),
            ("partx", &["-d", DISK]),
            ("partprobe", &[DISK]),
            ("blockdev", &["--getsize64", DISK]),
            ("blockdev", &["--rereadpt", DISK]),
            ("udevadm", &["settle"]),
            ("udevadm", &["settle", "--timeout=15"]),
            ("wipefs", &["-a", DISK]),
            ("mkfs.ext4", &["-F", "-q", DISK]),
            ("mkfs.ext4", &["-F", "-q", "-L", "Fotos 2024", DISK]),
            ("mkfs.vfat", &["-F", "32", "-n", "USB", DISK]),
            ("mkfs.vfat", &["-I", "-F", "32", DISK]),
            ("mkfs.exfat", &["-q", "-L", "Datos", DISK]),
            ("mkfs.ntfs", &["-f", "-q", "-L", "Windows", DISK]),
            ("mkfs.ntfs", &["-F", "-f", "-q", DISK]),
            ("mkfs.btrfs", &["-f", "-q", "-L", "Datos", DISK]),
            ("mkfs.xfs", &["-f", "-q", "-L", "Datos", DISK]),
            ("mkswap", &[DISK]),
            ("mkswap", &["-L", "swap", DISK]),
            ("mkswap", &["-L", "-raro", "-U", "0b5a8a39-8c44-4c40-9a3e-0a1f5d0c7a11", DISK]),
            ("mkswap", &["-U", "0b5a8a39-8c44-4c40-9a3e-0a1f5d0c7a11", DISK]),
            ("swapoff", &[DISK]),
            ("umount", &[DISK]),
            ("e2fsck", &["-f", "-p", DISK]),
            ("e2fsck", &["-f", "-n", DISK]),
            ("e2fsck", &["-f", "-y", DISK]),
            ("resize2fs", &["-P", DISK]),
            ("resize2fs", &[DISK, "1048576K"]),
            ("e2label", &[DISK, "Datos"]),
            ("e2label", &[DISK, ""]),
            ("tune2fs", &["-l", DISK]),
            ("fsck.fat", &["-a", DISK]),
            ("fsck.fat", &["-n", DISK]),
            ("fatlabel", &[DISK, "-r"]),
            ("fatlabel", &[DISK, "USB"]),
            ("fsck.exfat", &["-p", DISK]),
            ("fsck.exfat", &["-n", DISK]),
            ("fsck.exfat", &["-y", DISK]),
            ("exfatlabel", &[DISK, "Datos"]),
            ("ntfsresize", &["--info", "-f", "-f", DISK]),
            ("ntfsresize", &["-f", "-f", "--no-action", "-s", "1000000000", DISK]),
            ("ntfsresize", &["-f", "-f", "-s", "1000000000", DISK]),
            ("ntfsresize", &["-f", "-f", DISK]),
            ("ntfsfix", &["-d", DISK]),
            ("ntfsfix", &["-n", DISK]),
            ("ntfslabel", &["-f", DISK, "Windows"]),
            ("swaplabel", &["-L", "swap", DISK]),
            ("swaplabel", &["-L", "", DISK]),
            ("btrfs", &["check", "--readonly", DISK]),
            ("btrfs", &["check", "--readonly", "--force", DISK]),
            ("btrfs", &["filesystem", "label", "/mnt/datos"]),
            ("btrfs", &["filesystem", "label", DISK, "Datos"]),
            ("btrfs", &["filesystem", "resize", "max", "/mnt/datos"]),
            ("xfs_repair", &["-n", DISK]),
            ("xfs_repair", &[DISK]),
            ("xfs_growfs", &["-n", "/mnt/datos"]),
            ("xfs_growfs", &["/mnt/datos"]),
            ("xfs_db", &["-x", "-c", "label Datos", DISK]),
            ("xfs_db", &["-x", "-c", "label --", DISK]),
            ("umount", &["/mnt/datos"]),
            ("smartctl", &["-j", "-a", DISK]),
        ];
        for (program, args) in cases {
            match shape(program, args) {
                Ok(order) => assert_eq!((order.program, order.args), (*program, strings(args))),
                Err(e) => panic!("{program} {args:?}: {e}"),
            }
        }
    }

    #[test]
    fn unprivileged_queries_stay_out_of_the_helper() {
        // Lo que no necesita privilegios no se le pide al auxiliar, y él no lo aceptaría.
        for name in UNPRIVILEGED {
            assert!(!ALLOWED.contains(name), "{name}");
            assert!(shape(name, &["--json", DISK]).is_err());
            assert_sendable(name, &strings(&["--json", DISK]));
        }
        if runner::find_program("lsblk").is_none() {
            return;
        }
        // La consulta se atiende sin arrancar ningún proceso con privilegios: el canal
        // del auxiliar de prueba no recibe nada.
        let mut h = start();
        let out = h.run("lsblk", &strings(&["--version"]), None, &mut |_| {}).unwrap();
        assert!(out.ok() && out.stdout.contains("lsblk"), "{out:?}");
        assert!(h.alive());
    }

    #[test]
    #[should_panic(expected = "el auxiliar rechazaría")]
    fn unsendable_orders_are_caught() {
        assert_sendable("wipefs", &strings(&["-a", "--force", DISK]));
    }

    #[test]
    fn anything_else_is_refused() {
        // La comprobación es positiva: lo que no es una forma prevista no pasa, aunque
        // no figure en ninguna lista de opciones peligrosas.
        let cases: &[(&str, &[&str])] = &[
            ("sfdisk", &[]),
            ("sfdisk", &["--quiet"]),
            ("sfdisk", &[DISK, DISK]),
            ("sfdisk", &["--force", DISK]),
            ("sfdisk", &["--delete", DISK]),
            ("sfdisk", &["--delete", DISK, "1", "2"]),
            ("sfdisk", &["--delete", DISK, "-1"]),
            ("sfdisk", &["--delete", DISK, "1234"]),
            ("sfdisk", &["--activate", DISK]),
            ("sfdisk", &["--activate", DISK, "1", "-"]),
            ("sfdisk", &["--part-label", DISK, "1", "--opcion"]),
            ("sfdisk", &["--part-type", DISK, "1", "linux; reboot"]),
            ("sfdisk", &["--append", DISK]),
            ("sfdisk", &["--quiet", "--quiet", DISK]),
            ("wipefs", &["-a", "--force", DISK]),
            ("wipefs", &[DISK]),
            ("wipefs", &["-a", "-o", "0x438", DISK]),
            ("mkfs.ext4", &[DISK]),
            ("mkfs.ext4", &["-F", "-q", "-E", "lazy_itable_init=0", DISK]),
            ("mkfs.ext4", &["-F", "-q", "-L", "con\nsalto", DISK]),
            ("mkfs.ext4", &["-F", "-q", "-L", DISK]),
            ("mkfs.ext4", &["-F", "-q", DISK, "1024"]),
            ("mkfs.vfat", &["-F", "16", DISK]),
            ("mkswap", &["-U", "no-es-un-uuid", DISK]),
            ("mkswap", &["-c", DISK]),
            ("e2fsck", &["-f", DISK]),
            ("e2fsck", &["-f", "-p", "-y", DISK]),
            ("e2fsck", &["-f", "-b", "32768", DISK]),
            ("resize2fs", &[DISK, "10G"]),
            ("resize2fs", &[DISK]),
            ("resize2fs", &["-M", DISK]),
            ("e2label", &[DISK, "-x"]),
            ("e2label", &[DISK]),
            ("tune2fs", &["-O", "^has_journal", DISK]),
            ("tune2fs", &["-U", "random", DISK]),
            ("fatlabel", &[DISK, "-i"]),
            ("ntfsresize", &["-f", "-s", "1000", DISK]),
            ("ntfsresize", &["-f", "-f", "-s", "1G", DISK]),
            ("ntfsfix", &["-b", DISK]),
            ("ntfslabel", &[DISK, "x"]),
            ("blockdev", &["--setrw", DISK]),
            ("blockdev", &["--flushbufs", DISK]),
            ("blockdev", &["--getsize64", DISK, DISK]),
            ("partx", &["-a", DISK]),
            ("partprobe", &["-s", DISK]),
            ("partprobe", &[]),
            ("smartctl", &["-a", DISK]),
            ("smartctl", &["-j", "-a", "-s", "off", DISK]),
            ("smartctl", &["-j", "-t", "long", DISK]),
            ("xfs_repair", &["-L", DISK]),
            ("xfs_growfs", &["-D", "100", "/mnt/datos"]),
            ("swaplabel", &["-U", "0b5a8a39-8c44-4c40-9a3e-0a1f5d0c7a11", DISK]),
        ];
        for (program, args) in cases {
            let e = bad_shape(program, args);
            assert!(e.contains("no está permitida"), "{program} {args:?}: {e}");
        }
        let long = "x".repeat(MAX_TEXT + 1);
        assert!(bad_shape("e2label", &[DISK, &long]).contains("no está permitida"));
    }

    #[test]
    fn helper_checks_arguments() {
        let dir = TempDir::new("policy");
        let image = dir.file("disco.img");
        File::create(&image).unwrap().set_len(32 * 1024 * 1024).unwrap();
        let outside = TempDir::new("policy-out");
        let private = outside.file("privado.txt");
        std::fs::write(&private, "no debe salir de aquí").unwrap();
        let target = outside.file("creado.bak");
        let mut h = start_in(&dir);
        let mut refuse = |program: &str, args: &[&str], expect: &str| {
            let mut called = false;
            let e = h.run(program, &strings(args), None, &mut |_| called = true).unwrap_err();
            assert!(e.contains(expect), "{program} {args:?}: {e}");
            assert!(!called);
        };
        // Copiar una carpeta ajena a la imagen, o crear archivos donde se quiera.
        refuse("mkfs.ext4", &["-F", "-q", "-d", outside.0.to_str().unwrap(), &image], "no está permitida");
        refuse("sgdisk", &[&format!("--backup={target}"), &image], "no está permitido");
        refuse("sfdisk", &["--backup-file", &target, &image], "no está permitida");
        // Destruir un archivo que no es un disco.
        refuse("mkfs.ext4", &["-F", "-q", &private], "no es un disco");
        refuse("wipefs", &["-a", &private], "no es un disco");
        refuse("sfdisk", &["--delete", "/etc/hostname", "1"], "no es un disco");
        // Programas que no terminan o que tocan el sistema.
        refuse("udevadm", &["monitor"], "no está permitida");
        refuse("udevadm", &["control", "--exit"], "no está permitida");
        refuse("btrfs", &["restore", &image, outside.0.to_str().unwrap()], "no está permitida");
        assert!(!Path::new(&target).exists());
        assert_eq!(std::fs::read_to_string(&private).unwrap(), "no debe salir de aquí");
        assert_eq!(std::fs::metadata(&image).unwrap().blocks(), 0, "la imagen no debe haberse tocado");
        // Una ruta relativa no es una forma admitida; además, el auxiliar trabaja en una carpeta vacía.
        refuse("sfdisk", &["--dump", "etc/hostname"], "no está permitida");
        // Usos de alcance global, y el guion que pasaba sus argumentos por una shell.
        refuse("umount", &["-a"], "no está permitida");
        refuse("swapoff", &["-a"], "no está permitida");
        refuse("udevadm", &["trigger", "--action=remove"], "no está permitida");
        refuse("xfs_admin", &["-L", "';reboot;'", &image], "no está permitida");
        refuse("xfs_admin", &["-U", "generate", &image], "no está permitida");
        // Los rechazos no rompen la conexión y lo normal sigue funcionando.
        assert!(h.alive());
        if runner::find_program("mkfs.ext4").is_some() && runner::find_program("e2fsck").is_some() {
            let out = h.run("mkfs.ext4", &strings(&["-F", "-q", "-L", "Datos", &image]), None, &mut |_| {}).unwrap();
            assert!(out.ok(), "{}", out.message());
            let out = h.run("e2fsck", &strings(&["-f", "-n", &image]), None, &mut |_| {}).unwrap();
            assert!(out.ok(), "{}", out.message());
        }
    }

    #[test]
    fn passes_stdin() {
        if runner::find_program("sfdisk").is_none() {
            return;
        }
        let dir = TempDir::new("stdin");
        let image = dir.file("disco.img");
        File::create(&image).unwrap().set_len(64 * 1024 * 1024).unwrap();
        let mut h = start_in(&dir);
        let script = "label: gpt\nstart=2048, size=20480, name=\"Prueba\"\nstart=22528, size=40960\n";
        let mut lines = 0;
        let out = h.run("sfdisk", &strings(&[&image]), Some(script), &mut |_| lines += 1).unwrap();
        assert!(out.ok(), "{}", out.message());
        assert!(lines > 0);
        let dump = h.run("sfdisk", &strings(&["--dump", &image]), None, &mut |_| {}).unwrap();
        assert!(dump.ok(), "{}", dump.message());
        assert!(dump.stdout.contains("label: gpt"), "{}", dump.stdout);
        assert!(dump.stdout.contains("start=        2048, size=       20480"), "{}", dump.stdout);
        assert!(dump.stdout.contains("start=       22528, size=       40960"), "{}", dump.stdout);
        assert!(dump.stdout.contains("name=\"Prueba\""), "{}", dump.stdout);
    }

    // ── Programas vigilados ──

    #[test]
    fn watched_run_streams_like_the_runner() {
        let args = strings(&["-c", "echo uno; printf 'a\\rb\\n' >&2; cat; exit 3"]);
        let mut lines = Vec::new();
        let out = run_watched("/bin/sh", &args, Some("entrada\n"), &mut |l| lines.push(l.to_string()), &mut || false).unwrap();
        assert_eq!(out.code, 3);
        assert!(out.stdout.contains("uno") && out.stdout.contains("entrada"));
        assert_eq!(out.stderr, "a\nb\n");
        assert_eq!(lines.len(), 4);
        // Igual que el ejecutor normal.
        let same = runner::run_process("/bin/sh", &args, Some("entrada\n"), &mut |_| {}).unwrap();
        assert_eq!((same.code, same.stderr), (out.code, out.stderr));
        assert!(run_watched("/no/existe/disknova", &[], None, &mut |_| {}, &mut || false).is_err());
    }

    #[test]
    fn abandoned_program_is_stopped() {
        // Un programa mudo que no termina: se corta en cuanto se pide.
        let t = Instant::now();
        let mut asked = 0;
        let out = run_watched("/bin/sleep", &strings(&["60"]), None, &mut |_| {}, &mut || {
            asked += 1;
            asked >= 2
        })
        .unwrap();
        assert_eq!(out.code, -1);
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
        // Y uno que no para de escribir.
        let t = Instant::now();
        let mut seen = 0;
        let mut stop = false;
        let out = run_watched("/bin/sh", &strings(&["-c", "while :; do echo sigo; sleep 0.05; done"]), None, &mut |_| seen += 1, &mut || {
            stop = stop || t.elapsed() > Duration::from_millis(400);
            stop
        })
        .unwrap();
        assert_eq!(out.code, -1);
        assert!(seen > 0 && t.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn hang_up_is_noticed() {
        let (a, b) = UnixStream::pair().unwrap();
        assert!(!hung_up(&a));
        // Tener datos pendientes no es haber colgado.
        send_frame(&b, &json!({ "ping": true }), None).unwrap();
        assert!(!hung_up(&a));
        // Otra prueba puede estar lanzando un proceso justo ahora y conservar un instante
        // una copia del extremo cerrado; por eso se da un margen.
        let soon = |stream: &UnixStream| {
            let until = Instant::now() + Duration::from_secs(5);
            while !hung_up(stream) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            hung_up(stream)
        };
        drop(b);
        assert!(soon(&a));
        let (a, b) = UnixStream::pair().unwrap();
        b.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(hung_up(&a));
    }

    #[test]
    fn queries_are_told_apart() {
        for (program, args) in [("smartctl", &["-j", "-a", "disco"][..]), ("udevadm", &["settle"]), ("sfdisk", &["--json", "disco"]), ("sfdisk", &["--dump", "disco"])] {
            assert!(is_query(program, &strings(args), None), "{program} {args:?}");
        }
        for (program, args) in [("sfdisk", &["disco"][..]), ("sfdisk", &["--delete", "disco", "1"]), ("mkfs.ext4", &["disco"]), ("wipefs", &["-a", "disco"]), ("resize2fs", &["disco"]), ("e2fsck", &["-n", "disco"])] {
            assert!(!is_query(program, &strings(args), None), "{program} {args:?}");
        }
        // Con un guion por la entrada, sfdisk está escribiendo.
        assert!(!is_query("sfdisk", &strings(&["--json", "disco"]), Some("label: gpt\n")));
    }

    /// Arranca el auxiliar a mano sobre `dir`, completa el saludo y le encarga una orden
    /// de sfdisk sobre una tubería con nombre, que se queda esperando sin fin.
    fn run_stuck_sfdisk(dir: &TempDir, fifo: &str, stdin: Option<&str>) -> (UnixStream, Child) {
        let made = Command::new("mkfifo").arg(fifo).status().unwrap();
        assert!(made.success());
        let (ours, child) = spawn_raw(|c| {
            c.env(TEST_DEVICES_ENV, &dir.0);
        });
        let (hello, _) = recv_frame(&ours).unwrap().unwrap();
        assert!(hello.get("hello").is_some());
        send_frame(&ours, &json!({ "ok": true }), None).unwrap();
        send_frame(&ours, &json!({ "run": { "program": "sfdisk", "args": ["--dump", fifo], "stdin": stdin } }), None).unwrap();
        (ours, child)
    }

    /// Espera a que el proceso termine, como mucho `wait`.
    fn exits_within(child: &mut Child, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn helper_stops_a_query_when_the_interface_leaves() {
        if runner::find_program("sfdisk").is_none() {
            return;
        }
        let dir = TempDir::new("colgado");
        let (ours, mut child) = run_stuck_sfdisk(&dir, &dir.file("tuberia"), None);
        // Mientras la interfaz sigue ahí, la consulta sigue en marcha.
        assert!(!exits_within(&mut child, Duration::from_millis(700)));
        // Al cerrarse el canal, la consulta se corta y el auxiliar termina solo; antes
        // se quedaba para siempre esperando al programa.
        drop(ours);
        assert!(exits_within(&mut child, Duration::from_secs(10)), "el auxiliar sigue en marcha");
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(1));
        assert!(status.signal().is_none());
    }

    #[test]
    fn helper_lets_a_writer_finish_when_the_interface_leaves() {
        if runner::find_program("sfdisk").is_none() {
            return;
        }
        let dir = TempDir::new("escribe");
        let fifo = dir.file("tuberia");
        // Con un guion por la entrada, sfdisk está modificando el disco: no se corta.
        let (ours, mut child) = run_stuck_sfdisk(&dir, &fifo, Some("label: gpt\n"));
        drop(ours);
        assert!(!exits_within(&mut child, Duration::from_millis(1200)), "no debía cortarse una orden que escribe");
        // Se desbloquea el programa; cuando acaba, el auxiliar termina.
        drop(std::fs::OpenOptions::new().write(true).open(&fifo).unwrap());
        assert!(exits_within(&mut child, Duration::from_secs(10)));
        assert_eq!(child.wait().unwrap().code(), Some(1));
    }

    // ── Apertura de dispositivos ──

    #[test]
    fn opens_a_device_end_to_end() {
        let dir = TempDir::new("open-ok");
        let disk = dir.file("disco.img");
        std::fs::write(&disk, b"sector de arranque").unwrap();
        let mut h = start_in(&dir);
        // Lectura: el descriptor lo abre el auxiliar y llega por el canal.
        let mut file = h.open_remote(&disk, OpenMode::READ).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "sector de arranque");
        assert!(file.write_all(b"x").is_err(), "abierto solo para leer");
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags & libc::FD_CLOEXEC != 0);
        // Escritura.
        let mut file = h.open_remote(&disk, OpenMode { write: true, direct: false, exclusive: false }).unwrap();
        file.write_all(b"SECTOR").unwrap();
        drop(file);
        assert_eq!(std::fs::read(&disk).unwrap(), b"SECTOR de arranque");
        // Un enlace que apunta fuera, una carpeta y un archivo de otra parte se rechazan.
        let link = dir.file("enlace");
        std::os::unix::fs::symlink("/etc/hostname", &link).unwrap();
        let other = TempDir::new("open-out");
        let plain = other.file("normal.img");
        std::fs::write(&plain, "x").unwrap();
        for path in [link.as_str(), dir.0.to_str().unwrap(), plain.as_str(), "/etc/hostname"] {
            let e = h.open_remote(path, OpenMode::READ).unwrap_err();
            assert!(e.contains("Solo se pueden abrir"), "{path}: {e}");
        }
        // Varias aperturas seguidas, mezcladas con órdenes, por la misma conexión.
        for _ in 0..5 {
            assert!(h.open_remote(&disk, OpenMode::READ).is_ok());
            assert!(h.run("udevadm", &strings(&["monitor"]), None, &mut |_| {}).unwrap_err().contains("no está permitida"));
        }
        assert!(h.alive());
    }

    #[test]
    fn ordinary_files_are_opened_as_the_user() {
        let dir = TempDir::new("open");
        let plain = dir.file("normal.img");
        std::fs::write(&plain, "imagen de disco").unwrap();
        assert!(!needs_privileges(&plain) && !needs_privileges("/etc/hostname") && !needs_privileges("relativo.img"));
        assert!(needs_privileges("/dev/null") && needs_privileges("/dev/no-existe-disknova") && needs_privileges("/dev"));
        let link = dir.file("enlace");
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        assert!(needs_privileges(&link));

        let mut h = start();
        // Un archivo de imagen se abre igual que con el ejecutor local.
        let mut text = String::new();
        h.open(&plain, OpenMode::READ).unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "imagen de disco");
        let mut file = h.open(&plain, OpenMode { write: true, direct: false, exclusive: false }).unwrap();
        file.write_all(b"IMAGEN").unwrap();
        drop(file);
        assert_eq!(std::fs::read_to_string(&plain).unwrap(), "IMAGEN de disco");
        let e = h.open(&dir.file("no-existe.img"), OpenMode::READ).unwrap_err();
        assert!(e.contains("ya no está conectado"), "{e}");
        // Lo que está en /dev lo decide el auxiliar, que solo abre discos.
        for path in ["/dev/null", "/dev", link.as_str()] {
            let e = h.open(path, OpenMode::READ).unwrap_err();
            assert!(e.contains("Solo se pueden abrir"), "{path}: {e}");
        }
        let e = h.open("/dev/no-existe-disknova", OpenMode::WRITE_DIRECT_EXCL).unwrap_err();
        assert!(e.contains("ya no está conectado"), "{e}");
        assert!(h.alive());
    }
}
