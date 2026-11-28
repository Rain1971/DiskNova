//! Motor de DiskNova, sin interfaz: modelo de discos, lectura del sistema, operaciones
//! de particiones, proceso auxiliar con privilegios, imágenes de disco y gestor de archivos.

pub mod files;
pub mod helper;
pub mod i18n;
pub mod imaging;
pub mod model;
pub mod ops;
pub mod runner;
pub mod sys;
pub mod tools;
pub mod usage;

pub use i18n::{t, tkey};

pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * 1024 * 1024;

/// Tamaño legible con unidades binarias y el separador decimal del idioma actual:
/// «476,94 GB» en español, «476.94 GB» en inglés.
pub fn fmt_size(bytes: u64) -> String {
    const U: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else if v >= 100.0 {
        format!("{:.0} {}", v, U[i])
    } else {
        format!("{} {}", i18n::fmt_decimal(v, if v >= 10.0 { 1 } else { 2 }), U[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizes() {
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(1536), "1,50 KB");
        assert_eq!(fmt_size(12 * MIB + MIB / 2), "12,5 MB");
        assert_eq!(fmt_size(476 * GIB), "476 GB");
    }
}
