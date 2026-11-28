//! Cómo se ejecutan los programas del sistema y se abren los dispositivos. La interfaz
//! usa `helper::Helper` (proceso auxiliar con privilegios); las pruebas y las imágenes
//! propias usan `Local`, que lo hace todo como el usuario actual.

use crate::tr;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
    /// Texto de error más útil: stderr si lo hay; si no, stdout.
    pub fn message(&self) -> String {
        let e = self.stderr.trim();
        if e.is_empty() {
            self.stdout.trim().to_string()
        } else {
            e.to_string()
        }
    }
}

/// Modo de apertura de un dispositivo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenMode {
    pub write: bool,
    /// O_DIRECT: sin caché de páginas (las lecturas y escrituras deben ir alineadas).
    pub direct: bool,
    /// O_EXCL: falla si el dispositivo está montado o en uso.
    pub exclusive: bool,
}

impl OpenMode {
    pub const READ: OpenMode = OpenMode { write: false, direct: false, exclusive: false };
    pub const READ_DIRECT: OpenMode = OpenMode { write: false, direct: true, exclusive: false };
    pub const WRITE_DIRECT_EXCL: OpenMode = OpenMode { write: true, direct: true, exclusive: true };
}

pub trait Runner: Send {
    /// Ejecuta un programa y espera a que termine. `program` es un nombre sin ruta
    /// («sfdisk»); `on_line` recibe cada línea de salida (stdout y stderr) según llega.
    /// Devuelve Err solo si no se pudo ejecutar; un código distinto de 0 va en `Output`.
    fn run(&mut self, program: &str, args: &[String], stdin: Option<&str>, on_line: &mut dyn FnMut(&str)) -> Result<Output, String>;

    /// Abre un dispositivo de bloques (o un archivo de imagen) y devuelve el descriptor.
    fn open(&mut self, path: &str, mode: OpenMode) -> Result<File, String>;
}

/// Carpetas donde se buscan los programas; nunca se usa el PATH del usuario.
pub const BIN_DIRS: [&str; 4] = ["/usr/sbin", "/usr/bin", "/sbin", "/bin"];

/// Ruta absoluta de un programa del sistema, si está instalado.
pub fn find_program(name: &str) -> Option<String> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return None;
    }
    BIN_DIRS.iter().map(|d| format!("{d}/{name}")).find(|p| std::path::Path::new(p).is_file())
}

/// Ejecuta `path` (ruta absoluta) con entrada opcional, pasando cada línea a `on_line`.
/// Las barras de progreso que usan retorno de carro se parten también en líneas.
pub fn run_process(path: &str, args: &[String], stdin: Option<&str>, on_line: &mut dyn FnMut(&str)) -> Result<Output, String> {
    let mut child = Command::new(path)
        .args(args)
        .env_clear()
        .env("PATH", BIN_DIRS.join(":"))
        .env("LC_ALL", "C")
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| tr!("No se pudo ejecutar {path}: {error}", path = path, error = e))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let text = text.to_string();
        std::thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }
    let err_pipe = child.stderr.take();
    let (tx, rx) = std::sync::mpsc::channel::<(bool, String)>();
    let tx2 = tx.clone();
    let t_err = std::thread::spawn(move || {
        if let Some(p) = err_pipe {
            read_lines(p, |l| {
                let _ = tx2.send((true, l.to_string()));
            });
        }
    });
    let out_pipe = child.stdout.take();
    let t_out = std::thread::spawn(move || {
        if let Some(p) = out_pipe {
            read_lines(p, |l| {
                let _ = tx.send((false, l.to_string()));
            });
        }
    });
    let mut out = Output::default();
    for (is_err, line) in rx {
        on_line(&line);
        let dst = if is_err { &mut out.stderr } else { &mut out.stdout };
        dst.push_str(&line);
        dst.push('\n');
    }
    let _ = t_err.join();
    let _ = t_out.join();
    let status = child.wait().map_err(|e| tr!("No se pudo esperar a {path}: {error}", path = path, error = e))?;
    out.code = status.code().unwrap_or(-1);
    Ok(out)
}

/// Lee un flujo partiéndolo por «\n» y «\r», sin exigir UTF-8 válido.
fn read_lines(pipe: impl std::io::Read, mut f: impl FnMut(&str)) {
    let mut r = BufReader::new(pipe);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = match r.fill_buf() {
            Ok(c) if !c.is_empty() => c.to_vec(),
            _ => break,
        };
        r.consume(chunk.len());
        for b in chunk {
            if b == b'\n' || b == b'\r' {
                if !buf.is_empty() {
                    f(String::from_utf8_lossy(&buf).trim_end());
                    buf.clear();
                }
            } else {
                buf.push(b);
            }
        }
    }
    if !buf.is_empty() {
        f(String::from_utf8_lossy(&buf).trim_end());
    }
}

/// Abre con las banderas pedidas. Si el sistema de archivos no admite O_DIRECT (EINVAL),
/// reintenta sin ella.
pub fn open_with(path: &str, mode: OpenMode) -> Result<File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let attempt = |direct: bool| {
        let mut flags = libc::O_CLOEXEC;
        if direct {
            flags |= libc::O_DIRECT;
        }
        if mode.exclusive {
            flags |= libc::O_EXCL;
        }
        std::fs::OpenOptions::new().read(true).write(mode.write).custom_flags(flags).open(path)
    };
    let res = match attempt(mode.direct) {
        Err(e) if mode.direct && e.raw_os_error() == Some(libc::EINVAL) => attempt(false),
        r => r,
    };
    res.map_err(|e| open_error(path, &e))
}

pub fn open_error(path: &str, e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => tr!("No hay permiso para abrir {path}.", path = path),
        Some(libc::EBUSY) => tr!("{path} está en uso. Desmonta sus volúmenes y vuelve a intentarlo.", path = path),
        Some(libc::ENOENT) | Some(libc::ENXIO) | Some(libc::ENODEV) => tr!("{path} ya no está conectado.", path = path),
        Some(libc::EROFS) => tr!("{path} es de solo lectura.", path = path),
        Some(libc::ENOMEDIUM) => tr!("No hay ningún medio en {path}.", path = path),
        _ => tr!("No se pudo abrir {path}: {error}", path = path, error = e),
    }
}

/// Lo ejecuta todo directamente, con los permisos del usuario actual.
#[derive(Default)]
pub struct Local;

impl Runner for Local {
    fn run(&mut self, program: &str, args: &[String], stdin: Option<&str>, on_line: &mut dyn FnMut(&str)) -> Result<Output, String> {
        let path = find_program(program).ok_or_else(|| tr!("El programa «{program}» no está instalado.", program = program))?;
        run_process(&path, args, stdin, on_line)
    }
    fn open(&mut self, path: &str, mode: OpenMode) -> Result<File, String> {
        open_with(path, mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_and_streams() {
        let mut lines = Vec::new();
        let out = Local.run("sh", &["-c".into(), "echo uno; printf 'a\\rb\\n' >&2; cat; exit 3".into()], Some("entrada\n"), &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(out.code, 3);
        assert!(out.stdout.contains("uno") && out.stdout.contains("entrada"));
        assert_eq!(out.stderr, "a\nb\n");
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn rejects_paths() {
        assert!(find_program("../bin/sh").is_none());
        assert!(find_program("/bin/sh").is_none());
        assert!(Local.run("no-existe-xyz", &[], None, &mut |_| {}).is_err());
    }
}
