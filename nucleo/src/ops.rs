//! Operaciones sobre discos y particiones: borrar un disco, crear, eliminar, formatear y
//! redimensionar particiones, cambiar nombres, comprobar sistemas de archivos y guardar o
//! restaurar la tabla de particiones.
//!
//! Las operaciones se aplican al momento. Cada una se valida contra el estado leído
//! (`validate`) y, al ejecutarla (`execute`), se vuelve a comparar ese estado con el disco
//! real antes de escribir nada. Los programas del sistema se lanzan siempre con su lista
//! de argumentos, nunca a través de una shell.

use crate::model::{Disk, PartKind, Partition, Segment, Table, Volume};
use crate::runner::{find_program, Output, Runner};
use crate::{fmt_size, t, tkey, tr, trn, GIB, MIB};
use std::path::{Path, PathBuf};

// ───────────────────────── Sistemas de archivos ─────────────────────────

/// Sistemas de archivos con los que se puede formatear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fs {
    Ext4,
    Fat32,
    ExFat,
    Ntfs,
    Btrfs,
    Xfs,
    Swap,
    /// Sin sistema de archivos: la partición se crea (o se vacía) y nada más.
    Unformatted,
}

const GPT_LINUX: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
const GPT_DATA: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
const GPT_SWAP: &str = "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f";
const GPT_EFI: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
/// Máximo de caracteres del nombre de una partición GPT.
const GPT_NAME_MAX: usize = 36;
/// Máximo de particiones de una tabla GPT estándar.
const GPT_MAX_PARTS: usize = 128;

impl Fs {
    pub const ALL: [Fs; 8] = [Fs::Ext4, Fs::Fat32, Fs::ExFat, Fs::Ntfs, Fs::Btrfs, Fs::Xfs, Fs::Swap, Fs::Unformatted];

    /// Nombre para el usuario.
    pub fn name(&self) -> &'static str {
        match self {
            Fs::Ext4 => "ext4 (Linux)",
            Fs::Fat32 => t("FAT32 (compatible)"),
            Fs::ExFat => "exFAT",
            Fs::Ntfs => "NTFS (Windows)",
            Fs::Btrfs => "Btrfs (Linux)",
            Fs::Xfs => "XFS (Linux)",
            Fs::Swap => t("Intercambio (Linux)"),
            Fs::Unformatted => t("Sin formato"),
        }
    }

    /// Nombre corto, para componer frases.
    fn short(&self) -> &'static str {
        match self {
            Fs::Ext4 => "ext4",
            Fs::Fat32 => "FAT32",
            Fs::ExFat => "exFAT",
            Fs::Ntfs => "NTFS",
            Fs::Btrfs => "Btrfs",
            Fs::Xfs => "XFS",
            Fs::Swap => t("intercambio"),
            Fs::Unformatted => t("sin formato"),
        }
    }

    /// Identificador tal como lo da blkid; vacío para «sin formato».
    pub fn id(&self) -> &'static str {
        match self {
            Fs::Ext4 => "ext4",
            Fs::Fat32 => "vfat",
            Fs::ExFat => "exfat",
            Fs::Ntfs => "ntfs",
            Fs::Btrfs => "btrfs",
            Fs::Xfs => "xfs",
            Fs::Swap => "swap",
            Fs::Unformatted => "",
        }
    }

    pub fn from_id(id: &str) -> Option<Fs> {
        match id {
            "ext4" => Some(Fs::Ext4),
            "vfat" => Some(Fs::Fat32),
            "exfat" => Some(Fs::ExFat),
            "ntfs" | "ntfs3" => Some(Fs::Ntfs),
            "btrfs" => Some(Fs::Btrfs),
            "xfs" => Some(Fs::Xfs),
            "swap" => Some(Fs::Swap),
            "" => Some(Fs::Unformatted),
            _ => None,
        }
    }

    /// Programa que crea el sistema de archivos.
    pub fn mkfs_program(&self) -> Option<&'static str> {
        match self {
            Fs::Ext4 => Some("mkfs.ext4"),
            Fs::Fat32 => Some("mkfs.vfat"),
            Fs::ExFat => Some("mkfs.exfat"),
            Fs::Ntfs => Some("mkfs.ntfs"),
            Fs::Btrfs => Some("mkfs.btrfs"),
            Fs::Xfs => Some("mkfs.xfs"),
            Fs::Swap => Some("mkswap"),
            Fs::Unformatted => None,
        }
    }

    /// Paquete del sistema que aporta las herramientas de este formato.
    pub fn package(&self) -> &'static str {
        match self {
            Fs::Ext4 => "e2fsprogs",
            Fs::Fat32 => "dosfstools",
            Fs::ExFat => "exfatprogs",
            Fs::Ntfs => "ntfs-3g",
            Fs::Btrfs => "btrfs-progs",
            Fs::Xfs => "xfsprogs",
            Fs::Swap | Fs::Unformatted => "util-linux",
        }
    }

    /// El programa de formato está instalado.
    pub fn available(&self) -> bool {
        self.mkfs_program().is_none_or(|p| find_program(p).is_some())
    }

    /// Longitud máxima de la etiqueta. Para «sin formato» es la del nombre de una
    /// partición GPT, que es lo único que puede llevar.
    pub fn max_label(&self) -> usize {
        match self {
            Fs::Ext4 => 16,
            Fs::Fat32 => 11,
            Fs::ExFat => 11,
            Fs::Ntfs => 32,
            Fs::Btrfs => 255,
            Fs::Xfs => 12,
            Fs::Swap => 15,
            Fs::Unformatted => GPT_NAME_MAX,
        }
    }

    /// Tamaño mínimo razonable de una partición con este formato.
    pub fn min_size(&self) -> u64 {
        match self {
            Fs::Ext4 | Fs::ExFat | Fs::Ntfs | Fs::Swap => 16 * MIB,
            Fs::Fat32 => 40 * MIB,
            Fs::Btrfs => 256 * MIB,
            Fs::Xfs => 300 * MIB,
            Fs::Unformatted => MIB,
        }
    }

    /// Tamaño máximo, si el formato tiene límite.
    pub fn max_size(&self) -> Option<u64> {
        match self {
            Fs::Fat32 => Some(2048 * GIB),
            _ => None,
        }
    }

    pub fn can_grow(&self) -> bool {
        !matches!(self, Fs::Fat32 | Fs::ExFat)
    }

    pub fn can_shrink(&self) -> bool {
        matches!(self, Fs::Ext4 | Fs::Ntfs | Fs::Swap | Fs::Unformatted)
    }

    /// GUID del tipo de partición GPT que corresponde, en minúsculas como en el modelo.
    pub fn gpt_type(&self) -> &'static str {
        match self {
            Fs::Ext4 | Fs::Btrfs | Fs::Xfs | Fs::Unformatted => GPT_LINUX,
            Fs::Fat32 | Fs::ExFat | Fs::Ntfs => GPT_DATA,
            Fs::Swap => GPT_SWAP,
        }
    }

    /// Código del tipo de partición MBR que corresponde, como en el modelo («0x83»).
    pub fn mbr_type(&self) -> &'static str {
        match self {
            Fs::Ext4 | Fs::Btrfs | Fs::Xfs | Fs::Unformatted => "0x83",
            Fs::Fat32 => "0x0c",
            Fs::ExFat | Fs::Ntfs => "0x07",
            Fs::Swap => "0x82",
        }
    }

    /// Tipo de partición en la forma que espera sfdisk para la tabla indicada.
    fn sfdisk_type(&self, table: Table) -> String {
        match table {
            Table::Mbr => self.mbr_type().trim_start_matches("0x").to_string(),
            _ => self.gpt_type().to_string(),
        }
    }

    fn missing(&self) -> String {
        tr!(
            "No se puede formatear como {fs} porque falta el programa «{program}». Instala el paquete «{package}» y vuelve a intentarlo.",
            fs = self.short(),
            program = self.mkfs_program().unwrap_or(""),
            package = self.package()
        )
    }
}

/// Valida y normaliza una etiqueta para el sistema de archivos indicado. Una etiqueta
/// vacía siempre es válida. En FAT32 se pasa a mayúsculas. Ningún formato admite «/»
/// ni «..» como palabra suelta, exFAT tampoco `\ : < > | ? * "`, y XFS ni espacios ni
/// comillas ni `\`.
pub fn clean_label(fs: Fs, text: &str) -> Result<String, String> {
    let name = text.trim();
    if name.is_empty() {
        return Ok(String::new());
    }
    if name.chars().any(char::is_control) {
        return Err(tr!("El nombre no puede contener saltos de línea ni caracteres de control."));
    }
    if name.starts_with('-') {
        return Err(tr!("El nombre no puede empezar por un guion."));
    }
    // Las herramientas reciben el nombre como un argumento más: no debe poder confundirse
    // con una ruta.
    if name.contains('/') {
        return Err(tr!("El nombre no puede contener «/»."));
    }
    if name.split(['=', ',']).any(|piece| piece == "..") {
        return Err(tr!("El nombre no puede ser «..» ni contenerlo como palabra suelta."));
    }
    let label = match fs {
        Fs::Fat32 => {
            if !name.is_ascii() {
                return Err(tr!("En FAT32 el nombre solo admite letras sin tilde, números, espacios, guiones y guiones bajos."));
            }
            if let Some(c) = name.chars().find(|c| "*?.,;:/\\|+=<>[]\"".contains(*c)) {
                return Err(tr!("En FAT32 el nombre no puede contener «{symbol}».", symbol = c));
            }
            name.to_ascii_uppercase()
        }
        Fs::ExFat => {
            if let Some(c) = name.chars().find(|c| "\\:<>|?*\"".contains(*c)) {
                return Err(tr!("En exFAT el nombre no puede contener «{symbol}».", symbol = c));
            }
            name.to_string()
        }
        Fs::Xfs => {
            if name.chars().any(char::is_whitespace) {
                return Err(tr!("En XFS el nombre no puede contener espacios."));
            }
            // El nombre viaja dentro de una orden de xfs_db, que trata de forma especial
            // las comillas y la barra invertida.
            if let Some(c) = name.chars().find(|c| "\"'\\".contains(*c)) {
                return Err(tr!("En XFS el nombre no puede contener «{symbol}».", symbol = c));
            }
            name.to_string()
        }
        _ => name.to_string(),
    };
    let max = fs.max_label();
    // exFAT, NTFS y GPT cuentan caracteres (UTF-16); el resto, bytes en UTF-8.
    let by_chars = matches!(fs, Fs::ExFat | Fs::Ntfs | Fs::Unformatted);
    let len = if by_chars { label.encode_utf16().count() } else { label.len() };
    if len > max {
        // «Sin formato» siempre cuenta caracteres: solo los otros dos casos avisan de las tildes.
        return Err(if fs == Fs::Unformatted {
            tr!("El nombre es demasiado largo: el nombre de una partición admite como máximo {max} caracteres.", max = max)
        } else if by_chars || label.is_ascii() {
            tr!("El nombre es demasiado largo: un volumen {fs} admite como máximo {max} caracteres.", fs = fs.short(), max = max)
        } else {
            tr!("El nombre es demasiado largo: un volumen {fs} admite como máximo {max} caracteres, y las letras con tilde y la «ñ» cuentan doble.", fs = fs.short(), max = max)
        });
    }
    Ok(label)
}

/// Familia del sistema de archivos de un volumen existente, según lo nombra blkid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Ext,
    Fat,
    ExFat,
    Ntfs,
    Btrfs,
    Xfs,
    Swap,
    /// Sin sistema de archivos reconocible.
    Empty,
    /// Contenido que no se gestiona aquí: cifrado, LVM, RAID, otros sistemas.
    Other,
}

fn family(fs: &str) -> Family {
    match fs {
        "ext2" | "ext3" | "ext4" => Family::Ext,
        "vfat" | "fat32" | "fat16" | "fat12" | "msdos" => Family::Fat,
        "exfat" => Family::ExFat,
        "ntfs" | "ntfs3" => Family::Ntfs,
        "btrfs" => Family::Btrfs,
        "xfs" => Family::Xfs,
        "swap" => Family::Swap,
        "" => Family::Empty,
        _ => Family::Other,
    }
}

impl Family {
    /// Reglas de etiqueta aplicables (las del formato equivalente).
    fn label_rules(self) -> Option<Fs> {
        match self {
            Family::Ext => Some(Fs::Ext4),
            Family::Fat => Some(Fs::Fat32),
            Family::ExFat => Some(Fs::ExFat),
            Family::Ntfs => Some(Fs::Ntfs),
            Family::Btrfs => Some(Fs::Btrfs),
            Family::Xfs => Some(Fs::Xfs),
            Family::Swap => Some(Fs::Swap),
            Family::Empty | Family::Other => None,
        }
    }
}

// ───────────────────────── Operaciones ─────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// Borra el disco entero: tabla nueva y, si `fs` no es `Unformatted`, una única
    /// partición que lo ocupa todo. Con `Table::None` el disco queda sin tabla y el
    /// sistema de archivos (si se pide) ocupa el disco entero.
    EraseDisk { table: Table, fs: Fs, label: String },
    /// Crea una partición en un hueco (inicio y tamaño en bytes, ya alineados a 1 MiB).
    /// Los huecos válidos son los de `usable_segments`.
    Create { start: u64, size: u64, fs: Fs, label: String },
    Delete { number: u32 },
    /// Formatea una partición existente (`number: Some`) o el disco entero sin tabla (`None`).
    Format { number: Option<u32>, fs: Fs, label: String },
    /// Cambia el tamaño conservando el inicio y los datos.
    Resize { number: u32, new_size: u64 },
    SetLabel { number: Option<u32>, label: String },
    /// Marca de arranque de un disco MBR. El tipo «Sistema EFI» de GPT no se toca aquí.
    SetBootable { number: u32, on: bool },
    /// Comprobación del sistema de archivos; con `repair` intenta arreglarlo.
    Check { number: Option<u32>, repair: bool },
    /// Guarda una copia de la tabla de particiones en un archivo del usuario.
    BackupTable { file: PathBuf },
    /// Restaura la tabla de particiones desde una copia guardada.
    RestoreTable { file: PathBuf },
}

/// Aviso de progreso durante `execute`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// Empieza un paso («Formateando como ext4…»).
    Step(&'a str),
    /// Línea de salida del programa en curso.
    Line(&'a str),
}

const CHANGED: &str = tkey("El disco ha cambiado desde la última lectura; actualiza la lista de discos y vuelve a intentarlo.");
const NEEDS_DEVICE: &str = tkey("Esta operación solo se puede hacer sobre un disco conectado. Si es un archivo de imagen, conéctalo antes como disco.");
const DEMO_DISK: &str = tkey("Es un disco de demostración: sirve para ver cómo funciona DiskNova, pero no se puede modificar.");
const NOTE_UNMOUNTED: &str = tkey("El volumen ha quedado desmontado.");
const NOTE_LEFT_UNMOUNTED: &str = tkey("Para hacer la operación se han desmontado volúmenes de este disco, y siguen desmontados.");
const XFS_DIRTY_LOG: &str = tkey("El volumen se desconectó sin cerrar bien y tiene cambios pendientes de anotar. Móntalo y desmóntalo una vez para que se ponga al día y vuelve a intentarlo.");
const CHECK_OK: &str = tkey("No se han encontrado errores.");
const CHECK_FIXED: &str = tkey("Se han corregido errores.");
const CHECK_ERRORS: &str = tkey("Hay errores que requieren reparación.");
const NOTE_REREAD: &str = tkey("El sistema no ha podido releer la tabla de particiones: desconecta y vuelve a conectar el disco, o reinicia el equipo, para ver los cambios.");
const NTFS_BASIC: &str = tkey("En NTFS solo se hace una revisión básica; la comprobación completa se hace desde Windows con «chkdsk /f».");
const CHECK_LIVE: &str = tkey("El volumen está en uso, así que el resultado es orientativo: una comprobación fiable exige tenerlo desmontado.");

/// Añade una frase completa detrás de otra. La unión es un texto traducible porque no
/// todos los idiomas separan las frases con un espacio.
fn append(text: &str, note: &str) -> String {
    tr!("{text} {note}", text = text, note = note)
}

/// Lo que no se pudo hacer, seguido del motivo.
fn with_cause(what: &str, cause: &str) -> String {
    tr!("{what}. {error}", what = what, error = cause)
}

/// Lo que no se pudo hacer, como frase terminada.
fn sentence(what: &str) -> String {
    tr!("{what}.", what = what)
}

fn sector_of(disk: &Disk) -> u64 {
    if disk.sector == 0 {
        512
    } else {
        disk.sector
    }
}

fn is_block(disk: &Disk) -> bool {
    disk.path.starts_with("/dev/")
}

/// Ruta del dispositivo de la partición `number` de un disco: lleva una «p» delante del
/// número cuando el nombre del disco termina en dígito («/dev/nvme0n1p2», «/dev/sda2»).
pub fn partition_path(disk: &Disk, number: u32) -> String {
    if disk.path.ends_with(|c: char| c.is_ascii_digit()) {
        format!("{}p{number}", disk.path)
    } else {
        format!("{}{number}", disk.path)
    }
}

fn find_part(disk: &Disk, number: u32) -> Result<(usize, &Partition), String> {
    disk.partitions
        .iter()
        .enumerate()
        .find(|(_, p)| p.number == number)
        .ok_or_else(|| tr!("La partición {number} ya no existe en este disco. Actualiza la lista de discos.", number = number))
}

/// Volumen sobre el que actúa una operación: una partición o el disco entero sin tabla.
struct Target<'a> {
    vol: &'a Volume,
    part: Option<&'a Partition>,
    name: String,
    size: u64,
    read_only: bool,
}

fn whole_disk_name(disk: &Disk) -> String {
    if disk.vol.label.is_empty() {
        disk.display_name()
    } else {
        disk.vol.label.clone()
    }
}

fn target(disk: &Disk, number: Option<u32>) -> Result<Target<'_>, String> {
    match number {
        Some(n) => {
            let (_, p) = find_part(disk, n)?;
            Ok(Target { vol: &p.vol, part: Some(p), name: p.display_name(), size: p.size, read_only: p.read_only || disk.read_only })
        }
        None => {
            if disk.table != Table::None {
                return Err(tr!("Este disco tiene tabla de particiones: elige una de sus particiones."));
            }
            Ok(Target { vol: &disk.vol, part: None, name: whole_disk_name(disk), size: disk.size, read_only: disk.read_only })
        }
    }
}

/// Nombre del destino para títulos y avisos, aunque la operación no sea válida.
fn target_name(disk: &Disk, number: Option<u32>) -> String {
    match number {
        Some(n) => match find_part(disk, n) {
            Ok((_, p)) => p.display_name(),
            Err(_) => tr!("partición {number}", number = n),
        },
        None => whole_disk_name(disk),
    }
}

/// Por qué un volumen cuenta como «del sistema», en palabras para el usuario.
fn system_reason(vol: &Volume) -> String {
    let all = vol.mountpoints.iter().chain(vol.holders.iter().flat_map(|h| h.mountpoints.iter()));
    let mut found: Option<&str> = None;
    for m in all {
        match m.as_str() {
            "/" => return tr!("contiene el sistema que está en marcha"),
            "[SWAP]" => found = found.or(Some("[SWAP]")),
            "/boot" | "/boot/efi" | "/efi" | "/usr" | "/var" | "/home" => found = Some(m),
            _ => {}
        }
    }
    match found {
        Some("[SWAP]") => tr!("es la memoria de intercambio que el sistema está usando"),
        Some(m) => tr!("el sistema lo está usando en {mountpoint}", mountpoint = m),
        None => tr!("el sistema lo está usando"),
    }
}

fn holders_text(vol: &Volume) -> String {
    let kind = vol.holders.first().map(|h| h.kind.as_str()).unwrap_or("");
    let what = if kind == "crypt" {
        t("un volumen cifrado abierto")
    } else if kind == "lvm" {
        t("volúmenes LVM activos")
    } else if kind.starts_with("raid") {
        t("un RAID activo")
    } else {
        t("otros dispositivos que dependen de él")
    };
    let names: Vec<&str> = vol.holders.iter().map(|h| h.name.as_str()).filter(|n| !n.is_empty()).collect();
    if names.is_empty() {
        what.to_string()
    } else {
        tr!("{what} ({names})", what = what, names = names.join(", "))
    }
}

/// Acción sobre un volumen que `guard` puede rechazar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VolAction {
    Delete,
    Format,
}

/// Rechaza la acción si el volumen es del sistema o tiene dependientes abiertos.
fn guard(vol: &Volume, name: &str, action: VolAction) -> Result<(), String> {
    if vol.system() {
        let reason = system_reason(vol);
        return Err(match action {
            VolAction::Delete => tr!("No se puede eliminar «{name}»: {reason}.", name = name, reason = reason),
            VolAction::Format => tr!("No se puede formatear «{name}»: {reason}.", name = name, reason = reason),
        });
    }
    if !vol.holders.is_empty() {
        let holders = holders_text(vol);
        return Err(match action {
            VolAction::Delete => tr!("No se puede eliminar «{name}» porque contiene {holders}. Ciérralo o desactívalo antes.", name = name, holders = holders),
            VolAction::Format => tr!("No se puede formatear «{name}» porque contiene {holders}. Ciérralo o desactívalo antes.", name = name, holders = holders),
        });
    }
    Ok(())
}

fn guard_read_only(read_only: bool, name: &str) -> Result<(), String> {
    if read_only {
        Err(tr!("«{name}» es de solo lectura y no se puede modificar.", name = name))
    } else {
        Ok(())
    }
}

/// Comprueba formato disponible, tamaño y etiqueta; devuelve la etiqueta normalizada.
fn check_fs(disk: &Disk, fs: Fs, size: u64, label: &str) -> Result<String, String> {
    if fs == Fs::Unformatted {
        return Ok(String::new());
    }
    if !fs.available() {
        return Err(fs.missing());
    }
    let mut min = fs.min_size();
    if fs == Fs::Fat32 && sector_of(disk) >= 4096 {
        // FAT32 necesita al menos 65 525 clústeres, y un clúster no baja del sector.
        min = min.max(260 * MIB);
    }
    if size < min {
        return Err(tr!("{fs} necesita al menos {min}; aquí solo hay {size}.", fs = fs.short_cap(), min = fmt_size(min), size = fmt_size(size)));
    }
    if let Some(max) = fs.max_size() {
        if size > max {
            return Err(tr!(
                "{fs} no admite volúmenes de más de {max}; este tendría {size}. Elige exFAT, que tampoco tiene problemas de compatibilidad.",
                fs = fs.short_cap(),
                max = fmt_size(max),
                size = fmt_size(size)
            ));
        }
    }
    clean_label(fs, label)
}

impl Fs {
    /// Nombre corto con mayúscula inicial, para empezar frases.
    fn short_cap(&self) -> &'static str {
        match self {
            Fs::Ext4 => "Ext4",
            Fs::Swap => t("El intercambio"),
            Fs::Unformatted => t("Una partición sin formato"),
            other => other.short(),
        }
    }
}

impl Op {
    /// Título corto de la operación: «Eliminar «Datos»», «Crear partición de 20 GB»…
    pub fn title(&self, disk: &Disk) -> String {
        match self {
            Op::EraseDisk { .. } => tr!("Borrar «{name}»", name = disk.display_name()),
            Op::Create { size, .. } => tr!("Crear partición de {size}", size = fmt_size(*size)),
            Op::Delete { number } => tr!("Eliminar «{name}»", name = target_name(disk, Some(*number))),
            Op::Format { number, fs, .. } => {
                let name = target_name(disk, *number);
                if *fs == Fs::Unformatted {
                    tr!("Vaciar «{name}»", name = name)
                } else {
                    tr!("Formatear «{name}» como {fs}", name = name, fs = fs.short())
                }
            }
            Op::Resize { number, new_size } => {
                let name = target_name(disk, Some(*number));
                // Se anuncia lo que de verdad se va a hacer, con el tamaño ya redondeado.
                let (grows, size) = match find_part(disk, *number) {
                    Ok((i, p)) => {
                        let planned = planned_for(disk, i, *new_size);
                        (planned >= p.size, planned)
                    }
                    Err(_) => (true, *new_size),
                };
                if grows {
                    tr!("Ampliar «{name}» a {size}", name = name, size = fmt_size(size))
                } else {
                    tr!("Reducir «{name}» a {size}", name = name, size = fmt_size(size))
                }
            }
            Op::SetLabel { number, label } => {
                let name = target_name(disk, *number);
                if label.trim().is_empty() {
                    tr!("Quitar el nombre de «{name}»", name = name)
                } else {
                    tr!("Renombrar «{name}» como «{label}»", name = name, label = label.trim())
                }
            }
            Op::SetBootable { number, on } => {
                let name = target_name(disk, Some(*number));
                if *on {
                    tr!("Marcar «{name}» como partición de arranque", name = name)
                } else {
                    tr!("Quitar la marca de arranque de «{name}»", name = name)
                }
            }
            Op::Check { number, repair } => {
                let name = target_name(disk, *number);
                if *repair {
                    tr!("Reparar «{name}»", name = name)
                } else {
                    tr!("Comprobar «{name}»", name = name)
                }
            }
            Op::BackupTable { .. } => tr!("Guardar una copia de la tabla de particiones"),
            Op::RestoreTable { .. } => tr!("Restaurar la tabla de particiones"),
        }
    }

    /// La operación destruye datos y debe confirmarse expresamente.
    pub fn destructive(&self) -> bool {
        matches!(self, Op::EraseDisk { .. } | Op::Delete { .. } | Op::Format { .. } | Op::RestoreTable { .. })
    }

    /// Qué se pierde o qué va a pasar, en una o dos frases para el diálogo de confirmación.
    pub fn warning(&self, disk: &Disk) -> String {
        match self {
            Op::EraseDisk { .. } => {
                let n = disk.partitions.iter().filter(|p| p.kind != PartKind::Extended).count();
                let name = disk.display_name();
                let size = fmt_size(disk.size);
                match n {
                    0 => tr!("Se borrarán todos los datos de «{name}» ({size}). Esta acción no se puede deshacer.", name = name, size = size),
                    n => trn!(
                        n,
                        "Se borrarán todos los datos y su partición de «{name}» ({size}). Esta acción no se puede deshacer.",
                        "Se borrarán todos los datos y sus {n} particiones de «{name}» ({size}). Esta acción no se puede deshacer.",
                        name = name,
                        size = size
                    ),
                }
            }
            Op::Create { fs, .. } => {
                if *fs == Fs::Unformatted {
                    tr!("Se creará una partición vacía en el espacio libre. Los demás volúmenes no se tocan.")
                } else {
                    tr!("Se creará una partición {fs} en el espacio libre. Los demás volúmenes no se tocan.", fs = fs.short())
                }
            }
            Op::Delete { number } => match find_part(disk, *number) {
                Ok((_, p)) => {
                    let text = tr!("Se perderán todos los datos de «{name}» ({size}) y su espacio quedará libre. Esta acción no se puede deshacer.", name = p.display_name(), size = fmt_size(p.size));
                    if later_logicals(disk, p).next().is_some() {
                        append(&text, t("Las particiones lógicas que van detrás cambiarán de número."))
                    } else {
                        text
                    }
                }
                Err(e) => e,
            },
            Op::Format { number, .. } => match target(disk, *number) {
                Ok(tgt) => tr!("Se perderán todos los datos de «{name}» ({size}). Esta acción no se puede deshacer.", name = tgt.name, size = fmt_size(tgt.size)),
                Err(e) => e,
            },
            Op::Resize { number, new_size } => match find_part(disk, *number) {
                Ok((i, p)) => {
                    let text = if planned_for(disk, i, *new_size) < p.size {
                        t("Los datos se conservan, pero conviene tener una copia de seguridad antes de reducir un volumen. Puede tardar varios minutos: no desconectes el disco.")
                    } else {
                        t("Los datos se conservan. No desconectes el disco hasta que termine.")
                    };
                    if resize_unmounts(p, *new_size) {
                        append(text, t("El volumen se desmontará mientras dure la operación."))
                    } else {
                        text.to_string()
                    }
                }
                Err(e) => e,
            },
            Op::SetLabel { number, .. } => match target(disk, *number) {
                Ok(tgt) => {
                    if tgt.vol.mounted() && !tgt.vol.system() && label_unmounts(family(&tgt.vol.fs)) {
                        tr!("Solo cambia el nombre; los datos no se tocan. El volumen se desmontará para hacerlo.")
                    } else {
                        tr!("Solo cambia el nombre; los datos no se tocan.")
                    }
                }
                Err(e) => e,
            },
            Op::SetBootable { on, .. } => {
                if *on {
                    tr!("El equipo intentará arrancar desde esta partición. Las demás particiones del disco dejarán de estar marcadas.")
                } else {
                    tr!("El disco se quedará sin partición de arranque marcada; algunos equipos antiguos no podrán arrancar desde él.")
                }
            }
            Op::Check { number, repair } => {
                let will_unmount = target(disk, *number).map(|tgt| tgt.vol.mounted() && !tgt.vol.system()).unwrap_or(false);
                let text = if *repair {
                    t("Se revisará el sistema de archivos y se corregirán los errores que se encuentren. Puede tardar varios minutos.")
                } else {
                    t("Se revisará el sistema de archivos sin modificar nada. Puede tardar varios minutos.")
                };
                if will_unmount {
                    append(text, t("El volumen se desmontará para hacerlo."))
                } else {
                    text.to_string()
                }
            }
            Op::BackupTable { .. } => tr!("Se guardará la posición y el tamaño de las particiones, no su contenido. Sirve para recuperarlas si la tabla se daña."),
            Op::RestoreTable { .. } => tr!(
                "La tabla de particiones de «{name}» se sustituirá por la de la copia. Las particiones creadas o cambiadas después de hacer la copia dejarán de ser accesibles. Esta acción no se puede deshacer.",
                name = disk.display_name()
            ),
        }
    }
}

/// Particiones lógicas que cambian de número si se elimina `p` (las de número mayor).
fn later_logicals<'a>(disk: &'a Disk, p: &'a Partition) -> impl Iterator<Item = &'a Partition> {
    disk.partitions.iter().filter(move |l| p.kind == PartKind::Logical && l.kind == PartKind::Logical && l.number > p.number)
}

/// Familias cuyo cambio de nombre exige tener el volumen desmontado.
fn label_unmounts(fam: Family) -> bool {
    matches!(fam, Family::Fat | Family::ExFat | Family::Ntfs | Family::Xfs)
}

/// La redimensión pedida necesita desmontar el volumen.
fn resize_unmounts(p: &Partition, new_size: u64) -> bool {
    if !p.vol.mounted() || p.vol.system() {
        return false;
    }
    match family(&p.vol.fs) {
        Family::Ntfs => true,
        Family::Ext => new_size < p.size,
        _ => false,
    }
}

// ───────────────────────── Validación ─────────────────────────

/// Comprueba que la operación es posible; el error es el motivo para mostrar al usuario.
pub fn validate(disk: &Disk, op: &Op) -> Result<(), String> {
    if disk.demo {
        return Err(t(DEMO_DISK).into());
    }
    let read_only_ok = matches!(op, Op::BackupTable { .. } | Op::Check { repair: false, .. });
    if !read_only_ok {
        guard_read_only(disk.read_only, &disk.display_name())?;
    }
    match op {
        Op::EraseDisk { table, fs, label } => validate_erase(disk, *table, *fs, label),
        Op::Create { start, size, fs, label } => validate_create(disk, *start, *size, *fs, label),
        Op::Delete { number } => {
            let (_, p) = find_part(disk, *number)?;
            let name = p.display_name();
            guard_read_only(p.read_only, &name)?;
            if p.kind == PartKind::Extended {
                if disk.partitions.iter().any(|l| l.kind == PartKind::Logical) {
                    return Err(tr!("La partición extendida contiene particiones lógicas. Elimínalas antes de eliminar la extendida."));
                }
                return Ok(());
            }
            guard(&p.vol, &name, VolAction::Delete)?;
            // Al eliminar una lógica, las que van detrás cambian de número (y de nombre
            // de dispositivo); si alguna está en uso, el sistema no puede seguir el cambio.
            if let Some(later) = later_logicals(disk, p).find(|l| l.vol.busy()) {
                let later_name = later.display_name();
                return Err(if later.vol.system() {
                    tr!(
                        "Al eliminar esta partición cambian de número las que van detrás, y «{name}» está en uso: {reason}. Para eliminarla, arranca el equipo desde otro disco o memoria USB.",
                        name = later_name,
                        reason = system_reason(&later.vol)
                    )
                } else if later.vol.mounted() {
                    tr!("Al eliminar esta partición cambian de número las que van detrás, y «{name}» está en uso. Desmóntala antes.", name = later_name)
                } else {
                    tr!(
                        "Al eliminar esta partición cambian de número las que van detrás, y «{name}» contiene {holders}. Ciérralo o desactívalo antes.",
                        name = later_name,
                        holders = holders_text(&later.vol)
                    )
                });
            }
            Ok(())
        }
        Op::Format { number, fs, label } => {
            let tgt = target(disk, *number)?;
            if tgt.part.is_some_and(|p| p.kind == PartKind::Extended) {
                return Err(tr!("La partición extendida solo es un contenedor de particiones lógicas y no se puede formatear."));
            }
            guard_read_only(tgt.read_only, &tgt.name)?;
            guard(tgt.vol, &tgt.name, VolAction::Format)?;
            if number.is_some() && !is_block(disk) {
                return Err(t(NEEDS_DEVICE).into());
            }
            check_fs(disk, *fs, tgt.size, label).map(|_| ())
        }
        Op::Resize { number, new_size } => {
            let (i, p) = find_part(disk, *number)?;
            let (min, max) = resize_limits(disk, i)?;
            let name = p.display_name();
            if family(&p.vol.fs) != Family::Empty && !is_block(disk) {
                return Err(t(NEEDS_DEVICE).into());
            }
            if *new_size % sector_of(disk) != 0 {
                return Err(tr!("El tamaño nuevo debe ser un múltiplo del tamaño de sector del disco."));
            }
            if *new_size < min {
                return Err(if min == p.size {
                    tr!("«{name}» no se puede reducir en este momento; solo se puede ampliar.", name = name)
                } else {
                    tr!("«{name}» no se puede reducir por debajo de {min}.", name = name, min = fmt_size(min))
                });
            }
            if *new_size > max {
                return Err(if max == p.size {
                    tr!("«{name}» no se puede ampliar: no hay espacio libre justo a continuación.", name = name)
                } else {
                    tr!("«{name}» no se puede ampliar por encima de {max}: no hay más espacio libre a continuación.", name = name, max = fmt_size(max))
                });
            }
            if planned_size(*new_size, p.size, max) == p.size {
                return Err(tr!("«{name}» ya tiene ese tamaño.", name = name));
            }
            Ok(())
        }
        Op::SetLabel { number, label } => {
            let tgt = target(disk, *number)?;
            guard_read_only(tgt.read_only, &tgt.name)?;
            let fam = family(&tgt.vol.fs);
            match fam.label_rules() {
                Some(rules) => {
                    clean_label(rules, label)?;
                    if tgt.vol.mounted() && label_unmounts(fam) && tgt.vol.system() {
                        return Err(tr!("No se puede cambiar el nombre de «{name}» mientras el sistema lo usa: {reason}.", name = tgt.name, reason = system_reason(tgt.vol)));
                    }
                    if number.is_some() && !is_block(disk) {
                        return Err(t(NEEDS_DEVICE).into());
                    }
                    Ok(())
                }
                None => {
                    if tgt.part.is_some_and(|p| p.kind == PartKind::Extended) {
                        return Err(tr!("La partición extendida no lleva nombre."));
                    }
                    if disk.table == Table::Gpt && tgt.part.is_some() {
                        // Sin sistema de archivos conocido solo se cambia el nombre de la partición.
                        clean_label(Fs::Unformatted, label).map(|_| ())
                    } else if fam == Family::Empty {
                        Err(tr!("«{name}» no tiene formato, así que no puede llevar nombre. Formatéalo primero.", name = tgt.name))
                    } else {
                        Err(tr!("No se puede cambiar el nombre de un volumen de tipo {fs}.", fs = tgt.vol.fs_name()))
                    }
                }
            }
        }
        Op::SetBootable { number, on } => {
            let (_, p) = find_part(disk, *number)?;
            if disk.table != Table::Mbr {
                return Err(tr!("La marca de arranque solo existe en los discos MBR. En un disco GPT el equipo arranca desde la partición «Sistema EFI»."));
            }
            if p.kind != PartKind::Primary {
                return Err(tr!("Solo las particiones primarias pueden marcarse como partición de arranque."));
            }
            guard_read_only(p.read_only, &p.display_name())?;
            if *on == p.bootable {
                return Err(if *on {
                    tr!("«{name}» ya es la partición de arranque.", name = p.display_name())
                } else {
                    tr!("«{name}» no está marcada como partición de arranque.", name = p.display_name())
                });
            }
            Ok(())
        }
        Op::Check { number, repair } => validate_check(disk, *number, *repair),
        Op::BackupTable { file } => {
            if disk.table == Table::None {
                return Err(tr!("Este disco no tiene tabla de particiones, así que no hay nada que guardar."));
            }
            if file.as_os_str().is_empty() {
                return Err(tr!("Elige dónde guardar la copia."));
            }
            if file.starts_with("/dev") {
                return Err(tr!("Elige un archivo normal para guardar la copia, no un dispositivo."));
            }
            Ok(())
        }
        Op::RestoreTable { file } => {
            guard_whole_disk(disk, DiskAction::Restore)?;
            let text = read_dump(file)?;
            check_dump(&text, disk).map(|_| ())
        }
    }
}

/// Acción sobre un disco entero que `guard_whole_disk` puede rechazar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiskAction {
    Erase,
    Restore,
    Unmount,
}

/// Ninguna partición del disco puede ser del sistema ni tener dependientes abiertos.
fn guard_whole_disk(disk: &Disk, action: DiskAction) -> Result<(), String> {
    let name = disk.display_name();
    if disk.vol.system() {
        let reason = system_reason(&disk.vol);
        return Err(match action {
            DiskAction::Erase => tr!("No se puede borrar «{name}»: {reason}.", name = name, reason = reason),
            DiskAction::Restore => tr!("No se puede restaurar la tabla de «{name}»: {reason}.", name = name, reason = reason),
            DiskAction::Unmount => tr!("No se puede desmontar «{name}»: {reason}.", name = name, reason = reason),
        });
    }
    if let Some(p) = disk.partitions.iter().find(|p| p.vol.system()) {
        let partition = p.display_name();
        let reason = system_reason(&p.vol);
        return Err(match action {
            DiskAction::Erase => tr!("No se puede borrar «{name}» porque su partición «{partition}» está en uso: {reason}.", name = name, partition = partition, reason = reason),
            DiskAction::Restore => {
                tr!("No se puede restaurar la tabla de «{name}» porque su partición «{partition}» está en uso: {reason}.", name = name, partition = partition, reason = reason)
            }
            DiskAction::Unmount => tr!("No se puede desmontar «{name}» porque su partición «{partition}» está en uso: {reason}.", name = name, partition = partition, reason = reason),
        });
    }
    if !disk.vol.holders.is_empty() {
        let holders = holders_text(&disk.vol);
        return Err(match action {
            DiskAction::Erase => tr!("No se puede borrar «{name}» porque contiene {holders}. Ciérralo o desactívalo antes.", name = name, holders = holders),
            DiskAction::Restore => tr!("No se puede restaurar la tabla de «{name}» porque contiene {holders}. Ciérralo o desactívalo antes.", name = name, holders = holders),
            DiskAction::Unmount => tr!("No se puede desmontar «{name}» porque contiene {holders}. Ciérralo o desactívalo antes.", name = name, holders = holders),
        });
    }
    if let Some(p) = disk.partitions.iter().find(|p| !p.vol.holders.is_empty()) {
        let partition = p.display_name();
        let holders = holders_text(&p.vol);
        return Err(match action {
            DiskAction::Erase => {
                tr!("No se puede borrar «{name}» porque su partición «{partition}» contiene {holders}. Ciérralo o desactívalo antes.", name = name, partition = partition, holders = holders)
            }
            DiskAction::Restore => tr!(
                "No se puede restaurar la tabla de «{name}» porque su partición «{partition}» contiene {holders}. Ciérralo o desactívalo antes.",
                name = name,
                partition = partition,
                holders = holders
            ),
            DiskAction::Unmount => {
                tr!("No se puede desmontar «{name}» porque su partición «{partition}» contiene {holders}. Ciérralo o desactívalo antes.", name = name, partition = partition, holders = holders)
            }
        });
    }
    Ok(())
}

/// Primer byte y tamaño de la partición única que crea «Borrar» con la tabla indicada.
fn erase_layout(disk: &Disk, table: Table) -> (u64, u64) {
    let probe = Disk { size: disk.size, sector: disk.sector, table, ..Default::default() };
    let (first, last) = probe.usable();
    (first, last.saturating_sub(first))
}

fn validate_erase(disk: &Disk, table: Table, fs: Fs, label: &str) -> Result<(), String> {
    guard_whole_disk(disk, DiskAction::Erase)?;
    let sector = sector_of(disk);
    if table == Table::Mbr && disk.size / sector > u32::MAX as u64 {
        return Err(tr!("Una tabla MBR no puede usar discos de más de 2 TiB. Elige GPT para este disco."));
    }
    let size = match table {
        Table::None => disk.size,
        _ => erase_layout(disk, table).1,
    };
    if table != Table::None && size < MIB {
        return Err(tr!("El disco es demasiado pequeño para tener tabla de particiones."));
    }
    if !is_block(disk) && table != Table::None && fs != Fs::Unformatted {
        return Err(t(NEEDS_DEVICE).into());
    }
    check_fs(disk, fs, size, label).map(|_| ())
}

fn validate_create(disk: &Disk, start: u64, size: u64, fs: Fs, label: &str) -> Result<(), String> {
    if disk.table == Table::None {
        return Err(tr!("Este disco no tiene tabla de particiones. Usa «Borrar» sobre el disco para prepararlo y después podrás crear particiones."));
    }
    if size == 0 || start % MIB != 0 || size % MIB != 0 {
        return Err(tr!("La posición y el tamaño de la partición nueva deben ser múltiplos de 1 MiB."));
    }
    let end = start.checked_add(size).ok_or_else(|| tr!("El tamaño indicado no es válido."))?;
    let holds = |s: Segment| match s {
        Segment::Free { start: hs, size: hz, logical } if start >= hs && end <= hs + hz => Some(logical),
        _ => None,
    };
    let Some(logical) = usable_segments(disk).into_iter().find_map(holds) else {
        if disk.segments().into_iter().find_map(holds).is_some() {
            // Cabe en el hueco, pero pisaría la cabecera de la lógica que viene detrás.
            let limit = before_next_logical(disk, start, end);
            return Err(if limit > start {
                tr!(
                    "Hay que dejar 1 MiB libre delante de la partición lógica siguiente. Aquí la partición nueva puede medir como máximo {size}.",
                    size = fmt_size(limit - start)
                )
            } else {
                tr!("Hay que dejar 1 MiB libre delante de la partición lógica siguiente, y en este hueco no queda sitio.")
            });
        }
        return Err(tr!("La partición nueva no cabe en el espacio libre elegido. Actualiza la lista de discos y vuelve a intentarlo."));
    };
    match disk.table {
        Table::Mbr if !logical && disk.mbr_primary_slots() == 0 => {
            return Err(if disk.extended().is_some() {
                tr!("Este disco MBR ya tiene sus cuatro particiones primarias. Solo se pueden crear más dentro de la partición extendida.")
            } else {
                tr!("Un disco MBR admite como máximo cuatro particiones y este ya las tiene. Elimina alguna, o borra el disco con una tabla GPT.")
            });
        }
        Table::Gpt if disk.partitions.len() >= GPT_MAX_PARTS => {
            return Err(tr!("Este disco ya tiene {max} particiones, el máximo de una tabla GPT.", max = GPT_MAX_PARTS));
        }
        _ => {}
    }
    if !is_block(disk) && fs != Fs::Unformatted {
        return Err(t(NEEDS_DEVICE).into());
    }
    check_fs(disk, fs, size, label)?;
    if fs == Fs::Unformatted && disk.table == Table::Gpt {
        clean_label(Fs::Unformatted, label)?;
    }
    Ok(())
}

fn validate_check(disk: &Disk, number: Option<u32>, repair: bool) -> Result<(), String> {
    let tgt = target(disk, number)?;
    let name = tgt.name.as_str();
    let fam = family(&tgt.vol.fs);
    match fam {
        Family::Empty => return Err(tr!("«{name}» no tiene formato: no hay nada que comprobar.", name = name)),
        Family::Swap => return Err(tr!("El espacio de intercambio no guarda archivos y no necesita comprobación.")),
        Family::Other => return Err(tr!("No se puede comprobar un volumen de tipo {fs}.", fs = tgt.vol.fs_name())),
        _ => {}
    }
    if !tgt.vol.holders.is_empty() {
        return Err(tr!("No se puede comprobar «{name}» porque contiene {holders}.", name = name, holders = holders_text(tgt.vol)));
    }
    if repair {
        guard_read_only(tgt.read_only, &tgt.name)?;
        if fam == Family::Btrfs {
            return Err(tr!("Btrfs se repara por sí mismo mientras está en uso; aquí solo se puede comprobar."));
        }
        if tgt.vol.system() {
            return Err(tr!(
                "No se puede reparar «{name}» mientras el sistema lo usa: {reason}. Arranca el equipo desde otro disco o memoria USB para repararlo.",
                name = name,
                reason = system_reason(tgt.vol)
            ));
        }
    } else if tgt.vol.system() && !matches!(fam, Family::Ext | Family::Btrfs) {
        return Err(tr!("No se puede comprobar «{name}» mientras el sistema lo usa: {reason}.", name = name, reason = system_reason(tgt.vol)));
    }
    if number.is_some() && !is_block(disk) {
        return Err(t(NEEDS_DEVICE).into());
    }
    Ok(())
}

/// Tamaño que tendrá la partición: el pedido redondeado hacia arriba a 1 MiB, sin pasar
/// del máximo. El redondeo nunca cruza el tamaño actual: una petición de reducir no
/// acaba ampliando.
fn planned_size(new_size: u64, current: u64, max: u64) -> u64 {
    let rounded = new_size.div_ceil(MIB) * MIB;
    if new_size < current {
        rounded.min(current)
    } else {
        rounded.min(max).max(new_size.min(max))
    }
}

/// Primer byte de la partición lógica que sigue a la posición `from`, si la hay.
fn next_logical(disk: &Disk, from: u64) -> Option<u64> {
    disk.partitions.iter().filter(|l| l.kind == PartKind::Logical && l.start >= from).map(|l| l.start).min()
}

/// Final utilizable de un tramo que empieza en `from` y llega hasta `end`. Cada partición
/// lógica lleva delante un sector de cabecera (EBR) que la enlaza con las demás; se le
/// reserva el MiB anterior a su inicio. Si otra partición lo pisara, esa lógica y las
/// que la siguen desaparecerían.
fn before_next_logical(disk: &Disk, from: u64, end: u64) -> u64 {
    match next_logical(disk, from) {
        Some(next) => end.min(next.saturating_sub(MIB) / MIB * MIB),
        None => end,
    }
}

/// Tramos del disco como `Disk::segments`, pero con los huecos recortados para dejar
/// 1 MiB libre delante de la partición lógica siguiente y no pisar su cabecera. Afecta a
/// los huecos de la partición extendida y también al hueco primario que queda justo
/// delante de ella cuando la primera lógica empieza a menos de 1 MiB del inicio de la
/// extendida (discos particionados con herramientas antiguas): sfdisk no deja crear ahí.
/// Son los huecos en los que `Op::Create` acepta crear particiones.
pub fn usable_segments(disk: &Disk) -> Vec<Segment> {
    disk.segments()
        .into_iter()
        .filter_map(|s| match s {
            Segment::Free { start, size, logical } => {
                let end = before_next_logical(disk, start, start + size);
                (end > start && end - start >= MIB).then_some(Segment::Free { start, size: end - start, logical })
            }
            other => Some(other),
        })
        .collect()
}

/// Tamaño máximo al que puede crecer la partición `index`: hasta el final del hueco que
/// tiene justo detrás, sin pisar la cabecera de la partición lógica siguiente.
fn max_size(disk: &Disk, index: usize) -> u64 {
    let Some(p) = disk.partitions.get(index) else { return 0 };
    let mut end = p.end() + disk.free_after(index);
    if p.kind == PartKind::Logical {
        end = before_next_logical(disk, p.end(), end);
    }
    end.saturating_sub(p.start).max(p.size)
}

/// Tamaño que tendría la partición `index` con la redimensión pedida.
fn planned_for(disk: &Disk, index: usize, new_size: u64) -> u64 {
    let current = disk.partitions.get(index).map(|p| p.size).unwrap_or(0);
    planned_size(new_size, current, max_size(disk, index))
}

/// Límites de redimensión de una partición: (mínimo, máximo) en bytes, o el motivo por
/// el que no se puede redimensionar. `index` es la posición en `disk.partitions`.
///
/// El mínimo de un volumen ext o NTFS desmontado es provisional (no se conoce su uso):
/// el valor real se calcula y se comprueba al ejecutar, antes de tocar nada.
pub fn resize_limits(disk: &Disk, index: usize) -> Result<(u64, u64), String> {
    if disk.demo {
        return Err(t(DEMO_DISK).into());
    }
    let p = disk.partitions.get(index).ok_or_else(|| tr!("La partición ya no existe en este disco. Actualiza la lista de discos."))?;
    let name = p.display_name();
    guard_read_only(disk.read_only || p.read_only, &p.display_name())?;
    if p.kind == PartKind::Extended {
        return Err(tr!("La partición extendida no se puede redimensionar; redimensiona las particiones lógicas que contiene."));
    }
    if !p.vol.holders.is_empty() {
        return Err(tr!("No se puede cambiar el tamaño de «{name}» porque contiene {holders}. Ciérralo o desactívalo antes.", name = name, holders = holders_text(&p.vol)));
    }
    let max = max_size(disk, index);
    let room = max > p.size;
    let system = p.vol.system();
    let mounted = p.vol.mounted();
    let floor = |v: u64| (v.div_ceil(MIB) * MIB).min(p.size);

    let min = match family(&p.vol.fs) {
        Family::Fat | Family::ExFat => {
            return Err(tr!(
                "Los volúmenes {fs} no se pueden redimensionar conservando los datos. Copia su contenido a otro sitio, elimina la partición y créala de nuevo con el tamaño que quieras.",
                fs = p.vol.fs_name()
            ));
        }
        Family::Other => return Err(tr!("No se puede cambiar el tamaño de un volumen de tipo {fs}.", fs = p.vol.fs_name())),
        Family::Ext if system => {
            if !room {
                return Err(tr!("«{name}» está en uso por el sistema, así que solo se puede ampliar, y no hay espacio libre justo a continuación.", name = name));
            }
            p.size
        }
        Family::Ntfs if system => return Err(tr!("No se puede cambiar el tamaño de «{name}» mientras el sistema lo usa.", name = name)),
        Family::Ext | Family::Ntfs => match p.vol.used {
            // Margen para que el sistema de archivos siga siendo utilizable tras reducirlo.
            Some(used) => floor(used.saturating_add((used / 20).max(64 * MIB))),
            None => floor(Fs::Ext4.min_size()),
        },
        Family::Btrfs | Family::Xfs => {
            if !room {
                return Err(tr!("Los volúmenes {fs} solo se pueden ampliar, y no hay espacio libre justo a continuación de «{name}».", fs = p.vol.fs_name(), name = name));
            }
            if p.vol.mountpoint().is_none() {
                return Err(tr!("Los volúmenes {fs} se amplían mientras están montados. Monta «{name}» y vuelve a intentarlo.", fs = p.vol.fs_name(), name = name));
            }
            p.size
        }
        Family::Swap => {
            if mounted {
                return Err(tr!("«{name}» es memoria de intercambio en uso. Desactívala antes de cambiar su tamaño.", name = name));
            }
            floor(Fs::Swap.min_size())
        }
        Family::Empty => floor(MIB),
    };
    if min >= p.size && !room {
        return Err(tr!("«{name}» no se puede cambiar de tamaño: no admite reducirse más y no hay espacio libre justo a continuación.", name = name));
    }
    Ok((min, max))
}

// ───────────────────────── Tabla real del disco ─────────────────────────

/// Partición tal como está escrita en el disco (posiciones en bytes).
#[derive(Clone, Debug, PartialEq)]
struct RealPart {
    number: u32,
    start: u64,
    size: u64,
    /// Como en el modelo: GUID en minúsculas o «0x83».
    type_code: String,
    bootable: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct RealTable {
    label: Table,
    parts: Vec<RealPart>,
}

/// Indica si las particiones leídas pueden ser una tabla de verdad en un disco de
/// `disk_size` bytes: todas empiezan después del sector 0, tienen tamaño, caben en el
/// disco y no se pisan unas a otras.
fn coherent_parts(parts: &[RealPart], disk_size: u64) -> bool {
    let end = |r: &RealPart| r.start.checked_add(r.size).filter(|end| *end <= disk_size);
    let fits = |r: &RealPart| r.start > 0 && r.size > 0 && end(r).is_some();
    // Las sumas no desbordan: solo se comparan particiones que ya caben en el disco.
    let overlap = |a: &RealPart, b: &RealPart| a.start < b.start + b.size && b.start < a.start + a.size;
    parts.iter().enumerate().all(|(i, a)| fits(a) && parts[i + 1..].iter().all(|b| !fits(b) || !overlap(a, b)))
}

fn json_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// Interpreta la salida de `sfdisk --json`.
fn parse_table(json: &str, default_sector: u64) -> Result<RealTable, String> {
    let bad = || tr!("No se ha podido interpretar la tabla de particiones del disco.");
    let v: serde_json::Value = serde_json::from_str(json).map_err(|_| bad())?;
    let root = v.get("partitiontable").ok_or_else(bad)?;
    let label = match root.get("label").and_then(|l| l.as_str()) {
        Some("gpt") => Table::Gpt,
        Some("dos") => Table::Mbr,
        _ => Table::None,
    };
    if let Some(unit) = root.get("unit").and_then(|u| u.as_str()) {
        if unit != "sectors" {
            return Err(bad());
        }
    }
    let sector = root.get("sectorsize").and_then(json_u64).filter(|s| *s > 0).unwrap_or(default_sector);
    let device = root.get("device").and_then(|d| d.as_str()).unwrap_or("");
    let mut parts = Vec::new();
    if let Some(list) = root.get("partitions").and_then(|p| p.as_array()) {
        for item in list {
            let node = item.get("node").and_then(|n| n.as_str()).ok_or_else(bad)?;
            let rest = node.strip_prefix(device).unwrap_or(node);
            let digits = rest.len() - rest.bytes().rev().take_while(u8::is_ascii_digit).count();
            let number: u32 = rest[digits..].parse().map_err(|_| bad())?;
            let start = item.get("start").and_then(json_u64).ok_or_else(bad)?;
            let size = item.get("size").and_then(json_u64).ok_or_else(bad)?;
            let raw = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
            let type_code = if label == Table::Mbr {
                u8::from_str_radix(raw.trim_start_matches("0x"), 16).map(|c| format!("0x{c:02x}")).unwrap_or_else(|_| raw.to_ascii_lowercase())
            } else {
                raw.to_ascii_lowercase()
            };
            let bootable = item.get("bootable").and_then(|b| b.as_bool()).unwrap_or(false);
            parts.push(RealPart {
                number,
                start: start.checked_mul(sector).ok_or_else(bad)?,
                size: size.checked_mul(sector).ok_or_else(bad)?,
                type_code,
                bootable,
            });
        }
    }
    Ok(RealTable { label, parts })
}

// ───────────────────────── Copia de la tabla ─────────────────────────

const DUMP_MAX: u64 = MIB;

fn read_dump(file: &Path) -> Result<String, String> {
    let shown = file.display();
    let meta = std::fs::metadata(file).map_err(|e| tr!("No se ha podido abrir {file}: {reason}.", file = shown, reason = io_reason(&e)))?;
    if !meta.is_file() || meta.len() > DUMP_MAX {
        return Err(tr!("{file} no es una copia de la tabla de particiones.", file = shown));
    }
    let bytes = std::fs::read(file).map_err(|e| tr!("No se ha podido leer {file}: {reason}.", file = shown, reason = io_reason(&e)))?;
    String::from_utf8(bytes).map_err(|_| tr!("{file} no es una copia de la tabla de particiones.", file = shown))
}

fn io_reason(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => tr!("el archivo o la carpeta no existe"),
        std::io::ErrorKind::PermissionDenied => tr!("no tienes permiso"),
        _ => match e.raw_os_error() {
            Some(libc::ENOSPC) => tr!("no queda espacio en el destino"),
            Some(libc::EROFS) => tr!("el destino es de solo lectura"),
            Some(libc::EISDIR) => tr!("es una carpeta"),
            _ => e.to_string(),
        },
    }
}

/// Número que sigue a `key` («start=») en una línea de volcado.
fn dump_field(line: &str, key: &str) -> Option<u64> {
    let mut from = 0;
    while let Some(pos) = line[from..].find(key) {
        let at = from + pos;
        // La clave debe empezar palabra: «size=» no vale dentro de «sector-size=».
        let boundary = at == 0 || !line.as_bytes()[at - 1].is_ascii_alphanumeric() && line.as_bytes()[at - 1] != b'-';
        if boundary {
            let rest = line[at + key.len()..].trim_start();
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            return digits.parse().ok();
        }
        from = at + key.len();
    }
    None
}

/// Resumen de una copia de tabla válida para un disco.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DumpInfo {
    label: Table,
    parts: usize,
}

/// Comprueba que `text` es un volcado de tabla de particiones y que cabe en `disk`.
fn check_dump(text: &str, disk: &Disk) -> Result<DumpInfo, String> {
    let not_dump = || tr!("El archivo no es una copia de la tabla de particiones hecha con DiskNova o con sfdisk.");
    let sector = sector_of(disk);
    let mut label = Table::None;
    let mut dump_sector = sector;
    let mut last_lba: Option<u64> = None;
    let mut need: u64 = 0;
    let mut parts = 0usize;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.contains("start=") {
            let start = dump_field(line, "start=").ok_or_else(not_dump)?;
            let size = dump_field(line, "size=").ok_or_else(not_dump)?;
            need = need.max(start.checked_add(size).ok_or_else(not_dump)?);
            parts += 1;
            continue;
        }
        let (key, value) = line.split_once(':').ok_or_else(not_dump)?;
        let value = value.trim();
        match key.trim() {
            "label" => {
                label = match value {
                    "gpt" => Table::Gpt,
                    "dos" => Table::Mbr,
                    other => return Err(tr!("La copia usa un tipo de tabla ({kind}) que DiskNova no gestiona.", kind = other)),
                }
            }
            "unit" => {
                if value != "sectors" {
                    return Err(not_dump());
                }
            }
            "sector-size" => dump_sector = value.parse().map_err(|_| not_dump())?,
            "last-lba" => last_lba = Some(value.parse().map_err(|_| not_dump())?),
            "first-lba" | "table-length" => {
                value.parse::<u64>().map_err(|_| not_dump())?;
            }
            // Otras cabeceras (identificador, dispositivo de origen, o las que añadan
            // versiones futuras) no afectan a las comprobaciones.
            other if !other.is_empty() && other.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') => {}
            _ => return Err(not_dump()),
        }
    }
    if label == Table::None {
        return Err(not_dump());
    }
    if dump_sector != sector {
        return Err(tr!("La copia es de un disco con sectores de {dump_sector} bytes y este los tiene de {sector}: no se puede restaurar aquí.", dump_sector = dump_sector, sector = sector));
    }
    if let Some(last) = last_lba {
        need = need.max(last.saturating_add(1));
    }
    let need_bytes = need.checked_mul(sector).ok_or_else(not_dump)?;
    if need_bytes > disk.size {
        return Err(tr!(
            "La copia es de un disco más grande: necesita al menos {needed} y este tiene {size}.",
            needed = fmt_size(need_bytes),
            size = fmt_size(disk.size)
        ));
    }
    Ok(DumpInfo { label, parts })
}

/// Texto que se pasa a sfdisk para restaurar una copia: el volcado sin la cabecera
/// «last-lba». Esa cabecera es el final utilizable del disco de origen: si se conservara
/// al restaurar en un disco mayor, el espacio de más quedaría fuera de la tabla y no se
/// podría usar. Sin ella, sfdisk la calcula para el disco de destino (en uno del mismo
/// tamaño sale la misma). Las líneas de partición no se tocan nunca.
fn restore_script(text: &str) -> String {
    let is_last_lba = |line: &str| !line.contains("start=") && line.split_once(':').is_some_and(|(key, _)| key.trim() == "last-lba");
    text.lines().filter(|l| !is_last_lba(l)).map(|l| format!("{l}\n")).collect()
}

// ───────────────────────── Ejecución ─────────────────────────

/// Ejecuta la operación. `disk` es el estado recién leído. Devuelve un resumen legible
/// (para `Check`, el resultado de la comprobación; para `BackupTable`, nada).
///
/// Antes de modificar nada se vuelve a validar la operación y se compara `disk` con el
/// disco real; si no coinciden, no se toca nada.
pub fn execute(runner: &mut dyn Runner, disk: &Disk, op: &Op, on_event: &mut dyn FnMut(Event)) -> Result<String, String> {
    validate(disk, op)?;
    let mut cx = Ctx { runner, on_event, disk, block: is_block(disk), notes: Vec::new(), unmounted: false };
    let result = match op {
        Op::EraseDisk { table, fs, label } => cx.erase(*table, *fs, label),
        Op::Create { start, size, fs, label } => cx.create(*start, *size, *fs, label),
        Op::Delete { number } => cx.delete(*number),
        Op::Format { number, fs, label } => cx.format(*number, *fs, label),
        Op::Resize { number, new_size } => cx.resize(*number, *new_size),
        Op::SetLabel { number, label } => cx.set_label(*number, label),
        Op::SetBootable { number, on } => cx.set_bootable(*number, *on),
        Op::Check { number, repair } => cx.check(*number, *repair),
        Op::BackupTable { file } => cx.backup(file),
        Op::RestoreTable { file } => cx.restore(file),
    };
    // Las observaciones valen también si la operación se ha quedado a medias: el usuario
    // debe saber que su volumen está desmontado o que tiene que reconectar el disco.
    // Las observaciones se guardan por su clave y se traducen aquí, al mostrarlas.
    let mut notes = cx.notes;
    if result.is_err() && cx.unmounted && !notes.contains(&NOTE_UNMOUNTED) {
        notes.push(NOTE_LEFT_UNMOUNTED);
    }
    match result {
        Ok(mut text) => {
            for note in notes {
                text = if text.is_empty() { t(note).to_string() } else { append(&text, t(note)) };
            }
            Ok(text)
        }
        Err(mut text) => {
            for note in notes {
                text.push('\n');
                text.push_str(t(note));
            }
            Err(text)
        }
    }
}

/// Desmonta todo lo que haya montado de un disco, como paso previo a sobrescribirlo
/// entero: el disco, todas sus particiones y todos sus puntos de montaje, y desactiva el
/// intercambio que tenga en uso. No se fía solo de `disk`: pregunta al sistema qué hay
/// montado y repite hasta que no queda nada.
///
/// Se niega, sin desmontar nada, si alguna parte del disco es del sistema (raíz,
/// arranque, /usr, /var, /home) o tiene abiertos volúmenes cifrados, LVM o RAID. Un
/// archivo de imagen no tiene nada montado y se da por bueno.
///
/// Devuelve si ha desmontado algo, para que quien llama pueda avisar de ello si lo que
/// viene después falla. Si es el propio desmontaje el que se queda a medias, el error ya
/// dice que hay volúmenes que siguen desmontados.
pub fn unmount_all(runner: &mut dyn Runner, disk: &Disk, on_event: &mut dyn FnMut(Event)) -> Result<bool, String> {
    if disk.demo {
        return Err(t(DEMO_DISK).into());
    }
    // El intercambio en uso no impide seguir: se desactiva. Lo demás que cuenta como
    // «del sistema», sí.
    let mut known = disk.clone();
    known.vol.mountpoints.retain(|m| m != "[SWAP]");
    for p in &mut known.partitions {
        p.vol.mountpoints.retain(|m| m != "[SWAP]");
    }
    guard_whole_disk(&known, DiskAction::Unmount)?;
    if !is_block(disk) {
        return Ok(false);
    }
    let mut cx = Ctx { runner, on_event, disk, block: true, notes: Vec::new(), unmounted: false };
    match cx.release_disk() {
        Ok(()) => Ok(cx.unmounted),
        Err(e) if cx.unmounted => Err(format!("{e}\n{}", t(NOTE_LEFT_UNMOUNTED))),
        Err(e) => Err(e),
    }
}

/// Dispositivo del árbol de un disco tal como lo ve el sistema en este momento.
#[derive(Clone, Debug, PartialEq)]
struct LiveDevice {
    path: String,
    name: String,
    /// Tipo que da lsblk: «disk», «part», «crypt», «lvm», «raid1»…
    kind: String,
    /// Depende de una partición o del disco sin ser una partición: cifrado abierto,
    /// volumen LVM, RAID…
    holder: bool,
    mountpoints: Vec<String>,
}

/// Interpreta la salida de `lsblk --json -o NAME,PATH,TYPE,MOUNTPOINTS <disco>` (o con
/// «MOUNTPOINT» en versiones antiguas) y devuelve el disco y todo lo que cuelga de él.
fn parse_live(json: &str) -> Option<Vec<LiveDevice>> {
    fn walk(item: &serde_json::Value, depth: usize, out: &mut Vec<LiveDevice>) -> Option<()> {
        let text = |key: &str| item.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let path = text("path");
        if path.is_empty() {
            return None;
        }
        let kind = text("type");
        let mut mountpoints: Vec<String> = match item.get("mountpoints").and_then(|m| m.as_array()) {
            Some(list) => list.iter().filter_map(|m| m.as_str()).map(str::to_string).collect(),
            None => item.get("mountpoint").and_then(|m| m.as_str()).map(|m| vec![m.to_string()]).unwrap_or_default(),
        };
        mountpoints.retain(|m| !m.is_empty());
        let holder = depth > 1 || (depth == 1 && kind != "part");
        out.push(LiveDevice { path, name: text("name"), kind, holder, mountpoints });
        if let Some(children) = item.get("children").and_then(|c| c.as_array()) {
            for child in children {
                walk(child, depth + 1, out)?;
            }
        }
        Some(())
    }
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let mut out = Vec::new();
    for item in v.get("blockdevices")?.as_array()? {
        walk(item, 0, &mut out)?;
    }
    Some(out)
}

/// Paquete del sistema que aporta cada programa.
fn package_of(program: &str) -> &'static str {
    match program {
        "sfdisk" => "fdisk",
        "partprobe" => "parted",
        "udevadm" => "udev",
        "e2fsck" | "resize2fs" | "e2label" | "tune2fs" | "mkfs.ext4" => "e2fsprogs",
        "fsck.fat" | "fatlabel" | "mkfs.vfat" => "dosfstools",
        "fsck.exfat" | "exfatlabel" | "mkfs.exfat" => "exfatprogs",
        "ntfsresize" | "ntfsfix" | "ntfslabel" | "mkfs.ntfs" => "ntfs-3g",
        "btrfs" | "mkfs.btrfs" => "btrfs-progs",
        "xfs_repair" | "xfs_db" | "xfs_growfs" | "mkfs.xfs" => "xfsprogs",
        _ => "util-linux",
    }
}

/// Si el programa no está instalado, el mensaje que lo explica.
fn not_installed(program: &str) -> Option<String> {
    if find_program(program).is_some() {
        return None;
    }
    Some(tr!("Falta el programa «{program}». Instala el paquete «{package}» y vuelve a intentarlo.", program = program, package = package_of(program)))
}

/// Traduce los motivos de fallo más habituales que dan las herramientas.
fn hint(detail: &str) -> Option<&'static str> {
    let d = detail.to_ascii_lowercase();
    if d.contains("resource busy") || d.contains("is busy") || d.contains("is mounted") || d.contains("currently mounted") {
        Some(t("El dispositivo está en uso: cierra los programas que lo estén usando, desmonta sus volúmenes y vuelve a intentarlo."))
    } else if d.contains("permission denied") || d.contains("operation not permitted") {
        Some(t("No hay permiso para modificar este dispositivo."))
    } else if d.contains("no such file or directory") || d.contains("no such device") || d.contains("no medium found") {
        Some(t("El disco ya no está conectado. Actualiza la lista de discos."))
    } else if d.contains("read-only") {
        Some(t("El dispositivo está protegido contra escritura."))
    } else if d.contains("input/output error") {
        Some(t("Ha habido un error de lectura o escritura: el disco puede estar dañado."))
    } else {
        None
    }
}

/// Línea de presentación de un programa («e2fsck 1.47.2 (1-Jan-2025)»), que no explica nada.
fn is_banner(line: &str) -> bool {
    let mut words = line.split_whitespace();
    let (Some(_), Some(second)) = (words.next(), words.next()) else { return false };
    let version = second.trim_start_matches('v');
    line.len() < 60 && (second == "version" || (version.starts_with(|c: char| c.is_ascii_digit()) && version.contains('.') && !version.ends_with(':')))
}

/// Últimas líneas útiles de la salida de un programa que ha fallado: las de error si
/// las hay y, si no, las de la salida normal.
fn tail(out: &Output) -> String {
    let useful = |text: &str| -> Vec<String> { text.lines().map(str::trim).filter(|l| !l.is_empty() && !is_banner(l)).map(str::to_string).collect() };
    let mut lines = useful(&out.stderr);
    if lines.is_empty() {
        lines = useful(&out.stdout);
    }
    lines[lines.len().saturating_sub(3)..].join("\n")
}

/// Mensaje de error de un paso: qué no se pudo hacer y qué dijo el programa.
fn failure(what: &str, out: &Output) -> String {
    let detail = tail(out);
    if detail.is_empty() {
        return tr!("{what} (código de error {code}).", what = what, code = out.code);
    }
    match hint(&detail) {
        Some(h) => tr!("{what}. {hint}\n{detail}", what = what, hint = h, detail = detail),
        None => tr!("{what}:\n{detail}", what = what, detail = detail),
    }
}

/// Resultado de comprobar un sistema de archivos.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Clean,
    Fixed,
    /// Hay errores y no se ha intentado (o no se ha conseguido) corregirlos.
    Errors,
    /// El programa no ha podido hacer la comprobación.
    Failed,
}

/// Interpreta el código de salida de e2fsck (y de fsck.exfat, que usa los mismos):
/// 1 y 2 indican errores corregidos; 4, errores sin corregir (puede venir acompañado del
/// 8); 8 a solas, que no se pudo comprobar; 16 o más, uso incorrecto o cancelación.
fn fsck_verdict(code: i32) -> Verdict {
    if !(0..16).contains(&code) {
        Verdict::Failed
    } else if code & 4 != 0 {
        Verdict::Errors
    } else if code & 8 != 0 {
        Verdict::Failed
    } else if code == 0 {
        Verdict::Clean
    } else {
        Verdict::Fixed
    }
}

struct Ctx<'a> {
    runner: &'a mut dyn Runner,
    on_event: &'a mut dyn FnMut(Event),
    disk: &'a Disk,
    /// El destino es un dispositivo de bloques (y no un archivo de imagen).
    block: bool,
    /// Observaciones que se añaden al resumen final: sus claves, sin traducir.
    notes: Vec<&'static str>,
    /// Se ha desmontado algún volumen durante la operación.
    unmounted: bool,
}

impl Ctx<'_> {
    fn step(&mut self, text: &str) {
        (self.on_event)(Event::Step(text));
    }

    /// Ejecuta un programa enviando su salida como eventos.
    fn run(&mut self, program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let on_event = &mut *self.on_event;
        self.runner.run(program, &args, stdin, &mut |line| on_event(Event::Line(line))).map_err(|e| not_installed(program).unwrap_or(e))
    }

    /// Ejecuta un programa de consulta, sin mostrar su salida.
    fn query(&mut self, program: &str, args: &[&str]) -> Result<Output, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        self.runner.run(program, &args, None, &mut |_| {}).map_err(|e| not_installed(program).unwrap_or(e))
    }

    /// Ejecuta un programa que debe terminar bien; si no, el error empieza por `what`.
    fn must(&mut self, what: &str, program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output, String> {
        let out = self.run(program, args, stdin).map_err(|e| with_cause(what, &e))?;
        if out.ok() {
            Ok(out)
        } else {
            Err(failure(what, &out))
        }
    }

    /// Lanza sfdisk para modificar la tabla. Sobre un dispositivo nunca se deja que
    /// avise él al núcleo: se hace después, de forma controlada, con `reread`.
    fn sfdisk(&mut self, what: &str, args: &[&str], script: Option<&str>) -> Result<Output, String> {
        let mut all = vec!["--quiet"];
        if self.block {
            all.extend(["--no-reread", "--no-tell-kernel"]);
        }
        all.extend_from_slice(args);
        self.must(what, "sfdisk", &all, script)
    }

    /// Hace que el sistema vea la tabla recién escrita.
    fn reread(&mut self) {
        if !self.block {
            return;
        }
        self.step(t("Actualizando la lista de particiones…"));
        let path = self.disk.path.as_str();
        let mut ok = matches!(self.run("partx", &["-u", path], None), Ok(o) if o.ok());
        if !ok {
            ok = matches!(self.run("partprobe", &[path], None), Ok(o) if o.ok());
        }
        self.settle();
        if !ok {
            self.notes.push(NOTE_REREAD);
        }
    }

    fn settle(&mut self) {
        if self.block {
            let _ = self.run("udevadm", &["settle", "--timeout=15"], None);
        }
    }

    fn real_size(&mut self) -> Result<u64, String> {
        let path = self.disk.path.as_str();
        if self.block {
            let what = tr!("No se ha podido leer el tamaño de {device}", device = path);
            let out = self.query("blockdev", &["--getsize64", path]).map_err(|e| with_cause(&what, &e))?;
            if !out.ok() {
                return Err(failure(&what, &out));
            }
            out.stdout.trim().parse().map_err(|_| sentence(&what))
        } else {
            std::fs::metadata(path).map(|m| m.len()).map_err(|e| tr!("No se ha podido abrir {file}: {reason}.", file = path, reason = io_reason(&e)))
        }
    }

    /// Lee la tabla de particiones escrita en el disco.
    fn read_table(&mut self) -> Result<RealTable, String> {
        let what = t("No se ha podido leer la tabla de particiones");
        let out = self.query("sfdisk", &["--json", self.disk.path.as_str()]).map_err(|e| with_cause(what, &e))?;
        if !out.ok() {
            if out.stderr.contains("does not contain a recognized partition table") {
                return Ok(RealTable { label: Table::None, parts: Vec::new() });
            }
            return Err(failure(what, &out));
        }
        parse_table(&out.stdout, sector_of(self.disk))
    }

    /// Compara el estado leído con el disco real. Si algo no coincide, la operación se
    /// abandona sin tocar nada.
    fn verify(&mut self) -> Result<RealTable, String> {
        self.step(t("Comprobando el estado del disco…"));
        if self.real_size()? != self.disk.size {
            return Err(t(CHANGED).into());
        }
        if self.disk.table == Table::None {
            // Aunque el modelo lo dé por «sin tabla», el disco puede haber recibido una
            // entretanto: si ahora tiene particiones que no conocemos, ha cambiado. (Se
            // miran las particiones y no el tipo de tabla: una tabla vacía no contiene
            // nada que perder, y hay tablas de otros sistemas que aquí no se gestionan.)
            let real = self.read_table()?;
            // El sector de arranque FAT, exFAT o NTFS que escribe Windows lleva texto donde
            // iría la tabla MBR, y sfdisk lo lee como particiones imposibles: fuera del
            // disco, vacías, en el sector 0 o solapadas entre sí (en un disco de 2 TB las
            // de NTFS caben todas, pero se pisan). Si el modelo dice que el disco entero es
            // un sistema de archivos, eso no es una tabla nueva. Una tabla de verdad escrita
            // entretanto tiene particiones coherentes y se sigue detectando.
            let boot_sector = real.label == Table::Mbr && !self.disk.vol.fs.is_empty() && !coherent_parts(&real.parts, self.disk.size);
            if !boot_sector && !real.parts.is_empty() && real.parts.len() != self.disk.partitions.len() {
                return Err(t(CHANGED).into());
            }
            return Ok(RealTable { label: Table::None, parts: Vec::new() });
        }
        let real = self.read_table()?;
        if real.label != self.disk.table || real.parts.len() != self.disk.partitions.len() {
            return Err(t(CHANGED).into());
        }
        for p in &self.disk.partitions {
            // El sistema no informa del tamaño real de la extendida: basta su inicio.
            let same = real.parts.iter().any(|r| r.number == p.number && r.start == p.start && (r.size == p.size || p.kind == PartKind::Extended));
            if !same {
                return Err(t(CHANGED).into());
            }
        }
        Ok(real)
    }

    /// Ruta del dispositivo de una partición del modelo.
    fn node(&self, p: &Partition) -> Result<String, String> {
        if !self.block {
            return Err(t(NEEDS_DEVICE).into());
        }
        Ok(if p.path.starts_with("/dev/") { p.path.clone() } else { partition_path(self.disk, p.number) })
    }

    /// Ruta del dispositivo del destino: la partición o el disco entero.
    fn target_node(&self, tgt: &Target) -> Result<String, String> {
        match tgt.part {
            Some(p) => self.node(p),
            None => Ok(self.disk.path.clone()),
        }
    }

    /// Desmonta un volumen de todos sus puntos de montaje (o desactiva el intercambio).
    fn unmount(&mut self, vol: &Volume, node: &str, name: &str) -> Result<(), String> {
        if !vol.mounted() {
            return Ok(());
        }
        if vol.system() {
            return Err(tr!("«{name}» está en uso por el sistema y no se puede desmontar.", name = name));
        }
        self.step(&tr!("Desmontando «{name}»…", name = name));
        let busy = tr!("No se ha podido desmontar «{name}» porque está en uso. Cierra los programas y las carpetas que lo estén usando y vuelve a intentarlo", name = name);
        let mut points: Vec<&str> = vol.mountpoints.iter().map(String::as_str).collect();
        // Primero los más profundos, por si hay montajes anidados.
        points.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
        points.dedup();
        for m in points {
            let (program, arg, gone) = if m == "[SWAP]" {
                // «Invalid argument»: ya no es intercambio activo.
                ("swapoff", node, "invalid argument")
            } else if m.starts_with('/') {
                ("umount", m, "not mounted")
            } else {
                continue;
            };
            let out = self.run(program, &[arg], None).map_err(|e| with_cause(&busy, &e))?;
            if out.ok() {
                self.unmounted = true;
            } else if !out.message().to_ascii_lowercase().contains(gone) {
                // Si ya estaba desmontado (lo hizo el usuario tras la lectura), no hay
                // nada que hacer; cualquier otro fallo sí impide seguir.
                return Err(failure(&busy, &out));
            }
        }
        Ok(())
    }

    /// Desmonta todo lo montado del disco.
    fn unmount_all(&mut self) -> Result<(), String> {
        let disk = self.disk;
        if disk.vol.mounted() {
            self.unmount(&disk.vol, &disk.path, &whole_disk_name(disk))?;
        }
        for p in &disk.partitions {
            if p.vol.mounted() {
                let node = self.node(p)?;
                self.unmount(&p.vol, &node, &p.display_name())?;
            }
        }
        Ok(())
    }

    /// Lee del sistema qué hay montado ahora mismo en el disco y en lo que cuelga de él.
    fn live_devices(&mut self) -> Result<Vec<LiveDevice>, String> {
        let what = t("No se ha podido comprobar qué hay montado en el disco");
        let path = self.disk.path.as_str();
        let mut out = self.query("lsblk", &["--json", "-o", "NAME,PATH,TYPE,MOUNTPOINTS", path]).map_err(|e| with_cause(what, &e))?;
        if !out.ok() && out.stderr.contains("unknown column") {
            // Las versiones antiguas de lsblk solo dan un punto de montaje por
            // dispositivo; los demás aparecen en las vueltas siguientes.
            out = self.query("lsblk", &["--json", "-o", "NAME,PATH,TYPE,MOUNTPOINT", path]).map_err(|e| with_cause(what, &e))?;
        }
        if !out.ok() {
            return Err(failure(what, &out));
        }
        parse_live(&out.stdout).ok_or_else(|| sentence(what))
    }

    /// Nombre para el usuario de un dispositivo del disco.
    fn live_name(&self, node: &str) -> String {
        let disk = self.disk;
        if node == disk.path {
            return whole_disk_name(disk);
        }
        match disk.partitions.iter().find(|p| p.path == node || partition_path(disk, p.number) == node) {
            Some(p) => p.display_name(),
            None => node.to_string(),
        }
    }

    /// Desmonta todo lo montado del disco según el sistema, y no según el modelo: repite
    /// la consulta hasta que no queda ningún punto de montaje ni intercambio en uso.
    fn release_disk(&mut self) -> Result<(), String> {
        // Tope de vueltas: cada una desmonta al menos un montaje, y nadie apila tantos.
        const MAX_ROUNDS: usize = 64;
        let disk_name = self.disk.display_name();
        for _ in 0..MAX_ROUNDS {
            let devices = self.live_devices()?;
            if let Some(h) = devices.iter().find(|d| d.holder) {
                let probe = Volume { holders: vec![crate::model::Holder { name: h.name.clone(), kind: h.kind.clone(), ..Default::default() }], ..Default::default() };
                return Err(tr!("No se puede desmontar «{name}» porque contiene {holders}. Ciérralo o desactívalo antes.", name = disk_name, holders = holders_text(&probe)));
            }
            for d in &devices {
                let probe = Volume { mountpoints: d.mountpoints.iter().filter(|m| *m != "[SWAP]").cloned().collect(), ..Default::default() };
                if probe.system() {
                    return Err(tr!("No se puede desmontar «{name}»: {reason}.", name = self.live_name(&d.path), reason = system_reason(&probe)));
                }
            }
            // (dispositivo, punto de montaje), primero los más profundos por si hay
            // montajes anidados entre particiones del mismo disco.
            let mut pending: Vec<(String, String)> = devices.iter().flat_map(|d| d.mountpoints.iter().map(|m| (d.path.clone(), m.clone()))).collect();
            pending.retain(|(_, m)| m == "[SWAP]" || m.starts_with('/'));
            if pending.is_empty() {
                return Ok(());
            }
            pending.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.cmp(b)));
            pending.dedup();
            let mut progress = false;
            let mut announced: Vec<String> = Vec::new();
            for (node, point) in &pending {
                let name = self.live_name(node);
                if !announced.contains(node) {
                    announced.push(node.clone());
                    self.step(&tr!("Desmontando «{name}»…", name = name));
                }
                let (program, arg, gone, what) = if point == "[SWAP]" {
                    // «Invalid argument»: ya no es intercambio activo.
                    ("swapoff", node.as_str(), "invalid argument", tr!("No se ha podido desactivar el intercambio de «{name}»", name = name))
                } else {
                    ("umount", point.as_str(), "not mounted", tr!("No se ha podido desmontar «{name}»", name = name))
                };
                let out = self.run(program, &[arg], None).map_err(|e| with_cause(&what, &e))?;
                let said = out.message().to_ascii_lowercase();
                if out.ok() {
                    self.unmounted = true;
                    progress = true;
                } else if program == "umount" && said.contains("busy") {
                    return Err(tr!(
                        "No se ha podido desmontar «{name}» porque está en uso. Cierra los programas y las carpetas que lo estén usando y vuelve a intentarlo.\n{detail}",
                        name = name,
                        detail = tail(&out)
                    ));
                } else if !said.contains(gone) {
                    // Si ya estaba desmontado no hay nada que hacer; cualquier otro fallo
                    // sí impide seguir.
                    return Err(failure(&what, &out));
                }
            }
            if !progress {
                break;
            }
        }
        Err(tr!("No se ha podido desmontar todo lo que hay montado en «{name}». Desmonta sus volúmenes a mano y vuelve a intentarlo.", name = disk_name))
    }

    /// Borra las firmas de sistemas de archivos (y de tablas de particiones) de un
    /// dispositivo. Sobre un dispositivo, wipefs lo abre en exclusiva y se niega si
    /// alguien lo está usando; esa protección se conserva. Sobre un archivo de imagen
    /// hace falta «--force» para que borre también las tablas de particiones.
    fn wipe(&mut self, node: &str, required: bool) -> Result<(), String> {
        let args: &[&str] = if self.block { &["-a", node] } else { &["-a", "--force", node] };
        let res = self.must(t("No se ha podido borrar el contenido anterior"), "wipefs", args, None);
        if required {
            res.map(|_| ())
        } else {
            Ok(())
        }
    }

    /// Crea el sistema de archivos. `whole` indica que el destino es un disco entero.
    fn mkfs(&mut self, fs: Fs, label: &str, node: &str, whole: bool) -> Result<(), String> {
        let Some(program) = fs.mkfs_program() else { return Ok(()) };
        self.step(&tr!("Formateando como {fs}…", fs = fs.short()));
        // Sobre un disco entero o un archivo algunos programas piden confirmación expresa.
        let plain = whole || !self.block;
        let (mut args, label_flag): (Vec<&str>, &str) = match fs {
            Fs::Ext4 => (vec!["-F", "-q"], "-L"),
            Fs::Fat32 => (if plain { vec!["-I", "-F", "32"] } else { vec!["-F", "32"] }, "-n"),
            Fs::ExFat => (vec!["-q"], "-L"),
            // «-f» es el formato rápido; «-F» acepta discos enteros y archivos.
            Fs::Ntfs => (if plain { vec!["-F", "-f", "-q"] } else { vec!["-f", "-q"] }, "-L"),
            Fs::Btrfs => (vec!["-f", "-q"], "-L"),
            Fs::Xfs => (vec!["-f", "-q"], "-L"),
            Fs::Swap => (Vec::new(), "-L"),
            Fs::Unformatted => return Ok(()),
        };
        if !label.is_empty() {
            args.extend([label_flag, label]);
        }
        args.push(node);
        self.must(&tr!("No se ha podido formatear como {fs}", fs = fs.short()), program, &args, None).map_err(|e| ascii_hint(e, label))?;
        self.settle();
        Ok(())
    }

    // ── Borrar el disco ──

    fn erase(&mut self, table: Table, fs: Fs, label: &str) -> Result<String, String> {
        let disk = self.disk;
        let path = disk.path.as_str();
        let sector = sector_of(disk);
        let size = if table == Table::None { disk.size } else { erase_layout(disk, table).1 };
        let label = check_fs(disk, fs, size, label)?;
        self.verify()?;
        self.unmount_all()?;

        self.step(t("Borrando el contenido anterior…"));
        if self.block {
            for p in disk.partitions.iter().filter(|p| p.kind != PartKind::Extended) {
                let node = self.node(p)?;
                self.wipe(&node, false)?;
            }
            if table == Table::None && !disk.partitions.is_empty() {
                // Sin tabla nueva que releer, las particiones antiguas se retiran ahora.
                let _ = self.run("partx", &["-d", path], None);
            }
        }
        self.wipe(path, true)?;

        if table == Table::None {
            self.settle();
            if fs == Fs::Unformatted {
                return Ok(tr!("«{name}» se ha borrado por completo y ha quedado vacío.", name = disk.display_name()));
            }
            self.mkfs(fs, &label, path, true)?;
            return Ok(tr!("«{name}» se ha borrado y formateado como {fs}.", name = disk.display_name(), fs = fs.short()));
        }

        self.step(&tr!("Creando la tabla de particiones {table}…", table = table.name()));
        let mut script = format!("label: {}\n", if table == Table::Gpt { "gpt" } else { "dos" });
        if fs != Fs::Unformatted {
            let (first, len) = erase_layout(disk, table);
            script.push_str(&format!("start={}, size={}, type={}\n", first / sector, len / sector, fs.sfdisk_type(table)));
        }
        self.sfdisk(t("No se ha podido crear la tabla de particiones"), &[path], Some(&script))?;
        if fs == Fs::Unformatted {
            self.reread();
            return Ok(tr!("«{name}» se ha borrado y tiene una tabla de particiones {table} vacía.", name = disk.display_name(), table = table.name()));
        }
        if table == Table::Gpt && !label.is_empty() {
            self.sfdisk(t("No se ha podido poner nombre a la partición"), &["--part-label", path, "1", &gpt_name(&label)], None)?;
        }
        self.reread();
        // La validación garantiza que aquí el destino es un dispositivo.
        let probe = Disk { path: disk.path.clone(), ..Default::default() };
        let node = partition_path(&probe, 1);
        self.mkfs(fs, &label, &node, false).map_err(|e| tr!("El disco se ha borrado y tiene una partición nueva, pero no se ha podido formatear. {error}", error = e))?;
        Ok(tr!("«{name}» se ha borrado y formateado como {fs}.", name = disk.display_name(), fs = fs.short()))
    }

    // ── Crear una partición ──

    fn create(&mut self, start: u64, size: u64, fs: Fs, label: &str) -> Result<String, String> {
        let disk = self.disk;
        let path = disk.path.as_str();
        let sector = sector_of(disk);
        let label = if fs == Fs::Unformatted {
            if disk.table == Table::Gpt {
                clean_label(Fs::Unformatted, label)?
            } else {
                String::new()
            }
        } else {
            check_fs(disk, fs, size, label)?
        };
        let real = self.verify()?;
        if disk.table == Table::Mbr {
            // sfdisk decide si la partición es lógica por su posición respecto a la
            // extendida real: debe coincidir con lo que se le ha enseñado al usuario.
            let end = start + size;
            let planned = disk.segments().into_iter().any(|s| matches!(s, Segment::Free { start: hs, size: hz, logical: true } if start >= hs && end <= hs + hz));
            let ext = real.parts.iter().find(|r| matches!(r.type_code.as_str(), "0x05" | "0x0f" | "0x85"));
            let inside = ext.is_some_and(|e| start >= e.start + sector && end <= e.start + e.size);
            let touches = ext.is_some_and(|e| start < e.start + e.size && end > e.start);
            if inside != planned || (touches && !inside) {
                return Err(t(CHANGED).into());
            }
        }

        self.step(t("Creando la partición…"));
        let script = format!("start={}, size={}, type={}\n", start / sector, size / sector, fs.sfdisk_type(disk.table));
        // «--wipe-partitions» limpia restos de sistemas de archivos antiguos en ese espacio.
        self.sfdisk(t("No se ha podido crear la partición"), &["--wipe-partitions", "always", "--append", path], Some(&script))?;
        let created = self.read_table().ok().and_then(|table| table.parts.into_iter().find(|r| r.start == start));
        let Some(created) = created else {
            self.reread();
            return Err(tr!("La partición se ha creado, pero no se ha podido localizar. Actualiza la lista de discos antes de seguir."));
        };
        let number = created.number.to_string();
        if disk.table == Table::Gpt && !label.is_empty() {
            self.sfdisk(t("La partición se ha creado, pero no se le ha podido poner nombre"), &["--part-label", path, &number, &gpt_name(&label)], None)?;
        }
        self.reread();
        if fs == Fs::Unformatted {
            return Ok(tr!("Se ha creado una partición sin formato de {size}.", size = fmt_size(created.size)));
        }
        let node = partition_path(disk, created.number);
        self.mkfs(fs, &label, &node, false).map_err(|e| tr!("La partición se ha creado, pero no se ha podido formatear. {error}", error = e))?;
        Ok(tr!("Se ha creado una partición {fs} de {size}.", fs = fs.short(), size = fmt_size(created.size)))
    }

    // ── Eliminar una partición ──

    fn delete(&mut self, number: u32) -> Result<String, String> {
        let disk = self.disk;
        let (_, p) = find_part(disk, number)?;
        let name = p.display_name();
        self.verify()?;
        if self.block && p.kind != PartKind::Extended {
            let node = self.node(p)?;
            self.unmount(&p.vol, &node, &name)?;
            self.step(t("Borrando el contenido…"));
            self.wipe(&node, false)?;
        }
        self.step(&tr!("Eliminando «{name}»…", name = name));
        self.sfdisk(t("No se ha podido eliminar la partición"), &["--delete", disk.path.as_str(), &number.to_string()], None)?;
        self.reread();
        Ok(tr!("Se ha eliminado «{name}»; su espacio ha quedado libre.", name = name))
    }

    // ── Formatear ──

    fn format(&mut self, number: Option<u32>, fs: Fs, label: &str) -> Result<String, String> {
        let disk = self.disk;
        let tgt = target(disk, number)?;
        let label = check_fs(disk, fs, tgt.size, label)?;
        let node = self.target_node(&tgt)?;
        self.verify()?;
        self.unmount(tgt.vol, &node, &tgt.name)?;

        self.step(t("Borrando el contenido anterior…"));
        self.wipe(&node, true)?;
        if fs == Fs::Unformatted {
            self.settle();
            return Ok(tr!("«{name}» se ha vaciado y ha quedado sin formato.", name = tgt.name));
        }
        if let Some(p) = tgt.part {
            let path = disk.path.as_str();
            let n = p.number.to_string();
            let wanted = if disk.table == Table::Mbr { fs.mbr_type() } else { fs.gpt_type() };
            let efi = p.type_code.eq_ignore_ascii_case(GPT_EFI) || p.type_code.eq_ignore_ascii_case("0xef");
            let keep_type = p.type_code.eq_ignore_ascii_case(wanted) || (efi && fs == Fs::Fat32);
            let mut changed = false;
            if !keep_type {
                self.step(t("Ajustando el tipo de partición…"));
                self.sfdisk(t("No se ha podido ajustar el tipo de la partición"), &["--part-type", path, &n, &fs.sfdisk_type(disk.table)], None)?;
                changed = true;
            }
            // Sin nombre nuevo, la partición conserva el que tuviera.
            if disk.table == Table::Gpt && !label.is_empty() && p.part_label != gpt_name(&label) {
                self.sfdisk(t("No se ha podido cambiar el nombre de la partición"), &["--part-label", path, &n, &gpt_name(&label)], None)?;
                changed = true;
            }
            if changed {
                self.reread();
            }
        }
        self.mkfs(fs, &label, &node, tgt.part.is_none()).map_err(|e| tr!("«{name}» ha quedado vacío. {error}", name = tgt.name, error = e))?;
        let shown = if label.is_empty() { tgt.name.clone() } else { label.clone() };
        Ok(tr!("«{name}» se ha formateado como {fs}.", name = shown, fs = fs.short()))
    }

    // ── Redimensionar ──

    fn set_part_size(&mut self, p: &Partition, size: u64) -> Result<(), String> {
        let sector = sector_of(self.disk);
        self.step(t("Cambiando el tamaño de la partición…"));
        let script = format!("start={}, size={}\n", p.start / sector, size / sector);
        let disk_path = self.disk.path.clone();
        self.sfdisk(t("No se ha podido cambiar el tamaño de la partición"), &["-N", &p.number.to_string(), &disk_path], Some(&script))?;
        self.reread();
        Ok(())
    }

    /// Comprobación previa obligatoria de un ext2/3/4 desmontado antes de redimensionarlo.
    fn ext_precheck(&mut self, node: &str) -> Result<(), String> {
        self.step(t("Comprobando el sistema de archivos…"));
        let what = t("No se ha podido comprobar el sistema de archivos");
        let out = self.run("e2fsck", &["-f", "-p", node], None).map_err(|e| with_cause(what, &e))?;
        match fsck_verdict(out.code) {
            Verdict::Clean | Verdict::Fixed => Ok(()),
            Verdict::Errors => Err(tr!("El sistema de archivos tiene errores. Repáralo con «Reparar» y vuelve a intentarlo; no se ha cambiado nada.")),
            Verdict::Failed => Err(failure(what, &out)),
        }
    }

    /// Ajusta un ext2/3/4 a `bytes` (crece o encoge).
    fn ext_resize(&mut self, node: &str, bytes: u64) -> Result<(), String> {
        self.step(t("Ajustando el sistema de archivos…"));
        let size = format!("{}K", bytes / 1024);
        self.must(t("No se ha podido ajustar el tamaño del sistema de archivos"), "resize2fs", &[node, &size], None).map(|_| ())
    }

    /// Tamaño mínimo, en bytes, al que se puede reducir un ext2/3/4 desmontado.
    fn ext_min_size(&mut self, node: &str) -> Result<u64, String> {
        let what = t("No se ha podido calcular el tamaño mínimo del volumen");
        let info = self.query("tune2fs", &["-l", node]).map_err(|e| with_cause(what, &e))?;
        if !info.ok() {
            return Err(failure(what, &info));
        }
        let block = info
            .stdout
            .lines()
            .find_map(|l| l.strip_prefix("Block size:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .ok_or_else(|| sentence(what))?;
        let est = self.query("resize2fs", &["-P", node]).map_err(|e| with_cause(what, &e))?;
        if !est.ok() {
            return Err(failure(what, &est));
        }
        let blocks = est
            .stdout
            .lines()
            .find_map(|l| l.strip_prefix("Estimated minimum size of the filesystem:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .ok_or_else(|| sentence(what))?;
        Ok(blocks.saturating_mul(block))
    }

    /// Reduce un ext2/3/4 desmontado a `bytes`, comprobando antes que cabe.
    fn ext_shrink(&mut self, node: &str, bytes: u64, name: &str) -> Result<(), String> {
        self.ext_precheck(node)?;
        let min = self.ext_min_size(node)?;
        if bytes < min {
            return Err(too_full(name, min));
        }
        self.ext_resize(node, bytes)
    }

    /// Tamaño mínimo, en bytes, al que se puede reducir un NTFS; de paso comprueba que
    /// el sistema de archivos está sano.
    fn ntfs_min_size(&mut self, node: &str) -> Result<u64, String> {
        self.step(t("Comprobando el sistema de archivos…"));
        let what = t("No se ha podido comprobar el volumen NTFS. Si se usa también con Windows, apágalo del todo (sin inicio rápido ni hibernación) y pasa «chkdsk /f» desde Windows");
        let out = self.must(what, "ntfsresize", &["--info", "-f", "-f", node], None)?;
        out.stdout
            .lines()
            .find_map(|l| l.strip_prefix("You might resize at "))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| tr!("No se ha podido calcular el tamaño mínimo del volumen NTFS."))
    }

    /// Ajusta un NTFS desmontado: a `bytes`, o a todo el dispositivo si es `None`.
    fn ntfs_resize(&mut self, node: &str, bytes: Option<u64>) -> Result<(), String> {
        let what = t("No se ha podido ajustar el tamaño del volumen NTFS");
        match bytes {
            Some(b) => {
                let size = b.to_string();
                self.step(t("Simulando el cambio de tamaño…"));
                self.must(what, "ntfsresize", &["-f", "-f", "--no-action", "-s", &size, node], None)?;
                self.step(t("Ajustando el sistema de archivos…"));
                self.must(what, "ntfsresize", &["-f", "-f", "-s", &size, node], None)?;
            }
            None => {
                self.step(t("Ajustando el sistema de archivos…"));
                self.must(what, "ntfsresize", &["-f", "-f", node], None)?;
            }
        }
        Ok(())
    }

    fn ntfs_shrink(&mut self, node: &str, bytes: u64, name: &str) -> Result<(), String> {
        let min = self.ntfs_min_size(node)?;
        if bytes < min {
            return Err(too_full(name, min));
        }
        self.ntfs_resize(node, Some(bytes))
    }

    /// Vuelve a crear el espacio de intercambio con su misma etiqueta e identificador.
    fn remake_swap(&mut self, vol: &Volume, node: &str) -> Result<(), String> {
        self.step(t("Preparando de nuevo el intercambio…"));
        let mut args: Vec<&str> = Vec::new();
        if !vol.label.is_empty() {
            args.extend(["-L", vol.label.as_str()]);
        }
        if !vol.uuid.is_empty() {
            args.extend(["-U", vol.uuid.as_str()]);
        }
        args.push(node);
        self.must(t("No se ha podido preparar el espacio de intercambio"), "mkswap", &args, None).map(|_| ())
    }

    fn resize(&mut self, number: u32, new_size: u64) -> Result<String, String> {
        let disk = self.disk;
        let (index, p) = find_part(disk, number)?;
        let (_, max) = resize_limits(disk, index)?;
        let name = p.display_name();
        let fam = family(&p.vol.fs);
        let part_size = planned_size(new_size, p.size, max);
        let grow = part_size > p.size;
        let node = if fam == Family::Empty { String::new() } else { self.node(p)? };
        self.verify()?;

        if grow {
            match fam {
                Family::Ext => {
                    if !p.vol.mounted() {
                        self.ext_precheck(&node)?;
                    }
                    self.set_part_size(p, part_size)?;
                    self.ext_resize(&node, part_size).map_err(after_grow)?;
                }
                Family::Ntfs => {
                    self.unmount(&p.vol, &node, &name)?;
                    self.ntfs_min_size(&node)?;
                    self.set_part_size(p, part_size)?;
                    self.ntfs_resize(&node, None).map_err(after_grow)?;
                }
                Family::Btrfs | Family::Xfs => {
                    let mount = p.vol.mountpoint().ok_or_else(|| tr!("Monta «{name}» y vuelve a intentarlo.", name = name))?;
                    // Antes de tocar la partición, que la herramienta que ampliará el
                    // sistema de archivos esté instalada: se le pide una consulta que no
                    // cambia nada (el nombre del volumen, o sus medidas). Solo importa
                    // que se pueda ejecutar, no lo que responda.
                    if fam == Family::Btrfs {
                        self.query("btrfs", &["filesystem", "label", mount])?;
                    } else {
                        self.query("xfs_growfs", &["-n", mount])?;
                    }
                    self.set_part_size(p, part_size)?;
                    self.step(t("Ajustando el sistema de archivos…"));
                    let what = t("No se ha podido ampliar el sistema de archivos");
                    let res = if fam == Family::Btrfs {
                        self.must(what, "btrfs", &["filesystem", "resize", "max", mount], None)
                    } else {
                        self.must(what, "xfs_growfs", &[mount], None)
                    };
                    res.map_err(after_grow)?;
                }
                Family::Swap => {
                    self.set_part_size(p, part_size)?;
                    self.remake_swap(&p.vol, &node)?;
                }
                Family::Empty => self.set_part_size(p, part_size)?,
                Family::Fat | Family::ExFat | Family::Other => return Err(tr!("«{name}» no se puede redimensionar.", name = name)),
            }
            if resize_unmounts(p, new_size) {
                self.notes.push(NOTE_UNMOUNTED);
            }
            return Ok(tr!("«{name}» se ha ampliado a {size}.", name = name, size = fmt_size(part_size)));
        }

        // Al reducir va primero el sistema de archivos y después la partición, que nunca
        // queda más pequeña que él: el sistema de archivos se redondea hacia abajo y la
        // partición hacia arriba.
        let fs_size = (new_size / MIB * MIB).clamp(MIB.min(part_size), part_size);
        match fam {
            Family::Ext => {
                self.unmount(&p.vol, &node, &name)?;
                self.ext_shrink(&node, fs_size, &name)?;
                self.set_part_size(p, part_size).map_err(after_fs_shrink)?;
                if fs_size < part_size {
                    self.ext_resize(&node, part_size)?;
                }
            }
            Family::Ntfs => {
                self.unmount(&p.vol, &node, &name)?;
                self.ntfs_shrink(&node, fs_size, &name)?;
                self.set_part_size(p, part_size).map_err(after_fs_shrink)?;
                if fs_size < part_size {
                    self.ntfs_resize(&node, None)?;
                }
            }
            Family::Swap => {
                self.set_part_size(p, part_size)?;
                self.remake_swap(&p.vol, &node)?;
            }
            Family::Empty => self.set_part_size(p, part_size)?,
            Family::Btrfs | Family::Xfs | Family::Fat | Family::ExFat | Family::Other => {
                return Err(tr!("«{name}» no se puede reducir.", name = name));
            }
        }
        if resize_unmounts(p, new_size) {
            self.notes.push(NOTE_UNMOUNTED);
        }
        Ok(tr!("«{name}» se ha reducido a {size}.", name = name, size = fmt_size(part_size)))
    }

    // ── Nombre ──

    fn set_label(&mut self, number: Option<u32>, label: &str) -> Result<String, String> {
        let disk = self.disk;
        let tgt = target(disk, number)?;
        let fam = family(&tgt.vol.fs);
        let rules = fam.label_rules();
        let label = clean_label(rules.unwrap_or(Fs::Unformatted), label)?;
        let node = if rules.is_some() { self.target_node(&tgt)? } else { String::new() };
        self.verify()?;

        if rules.is_some() {
            let unmounted = tgt.vol.mounted() && label_unmounts(fam);
            if unmounted {
                self.unmount(tgt.vol, &node, &tgt.name)?;
                self.notes.push(NOTE_UNMOUNTED);
            }
            self.step(t("Cambiando el nombre…"));
            let what = t("No se ha podido cambiar el nombre del volumen");
            match fam {
                Family::Ext => self.must(what, "e2label", &[&node, &label], None),
                // «-r» quita la etiqueta: fatlabel no acepta una vacía.
                Family::Fat if label.is_empty() => self.must(what, "fatlabel", &[&node, "-r"], None),
                Family::Fat => self.must(what, "fatlabel", &[&node, &label], None),
                Family::ExFat => self.must(what, "exfatlabel", &[&node, &label], None),
                // «-f»: cambiar el nombre no es peligroso aunque el volumen esté pendiente de revisión.
                Family::Ntfs => self.must(what, "ntfslabel", &["-f", &node, &label], None),
                Family::Swap => self.must(what, "swaplabel", &["-L", &label, &node], None),
                // Montado, Btrfs solo admite el cambio a través del punto de montaje.
                Family::Btrfs => {
                    let place = tgt.vol.mountpoint().unwrap_or(&node);
                    self.must(what, "btrfs", &["filesystem", "label", place, &label], None)
                }
                Family::Xfs => self.xfs_label(what, &node, &label),
                Family::Empty | Family::Other => return Err(tr!("«{name}» no puede llevar nombre.", name = tgt.name)),
            }
            .map_err(|e| ascii_hint(e, &label))?;
        }
        if let (Table::Gpt, Some(p)) = (disk.table, tgt.part) {
            let name = gpt_name(&label);
            if p.part_label != name || rules.is_none() {
                self.step(t("Cambiando el nombre de la partición…"));
                self.sfdisk(t("No se ha podido cambiar el nombre de la partición"), &["--part-label", disk.path.as_str(), &p.number.to_string(), &name], None)?;
                self.reread();
            }
        }
        self.settle();
        Ok(if label.is_empty() {
            tr!("Se ha quitado el nombre de «{name}».", name = tgt.name)
        } else {
            tr!("«{name}» ahora se llama «{label}».", name = tgt.name, label = label)
        })
    }

    /// Cambia la etiqueta de un volumen XFS desmontado con «xfs_db -x -c "label …"», que
    /// es un programa de verdad (xfs_admin es un guion de shell que acaba llamando a este
    /// mismo). La etiqueta llega validada: sin espacios, comillas ni barras invertidas.
    /// «--» es la forma que tiene xfs_db de quitarla.
    fn xfs_label(&mut self, what: &str, node: &str, label: &str) -> Result<Output, String> {
        let command = format!("label {}", if label.is_empty() { "--" } else { label });
        let out = self.must(what, "xfs_db", &["-x", "-c", &command, node], None)?;
        // xfs_db termina con código 0 aunque la orden no haya hecho nada; solo la línea
        // «new label = "…"» confirma que la etiqueta se ha escrito.
        let said = |text: &str| out.stdout.contains(text) || out.stderr.contains(text);
        if said("new label =") {
            Ok(out)
        } else if said("valuable metadata changes in a log") {
            Err(with_cause(what, t(XFS_DIRTY_LOG)))
        } else {
            Err(failure(what, &out))
        }
    }

    // ── Marca de arranque ──

    fn set_bootable(&mut self, number: u32, on: bool) -> Result<String, String> {
        let disk = self.disk;
        let (_, p) = find_part(disk, number)?;
        let name = p.display_name();
        self.verify()?;
        self.step(t("Cambiando la marca de arranque…"));
        let what = t("No se ha podido cambiar la marca de arranque");
        // sfdisk deja activas solo las particiones que se le indican.
        let mut args: Vec<String> = vec!["--activate".into(), disk.path.clone()];
        if on {
            args.push(number.to_string());
        } else {
            let others: Vec<String> = disk
                .partitions
                .iter()
                .filter(|o| o.bootable && o.number != number && o.kind != PartKind::Extended)
                .map(|o| o.number.to_string())
                .collect();
            if others.is_empty() {
                args.push("-".into());
            } else {
                args.extend(others);
            }
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.sfdisk(what, &refs, None)?;
        self.reread();
        Ok(if on {
            tr!("«{name}» es ahora la partición de arranque.", name = name)
        } else {
            tr!("«{name}» ya no está marcada como partición de arranque.", name = name)
        })
    }

    // ── Comprobar y reparar ──

    fn check(&mut self, number: Option<u32>, repair: bool) -> Result<String, String> {
        let disk = self.disk;
        let tgt = target(disk, number)?;
        let fam = family(&tgt.vol.fs);
        let node = self.target_node(&tgt)?;
        self.verify()?;
        let mut live = false;
        if tgt.vol.mounted() {
            if tgt.vol.system() {
                live = true;
            } else {
                self.unmount(tgt.vol, &node, &tgt.name)?;
                self.notes.push(NOTE_UNMOUNTED);
            }
        }
        let verdict = self.fsck(fam, &node, repair, live)?;
        let mut text = match verdict {
            Verdict::Clean => t(CHECK_OK).to_string(),
            Verdict::Fixed => t(CHECK_FIXED).to_string(),
            Verdict::Errors if repair => return Err(tr!("No se han podido corregir todos los errores. Copia los datos importantes a otro disco cuanto antes y formatea el volumen.")),
            Verdict::Errors => t(CHECK_ERRORS).to_string(),
            Verdict::Failed => return Err(tr!("No se ha podido completar la comprobación.")),
        };
        if fam == Family::Ntfs {
            if verdict == Verdict::Clean && repair {
                text = tr!("Se ha revisado el volumen y ha quedado listo para usarse.");
            }
            text = append(&text, t(NTFS_BASIC));
        }
        if live {
            text = append(&text, t(CHECK_LIVE));
        }
        Ok(text)
    }

    /// Lanza el programa de comprobación que corresponde e interpreta su resultado.
    /// `live` indica que el volumen sigue montado (solo en comprobaciones sin reparar).
    fn fsck(&mut self, fam: Family, node: &str, repair: bool, live: bool) -> Result<Verdict, String> {
        self.step(if repair { t("Reparando el sistema de archivos…") } else { t("Comprobando el sistema de archivos…") });
        let what = t("No se ha podido comprobar el sistema de archivos");
        let fail = |out: &Output| Err(failure(what, out));
        match fam {
            Family::Ext => {
                if !repair {
                    let out = self.run("e2fsck", &["-f", "-n", node], None)?;
                    return match fsck_verdict(out.code) {
                        Verdict::Failed => fail(&out),
                        v => Ok(v),
                    };
                }
                let out = self.run("e2fsck", &["-f", "-p", node], None)?;
                match fsck_verdict(out.code) {
                    Verdict::Failed => fail(&out),
                    // Hay daños que la reparación automática no se atreve a tocar.
                    Verdict::Errors => self.deep_repair("e2fsck", &["-f", "-y", node]),
                    v => Ok(v),
                }
            }
            Family::Fat => {
                let out = self.run("fsck.fat", &[if repair { "-a" } else { "-n" }, node], None)?;
                // El código 1 vale tanto para «hay errores» como para «no se ha podido
                // leer»; solo en el primer caso se llega a escribir el resumen final.
                if out.code == 1 && !fat_summary(&out) {
                    return fail(&out);
                }
                match (out.code, repair) {
                    (0, _) => Ok(Verdict::Clean),
                    (1, false) => Ok(Verdict::Errors),
                    (1, true) => {
                        // Con «-a» el código 1 solo dice que había errores: se confirma releyendo.
                        self.step(t("Comprobando el resultado…"));
                        let again = self.run("fsck.fat", &["-n", node], None)?;
                        match again.code {
                            0 => Ok(Verdict::Fixed),
                            1 if fat_summary(&again) => Ok(Verdict::Errors),
                            _ => fail(&again),
                        }
                    }
                    _ => fail(&out),
                }
            }
            Family::ExFat => {
                let out = self.run("fsck.exfat", &[if repair { "-p" } else { "-n" }, node], None)?;
                match fsck_verdict(out.code) {
                    Verdict::Failed => fail(&out),
                    Verdict::Fixed if !repair => Ok(Verdict::Errors),
                    Verdict::Errors if repair => self.deep_repair("fsck.exfat", &["-y", node]),
                    v => Ok(v),
                }
            }
            Family::Ntfs => {
                if repair {
                    // «-d» quita la marca de «pendiente de revisión» si el volumen queda bien,
                    // que es lo que impide montarlo tras un apagado incorrecto.
                    let out = self.run("ntfsfix", &["-d", node], None)?;
                    ntfs_verdict(&out).ok_or(()).or_else(|_| fail(&out))
                } else {
                    let out = self.run("ntfsfix", &["-n", node], None)?;
                    ntfs_verdict(&out).ok_or(()).or_else(|_| fail(&out))
                }
            }
            Family::Btrfs => {
                let mut args = vec!["check", "--readonly"];
                if live {
                    args.push("--force");
                }
                args.push(node);
                let out = self.run("btrfs", &args, None)?;
                Ok(if out.ok() { Verdict::Clean } else { Verdict::Errors })
            }
            Family::Xfs => {
                if repair {
                    // Primero se mira sin tocar nada: si está bien, no hay nada que reparar.
                    let before = self.run("xfs_repair", &["-n", node], None)?;
                    if before.code == 0 {
                        return Ok(Verdict::Clean);
                    }
                    self.step(t("Reparando a fondo…"));
                    let out = self.run("xfs_repair", &[node], None)?;
                    if out.ok() {
                        Ok(Verdict::Fixed)
                    } else if out.code == 2 || format!("{}{}", out.stdout, out.stderr).contains("valuable metadata changes in a log") {
                        // No ha tocado nada: el volumen no está dañado, solo sin cerrar.
                        Err(t(XFS_DIRTY_LOG).into())
                    } else {
                        Err(failure(t("No se ha podido reparar el sistema de archivos"), &out))
                    }
                } else {
                    let out = self.run("xfs_repair", &["-n", node], None)?;
                    match out.code {
                        0 => Ok(Verdict::Clean),
                        1 => Ok(Verdict::Errors),
                        _ => fail(&out),
                    }
                }
            }
            Family::Swap | Family::Empty | Family::Other => Err(tr!("Este volumen no se puede comprobar.")),
        }
    }

    /// Reparación sin preguntas. Una pasada puede dejar al descubierto más daños, así
    /// que se repite (hasta tres veces) mientras siga encontrando cosas que arreglar.
    fn deep_repair(&mut self, program: &str, args: &[&str]) -> Result<Verdict, String> {
        for pass in 1..=3 {
            self.step(if pass == 1 { t("Reparando a fondo…") } else { t("Repasando la reparación…") });
            let out = self.run(program, args, None)?;
            match fsck_verdict(out.code) {
                Verdict::Clean => return Ok(Verdict::Fixed),
                Verdict::Fixed => {}
                Verdict::Errors => return Ok(Verdict::Errors),
                Verdict::Failed => return Err(failure(t("No se ha podido reparar el sistema de archivos"), &out)),
            }
        }
        Ok(Verdict::Errors)
    }

    // ── Copia de la tabla de particiones ──

    fn backup(&mut self, file: &Path) -> Result<String, String> {
        self.step(t("Leyendo la tabla de particiones…"));
        let what = t("No se ha podido leer la tabla de particiones");
        let out = self.query("sfdisk", &["--dump", self.disk.path.as_str()]).map_err(|e| with_cause(what, &e))?;
        if !out.ok() {
            return Err(failure(what, &out));
        }
        // La copia debe poder restaurarse: si no la entendemos nosotros, no se guarda.
        check_dump(&out.stdout, self.disk).map_err(|_| tr!("La tabla de particiones de este disco no se puede copiar."))?;
        self.step(t("Guardando la copia…"));
        std::fs::write(file, out.stdout.as_bytes()).map_err(|e| tr!("No se ha podido guardar la copia en {file}: {reason}.", file = file.display(), reason = io_reason(&e)))?;
        Ok(String::new())
    }

    fn restore(&mut self, file: &Path) -> Result<String, String> {
        let disk = self.disk;
        let text = read_dump(file)?;
        let info = check_dump(&text, disk)?;
        self.verify()?;
        self.unmount_all()?;
        self.step(t("Restaurando la tabla de particiones…"));
        // No se borra ninguna firma: el contenido de las particiones debe quedar intacto.
        self.sfdisk(t("No se ha podido restaurar la tabla de particiones"), &[disk.path.as_str()], Some(&restore_script(&text)))?;
        self.reread();
        Ok(match info.parts {
            0 => tr!("Se ha restaurado una tabla {table} vacía.", table = info.label.name()),
            n => trn!(n, "Se ha restaurado la tabla {table} con {n} partición.", "Se ha restaurado la tabla {table} con {n} particiones.", table = info.label.name()),
        })
    }
}

/// fsck.fat ha llegado a revisar el volumen: su salida termina con el resumen
/// («disco: 12 files, 340/129022 clusters»). Si no, es que no ha podido leerlo.
fn fat_summary(out: &Output) -> bool {
    out.stdout.lines().chain(out.stderr.lines()).any(|l| l.contains(" files, ") && l.contains("clusters"))
}

/// Interpreta el resultado de ntfsfix; `None` si ni siquiera ha podido abrir el volumen
/// (que no es lo mismo que encontrar errores en él).
fn ntfs_verdict(out: &Output) -> Option<Verdict> {
    if out.ok() {
        return Some(Verdict::Clean);
    }
    let text = format!("{}{}", out.stdout, out.stderr).to_ascii_lowercase();
    let cannot_open = ["failed to open", "device or resource busy", "permission denied", "no such file or directory", "no such device", "input/output error"];
    if cannot_open.iter().any(|m| text.contains(m)) {
        None
    } else {
        Some(Verdict::Errors)
    }
}

/// Nombre de partición GPT a partir de una etiqueta: como mucho 36 caracteres.
fn gpt_name(label: &str) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in label.chars() {
        units += c.len_utf16();
        if units > GPT_NAME_MAX {
            break;
        }
        out.push(c);
    }
    out
}

/// Algunas herramientas rechazan los nombres con tildes o eñes según cómo esté
/// configurado el sistema; si ese puede ser el motivo del fallo, se sugiere la salida.
fn ascii_hint(error: String, label: &str) -> String {
    if label.is_ascii() {
        error
    } else {
        tr!("{error}\nSi el problema es el nombre, prueba con uno sin tildes, eñes ni otros caracteres especiales.", error = error)
    }
}

fn too_full(name: &str, min: u64) -> String {
    tr!(
        "«{name}» no se puede reducir tanto: con los datos que contiene necesita al menos {min}. No se ha cambiado nada.",
        name = name,
        min = fmt_size(min.div_ceil(MIB) * MIB)
    )
}

/// La partición ya es más grande pero el sistema de archivos no ha podido crecer.
fn after_grow(e: String) -> String {
    tr!("La partición se ha ampliado, pero su sistema de archivos sigue con el tamaño anterior; los datos están intactos. {error}", error = e)
}

/// El sistema de archivos ya es más pequeño pero la partición no se ha podido reducir.
fn after_fs_shrink(e: String) -> String {
    tr!("El sistema de archivos se ha reducido, pero la partición conserva su tamaño; los datos están intactos. Puedes volver a ampliarla para recuperar el espacio. {error}", error = e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Holder;
    use crate::runner::{Local, OpenMode};
    use std::fs::File;

    // ── Utilidades ──

    /// Carpeta temporal propia de cada test; se borra al terminar.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Tmp {
            let dir = std::env::temp_dir().join(format!("disknova-ops-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Tmp(dir)
        }
        /// Crea un archivo de imagen vacío (disperso) de `mib` MiB.
        fn image(&self, name: &str, mib: u64) -> String {
            let path = self.0.join(name);
            File::create(&path).unwrap().set_len(mib * MIB).unwrap();
            path.to_str().unwrap().to_string()
        }
        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn have(programs: &[&str]) -> bool {
        programs.iter().all(|p| find_program(p).is_some())
    }

    fn ctx_call<R>(runner: &mut dyn Runner, disk: &Disk, f: impl FnOnce(&mut Ctx) -> R) -> R {
        let mut sink = |_: Event| {};
        let mut cx = Ctx { runner, on_event: &mut sink, disk, block: is_block(disk), notes: Vec::new(), unmounted: false };
        f(&mut cx)
    }

    /// Lee un archivo de imagen y construye su modelo, como haría la lectura del sistema.
    fn load(path: &str) -> Disk {
        let size = std::fs::metadata(path).unwrap().len();
        let mut disk = Disk { path: path.to_string(), name: "imagen".into(), size, ..Default::default() };
        let real = ctx_call(&mut Local, &disk, |cx| cx.read_table()).unwrap();
        disk.table = real.label;
        for r in real.parts {
            let kind = if disk.table == Table::Mbr && matches!(r.type_code.as_str(), "0x05" | "0x0f" | "0x85") {
                PartKind::Extended
            } else if disk.table == Table::Mbr && r.number >= 5 {
                PartKind::Logical
            } else {
                PartKind::Primary
            };
            disk.partitions.push(Partition { number: r.number, start: r.start, size: r.size, kind, type_code: r.type_code, bootable: r.bootable, ..Default::default() });
        }
        disk.partitions.sort_by_key(|p| p.start);
        disk
    }

    fn run(disk: &Disk, op: &Op) -> Result<String, String> {
        execute(&mut Local, disk, op, &mut |_| {})
    }

    fn dump(path: &str) -> String {
        Local.run("sfdisk", &["--dump".to_string(), path.to_string()], None, &mut |_| {}).unwrap().stdout
    }

    fn sfdisk_append(path: &str, script: &str) {
        let out = Local.run("sfdisk", &["--quiet".to_string(), "--append".to_string(), path.to_string()], Some(script), &mut |_| {}).unwrap();
        assert!(out.ok(), "{}", out.message());
    }

    fn free_segments(disk: &Disk) -> Vec<(u64, u64, bool)> {
        disk.segments().into_iter().filter_map(|s| if let Segment::Free { start, size, logical } = s { Some((start, size, logical)) } else { None }).collect()
    }

    fn layout(disk: &Disk) -> Vec<(u32, u64, u64)> {
        disk.partitions.iter().map(|p| (p.number, p.start / MIB, p.size / MIB)).collect()
    }

    fn erase(table: Table) -> Op {
        Op::EraseDisk { table, fs: Fs::Unformatted, label: String::new() }
    }

    fn create(start: u64, size: u64, label: &str) -> Op {
        Op::Create { start, size, fs: Fs::Unformatted, label: label.into() }
    }

    // ── Modelos hechos a mano ──

    const G: u64 = GIB;

    fn part(number: u32, start: u64, size: u64) -> Partition {
        Partition { number, start, size, path: format!("/dev/sdz{number}"), name: format!("sdz{number}"), type_code: GPT_LINUX.into(), ..Default::default() }
    }

    fn with_fs(mut p: Partition, fs: &str, mounts: &[&str]) -> Partition {
        p.vol.fs = fs.into();
        p.vol.mountpoints = mounts.iter().map(|m| m.to_string()).collect();
        p
    }

    fn disk(table: Table, size: u64, partitions: Vec<Partition>) -> Disk {
        Disk { path: "/dev/sdz".into(), name: "sdz".into(), model: "Disco de prueba".into(), size, table, partitions, ..Default::default() }
    }

    fn err(disk: &Disk, op: &Op) -> String {
        validate(disk, op).expect_err("la operación debería rechazarse")
    }

    // ── Sistemas de archivos y etiquetas ──

    #[test]
    fn fs_table_is_consistent() {
        for fs in Fs::ALL {
            assert_eq!(Fs::from_id(fs.id()), Some(fs));
            assert!(!fs.name().is_empty());
            assert_eq!(fs.mkfs_program().is_none(), fs == Fs::Unformatted);
            assert!(fs.min_size() >= MIB && fs.min_size() % MIB == 0);
            assert_eq!(fs.gpt_type().len(), 36);
            assert_eq!(fs.gpt_type(), fs.gpt_type().to_lowercase());
            assert!(fs.mbr_type().starts_with("0x") && fs.mbr_type().len() == 4);
            assert!(!crate::model::type_name(fs.gpt_type(), "").is_empty());
            assert!(!crate::model::type_name(fs.mbr_type(), "").is_empty());
            if fs.can_shrink() {
                assert!(fs.can_grow());
            }
        }
        assert_eq!(Fs::from_id("ntfs3"), Some(Fs::Ntfs));
        assert_eq!(Fs::from_id("crypto_LUKS"), None);
        assert_eq!(Fs::Fat32.max_size(), Some(2048 * G));
        assert_eq!(Fs::Ext4.max_size(), None);
        assert!(Fs::Unformatted.available());
        assert_eq!(Fs::Fat32.sfdisk_type(Table::Mbr), "0c");
        assert_eq!(Fs::Swap.sfdisk_type(Table::Gpt), GPT_SWAP);
        assert!(Fs::Xfs.missing().contains("xfsprogs"));
        assert_eq!([Fs::Ext4, Fs::Fat32, Fs::ExFat, Fs::Ntfs, Fs::Btrfs, Fs::Xfs, Fs::Swap].map(|f| f.max_label()), [16, 11, 11, 32, 255, 12, 15]);
    }

    #[test]
    fn labels() {
        assert_eq!(clean_label(Fs::Ext4, "  Mis datos ").unwrap(), "Mis datos");
        assert_eq!(clean_label(Fs::Ext4, "").unwrap(), "");
        assert_eq!(clean_label(Fs::Ext4, "1234567890123456").unwrap().len(), 16);
        assert!(clean_label(Fs::Ext4, "12345678901234567").unwrap_err().contains("16"));
        // 15 letras pero 17 bytes: no cabe en ext4, y se explica por qué.
        assert!(clean_label(Fs::Ext4, "añoñañoñañoñaño").unwrap_err().contains("cuentan doble"));
        assert_eq!(clean_label(Fs::Fat32, "mis datos").unwrap(), "MIS DATOS");
        assert!(clean_label(Fs::Fat32, "FOTOS.2024").unwrap_err().contains("«.»"));
        assert!(clean_label(Fs::Fat32, "cañón").is_err());
        assert!(clean_label(Fs::Fat32, "ABCDEFGHIJKL").unwrap_err().contains("11"));
        assert_eq!(clean_label(Fs::ExFat, "Vídeos casa").unwrap(), "Vídeos casa");
        assert!(clean_label(Fs::ExFat, "Vídeos casa.").unwrap_err().contains("11"));
        // exFAT no admite los caracteres que tampoco valen en nombres de archivo.
        for c in ['\\', ':', '<', '>', '|', '?', '*', '"'] {
            assert!(clean_label(Fs::ExFat, &format!("a{c}b")).unwrap_err().contains(&format!("«{c}»")), "{c}");
        }
        assert_eq!(clean_label(Fs::ExFat, "a.b,c").unwrap(), "a.b,c");
        // Ningún formato admite nombres que puedan pasar por una ruta.
        for fs in Fs::ALL {
            for bad in ["/datos", "a/b", "a=/b", "copia,/2", "..", "a/../b", "x=..", "..,y"] {
                assert!(clean_label(fs, bad).is_err(), "{fs:?} {bad}");
            }
        }
        assert_eq!(clean_label(Fs::Ext4, "a..b").unwrap(), "a..b");
        assert_eq!(clean_label(Fs::Ext4, "v1=2,3").unwrap(), "v1=2,3");
        assert_eq!(clean_label(Fs::Ntfs, &"ñ".repeat(32)).unwrap().chars().count(), 32);
        assert!(clean_label(Fs::Ntfs, &"ñ".repeat(33)).is_err());
        assert!(clean_label(Fs::Xfs, "mis datos").unwrap_err().contains("espacios"));
        assert!(clean_label(Fs::Swap, "intercambio-largo").is_err());
        assert!(clean_label(Fs::Btrfs, &"a".repeat(255)).is_ok());
        assert!(clean_label(Fs::Ext4, "-rf").unwrap_err().contains("guion"));
        assert!(clean_label(Fs::Ntfs, "dos\nlíneas").is_err());
        assert!(clean_label(Fs::Unformatted, &"a".repeat(36)).is_ok());
        assert!(clean_label(Fs::Unformatted, &"a".repeat(37)).is_err());
        assert_eq!(gpt_name(&"é".repeat(40)).chars().count(), 36);
        assert_eq!(gpt_name("Datos"), "Datos");
    }

    #[test]
    fn partition_paths() {
        let mut d = Disk { path: "/dev/sda".into(), ..Default::default() };
        assert_eq!(partition_path(&d, 3), "/dev/sda3");
        d.path = "/dev/nvme0n1".into();
        assert_eq!(partition_path(&d, 12), "/dev/nvme0n1p12");
        d.path = "/dev/mmcblk0".into();
        assert_eq!(partition_path(&d, 1), "/dev/mmcblk0p1");
        d.path = "/dev/loop7".into();
        assert_eq!(partition_path(&d, 2), "/dev/loop7p2");
    }

    #[test]
    fn parses_sfdisk_json() {
        let json = r#"{"partitiontable": {"label": "dos", "id": "0x1", "device": "/dev/nvme0n1", "unit": "sectors", "sectorsize": 4096,
            "partitions": [
              {"node": "/dev/nvme0n1p1", "start": 256, "size": 25600, "type": "83", "bootable": true},
              {"node": "/dev/nvme0n1p2", "start": 25856, "size": 51200, "type": "f"},
              {"node": "/dev/nvme0n1p5", "start": "26112", "size": "1024", "type": "7"}]}}"#;
        let t = parse_table(json, 512).unwrap();
        assert_eq!(t.label, Table::Mbr);
        assert_eq!(t.parts.len(), 3);
        assert_eq!(t.parts[0], RealPart { number: 1, start: MIB, size: 100 * MIB, type_code: "0x83".into(), bootable: true });
        assert_eq!(t.parts[1].type_code, "0x0f");
        assert_eq!((t.parts[2].number, t.parts[2].start, t.parts[2].size, t.parts[2].type_code.as_str()), (5, 102 * MIB, 4 * MIB, "0x07"));

        let gpt = r#"{"partitiontable": {"label": "gpt", "device": "disco1.img", "unit": "sectors", "firstlba": 2048, "lastlba": 100,
            "partitions": [{"node": "disco1.imgp1", "start": 2048, "size": 4096, "type": "0FC63DAF-8483-4772-8E79-3D69D8477DE4", "uuid": "X", "name": "a"}]}}"#;
        let t = parse_table(gpt, 512).unwrap();
        assert_eq!(t.label, Table::Gpt);
        assert_eq!(t.parts[0], RealPart { number: 1, start: MIB, size: 2 * MIB, type_code: GPT_LINUX.into(), bootable: false });

        let empty = parse_table(r#"{"partitiontable": {"label": "gpt", "device": "x", "unit": "sectors"}}"#, 512).unwrap();
        assert!(empty.parts.is_empty());
        assert!(parse_table("no es json", 512).is_err());
        assert!(parse_table("{}", 512).is_err());
        assert!(parse_table(r#"{"partitiontable": {"label": "gpt", "device": "x", "partitions": [{"node": "x", "start": 1, "size": 1}]}}"#, 512).is_err());
    }

    #[test]
    fn dump_checks() {
        let d = disk(Table::Gpt, 256 * MIB, vec![]);
        let good = "label: gpt\nlabel-id: AD4C\ndevice: a.img\nunit: sectors\nfirst-lba: 2048\nlast-lba: 524254\nsector-size: 512\n\n\
            a.img1 : start=        2048, size=       65536, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, uuid=4B4E, name=\"a, size=9999999999\"\n\
            a.img2 : start=      133120, size=      131072, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n";
        assert_eq!(check_dump(good, &d).unwrap(), DumpInfo { label: Table::Gpt, parts: 2 });
        // El mismo volcado no cabe en un disco más pequeño.
        let small = disk(Table::Gpt, 100 * MIB, vec![]);
        assert!(check_dump(good, &small).unwrap_err().contains("más grande"));
        // Ni se restaura en un disco con otro tamaño de sector.
        let four_k = Disk { sector: 4096, ..disk(Table::Gpt, 256 * MIB, vec![]) };
        assert!(check_dump(good, &four_k).unwrap_err().contains("sectores de 512"));
        let mbr = "label: dos\nlabel-id: 0x1\ndevice: /dev/sdb\nunit: sectors\nsector-size: 512\n\n/dev/sdb1 : start=2048, size=65536, type=83, bootable\n";
        assert_eq!(check_dump(mbr, &d).unwrap(), DumpInfo { label: Table::Mbr, parts: 1 });
        assert!(check_dump("label: dos\n/dev/sdb1 : start=2048, size=99999999, type=83\n", &d).is_err());
        assert!(check_dump("", &d).is_err());
        assert!(check_dump("Hola, esto es una carta.\n", &d).is_err());
        assert!(check_dump("unit: sectors\n/dev/sdb1 : start=2048, size=65536, type=83\n", &d).is_err());
        assert!(check_dump("label: sun\n", &d).unwrap_err().contains("sun"));
        assert!(check_dump("label: gpt\nOrden rara: sí\n", &d).is_err());
        assert!(check_dump("label: gpt\nuna línea cualquiera\n", &d).is_err());
        assert_eq!(check_dump("label: gpt\ncabecera-nueva: 7\n", &d).unwrap().parts, 0);
        assert!(check_dump("label: gpt\n/dev/sdb1 : start=abc, size=1\n", &d).is_err());
        assert_eq!(dump_field("x : start= 12, size=34", "size="), Some(34));
        assert_eq!(dump_field("sector-size=512, size=7", "size="), Some(7));
        assert_eq!(dump_field("start=1", "size="), None);
    }

    // ── Validación ──

    #[test]
    fn demo_and_read_only_disks_are_untouchable() {
        let mut d = disk(Table::Gpt, 100 * G, vec![with_fs(part(1, MIB, 10 * G), "ext4", &[])]);
        d.demo = true;
        for op in [erase(Table::Gpt), Op::Delete { number: 1 }, Op::Check { number: Some(1), repair: false }, Op::BackupTable { file: "/tmp/x".into() }] {
            assert!(err(&d, &op).contains("demostración"));
        }
        assert!(resize_limits(&d, 0).unwrap_err().contains("demostración"));
        d.demo = false;
        d.read_only = true;
        assert!(err(&d, &erase(Table::Gpt)).contains("solo lectura"));
        assert!(err(&d, &Op::Delete { number: 1 }).contains("solo lectura"));
        assert!(err(&d, &Op::SetLabel { number: Some(1), label: "x".into() }).contains("solo lectura"));
        assert!(err(&d, &Op::Check { number: Some(1), repair: true }).contains("solo lectura"));
        // Leer sí se puede.
        assert!(validate(&d, &Op::Check { number: Some(1), repair: false }).is_ok());
        assert!(validate(&d, &Op::BackupTable { file: "/tmp/x".into() }).is_ok());
        d.read_only = false;
        d.partitions[0].read_only = true;
        assert!(err(&d, &Op::Delete { number: 1 }).contains("solo lectura"));
        assert!(err(&d, &Op::Format { number: Some(1), fs: Fs::Unformatted, label: String::new() }).contains("solo lectura"));
        assert!(resize_limits(&d, 0).unwrap_err().contains("solo lectura"));
    }

    #[test]
    fn system_volumes_are_protected() {
        let d = disk(
            Table::Gpt,
            100 * G,
            vec![
                with_fs(part(1, MIB, G), "vfat", &["/boot/efi"]),
                with_fs(part(2, G + MIB, 50 * G), "ext4", &["/"]),
                with_fs(part(3, 51 * G + MIB, 4 * G), "swap", &["[SWAP]"]),
                with_fs(part(4, 55 * G + MIB, 10 * G), "ext4", &["/media/datos"]),
            ],
        );
        for n in 1..=3 {
            assert!(validate(&d, &Op::Delete { number: n }).is_err());
            assert!(validate(&d, &Op::Format { number: Some(n), fs: Fs::Unformatted, label: String::new() }).is_err());
        }
        assert!(err(&d, &Op::Delete { number: 2 }).contains("sistema que está en marcha"));
        assert!(err(&d, &Op::Delete { number: 1 }).contains("/boot/efi"));
        assert!(err(&d, &Op::Delete { number: 3 }).contains("intercambio"));
        // La partición de datos del mismo disco sí se puede tocar.
        assert!(validate(&d, &Op::Delete { number: 4 }).is_ok());
        assert!(validate(&d, &Op::Format { number: Some(4), fs: Fs::Unformatted, label: String::new() }).is_ok());
        // Pero no el disco entero.
        assert!(err(&d, &erase(Table::Gpt)).contains("está en uso"));
        assert!(err(&d, &Op::RestoreTable { file: "/no/existe".into() }).contains("está en uso"));
        // La raíz solo puede crecer, y no hay hueco detrás.
        assert!(resize_limits(&d, 1).unwrap_err().contains("solo se puede ampliar"));
        assert!(validate(&d, &Op::Resize { number: 2, new_size: 40 * G }).is_err());
        assert!(resize_limits(&d, 2).unwrap_err().contains("intercambio en uso"));
        // Reparar o renombrar (FAT) lo que usa el sistema, tampoco.
        assert!(err(&d, &Op::Check { number: Some(2), repair: true }).contains("Arranca el equipo desde otro disco"));
        assert!(validate(&d, &Op::Check { number: Some(2), repair: false }).is_ok());
        assert!(validate(&d, &Op::Check { number: Some(1), repair: false }).is_err());
        assert!(validate(&d, &Op::SetLabel { number: Some(1), label: "EFI".into() }).is_err());
        assert!(validate(&d, &Op::SetLabel { number: Some(2), label: "Sistema".into() }).is_ok());
        assert!(!Op::Delete { number: 4 }.warning(&d).is_empty());
    }

    #[test]
    fn root_can_grow_online() {
        let mut d = disk(Table::Gpt, 100 * G, vec![with_fs(part(1, MIB, 50 * G), "ext4", &["/"])]);
        d.partitions[0].vol.used = Some(20 * G);
        let (min, max) = resize_limits(&d, 0).unwrap();
        assert_eq!(min, 50 * G);
        assert_eq!(max, 100 * G - 2 * MIB);
        assert!(validate(&d, &Op::Resize { number: 1, new_size: 80 * G }).is_ok());
        assert!(err(&d, &Op::Resize { number: 1, new_size: 30 * G }).contains("solo se puede ampliar"));
        assert!(err(&d, &Op::Resize { number: 1, new_size: 200 * G }).contains("por encima de"));
        assert!(err(&d, &Op::Resize { number: 1, new_size: 50 * G }).contains("ya tiene ese tamaño"));
        assert!(err(&d, &Op::Resize { number: 1, new_size: 60 * G + 1 }).contains("múltiplo"));
    }

    #[test]
    fn holders_block_destructive_operations() {
        let mut p = with_fs(part(1, MIB, 10 * G), "crypto_LUKS", &[]);
        p.vol.holders.push(Holder { name: "luks-datos".into(), kind: "crypt".into(), mountpoints: vec!["/media/secreto".into()], ..Default::default() });
        let d = disk(Table::Gpt, 100 * G, vec![p]);
        let e = err(&d, &Op::Delete { number: 1 });
        assert!(e.contains("volumen cifrado abierto") && e.contains("luks-datos"));
        assert!(validate(&d, &Op::Format { number: Some(1), fs: Fs::Unformatted, label: String::new() }).is_err());
        assert!(resize_limits(&d, 0).unwrap_err().contains("cifrado"));
        assert!(err(&d, &erase(Table::Gpt)).contains("cifrado"));
        // Un LUKS cerrado se puede eliminar, pero no redimensionar ni comprobar.
        let closed = disk(Table::Gpt, 100 * G, vec![with_fs(part(1, MIB, 10 * G), "crypto_LUKS", &[])]);
        assert!(validate(&closed, &Op::Delete { number: 1 }).is_ok());
        assert!(resize_limits(&closed, 0).unwrap_err().contains("Cifrado LUKS"));
        assert!(validate(&closed, &Op::Check { number: Some(1), repair: false }).is_err());
        // Un LUKS que sostiene la raíz es del sistema.
        let mut root = with_fs(part(1, MIB, 10 * G), "crypto_LUKS", &[]);
        root.vol.holders.push(Holder { name: "cryptroot".into(), kind: "crypt".into(), mountpoints: vec!["/".into()], ..Default::default() });
        let d = disk(Table::Gpt, 100 * G, vec![root]);
        assert!(err(&d, &Op::Delete { number: 1 }).contains("sistema que está en marcha"));
    }

    #[test]
    fn create_rules() {
        let d = disk(Table::Gpt, 100 * G, vec![part(1, MIB, 10 * G)]);
        let free = free_segments(&d);
        assert_eq!(free, vec![(10 * G + MIB, 90 * G - 2 * MIB, false)]);
        let (start, size, _) = free[0];
        assert!(validate(&d, &create(start, size, "Datos")).is_ok());
        assert!(validate(&d, &create(start + G, G, "")).is_ok());
        // Fuera del hueco, encima de otra partición, o sin alinear.
        assert!(err(&d, &create(start, size + MIB, "")).contains("no cabe"));
        assert!(err(&d, &create(5 * G, G, "")).contains("no cabe"));
        assert!(err(&d, &create(start + 4096, G, "")).contains("1 MiB"));
        assert!(err(&d, &create(start, G + 512, "")).contains("1 MiB"));
        assert!(err(&d, &create(start, 0, "")).contains("1 MiB"));
        assert!(validate(&d, &create(u64::MAX / MIB * MIB, MIB, "")).is_err());
        assert!(err(&d, &create(start, G, &"x".repeat(40))).contains("36"));
        // Sin tabla no se crean particiones.
        let raw = disk(Table::None, 100 * G, vec![]);
        assert!(err(&raw, &create(MIB, G, "")).contains("Borrar"));
        // Tamaños mínimos y máximos por formato (si el programa está instalado).
        if Fs::Fat32.available() {
            let big = disk(Table::Gpt, 4096 * G, vec![]);
            let e = err(&big, &Op::Create { start: MIB, size: 3000 * G, fs: Fs::Fat32, label: String::new() });
            assert!(e.contains("FAT32") && e.contains("exFAT"));
            assert!(validate(&big, &Op::Create { start: MIB, size: 2048 * G, fs: Fs::Fat32, label: String::new() }).is_ok());
            assert!(err(&d, &Op::Create { start, size: 8 * MIB, fs: Fs::Fat32, label: String::new() }).contains("al menos"));
            assert!(err(&d, &Op::Create { start, size: G, fs: Fs::Fat32, label: "a.b".into() }).contains("«.»"));
            let four_k = Disk { sector: 4096, phys_sector: 4096, ..d.clone() };
            assert!(err(&four_k, &Op::Create { start, size: 100 * MIB, fs: Fs::Fat32, label: String::new() }).contains("260"));
        }
        if !Fs::Xfs.available() {
            assert!(err(&d, &Op::Create { start, size: G, fs: Fs::Xfs, label: String::new() }).contains("xfsprogs"));
        }
        // 128 particiones es el tope de GPT.
        let many: Vec<Partition> = (0..128).map(|i| part(i + 1, MIB + i as u64 * 2 * MIB, MIB)).collect();
        let full = disk(Table::Gpt, 100 * G, many);
        assert!(err(&full, &create(G, G, "")).contains("128"));
    }

    #[test]
    fn mbr_rules() {
        let primary = |n: u32, start: u64, size: u64| Partition { type_code: "0x83".into(), ..part(n, start, size) };
        let four = disk(Table::Mbr, 100 * G, (0..4).map(|i| primary(i + 1, MIB + i as u64 * 10 * G, 10 * G)).collect());
        let (start, _, logical) = free_segments(&four)[0];
        assert!(!logical);
        assert!(err(&four, &create(start, G, "")).contains("cuatro particiones"));

        let ext = Partition { kind: PartKind::Extended, type_code: "0x0f".into(), ..part(4, 30 * G + MIB, 40 * G) };
        let log = Partition { kind: PartKind::Logical, type_code: "0x83".into(), ..part(5, 30 * G + 2 * MIB, 10 * G) };
        let mut d = disk(Table::Mbr, 100 * G, vec![primary(1, MIB, 10 * G), primary(2, 10 * G + MIB, 10 * G), primary(3, 20 * G + MIB, 10 * G), ext, log]);
        let free = free_segments(&d);
        let inside = free.iter().find(|f| f.2).unwrap();
        let outside = free.iter().find(|f| !f.2).unwrap();
        assert!(validate(&d, &create(inside.0, G, "")).is_ok());
        assert!(err(&d, &create(outside.0, G, "")).contains("dentro de la partición extendida"));
        // La extendida: ni formatear, ni redimensionar, ni eliminar con lógicas dentro.
        assert!(err(&d, &Op::Delete { number: 4 }).contains("lógicas"));
        assert!(err(&d, &Op::Format { number: Some(4), fs: Fs::Unformatted, label: String::new() }).contains("contenedor"));
        assert!(resize_limits(&d, 3).unwrap_err().contains("extendida"));
        assert!(validate(&d, &Op::Delete { number: 5 }).is_ok());
        // Una lógica crece dentro de la extendida, no más allá.
        let (_, max) = resize_limits(&d, 4).unwrap();
        assert!(max > 10 * G && d.partitions[4].start + max <= 70 * G + MIB);
        // Marca de arranque: solo primarias, y solo si cambia algo.
        assert!(validate(&d, &Op::SetBootable { number: 1, on: true }).is_ok());
        assert!(err(&d, &Op::SetBootable { number: 5, on: true }).contains("primarias"));
        assert!(err(&d, &Op::SetBootable { number: 4, on: true }).contains("primarias"));
        assert!(err(&d, &Op::SetBootable { number: 1, on: false }).contains("no está marcada"));
        d.partitions[0].bootable = true;
        assert!(err(&d, &Op::SetBootable { number: 1, on: true }).contains("ya es"));
        assert!(validate(&d, &Op::SetBootable { number: 1, on: false }).is_ok());
        d.partitions.retain(|p| p.kind != PartKind::Logical);
        assert!(validate(&d, &Op::Delete { number: 4 }).is_ok());
        // GPT no tiene marca de arranque; MBR no pasa de 2 TiB.
        let gpt = disk(Table::Gpt, 100 * G, vec![part(1, MIB, G)]);
        assert!(err(&gpt, &Op::SetBootable { number: 1, on: true }).contains("MBR"));
        let huge = disk(Table::None, 3000 * G, vec![]);
        assert!(err(&huge, &erase(Table::Mbr)).contains("2 TiB"));
        assert!(validate(&huge, &erase(Table::Gpt)).is_ok());
        // En MBR una partición sin formato no lleva nombre: se ignora sin protestar.
        let two = disk(Table::Mbr, 100 * G, vec![primary(1, MIB, 10 * G)]);
        assert!(validate(&two, &create(20 * G, G, &"x".repeat(60))).is_ok());
    }

    #[test]
    fn resize_rules() {
        let base = |fs: &str, mounts: &[&str]| disk(Table::Gpt, 100 * G, vec![with_fs(part(1, MIB, 40 * G), fs, mounts), part(2, 60 * G, 10 * G)]);
        let max = 60 * G - MIB;
        // Sin formato: de 1 MiB al hueco contiguo.
        assert_eq!(resize_limits(&base("", &[]), 0).unwrap(), (MIB, max));
        // ext4 desmontado: mínimo provisional; montado: lo usado más un margen.
        assert_eq!(resize_limits(&base("ext4", &[]), 0).unwrap(), (16 * MIB, max));
        let mut d = base("ext4", &["/media/datos"]);
        d.partitions[0].vol.used = Some(10 * G);
        assert_eq!(resize_limits(&d, 0).unwrap(), (10 * G + 512 * MIB, max));
        assert!(validate(&d, &Op::Resize { number: 1, new_size: 20 * G }).is_ok());
        assert!(err(&d, &Op::Resize { number: 1, new_size: 10 * G }).contains("por debajo de"));
        assert!(Op::Resize { number: 1, new_size: 20 * G }.warning(&d).contains("se desmontará"));
        assert!(!Op::Resize { number: 1, new_size: 50 * G }.warning(&d).contains("se desmontará"));
        d.partitions[0].vol.used = Some(39 * G + 900 * MIB);
        assert_eq!(resize_limits(&d, 0).unwrap().0, 40 * G);
        // NTFS igual; FAT y exFAT no se redimensionan.
        assert_eq!(resize_limits(&base("ntfs", &[]), 0).unwrap(), (16 * MIB, max));
        assert!(Op::Resize { number: 1, new_size: 50 * G }.warning(&base("ntfs", &["/media/win"])).contains("se desmontará"));
        assert!(resize_limits(&base("vfat", &[]), 0).unwrap_err().contains("FAT32"));
        assert!(resize_limits(&base("exfat", &[]), 0).unwrap_err().contains("exFAT"));
        assert!(err(&base("vfat", &[]), &Op::Resize { number: 1, new_size: 50 * G }).contains("Copia su contenido"));
        // Btrfs y XFS: solo crecer y montados.
        assert!(resize_limits(&base("xfs", &[]), 0).unwrap_err().contains("Monta"));
        assert_eq!(resize_limits(&base("btrfs", &["/media/b"]), 0).unwrap(), (40 * G, max));
        assert!(err(&base("xfs", &["/media/x"]), &Op::Resize { number: 1, new_size: 30 * G }).contains("solo se puede ampliar"));
        // Intercambio inactivo: se rehace con el tamaño nuevo.
        assert_eq!(resize_limits(&base("swap", &[]), 0).unwrap(), (16 * MIB, max));
        // La última partición no tiene hueco detrás.
        let d = base("btrfs", &["/media/b"]);
        assert_eq!(resize_limits(&d, 1).unwrap(), (MIB, 40 * G - MIB));
        let tight = disk(Table::Gpt, 100 * G, vec![with_fs(part(1, MIB, 40 * G), "xfs", &["/m"]), part(2, 40 * G + MIB, 10 * G)]);
        assert!(resize_limits(&tight, 0).unwrap_err().contains("no hay espacio libre"));
        assert!(resize_limits(&tight, 7).is_err());
        assert!(validate(&tight, &Op::Resize { number: 9, new_size: G }).unwrap_err().contains("ya no existe"));
        assert_eq!(planned_size(10 * MIB + 512, 50 * MIB, 100 * MIB), 11 * MIB);
        assert_eq!(planned_size(10 * MIB, 50 * MIB, 100 * MIB), 10 * MIB);
        assert_eq!(planned_size(100 * MIB - 512, 50 * MIB, 100 * MIB - 512), 100 * MIB - 512);
        // El redondeo no convierte una reducción en una ampliación.
        assert_eq!(planned_size(99 * MIB + 512, 99 * MIB + MIB / 2, 200 * MIB), 99 * MIB + MIB / 2);
        assert_eq!(planned_size(98 * MIB + 512, 99 * MIB + MIB / 2, 200 * MIB), 99 * MIB);
        assert_eq!(planned_size(99 * MIB + MIB / 2 + 512, 99 * MIB + MIB / 2, 200 * MIB), 100 * MIB);
    }

    #[test]
    fn label_format_and_check_rules() {
        let d = disk(
            Table::Gpt,
            100 * G,
            vec![with_fs(part(1, MIB, 10 * G), "ext4", &[]), with_fs(part(2, 10 * G + MIB, 10 * G), "", &[]), with_fs(part(3, 20 * G + MIB, 10 * G), "swap", &[]), with_fs(part(4, 30 * G + MIB, 10 * G), "zfs_member", &[])],
        );
        assert!(validate(&d, &Op::SetLabel { number: Some(1), label: "Datos".into() }).is_ok());
        assert!(err(&d, &Op::SetLabel { number: Some(1), label: "Un nombre larguísimo".into() }).contains("16"));
        // Sin formato, en GPT se cambia solo el nombre de la partición.
        assert!(validate(&d, &Op::SetLabel { number: Some(2), label: "Reserva".into() }).is_ok());
        assert!(validate(&d, &Op::SetLabel { number: Some(9), label: "x".into() }).is_err());
        assert!(err(&d, &Op::SetLabel { number: None, label: "x".into() }).contains("elige una de sus particiones"));
        assert!(err(&d, &Op::Check { number: Some(2), repair: false }).contains("no tiene formato"));
        assert!(err(&d, &Op::Check { number: Some(3), repair: false }).contains("intercambio"));
        assert!(err(&d, &Op::Check { number: Some(4), repair: false }).contains("ZFS"));
        assert!(validate(&d, &Op::Check { number: Some(1), repair: true }).is_ok());
        let b = disk(Table::Gpt, 100 * G, vec![with_fs(part(1, MIB, 10 * G), "btrfs", &[])]);
        assert!(err(&b, &Op::Check { number: Some(1), repair: true }).contains("Btrfs"));
        assert!(validate(&b, &Op::Check { number: Some(1), repair: false }).is_ok());
        let mbr = disk(Table::Mbr, 100 * G, vec![with_fs(part(1, MIB, 10 * G), "", &[])]);
        assert!(err(&mbr, &Op::SetLabel { number: Some(1), label: "x".into() }).contains("no tiene formato"));
        // Disco entero sin tabla.
        let mut whole = disk(Table::None, 8 * G, vec![]);
        whole.vol.fs = "vfat".into();
        assert!(validate(&whole, &Op::SetLabel { number: None, label: "usb".into() }).is_ok());
        assert!(validate(&whole, &Op::Format { number: None, fs: Fs::Unformatted, label: String::new() }).is_ok());
        assert!(validate(&whole, &Op::Check { number: None, repair: true }).is_ok());
        assert!(err(&whole, &Op::BackupTable { file: "/tmp/x".into() }).contains("no tiene tabla"));
        whole.vol.mountpoints = vec!["/home".into()];
        assert!(validate(&whole, &Op::Format { number: None, fs: Fs::Unformatted, label: String::new() }).is_err());
        assert!(validate(&whole, &erase(Table::Gpt)).is_err());
        // Copias de la tabla.
        assert!(err(&d, &Op::BackupTable { file: PathBuf::new() }).contains("Elige"));
        assert!(err(&d, &Op::BackupTable { file: "/dev/sdb".into() }).contains("archivo normal"));
        assert!(err(&d, &Op::RestoreTable { file: "/no/existe/copia.txt".into() }).contains("no existe"));
        // Sobre un archivo de imagen no se puede formatear una partición.
        let img = Disk { path: "/home/u/disco.img".into(), ..disk(Table::Gpt, G, vec![part(1, MIB, 512 * MIB)]) };
        if Fs::Ext4.available() {
            assert_eq!(err(&img, &Op::Create { start: 513 * MIB, size: 100 * MIB, fs: Fs::Ext4, label: String::new() }), NEEDS_DEVICE);
            assert_eq!(err(&img, &Op::EraseDisk { table: Table::Gpt, fs: Fs::Ext4, label: String::new() }), NEEDS_DEVICE);
        }
        assert!(validate(&img, &create(513 * MIB, 100 * MIB, "")).is_ok());
    }

    #[test]
    fn titles_and_warnings() {
        let mut p = with_fs(part(1, MIB, 20 * G), "ext4", &["/media/datos"]);
        p.vol.label = "Datos".into();
        let d = disk(Table::Gpt, 100 * G, vec![p, part(2, 30 * G, 10 * G)]);
        assert_eq!(Op::Delete { number: 1 }.title(&d), "Eliminar «Datos»");
        assert_eq!(create(G, 20 * G, "").title(&d), "Crear partición de 20,0 GB");
        assert_eq!(erase(Table::Gpt).title(&d), "Borrar «Disco de prueba»");
        assert_eq!(Op::Format { number: Some(1), fs: Fs::ExFat, label: String::new() }.title(&d), "Formatear «Datos» como exFAT");
        assert_eq!(Op::Format { number: Some(1), fs: Fs::Unformatted, label: String::new() }.title(&d), "Vaciar «Datos»");
        assert_eq!(Op::Resize { number: 1, new_size: 25 * G }.title(&d), "Ampliar «Datos» a 25,0 GB");
        assert_eq!(Op::Resize { number: 1, new_size: 10 * G }.title(&d), "Reducir «Datos» a 10,0 GB");
        assert_eq!(Op::SetLabel { number: Some(1), label: " Fotos ".into() }.title(&d), "Renombrar «Datos» como «Fotos»");
        assert_eq!(Op::SetLabel { number: Some(1), label: String::new() }.title(&d), "Quitar el nombre de «Datos»");
        assert_eq!(Op::Check { number: Some(1), repair: true }.title(&d), "Reparar «Datos»");
        assert_eq!(Op::Delete { number: 7 }.title(&d), "Eliminar «partición 7»");
        assert!(erase(Table::Gpt).warning(&d).contains("sus 2 particiones"));
        assert!(Op::Delete { number: 1 }.warning(&d).contains("no se puede deshacer"));
        assert!(Op::Check { number: Some(1), repair: false }.warning(&d).contains("se desmontará"));
        for op in [erase(Table::Gpt), Op::Delete { number: 1 }, Op::Format { number: Some(1), fs: Fs::Ext4, label: String::new() }, Op::RestoreTable { file: "x".into() }] {
            assert!(op.destructive());
            assert!(!op.warning(&d).is_empty() && !op.title(&d).is_empty());
        }
        for op in [create(G, G, ""), Op::Resize { number: 1, new_size: G }, Op::SetLabel { number: Some(1), label: "a".into() }, Op::SetBootable { number: 1, on: true }, Op::Check { number: Some(1), repair: true }, Op::BackupTable { file: "x".into() }] {
            assert!(!op.destructive());
            assert!(!op.warning(&d).is_empty() && !op.title(&d).is_empty());
        }
    }

    #[test]
    fn exit_codes() {
        assert_eq!(fsck_verdict(0), Verdict::Clean);
        assert_eq!(fsck_verdict(1), Verdict::Fixed);
        assert_eq!(fsck_verdict(2), Verdict::Fixed);
        assert_eq!(fsck_verdict(4), Verdict::Errors);
        assert_eq!(fsck_verdict(5), Verdict::Errors);
        assert_eq!(fsck_verdict(8), Verdict::Failed);
        assert_eq!(fsck_verdict(12), Verdict::Errors);
        assert_eq!(fsck_verdict(16), Verdict::Failed);
        assert_eq!(fsck_verdict(32), Verdict::Failed);
        assert_eq!(fsck_verdict(-1), Verdict::Failed);
        let out = Output { code: 1, stdout: "uno\n".into(), stderr: "a\n\nb\nc\nd\n".into() };
        assert_eq!(failure("No se ha podido", &out), "No se ha podido:\nb\nc\nd");
        assert_eq!(failure("No se ha podido", &Output { code: 3, ..Default::default() }), "No se ha podido (código de error 3).");
        // Las líneas de presentación no cuentan; si no hay errores, vale la salida normal.
        let out = Output { code: 8, stdout: "Pass 1: Checking inodes\nel motivo real\n".into(), stderr: "e2fsck 1.47.2 (1-Jan-2025)\n".into() };
        assert_eq!(failure("Falló", &out), "Falló:\nPass 1: Checking inodes\nel motivo real");
        for banner in ["e2fsck 1.47.2 (1-Jan-2025)", "mkfs.fat 4.2 (2021-01-31)", "exfatprogs version : 1.3.2", "ntfsresize v2022.10.3 (libntfs-3g)"] {
            assert!(is_banner(banner), "{banner}");
        }
        for line in ["Pass 1: Checking inodes, blocks, and sizes", "sfdisk: /dev/sdz: partition 9: failed to delete", "error", "Block size: 4096"] {
            assert!(!is_banner(line), "{line}");
        }
        let busy = Output { code: 1, stdout: String::new(), stderr: "wipefs: error: /dev/sdz1: probing initialization failed: Device or resource busy\n".into() };
        assert!(failure("No se ha podido borrar", &busy).starts_with("No se ha podido borrar. El dispositivo está en uso"));
        assert!(hint("umount: /mnt: target is busy.").is_some());
        assert!(hint("sfdisk: cannot open /dev/sdz: Permission denied").unwrap().contains("permiso"));
        assert!(hint("cannot open /dev/sdz: No such file or directory").unwrap().contains("conectado"));
        assert!(hint("algo distinto").is_none());
        assert!(not_installed("sh").is_none());
        let missing = not_installed("programa-que-no-existe").unwrap();
        assert!(missing.contains("«programa-que-no-existe»") && missing.contains("util-linux"));
        assert_eq!([package_of("sfdisk"), package_of("resize2fs"), package_of("fatlabel"), package_of("ntfsfix"), package_of("xfs_growfs")], ["fdisk", "e2fsprogs", "dosfstools", "ntfs-3g", "xfsprogs"]);
        assert!(ascii_hint("fallo".into(), "Cámara").contains("sin tildes"));
        assert_eq!(ascii_hint("fallo".into(), "Camara"), "fallo");
    }

    // ── Sobre archivos de imagen, con las herramientas reales ──

    #[test]
    fn erase_creates_empty_tables() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("erase");
        let img = tmp.image("disco.img", 256);
        let blank = load(&img);
        assert_eq!(blank.table, Table::None);

        let mut steps = Vec::new();
        let text = execute(&mut Local, &blank, &erase(Table::Gpt), &mut |e| {
            if let Event::Step(s) = e {
                steps.push(s.to_string())
            }
        })
        .unwrap();
        assert!(text.contains("GPT"));
        assert!(steps.iter().any(|s| s.contains("Comprobando")) && steps.iter().any(|s| s.contains("tabla de particiones GPT")));
        let d = load(&img);
        assert_eq!(d.table, Table::Gpt);
        assert!(d.partitions.is_empty());
        assert_eq!(free_segments(&d), vec![(MIB, 254 * MIB, false)]);

        // De GPT a MBR: no deben quedar restos de la GPT (ni la copia del final).
        run(&d, &erase(Table::Mbr)).unwrap();
        let d = load(&img);
        assert_eq!(d.table, Table::Mbr);
        assert_eq!(free_segments(&d), vec![(MIB, 255 * MIB, false)]);
        let out = Local.run("wipefs", &[img.clone()], None, &mut |_| {}).unwrap();
        assert!(out.stdout.contains("dos") && !out.stdout.contains("gpt"), "{}", out.stdout);

        // Sin tabla y sin formato: el disco queda vacío del todo.
        run(&d, &Op::EraseDisk { table: Table::None, fs: Fs::Unformatted, label: String::new() }).unwrap();
        assert_eq!(load(&img).table, Table::None);
        let out = Local.run("wipefs", &[img.clone()], None, &mut |_| {}).unwrap();
        assert!(out.stdout.trim().is_empty(), "{}", out.stdout);
    }

    #[test]
    fn creates_partitions_exactly_where_asked() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("create-gpt");
        let img = tmp.image("disco.img", 256);
        run(&load(&img), &erase(Table::Gpt)).unwrap();

        // Tres particiones, creadas fuera de orden y dejando huecos.
        run(&load(&img), &create(MIB, 64 * MIB, "Mis \"datos\", y más")).unwrap();
        run(&load(&img), &create(200 * MIB, 55 * MIB, "")).unwrap();
        let d = load(&img);
        assert_eq!(free_segments(&d), vec![(65 * MIB, 135 * MIB, false)]);
        run(&d, &create(100 * MIB, 32 * MIB, "Tercera")).unwrap();

        let d = load(&img);
        assert_eq!(layout(&d), vec![(1, 1, 64), (3, 100, 32), (2, 200, 55)]);
        assert!(d.partitions.iter().all(|p| p.type_code == GPT_LINUX));
        assert_eq!(free_segments(&d), vec![(65 * MIB, 35 * MIB, false), (132 * MIB, 68 * MIB, false)]);
        let text = dump(&img);
        assert!(text.contains("start=        2048, size=      131072"), "{text}");
        assert!(text.contains("start=      204800, size=       65536"), "{text}");
        assert!(text.contains("start=      409600, size=      112640"), "{text}");
        assert!(text.contains(r#"name="Mis \x22datos\x22, y m\xc3\xa1s""#), "{text}");
        assert!(text.contains(r#"name="Tercera""#), "{text}");

        // Lo que no cabe se rechaza sin tocar el disco.
        assert!(run(&d, &create(64 * MIB, 16 * MIB, "")).is_err());
        assert!(run(&d, &create(132 * MIB, 69 * MIB, "")).is_err());
        assert_eq!(dump(&img), text);
    }

    #[test]
    fn new_partitions_do_not_inherit_old_signatures() {
        if !have(&["sfdisk", "wipefs", "mkfs.ext4"]) {
            return;
        }
        let tmp = Tmp::new("create-wipe");
        let img = tmp.image("disco.img", 128);
        run(&load(&img), &erase(Table::Gpt)).unwrap();
        // Restos de un ext4 antiguo justo donde empezará la partición nueva.
        let old = tmp.image("viejo.img", 32);
        assert!(Local.run("mkfs.ext4", &["-F".into(), "-q".into(), old.clone()], None, &mut |_| {}).unwrap().ok());
        let data = std::fs::read(&old).unwrap();
        {
            use std::os::unix::fs::FileExt;
            let f = std::fs::OpenOptions::new().write(true).open(&img).unwrap();
            f.write_all_at(&data, 8 * MIB).unwrap();
        }
        run(&load(&img), &create(8 * MIB, 64 * MIB, "")).unwrap();
        let bytes = std::fs::read(&img).unwrap();
        let magic = (8 * MIB + 1024 + 0x38) as usize;
        assert_eq!(&bytes[magic..magic + 2], &[0, 0], "la firma ext4 antigua debería haberse borrado");
    }

    #[test]
    fn mbr_primaries_and_logicals() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("create-mbr");
        let img = tmp.image("disco.img", 256);
        run(&load(&img), &erase(Table::Mbr)).unwrap();
        run(&load(&img), &create(MIB, 32 * MIB, "")).unwrap();
        // La extendida la preparamos a mano: de 33 MiB a 161 MiB.
        sfdisk_append(&img, "start=67584, size=262144, type=f\n");

        let d = load(&img);
        assert_eq!(d.partitions[1].kind, PartKind::Extended);
        assert_eq!(free_segments(&d), vec![(34 * MIB, 127 * MIB, true), (161 * MIB, 95 * MIB, false)]);
        // Dos lógicas: la segunda se crea antes en el disco que la primera.
        run(&d, &create(100 * MIB, 20 * MIB, "")).unwrap();
        let d = load(&img);
        let inside: Vec<_> = free_segments(&d).into_iter().filter(|f| f.2).collect();
        assert_eq!(inside, vec![(34 * MIB, 66 * MIB, true), (121 * MIB, 40 * MIB, true)]);
        run(&d, &create(34 * MIB, 16 * MIB, "")).unwrap();
        // Y dos primarias detrás de la extendida.
        run(&load(&img), &create(161 * MIB, 40 * MIB, "")).unwrap();
        run(&load(&img), &create(201 * MIB, 40 * MIB, "")).unwrap();

        let d = load(&img);
        let logical: Vec<_> = d.partitions.iter().filter(|p| p.kind == PartKind::Logical).map(|p| (p.start / MIB, p.size / MIB)).collect();
        assert_eq!(logical, vec![(34, 16), (100, 20)]);
        let primary: Vec<_> = d.partitions.iter().filter(|p| p.kind == PartKind::Primary).map(|p| (p.number, p.start / MIB, p.size / MIB)).collect();
        assert_eq!(primary, vec![(1, 1, 32), (3, 161, 40), (4, 201, 40)]);
        assert!(d.partitions.iter().filter(|p| p.kind != PartKind::Extended).all(|p| p.type_code == "0x83"));
        // Ya no caben más primarias, pero sí lógicas.
        assert_eq!(d.mbr_primary_slots(), 0);
        assert!(run(&d, &create(241 * MIB, 8 * MIB, "")).unwrap_err().contains("extendida"));
        run(&d, &create(60 * MIB, 8 * MIB, "")).unwrap();
        let d = load(&img);
        assert_eq!(d.partitions.iter().filter(|p| p.kind == PartKind::Logical).count(), 3);

        // Redimensionar una lógica y eliminar otra (las demás se renumeran solas).
        let (number, start) = d.partitions.iter().find(|p| p.start == 100 * MIB).map(|p| (p.number, p.start)).unwrap();
        run(&d, &Op::Resize { number, new_size: 40 * MIB }).unwrap();
        let d = load(&img);
        assert_eq!(d.partitions.iter().find(|p| p.start == start).unwrap().size, 40 * MIB);
        let first = d.partitions.iter().find(|p| p.start == 34 * MIB).unwrap().number;
        run(&d, &Op::Delete { number: first }).unwrap();
        let d = load(&img);
        let logical: Vec<_> = d.partitions.iter().filter(|p| p.kind == PartKind::Logical).map(|p| (p.start / MIB, p.size / MIB)).collect();
        assert_eq!(logical, vec![(60, 8), (100, 40)]);
        // La extendida no se elimina mientras tenga lógicas.
        assert!(run(&d, &Op::Delete { number: 2 }).is_err());
        assert_eq!(load(&img).partitions.len(), d.partitions.len());
    }

    #[test]
    fn delete_and_resize_unformatted() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("resize");
        let img = tmp.image("disco.img", 256);
        run(&load(&img), &erase(Table::Gpt)).unwrap();
        run(&load(&img), &create(MIB, 64 * MIB, "Uno")).unwrap();
        run(&load(&img), &create(128 * MIB, 64 * MIB, "Dos")).unwrap();
        let uuid_line = |text: &str, n: u32| text.lines().find(|l| l.contains(&format!("disco.img{n} :"))).map(|l| l.split("type=").nth(1).unwrap().to_string()).unwrap();
        let before = dump(&img);

        // Crecer hasta el hueco contiguo, ni un sector más.
        let d = load(&img);
        assert_eq!(resize_limits(&d, 0).unwrap(), (MIB, 127 * MIB));
        assert!(run(&d, &Op::Resize { number: 1, new_size: 128 * MIB }).is_err());
        let text = run(&d, &Op::Resize { number: 1, new_size: 127 * MIB }).unwrap();
        assert!(text.contains("ampliado"));
        let d = load(&img);
        assert_eq!(layout(&d), vec![(1, 1, 127), (2, 128, 64)]);
        assert_eq!(d.free_after(0), 0);
        // Encoger: un tamaño sin alinear se redondea hacia arriba a 1 MiB.
        let text = run(&d, &Op::Resize { number: 1, new_size: 10 * MIB + 4096 }).unwrap();
        assert!(text.contains("reducido"));
        let d = load(&img);
        assert_eq!(layout(&d), vec![(1, 1, 11), (2, 128, 64)]);
        // Tipo, identificador y nombre de la partición se conservan.
        let after = dump(&img);
        assert_eq!(uuid_line(&before, 1), uuid_line(&after, 1));
        assert_eq!(uuid_line(&before, 2), uuid_line(&after, 2));

        // La segunda crece hasta el final utilizable del disco.
        let (_, max) = resize_limits(&d, 1).unwrap();
        assert_eq!(max, 127 * MIB);
        run(&d, &Op::Resize { number: 2, new_size: max }).unwrap();
        let d = load(&img);
        assert_eq!(layout(&d), vec![(1, 1, 11), (2, 128, 127)]);

        // Eliminar la primera deja intacta la segunda.
        let text = run(&d, &Op::Delete { number: 1 }).unwrap();
        assert!(text.contains("Uno") || text.contains("eliminado"));
        let d = load(&img);
        assert_eq!(layout(&d), vec![(2, 128, 127)]);
        assert!(run(&d, &Op::Delete { number: 1 }).unwrap_err().contains("ya no existe"));
        run(&d, &Op::Delete { number: 2 }).unwrap();
        assert!(load(&img).partitions.is_empty());
    }

    #[test]
    fn backup_and_restore_round_trip() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("backup");
        let img = tmp.image("disco.img", 256);
        run(&load(&img), &erase(Table::Gpt)).unwrap();
        run(&load(&img), &create(MIB, 64 * MIB, "Uno")).unwrap();
        run(&load(&img), &create(100 * MIB, 50 * MIB, "Dos")).unwrap();
        let reference = dump(&img);
        let copy = tmp.file("tabla.txt");
        assert_eq!(run(&load(&img), &Op::BackupTable { file: copy.clone() }).unwrap(), "");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), reference);

        // Se pierde la tabla y se recupera idéntica (mismos identificadores incluidos).
        run(&load(&img), &erase(Table::Mbr)).unwrap();
        assert_ne!(dump(&img), reference);
        let text = run(&load(&img), &Op::RestoreTable { file: copy.clone() }).unwrap();
        assert!(text.contains("2 particiones"), "{text}");
        assert_eq!(dump(&img), reference);

        // En otro disco del mismo tamaño también vale; en uno más pequeño, no.
        let other = tmp.image("otro.img", 256);
        run(&load(&other), &Op::RestoreTable { file: copy.clone() }).unwrap();
        assert_eq!(layout(&load(&other)), vec![(1, 1, 64), (2, 100, 50)]);
        let small = tmp.image("pequeno.img", 120);
        assert!(run(&load(&small), &Op::RestoreTable { file: copy.clone() }).unwrap_err().contains("más grande"));
        assert_eq!(load(&small).table, Table::None);

        // Un archivo cualquiera no se acepta como copia, y no se toca el disco.
        let junk = tmp.file("carta.txt");
        std::fs::write(&junk, "Querido disco:\nrm -rf /\n").unwrap();
        assert!(run(&load(&img), &Op::RestoreTable { file: junk }).is_err());
        assert!(run(&load(&img), &Op::RestoreTable { file: tmp.file("no-existe.txt") }).unwrap_err().contains("no existe"));
        assert_eq!(dump(&img), reference);
        // Tampoco se puede guardar donde no se puede escribir.
        assert!(run(&load(&img), &Op::BackupTable { file: tmp.file("no/hay/carpeta.txt") }).unwrap_err().contains("no existe"));
    }

    #[test]
    fn bootable_flag_on_mbr() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("boot");
        let img = tmp.image("disco.img", 128);
        run(&load(&img), &erase(Table::Mbr)).unwrap();
        run(&load(&img), &create(MIB, 32 * MIB, "")).unwrap();
        run(&load(&img), &create(40 * MIB, 32 * MIB, "")).unwrap();
        let flags = |d: &Disk| d.partitions.iter().map(|p| p.bootable).collect::<Vec<_>>();
        assert_eq!(flags(&load(&img)), vec![false, false]);
        run(&load(&img), &Op::SetBootable { number: 1, on: true }).unwrap();
        assert_eq!(flags(&load(&img)), vec![true, false]);
        // Marcar otra desmarca la anterior.
        run(&load(&img), &Op::SetBootable { number: 2, on: true }).unwrap();
        assert_eq!(flags(&load(&img)), vec![false, true]);
        assert!(run(&load(&img), &Op::SetBootable { number: 2, on: true }).is_err());
        run(&load(&img), &Op::SetBootable { number: 2, on: false }).unwrap();
        assert_eq!(flags(&load(&img)), vec![false, false]);
        // Si hubiera dos marcadas, quitar una conserva la otra.
        assert!(Local.run("sfdisk", &["--quiet".into(), "--activate".into(), img.clone(), "1".into(), "2".into()], None, &mut |_| {}).unwrap().ok());
        assert_eq!(flags(&load(&img)), vec![true, true]);
        run(&load(&img), &Op::SetBootable { number: 1, on: false }).unwrap();
        assert_eq!(flags(&load(&img)), vec![false, true]);
    }

    #[test]
    fn stale_model_is_rejected_before_touching_the_disk() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("stale");
        let img = tmp.image("disco.img", 256);
        run(&load(&img), &erase(Table::Gpt)).unwrap();
        run(&load(&img), &create(MIB, 64 * MIB, "")).unwrap();
        run(&load(&img), &create(100 * MIB, 50 * MIB, "")).unwrap();
        let good = load(&img);
        let reference = dump(&img);
        let mut tried = 0;
        let mut check = |d: &Disk, op: Op| {
            assert_eq!(run(d, &op).unwrap_err(), CHANGED, "{op:?}");
            tried += 1;
        };
        // Tamaño, inicio o número distintos de los reales.
        let mut d = good.clone();
        d.partitions[0].size -= MIB;
        check(&d, Op::Delete { number: 1 });
        check(&d, Op::Resize { number: 1, new_size: 70 * MIB });
        let mut d = good.clone();
        d.partitions[1].start -= MIB;
        check(&d, Op::Delete { number: 2 });
        check(&d, create(200 * MIB, 20 * MIB, ""));
        let mut d = good.clone();
        d.partitions[1].number = 3;
        check(&d, Op::Delete { number: 3 });
        // Una partición de menos o de más en el modelo.
        let mut d = good.clone();
        d.partitions.pop();
        check(&d, create(100 * MIB, 50 * MIB, ""));
        check(&d, erase(Table::Gpt));
        let mut d = good.clone();
        d.partitions.push(Partition { number: 3, start: 200 * MIB, size: 10 * MIB, ..Default::default() });
        check(&d, Op::Delete { number: 3 });
        // Otro tipo de tabla u otro tamaño de disco.
        let mut d = good.clone();
        d.table = Table::Mbr;
        check(&d, Op::Delete { number: 1 });
        let mut d = good.clone();
        d.size += MIB;
        check(&d, Op::Delete { number: 1 });
        check(&d, erase(Table::Mbr));
        let mut d = good.clone();
        d.table = Table::None;
        d.partitions.clear();
        d.size -= MIB;
        check(&d, erase(Table::Gpt));
        assert_eq!(tried, 12);
        assert_eq!(dump(&img), reference);
        // Y con el modelo bueno, la operación sí se hace.
        run(&good, &Op::Delete { number: 1 }).unwrap();
        assert_eq!(layout(&load(&img)), vec![(2, 100, 50)]);
    }

    /// Disco sin tabla formateado entero, sobre un archivo.
    fn whole(path: &str, fs: &str) -> Disk {
        let mut d = Disk { path: path.to_string(), name: "imagen".into(), size: std::fs::metadata(path).unwrap().len(), ..Default::default() };
        d.vol.fs = fs.into();
        d
    }

    fn tool(program: &str, args: &[&str]) -> Output {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        Local.run(program, &args, None, &mut |_| {}).unwrap()
    }

    /// Campo numérico de la cabecera de un ext2/3/4 («Block size:», «Block count:»…).
    fn ext_field(path: &str, key: &str) -> u64 {
        tool("tune2fs", &["-l", path]).stdout.lines().find_map(|l| l.strip_prefix(key)).unwrap().trim().parse().unwrap()
    }

    /// Sobrescribe `len` bytes del archivo con 0xFF a partir de `offset`.
    fn damage(path: &str, offset: u64, len: u64) {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.write_all_at(&vec![0xff; len as usize], offset).unwrap();
    }

    /// Las herramientas se ejecutan con una configuración regional que entiende UTF-8.
    fn utf8_locale() -> bool {
        find_program("locale").is_some() && tool("locale", &["charmap"]).stdout.trim() == "UTF-8"
    }

    fn blkid(path: &str, tag: &str) -> String {
        tool("blkid", &["-p", "-o", "value", "-s", tag, path]).stdout.trim().to_string()
    }

    #[test]
    fn whole_disk_ext4_format_label_check_repair() {
        if !have(&["mkfs.ext4", "e2fsck", "e2label", "tune2fs", "wipefs", "blkid"]) {
            return;
        }
        let tmp = Tmp::new("ext4");
        let img = tmp.image("usb.img", 64);
        let text = run(&whole(&img, ""), &Op::Format { number: None, fs: Fs::Ext4, label: "Mis datos".into() }).unwrap();
        assert_eq!(text, "«Mis datos» se ha formateado como ext4.");
        assert_eq!(blkid(&img, "TYPE"), "ext4");
        assert_eq!(blkid(&img, "LABEL"), "Mis datos");

        let d = whole(&img, "ext4");
        assert_eq!(run(&d, &Op::Check { number: None, repair: false }).unwrap(), CHECK_OK);
        assert_eq!(run(&d, &Op::Check { number: None, repair: true }).unwrap(), CHECK_OK);
        let text = run(&d, &Op::SetLabel { number: None, label: "Fotos".into() }).unwrap();
        assert!(text.contains("«Fotos»"));
        assert_eq!(blkid(&img, "LABEL"), "Fotos");
        run(&d, &Op::SetLabel { number: None, label: String::new() }).unwrap();
        assert_eq!(blkid(&img, "LABEL"), "");
        assert!(run(&d, &Op::SetLabel { number: None, label: "Un nombre demasiado largo".into() }).is_err());

        // Se estropea el descriptor del primer grupo: la comprobación lo detecta sin tocar nada…
        let block: u64 = ext_field(&img, "Block size:");
        let descriptors = if block == 1024 { 2048 } else { block };
        damage(&img, descriptors + 16, 16);
        let before = std::fs::read(&img).unwrap();
        let mut lines = 0;
        let text = execute(&mut Local, &d, &Op::Check { number: None, repair: false }, &mut |e| {
            if matches!(e, Event::Line(_)) {
                lines += 1
            }
        })
        .unwrap();
        assert_eq!(text, CHECK_ERRORS);
        assert!(lines > 0);
        assert!(before == std::fs::read(&img).unwrap(), "comprobar no debe modificar el volumen");
        // …y la reparación lo arregla.
        assert_eq!(run(&d, &Op::Check { number: None, repair: true }).unwrap(), CHECK_FIXED);
        assert_eq!(run(&d, &Op::Check { number: None, repair: false }).unwrap(), CHECK_OK);

        // Un inodo destrozado (el de «lost+found») exige la reparación a fondo.
        if have(&["dumpe2fs"]) {
            let groups = tool("dumpe2fs", &[&img]).stdout;
            let table: u64 = groups.lines().find_map(|l| l.trim().strip_prefix("Inode table at ")).and_then(|v| v.split('-').next()).unwrap().parse().unwrap();
            let inode: u64 = ext_field(&img, "Inode size:");
            damage(&img, table * block + 10 * inode, inode);
            assert_eq!(run(&d, &Op::Check { number: None, repair: false }).unwrap(), CHECK_ERRORS);
            let mut steps = Vec::new();
            let text = execute(&mut Local, &d, &Op::Check { number: None, repair: true }, &mut |e| {
                if let Event::Step(s) = e {
                    steps.push(s.to_string())
                }
            })
            .unwrap();
            assert_eq!(text, CHECK_FIXED);
            assert!(steps.iter().any(|s| s.contains("a fondo")), "{steps:?}");
            assert_eq!(run(&d, &Op::Check { number: None, repair: false }).unwrap(), CHECK_OK);
        }

        // «Vaciar» borra el sistema de archivos.
        run(&d, &Op::Format { number: None, fs: Fs::Unformatted, label: String::new() }).unwrap();
        assert_eq!(blkid(&img, "TYPE"), "");
        // Con el tamaño cambiado no se formatea nada.
        let mut stale = whole(&img, "");
        stale.size += MIB;
        assert_eq!(run(&stale, &Op::Format { number: None, fs: Fs::Ext4, label: String::new() }).unwrap_err(), CHANGED);
        assert_eq!(blkid(&img, "TYPE"), "");
    }

    #[test]
    fn whole_disk_fat32() {
        if !have(&["mkfs.vfat", "fsck.fat", "fatlabel", "wipefs", "blkid"]) {
            return;
        }
        let tmp = Tmp::new("fat");
        let img = tmp.image("usb.img", 64);
        // Antes había un ext4: no debe quedar rastro.
        if have(&["mkfs.ext4"]) {
            run(&whole(&img, ""), &Op::Format { number: None, fs: Fs::Ext4, label: String::new() }).unwrap();
        }
        let text = run(&whole(&img, "ext4"), &Op::Format { number: None, fs: Fs::Fat32, label: "mis fotos".into() }).unwrap();
        assert!(text.contains("«MIS FOTOS»") && text.contains("FAT32"));
        assert_eq!(blkid(&img, "TYPE"), "vfat");
        assert_eq!(blkid(&img, "VERSION"), "FAT32");
        assert_eq!(blkid(&img, "LABEL"), "MIS FOTOS");
        let d = whole(&img, "vfat");
        assert_eq!(run(&d, &Op::Check { number: None, repair: false }).unwrap(), CHECK_OK);
        assert_eq!(run(&d, &Op::Check { number: None, repair: true }).unwrap(), CHECK_OK);
        run(&d, &Op::SetLabel { number: None, label: "viaje".into() }).unwrap();
        assert_eq!(blkid(&img, "LABEL"), "VIAJE");
        run(&d, &Op::SetLabel { number: None, label: String::new() }).unwrap();
        assert_eq!(blkid(&img, "LABEL"), "");
        assert!(run(&d, &Op::SetLabel { number: None, label: "a:b".into() }).is_err());
        // Demasiado pequeño para FAT32.
        let tiny = tmp.image("mini.img", 16);
        assert!(run(&whole(&tiny, ""), &Op::Format { number: None, fs: Fs::Fat32, label: String::new() }).unwrap_err().contains("al menos"));
        // Daño en la FAT: se detecta y se repara.
        damage(&img, 20000, 3);
        assert_eq!(run(&d, &Op::Check { number: None, repair: false }).unwrap(), CHECK_ERRORS);
        assert_eq!(run(&d, &Op::Check { number: None, repair: true }).unwrap(), CHECK_FIXED);
        assert_eq!(run(&d, &Op::Check { number: None, repair: false }).unwrap(), CHECK_OK);
    }

    #[test]
    fn whole_disk_exfat_ntfs_and_swap() {
        let tmp = Tmp::new("otros");
        if have(&["mkfs.exfat", "fsck.exfat", "exfatlabel", "wipefs", "blkid"]) {
            let img = tmp.image("exfat.img", 64);
            run(&whole(&img, ""), &Op::Format { number: None, fs: Fs::ExFat, label: "Mis videos".into() }).unwrap();
            assert_eq!(blkid(&img, "TYPE"), "exfat");
            assert_eq!(blkid(&img, "LABEL"), "Mis videos");
            let d = whole(&img, "exfat");
            assert_eq!(run(&d, &Op::Check { number: None, repair: false }).unwrap(), CHECK_OK);
            assert_eq!(run(&d, &Op::Check { number: None, repair: true }).unwrap(), CHECK_OK);
            run(&d, &Op::SetLabel { number: None, label: "Camara 2".into() }).unwrap();
            assert_eq!(blkid(&img, "LABEL"), "Camara 2");
            // Las herramientas de exFAT solo aceptan tildes y eñes si se ejecutan con una
            // configuración regional UTF-8; si no, el error orienta al usuario.
            let accents = run(&d, &Op::SetLabel { number: None, label: "Cámara".into() });
            if utf8_locale() {
                accents.unwrap();
                assert_eq!(blkid(&img, "LABEL"), "Cámara");
            } else {
                assert!(accents.unwrap_err().contains("sin tildes"));
                assert_eq!(blkid(&img, "LABEL"), "Camara 2");
            }
            run(&d, &Op::SetLabel { number: None, label: String::new() }).unwrap();
            assert_eq!(blkid(&img, "LABEL"), "");
        }
        if have(&["mkfs.ntfs", "ntfsfix", "ntfslabel", "wipefs", "blkid"]) {
            let img = tmp.image("ntfs.img", 64);
            run(&whole(&img, ""), &Op::Format { number: None, fs: Fs::Ntfs, label: "Windows".into() }).unwrap();
            assert_eq!(blkid(&img, "TYPE"), "ntfs");
            assert_eq!(blkid(&img, "LABEL"), "Windows");
            let d = whole(&img, "ntfs");
            assert!(run(&d, &Op::Check { number: None, repair: false }).unwrap().starts_with(CHECK_OK));
            let text = run(&d, &Op::Check { number: None, repair: true }).unwrap();
            assert!(text.contains("listo para usarse") && text.contains("chkdsk"), "{text}");
            run(&d, &Op::SetLabel { number: None, label: "Copia de seguridad".into() }).unwrap();
            assert_eq!(blkid(&img, "LABEL"), "Copia de seguridad");
        }
        if have(&["mkswap", "swaplabel", "wipefs", "blkid"]) {
            let img = tmp.image("swap.img", 64);
            run(&whole(&img, ""), &Op::Format { number: None, fs: Fs::Swap, label: "reserva".into() }).unwrap();
            assert_eq!(blkid(&img, "TYPE"), "swap");
            let d = whole(&img, "swap");
            run(&d, &Op::SetLabel { number: None, label: "otra".into() }).unwrap();
            assert_eq!(blkid(&img, "LABEL"), "otra");
            // Rehacerlo conserva etiqueta e identificador.
            let uuid = blkid(&img, "UUID");
            let mut vol = Volume { fs: "swap".into(), label: "otra".into(), uuid: uuid.clone(), ..Default::default() };
            ctx_call(&mut Local, &d, |cx| cx.remake_swap(&vol, &img)).unwrap();
            assert_eq!((blkid(&img, "LABEL"), blkid(&img, "UUID")), ("otra".to_string(), uuid));
            vol.label.clear();
            vol.uuid.clear();
            ctx_call(&mut Local, &d, |cx| cx.remake_swap(&vol, &img)).unwrap();
            assert_eq!(blkid(&img, "LABEL"), "");
        }
    }

    #[test]
    fn ext4_filesystem_shrinks_and_grows() {
        if !have(&["mkfs.ext4", "e2fsck", "resize2fs", "tune2fs"]) {
            return;
        }
        let tmp = Tmp::new("ext-resize");
        let img = tmp.image("vol.img", 200);
        assert!(tool("mkfs.ext4", &["-F", "-q", &img]).ok());
        let d = whole(&img, "ext4");
        let blocks = |img: &str| {
            let out = tool("tune2fs", &["-l", img]);
            out.stdout.lines().find_map(|l| l.strip_prefix("Block count:")).unwrap().trim().parse::<u64>().unwrap()
        };
        assert_eq!(blocks(&img), 200 * MIB / 4096);
        let min = ctx_call(&mut Local, &d, |cx| cx.ext_min_size(&img)).unwrap();
        assert!(min > MIB && min < 100 * MIB, "{min}");
        // Por debajo del mínimo real no se toca nada.
        let e = ctx_call(&mut Local, &d, |cx| cx.ext_shrink(&img, 2 * MIB, "Datos")).unwrap_err();
        assert!(e.contains("necesita al menos") && e.contains("No se ha cambiado nada"), "{e}");
        assert_eq!(blocks(&img), 200 * MIB / 4096);
        ctx_call(&mut Local, &d, |cx| cx.ext_shrink(&img, 100 * MIB, "Datos")).unwrap();
        assert_eq!(blocks(&img), 100 * MIB / 4096);
        // (Sobre un archivo, resize2fs lo recorta; una partición conservaría su tamaño.)
        std::fs::OpenOptions::new().write(true).open(&img).unwrap().set_len(200 * MIB).unwrap();
        ctx_call(&mut Local, &d, |cx| cx.ext_precheck(&img)).unwrap();
        ctx_call(&mut Local, &d, |cx| cx.ext_resize(&img, 150 * MIB)).unwrap();
        assert_eq!(blocks(&img), 150 * MIB / 4096);
        assert_eq!(run(&whole(&img, "ext4"), &Op::Check { number: None, repair: false }).unwrap(), CHECK_OK);
        // Un sistema de archivos dañado no se redimensiona.
        let block = ext_field(&img, "Block size:");
        damage(&img, (if block == 1024 { 2048 } else { block }) + 16, 16);
        let e = ctx_call(&mut Local, &d, |cx| cx.ext_shrink(&img, 120 * MIB, "Datos"));
        // La comprobación previa lo repara si es leve; si no, se abandona sin cambiar el tamaño.
        if let Err(e) = e {
            assert!(e.contains("Reparar"), "{e}");
            assert_eq!(blocks(&img), 150 * MIB / 4096);
        } else {
            assert_eq!(blocks(&img), 120 * MIB / 4096);
        }
    }

    #[test]
    fn ntfs_filesystem_shrinks_and_grows() {
        if !have(&["mkfs.ntfs", "ntfsresize"]) {
            return;
        }
        let tmp = Tmp::new("ntfs-resize");
        let img = tmp.image("vol.img", 100);
        assert!(tool("mkfs.ntfs", &["-F", "-f", "-q", &img]).ok());
        let d = whole(&img, "ntfs");
        let volume_size = |img: &str| {
            let out = tool("ntfsresize", &["--info", "-f", "-f", img]);
            out.stdout.lines().find_map(|l| l.strip_prefix("Current volume size:")).unwrap().split_whitespace().next().unwrap().parse::<u64>().unwrap()
        };
        let full = volume_size(&img);
        let min = ctx_call(&mut Local, &d, |cx| cx.ntfs_min_size(&img)).unwrap();
        assert!(min > 0 && min < 50 * MIB, "{min}");
        let e = ctx_call(&mut Local, &d, |cx| cx.ntfs_shrink(&img, MIB, "Windows")).unwrap_err();
        assert!(e.contains("necesita al menos"), "{e}");
        assert_eq!(volume_size(&img), full);
        ctx_call(&mut Local, &d, |cx| cx.ntfs_shrink(&img, 50 * MIB, "Windows")).unwrap();
        let small = volume_size(&img);
        assert!(small <= 50 * MIB && small > 49 * MIB, "{small}");
        // Sin tamaño, vuelve a ocupar todo el dispositivo.
        ctx_call(&mut Local, &d, |cx| cx.ntfs_resize(&img, None)).unwrap();
        assert_eq!(volume_size(&img), full);
    }

    // ── Dispositivos de bloques simulados: qué órdenes se lanzan y en qué orden ──

    /// Ejecutor que no ejecuta nada: anota las órdenes y responde como lo harían las
    /// herramientas, a partir de una tabla de particiones simulada.
    struct Fake {
        calls: Vec<String>,
        device: String,
        label: &'static str,
        sector: u64,
        size: u64,
        /// (número, inicio y tamaño en sectores).
        parts: Vec<(u32, u64, u64)>,
        /// Programas que fallan (por nombre, o «nombre argumento»).
        failing: Vec<&'static str>,
        /// Respuestas a medida: (comienzo de la orden, código, salida de error).
        replies: Vec<(&'static str, i32, &'static str)>,
    }

    impl Fake {
        fn of(disk: &Disk) -> Fake {
            let sector = sector_of(disk);
            Fake {
                calls: Vec::new(),
                device: disk.path.clone(),
                label: match disk.table {
                    Table::Gpt => "gpt",
                    Table::Mbr => "dos",
                    Table::None => "",
                },
                sector,
                size: disk.size,
                parts: disk.partitions.iter().map(|p| (p.number, p.start / sector, p.size / sector)).collect(),
                failing: Vec::new(),
                replies: Vec::new(),
            }
        }
        fn json(&self) -> String {
            let sep = if self.device.ends_with(|c: char| c.is_ascii_digit()) { "p" } else { "" };
            let parts: Vec<String> = self
                .parts
                .iter()
                .map(|(n, start, size)| format!(r#"{{"node": "{}{sep}{n}", "start": {start}, "size": {size}, "type": "0FC63DAF-8483-4772-8E79-3D69D8477DE4"}}"#, self.device))
                .collect();
            format!(
                r#"{{"partitiontable": {{"label": "{}", "device": "{}", "unit": "sectors", "sectorsize": {}, "partitions": [{}]}}}}"#,
                self.label,
                self.device,
                self.sector,
                parts.join(",")
            )
        }
        /// Órdenes que modifican algo (todo menos las consultas de verificación).
        fn writes(&self) -> Vec<&str> {
            self.calls.iter().map(String::as_str).filter(|c| !c.starts_with("blockdev --getsize64") && !c.starts_with("sfdisk --json")).collect()
        }
    }

    impl Runner for Fake {
        fn run(&mut self, program: &str, args: &[String], stdin: Option<&str>, on_line: &mut dyn FnMut(&str)) -> Result<Output, String> {
            // Lo que el motor envía tiene que ser algo que el auxiliar acepte.
            crate::helper::assert_sendable(program, args);
            let mut call = format!("{program} {}", args.join(" "));
            if let Some(text) = stdin {
                call.push_str(&format!(" << {}", text.trim_end().replace('\n', " | ")));
            }
            self.calls.push(call.clone());
            if let Some((_, code, text)) = self.replies.iter().find(|r| call.starts_with(r.0)) {
                on_line(text);
                return Ok(Output { code: *code, stdout: String::new(), stderr: format!("{text}\n") });
            }
            if self.failing.iter().any(|f| *f == program || call.starts_with(f)) {
                on_line("simulated failure");
                return Ok(Output { code: 1, stdout: String::new(), stderr: "simulated failure\n".into() });
            }
            let has = |flag: &str| args.iter().any(|a| a == flag);
            let stdout = match program {
                "blockdev" => format!("{}\n", self.size),
                "sfdisk" if has("--json") => {
                    if self.label.is_empty() {
                        return Ok(Output { code: 1, stdout: String::new(), stderr: format!("sfdisk: {}: does not contain a recognized partition table\n", self.device) });
                    }
                    self.json()
                }
                "sfdisk" if has("--append") => {
                    let text = stdin.unwrap_or("");
                    let number = self.parts.iter().map(|p| p.0).max().unwrap_or(0) + 1;
                    self.parts.push((number, dump_field(text, "start=").unwrap(), dump_field(text, "size=").unwrap()));
                    String::new()
                }
                "xfs_db" => "writing all SBs\nnew label = \"simulada\"\n".into(),
                "tune2fs" => "Block count:              2621440\nBlock size:               4096\n".into(),
                "resize2fs" if has("-P") => "Estimated minimum size of the filesystem: 262144\n".into(),
                "ntfsresize" if has("--info") => "You might resize at 2147483648 bytes or 2148 MB (freeing 8000 MB).\n".into(),
                _ => String::new(),
            };
            Ok(Output { code: 0, stdout, stderr: String::new() })
        }
        fn open(&mut self, path: &str, _mode: OpenMode) -> Result<File, String> {
            Err(format!("no se abre {path} en las pruebas"))
        }
    }

    const SF: &str = "sfdisk --quiet --no-reread --no-tell-kernel";

    fn simulate(disk: &Disk, op: &Op) -> (Result<String, String>, Fake) {
        let mut fake = Fake::of(disk);
        let res = execute(&mut fake, disk, op, &mut |_| {});
        // Sobre un dispositivo, sfdisk nunca avisa por su cuenta al núcleo.
        for c in fake.writes() {
            if c.starts_with("sfdisk") {
                assert!(c.starts_with(SF), "{c}");
            }
        }
        (res, fake)
    }

    const VERIFY: [&str; 2] = ["blockdev --getsize64 /dev/sdz", "sfdisk --json /dev/sdz"];
    const REREAD: [&str; 2] = ["partx -u /dev/sdz", "udevadm settle --timeout=15"];
    const SETTLE: &str = "udevadm settle --timeout=15";

    fn data_disk() -> Disk {
        let mut p1 = with_fs(part(1, MIB, 10 * G), "ntfs", &["/media/u/Datos", "/mnt/otro sitio"]);
        p1.type_code = GPT_DATA.into();
        p1.vol.label = "Datos".into();
        p1.part_label = "Datos".into();
        let p2 = with_fs(part(2, 10 * G + MIB, 10 * G), "ext4", &[]);
        disk(Table::Gpt, 100 * G, vec![p1, p2])
    }

    #[test]
    fn format_sequence_on_a_device() {
        if !Fs::Ext4.available() {
            return;
        }
        let d = data_disk();
        let (res, fake) = simulate(&d, &Op::Format { number: Some(1), fs: Fs::Ext4, label: "Fotos".into() });
        assert_eq!(res.unwrap(), "«Fotos» se ha formateado como ext4.");
        let expected = vec![
            VERIFY[0].to_string(),
            VERIFY[1].to_string(),
            "umount /mnt/otro sitio".into(),
            "umount /media/u/Datos".into(),
            "wipefs -a /dev/sdz1".into(),
            format!("{SF} --part-type /dev/sdz 1 {GPT_LINUX}"),
            format!("{SF} --part-label /dev/sdz 1 Fotos"),
            REREAD[0].into(),
            REREAD[1].into(),
            "mkfs.ext4 -F -q -L Fotos /dev/sdz1".into(),
            SETTLE.into(),
        ];
        assert_eq!(fake.calls, expected);

        // Mismo tipo y mismo nombre: no se toca la tabla. Sin etiqueta no se pasa «-L».
        let (res, fake) = simulate(&d, &Op::Format { number: Some(2), fs: Fs::Ext4, label: String::new() });
        res.unwrap();
        assert_eq!(fake.writes(), vec!["wipefs -a /dev/sdz2", "mkfs.ext4 -F -q /dev/sdz2", SETTLE]);

        // La partición EFI conserva su tipo al formatearla como FAT32, pero no con otro formato.
        if Fs::Fat32.available() {
            let mut efi = data_disk();
            efi.partitions[0].type_code = GPT_EFI.into();
            efi.partitions[0].vol.mountpoints.clear();
            efi.partitions[0].part_label = "EFI".into();
            let (res, fake) = simulate(&efi, &Op::Format { number: Some(1), fs: Fs::Fat32, label: "efi".into() });
            res.unwrap();
            assert_eq!(fake.writes(), vec!["wipefs -a /dev/sdz1", "mkfs.vfat -F 32 -n EFI /dev/sdz1", SETTLE]);
            let (res, fake) = simulate(&efi, &Op::Format { number: Some(1), fs: Fs::Ext4, label: "EFI".into() });
            res.unwrap();
            assert!(fake.calls.contains(&format!("{SF} --part-type /dev/sdz 1 {GPT_LINUX}")));
        }
        // «Vaciar» solo borra las firmas.
        let (res, fake) = simulate(&d, &Op::Format { number: Some(2), fs: Fs::Unformatted, label: String::new() });
        res.unwrap();
        assert_eq!(fake.writes(), vec!["wipefs -a /dev/sdz2", SETTLE]);
    }

    #[test]
    fn nothing_is_written_when_verification_fails() {
        let d = data_disk();
        let ops = [
            Op::Format { number: Some(2), fs: Fs::Unformatted, label: String::new() },
            Op::Delete { number: 1 },
            erase(Table::Gpt),
            create(30 * G, G, ""),
            Op::Resize { number: 2, new_size: 20 * G },
            Op::SetLabel { number: Some(2), label: "x".into() },
            Op::Check { number: Some(2), repair: true },
        ];
        for op in ops {
            // La partición 2 real es más pequeña que la del modelo.
            let mut fake = Fake::of(&d);
            fake.parts[1].2 -= 2048;
            assert_eq!(execute(&mut fake, &d, &op, &mut |_| {}).unwrap_err(), CHANGED, "{op:?}");
            assert!(fake.writes().is_empty(), "{op:?}: {:?}", fake.calls);
            // El disco real tiene otro tamaño.
            let mut fake = Fake::of(&d);
            fake.size -= 512;
            assert_eq!(execute(&mut fake, &d, &op, &mut |_| {}).unwrap_err(), CHANGED, "{op:?}");
            assert!(fake.writes().is_empty());
            // No se puede leer la tabla.
            let mut fake = Fake::of(&d);
            fake.failing = vec!["sfdisk --json"];
            assert!(execute(&mut fake, &d, &op, &mut |_| {}).unwrap_err().contains("No se ha podido leer la tabla"));
            assert!(fake.writes().is_empty());
        }
        // Una operación inválida ni siquiera consulta el disco.
        let mut fake = Fake::of(&d);
        assert!(execute(&mut fake, &d, &Op::Delete { number: 9 }, &mut |_| {}).is_err());
        assert!(fake.calls.is_empty());
    }

    #[test]
    fn create_sequence_on_a_device() {
        if !Fs::Ntfs.available() {
            return;
        }
        let mut d = disk(Table::Gpt, 100 * G, vec![part(1, MIB, 10 * G), part(2, 10 * G + MIB, 10 * G)]);
        d.path = "/dev/nvme9n1".into();
        let op = Op::Create { start: 30 * G, size: 20 * G, fs: Fs::Ntfs, label: "Juegos".into() };
        let (res, fake) = simulate(&d, &op);
        assert_eq!(res.unwrap(), "Se ha creado una partición NTFS de 20,0 GB.");
        let expected = vec![
            "blockdev --getsize64 /dev/nvme9n1".to_string(),
            "sfdisk --json /dev/nvme9n1".into(),
            format!("{SF} --wipe-partitions always --append /dev/nvme9n1 << start={}, size={}, type={GPT_DATA}", 30 * G / 512, 20 * G / 512),
            "sfdisk --json /dev/nvme9n1".into(),
            format!("{SF} --part-label /dev/nvme9n1 3 Juegos"),
            "partx -u /dev/nvme9n1".into(),
            SETTLE.into(),
            "mkfs.ntfs -f -q -L Juegos /dev/nvme9n1p3".into(),
            SETTLE.into(),
        ];
        assert_eq!(fake.calls, expected);

        // Si el formato falla, se dice que la partición ya existe.
        let mut fake = Fake::of(&d);
        fake.failing = vec!["mkfs.ntfs"];
        let e = execute(&mut fake, &d, &op, &mut |_| {}).unwrap_err();
        assert!(e.starts_with("La partición se ha creado, pero no se ha podido formatear.") && e.contains("simulated failure"), "{e}");
        // Si falla la creación, no se formatea nada.
        let mut fake = Fake::of(&d);
        fake.failing = vec!["sfdisk --quiet"];
        let e = execute(&mut fake, &d, &op, &mut |_| {}).unwrap_err();
        assert!(e.starts_with("No se ha podido crear la partición"), "{e}");
        assert!(!fake.calls.iter().any(|c| c.starts_with("mkfs") || c.starts_with("partx")));

        // Discos con sectores de 4096 bytes: las posiciones van en esos sectores.
        let mut four_k = disk(Table::Gpt, 100 * G, vec![]);
        four_k.sector = 4096;
        let (res, fake) = simulate(&four_k, &create(MIB, G, ""));
        res.unwrap();
        assert!(fake.calls.iter().any(|c| c.ends_with(&format!("<< start=256, size=262144, type={GPT_LINUX}"))), "{:?}", fake.calls);
        // MBR: el tipo va en hexadecimal sin prefijo.
        let mbr = disk(Table::Mbr, 100 * G, vec![]);
        let (res, fake) = simulate(&mbr, &create(MIB, G, "ignorada"));
        res.unwrap();
        assert!(fake.calls.iter().any(|c| c.ends_with("<< start=2048, size=2097152, type=83")), "{:?}", fake.calls);
        assert!(!fake.calls.iter().any(|c| c.contains("--part-label")));
    }

    #[test]
    fn erase_sequence_on_a_device() {
        if !Fs::ExFat.available() {
            return;
        }
        let d = data_disk();
        let (res, fake) = simulate(&d, &Op::EraseDisk { table: Table::Gpt, fs: Fs::ExFat, label: "Viajes".into() });
        assert_eq!(res.unwrap(), "«Disco de prueba» se ha borrado y formateado como exFAT.");
        let sectors = (100 * G - 2 * MIB) / 512;
        let expected = vec![
            "umount /mnt/otro sitio".to_string(),
            "umount /media/u/Datos".into(),
            "wipefs -a /dev/sdz1".into(),
            "wipefs -a /dev/sdz2".into(),
            "wipefs -a /dev/sdz".into(),
            format!("{SF} /dev/sdz << label: gpt | start=2048, size={sectors}, type={GPT_DATA}"),
            format!("{SF} --part-label /dev/sdz 1 Viajes"),
            REREAD[0].into(),
            REREAD[1].into(),
            "mkfs.exfat -q -L Viajes /dev/sdz1".into(),
            SETTLE.into(),
        ];
        assert_eq!(fake.writes(), expected);

        // MBR ocupa hasta el final; sin tabla, el formato va sobre el disco entero.
        let (res, fake) = simulate(&d, &Op::EraseDisk { table: Table::Mbr, fs: Fs::ExFat, label: String::new() });
        res.unwrap();
        assert!(fake.calls.contains(&format!("{SF} /dev/sdz << label: dos | start=2048, size={}, type=07", (100 * G - MIB) / 512)), "{:?}", fake.calls);
        let (res, fake) = simulate(&d, &Op::EraseDisk { table: Table::None, fs: Fs::ExFat, label: "USB".into() });
        res.unwrap();
        let tail: Vec<&str> = fake.writes().into_iter().skip(4).collect();
        assert_eq!(tail, vec!["partx -d /dev/sdz", "wipefs -a /dev/sdz", SETTLE, "mkfs.exfat -q -L USB /dev/sdz", SETTLE]);

        // Si no se puede desmontar, no se borra nada.
        let mut fake = Fake::of(&d);
        fake.failing = vec!["umount"];
        let e = execute(&mut fake, &d, &erase(Table::Gpt), &mut |_| {}).unwrap_err();
        assert!(e.contains("No se ha podido desmontar «Datos»") && e.contains("Cierra los programas"), "{e}");
        assert_eq!(fake.writes(), vec!["umount /mnt/otro sitio"]);
        // Si el sistema no relee la tabla, se avisa en el resumen.
        let mut fake = Fake::of(&d);
        fake.failing = vec!["partx", "partprobe"];
        let text = execute(&mut fake, &d, &erase(Table::Gpt), &mut |_| {}).unwrap();
        assert!(text.contains("vuelve a conectar el disco"), "{text}");
        assert!(fake.calls.contains(&"partprobe /dev/sdz".to_string()));
    }

    #[test]
    fn delete_sequence_on_a_device() {
        let d = data_disk();
        let (res, fake) = simulate(&d, &Op::Delete { number: 1 });
        assert_eq!(res.unwrap(), "Se ha eliminado «Datos»; su espacio ha quedado libre.");
        let expected = vec!["umount /mnt/otro sitio".to_string(), "umount /media/u/Datos".into(), "wipefs -a /dev/sdz1".into(), format!("{SF} --delete /dev/sdz 1"), REREAD[0].into(), REREAD[1].into()];
        assert_eq!(fake.writes(), expected);
        // Que wipefs falle no impide eliminar; que falle sfdisk, sí es un error.
        let mut fake = Fake::of(&d);
        fake.failing = vec!["wipefs"];
        execute(&mut fake, &d, &Op::Delete { number: 2 }, &mut |_| {}).unwrap();
        let mut fake = Fake::of(&d);
        fake.failing = vec!["sfdisk --quiet"];
        assert!(execute(&mut fake, &d, &Op::Delete { number: 2 }, &mut |_| {}).unwrap_err().starts_with("No se ha podido eliminar la partición:\nsimulated failure"));
    }

    #[test]
    fn resize_sequences_on_a_device() {
        let d = data_disk();
        let p2 = format!("start={}, size=", (10 * G + MIB) / 512);
        // Reducir ext4 desmontado: comprobar, encoger el sistema de archivos y luego la partición.
        let (res, fake) = simulate(&d, &Op::Resize { number: 2, new_size: 5 * G });
        assert_eq!(res.unwrap(), "«Volumen de 10,0 GB» se ha reducido a 5,00 GB.");
        let expected = vec![
            "e2fsck -f -p /dev/sdz2".to_string(),
            "tune2fs -l /dev/sdz2".into(),
            "resize2fs -P /dev/sdz2".into(),
            format!("resize2fs /dev/sdz2 {}K", 5 * G / 1024),
            format!("{SF} -N 2 /dev/sdz << {p2}{}", 5 * G / 512),
            REREAD[0].into(),
            REREAD[1].into(),
        ];
        assert_eq!(fake.writes(), expected);
        // Con un tamaño sin alinear, el sistema de archivos baja y la partición sube al MiB.
        let (res, fake) = simulate(&d, &Op::Resize { number: 2, new_size: 5 * G + 4096 });
        res.unwrap();
        let w = fake.writes();
        assert_eq!(w[3], format!("resize2fs /dev/sdz2 {}K", 5 * G / 1024));
        assert_eq!(w[4], format!("{SF} -N 2 /dev/sdz << {p2}{}", (5 * G + MIB) / 512));
        assert_eq!(w[7], format!("resize2fs /dev/sdz2 {}K", (5 * G + MIB) / 1024));
        // Por debajo del mínimo real (1 GiB en la simulación) no se toca la partición.
        let (res, fake) = simulate(&d, &Op::Resize { number: 2, new_size: 512 * MIB });
        assert!(res.unwrap_err().contains("necesita al menos 1,00 GB"));
        assert!(!fake.calls.iter().any(|c| c.contains("-N") || c.starts_with("resize2fs /dev/sdz2 ")));
        // Si el sistema de archivos tiene errores, tampoco.
        let mut fake = Fake::of(&d);
        fake.failing = vec![];
        let mut broken = Fake::of(&d);
        broken.failing = vec!["resize2fs /dev/sdz2 "];
        assert!(execute(&mut broken, &d, &Op::Resize { number: 2, new_size: 5 * G }, &mut |_| {}).is_err());
        assert!(!broken.calls.iter().any(|c| c.contains("-N")));
        drop(fake);

        // Ampliar ext4 desmontado: primero la partición, después el sistema de archivos.
        let (res, fake) = simulate(&d, &Op::Resize { number: 2, new_size: 30 * G });
        assert!(res.unwrap().contains("ampliado a 30,0 GB"));
        let expected = vec![
            "e2fsck -f -p /dev/sdz2".to_string(),
            format!("{SF} -N 2 /dev/sdz << {p2}{}", 30 * G / 512),
            REREAD[0].into(),
            REREAD[1].into(),
            format!("resize2fs /dev/sdz2 {}K", 30 * G / 1024),
        ];
        assert_eq!(fake.writes(), expected);

        // La raíz montada crece en línea: ni se desmonta ni se comprueba.
        let mut root = data_disk();
        root.partitions[1].vol.mountpoints = vec!["/".into()];
        let (res, fake) = simulate(&root, &Op::Resize { number: 2, new_size: 30 * G });
        res.unwrap();
        assert_eq!(fake.writes().len(), 4);
        assert!(!fake.calls.iter().any(|c| c.starts_with("umount") || c.starts_with("e2fsck")));
        // Si el sistema de archivos no crece, se explica en qué estado queda.
        let mut fake = Fake::of(&root);
        fake.failing = vec!["resize2fs"];
        let e = execute(&mut fake, &root, &Op::Resize { number: 2, new_size: 30 * G }, &mut |_| {}).unwrap_err();
        assert!(e.starts_with("La partición se ha ampliado, pero su sistema de archivos sigue con el tamaño anterior"), "{e}");

        // NTFS: se desmonta, se simula y se reduce; después la partición.
        let mut win = data_disk();
        win.partitions[0].vol.used = Some(2 * G);
        win.partitions.remove(1);
        let (res, fake) = simulate(&win, &Op::Resize { number: 1, new_size: 4 * G });
        assert!(res.unwrap().ends_with("El volumen ha quedado desmontado."));
        let size = (4 * G).to_string();
        let expected = vec![
            "umount /mnt/otro sitio".to_string(),
            "umount /media/u/Datos".into(),
            "ntfsresize --info -f -f /dev/sdz1".into(),
            format!("ntfsresize -f -f --no-action -s {size} /dev/sdz1"),
            format!("ntfsresize -f -f -s {size} /dev/sdz1"),
            format!("{SF} -N 1 /dev/sdz << start=2048, size={}", 4 * G / 512),
            REREAD[0].into(),
            REREAD[1].into(),
        ];
        assert_eq!(fake.writes(), expected);
        let (res, fake) = simulate(&win, &Op::Resize { number: 1, new_size: 50 * G });
        res.unwrap();
        assert_eq!(fake.writes().last().copied(), Some("ntfsresize -f -f /dev/sdz1"));

        // Btrfs y XFS crecen a través de su punto de montaje; el intercambio se rehace.
        let mut b = data_disk();
        b.partitions[1] = with_fs(part(2, 10 * G + MIB, 10 * G), "btrfs", &["/media/b"]);
        let (res, fake) = simulate(&b, &Op::Resize { number: 2, new_size: 30 * G });
        res.unwrap();
        assert_eq!(fake.writes().last().copied(), Some("btrfs filesystem resize max /media/b"));
        b.partitions[1].vol.fs = "xfs".into();
        let (res, fake) = simulate(&b, &Op::Resize { number: 2, new_size: 30 * G });
        res.unwrap();
        assert_eq!(fake.writes().last().copied(), Some("xfs_growfs /media/b"));
        let mut s = data_disk();
        s.partitions[1] = with_fs(part(2, 10 * G + MIB, 10 * G), "swap", &[]);
        s.partitions[1].vol.label = "swap".into();
        s.partitions[1].vol.uuid = "1111-2222".into();
        let (res, fake) = simulate(&s, &Op::Resize { number: 2, new_size: 2 * G });
        res.unwrap();
        assert_eq!(fake.writes().last().copied(), Some("mkswap -L swap -U 1111-2222 /dev/sdz2"));
    }

    #[test]
    fn label_check_and_table_sequences_on_a_device() {
        let d = data_disk();
        // NTFS montado: se desmonta, se cambia la etiqueta y el nombre GPT.
        let (res, fake) = simulate(&d, &Op::SetLabel { number: Some(1), label: "Trabajo".into() });
        assert_eq!(res.unwrap(), "«Datos» ahora se llama «Trabajo». El volumen ha quedado desmontado.");
        let expected = vec![
            "umount /mnt/otro sitio".to_string(),
            "umount /media/u/Datos".into(),
            "ntfslabel -f /dev/sdz1 Trabajo".into(),
            format!("{SF} --part-label /dev/sdz 1 Trabajo"),
            REREAD[0].into(),
            REREAD[1].into(),
            SETTLE.into(),
        ];
        assert_eq!(fake.writes(), expected);
        // ext4 no necesita desmontarse; quitar el nombre es una etiqueta vacía.
        let (res, fake) = simulate(&d, &Op::SetLabel { number: Some(2), label: String::new() });
        assert_eq!(res.unwrap(), "Se ha quitado el nombre de «Volumen de 10,0 GB».");
        assert_eq!(fake.writes(), vec!["e2label /dev/sdz2 ", SETTLE]);
        // Cada sistema de archivos con su herramienta.
        let label_cmd = |fs: &str, mounts: &[&str], label: &str| {
            let mut x = data_disk();
            x.table = Table::Mbr;
            x.partitions[1] = with_fs(part(2, 10 * G + MIB, 10 * G), fs, mounts);
            let (res, fake) = simulate(&x, &Op::SetLabel { number: Some(2), label: label.into() });
            res.unwrap();
            fake.writes().iter().find(|c| !c.starts_with("umount") && !c.starts_with("udevadm")).unwrap().to_string()
        };
        assert_eq!(label_cmd("vfat", &["/media/usb"], "fotos"), "fatlabel /dev/sdz2 FOTOS");
        assert_eq!(label_cmd("vfat", &[], ""), "fatlabel /dev/sdz2 -r");
        assert_eq!(label_cmd("exfat", &[], "Mi cámara"), "exfatlabel /dev/sdz2 Mi cámara");
        assert_eq!(label_cmd("swap", &[], "reserva"), "swaplabel -L reserva /dev/sdz2");
        assert_eq!(label_cmd("btrfs", &["/media/b"], "datos"), "btrfs filesystem label /media/b datos");
        assert_eq!(label_cmd("btrfs", &[], "datos"), "btrfs filesystem label /dev/sdz2 datos");
        assert_eq!(label_cmd("xfs", &[], "datos"), "xfs_db -x -c label datos /dev/sdz2");
        assert_eq!(label_cmd("xfs", &[], ""), "xfs_db -x -c label -- /dev/sdz2");
        // Partición sin formato en GPT: solo el nombre de la partición.
        let mut raw = data_disk();
        raw.partitions[1].vol.fs.clear();
        let (res, fake) = simulate(&raw, &Op::SetLabel { number: Some(2), label: "Reserva".into() });
        res.unwrap();
        assert_eq!(fake.writes()[0], format!("{SF} --part-label /dev/sdz 2 Reserva"));

        // Comprobar: se desmonta lo que no es del sistema; la raíz se revisa en uso.
        let (res, fake) = simulate(&d, &Op::Check { number: Some(1), repair: false });
        assert!(res.unwrap().contains("chkdsk"));
        assert_eq!(fake.writes(), vec!["umount /mnt/otro sitio", "umount /media/u/Datos", "ntfsfix -n /dev/sdz1"]);
        let (res, fake) = simulate(&d, &Op::Check { number: Some(2), repair: true });
        assert_eq!(res.unwrap(), CHECK_OK);
        assert_eq!(fake.writes(), vec!["e2fsck -f -p /dev/sdz2"]);
        let mut root = data_disk();
        root.partitions[1].vol.mountpoints = vec!["/".into()];
        let (res, fake) = simulate(&root, &Op::Check { number: Some(2), repair: false });
        assert!(res.unwrap().contains("orientativo"));
        assert_eq!(fake.writes(), vec!["e2fsck -f -n /dev/sdz2"]);
        let mut b = data_disk();
        b.partitions[1] = with_fs(part(2, 10 * G + MIB, 10 * G), "btrfs", &["/"]);
        let (_, fake) = simulate(&b, &Op::Check { number: Some(2), repair: false });
        assert_eq!(fake.writes(), vec!["btrfs check --readonly --force /dev/sdz2"]);
        b.partitions[1] = with_fs(part(2, 10 * G + MIB, 10 * G), "xfs", &[]);
        let (_, fake) = simulate(&b, &Op::Check { number: Some(2), repair: false });
        assert_eq!(fake.writes(), vec!["xfs_repair -n /dev/sdz2"]);
        // Reparar XFS: primero se mira sin tocar; si está bien, no se repara nada.
        let (res, fake) = simulate(&b, &Op::Check { number: Some(2), repair: true });
        assert_eq!(res.unwrap(), CHECK_OK);
        assert_eq!(fake.writes(), vec!["xfs_repair -n /dev/sdz2"]);
        // Un fallo del programa de comprobación sin reparar cuenta como errores encontrados.
        let mut fake = Fake::of(&d);
        fake.failing = vec!["ntfsfix"];
        assert!(execute(&mut fake, &d, &Op::Check { number: Some(1), repair: false }, &mut |_| {}).unwrap().starts_with(CHECK_ERRORS));

        // Marca de arranque en MBR.
        let mut m = data_disk();
        m.table = Table::Mbr;
        m.partitions[1].bootable = true;
        let (res, fake) = simulate(&m, &Op::SetBootable { number: 1, on: true });
        res.unwrap();
        assert_eq!(fake.writes()[0], format!("{SF} --activate /dev/sdz 1"));
        let (res, fake) = simulate(&m, &Op::SetBootable { number: 2, on: false });
        res.unwrap();
        assert_eq!(fake.writes()[0], format!("{SF} --activate /dev/sdz -"));

        // Restaurar la tabla: se desmonta todo y no se borra ninguna firma.
        let tmp = Tmp::new("fake-restore");
        let copy = tmp.file("tabla.txt");
        let text = "label: gpt\nunit: sectors\nsector-size: 512\n\n/dev/sdz1 : start=2048, size=4096, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4\n";
        std::fs::write(&copy, text).unwrap();
        let (res, fake) = simulate(&d, &Op::RestoreTable { file: copy });
        assert_eq!(res.unwrap(), "Se ha restaurado la tabla GPT con 1 partición.");
        let w = fake.writes();
        assert_eq!(&w[..2], &["umount /mnt/otro sitio", "umount /media/u/Datos"]);
        assert!(w[2].starts_with(&format!("{SF} /dev/sdz << label: gpt")));
        assert!(!fake.calls.iter().any(|c| c.starts_with("wipefs")));
    }

    // ── Particiones lógicas y su cabecera (EBR) ──

    fn logical(number: u32, start: u64, size: u64) -> Partition {
        Partition { kind: PartKind::Logical, type_code: "0x83".into(), ..part(number, start, size) }
    }

    /// Disco MBR: primaria, extendida de 22 a 272 MiB y lógicas en 23..43 y 83..103 MiB.
    fn logical_disk() -> Disk {
        let ext = Partition { kind: PartKind::Extended, type_code: "0x05".into(), ..part(2, 22 * MIB, 250 * MIB) };
        let mut first = part(1, MIB, 10 * MIB);
        first.type_code = "0x83".into();
        disk(Table::Mbr, 300 * MIB, vec![first, ext, logical(5, 23 * MIB, 20 * MIB), logical(6, 83 * MIB, 20 * MIB)])
    }

    #[test]
    fn logical_holes_leave_room_for_the_next_header() {
        let d = logical_disk();
        // El modelo ofrece el hueco entero hasta la lógica siguiente…
        assert!(free_segments(&d).contains(&(44 * MIB, 39 * MIB, true)));
        // …pero el último MiB es de la cabecera de la 6.
        let usable: Vec<_> = usable_segments(&d).into_iter().filter_map(|s| if let Segment::Free { start, size, logical } = s { Some((start / MIB, size / MIB, logical)) } else { None }).collect();
        assert_eq!(usable, vec![(11, 11, false), (44, 38, true), (104, 168, true), (272, 28, false)]);
        assert_eq!(usable_segments(&d).iter().filter(|s| matches!(s, Segment::Part(_))).count(), 3);
        assert_eq!(resize_limits(&d, 2).unwrap().1, 59 * MIB);
        assert!(err(&d, &Op::Resize { number: 5, new_size: 60 * MIB }).contains("59,0 MB"));
        assert!(validate(&d, &Op::Resize { number: 5, new_size: 59 * MIB }).is_ok());
        // La última lógica sí llega hasta el final de la extendida.
        assert_eq!(resize_limits(&d, 3).unwrap().1, 189 * MIB);
        // Crear en el hueco entero se rechaza diciendo cuánto cabe; con 1 MiB menos, vale.
        let e = err(&d, &create(44 * MIB, 39 * MIB, ""));
        assert!(e.contains("1 MiB libre delante") && e.contains("38,0 MB"), "{e}");
        assert!(validate(&d, &create(44 * MIB, 38 * MIB, "")).is_ok());
        assert!(err(&d, &create(82 * MIB, MIB, "")).contains("no queda sitio"));
        // Lo mismo delante de la primera lógica.
        let mut g = logical_disk();
        g.partitions.remove(2);
        assert!(free_segments(&g).contains(&(23 * MIB, 60 * MIB, true)));
        assert!(err(&g, &create(23 * MIB, 60 * MIB, "")).contains("59,0 MB"));
        assert!(validate(&g, &create(23 * MIB, 59 * MIB, "")).is_ok());
        // Una lógica pegada a la siguiente no puede crecer nada.
        let mut tight = logical_disk();
        tight.partitions[2].size = 59 * MIB;
        assert!(resize_limits(&tight, 2).unwrap().1 == 59 * MIB);
        assert!(err(&tight, &Op::Resize { number: 5, new_size: 60 * MIB }).contains("no hay espacio libre"));
        // Fuera de la extendida nada cambia.
        let gpt = disk(Table::Gpt, 100 * G, vec![part(1, MIB, 10 * G), part(2, 20 * G, 10 * G)]);
        assert_eq!(usable_segments(&gpt), gpt.segments());
        assert_eq!(resize_limits(&gpt, 0).unwrap().1, 20 * G - MIB);
    }

    /// Cadena de cabeceras de las lógicas leída del disco: (sector de la cabecera,
    /// primer sector de la partición, sectores).
    fn ebr_chain(path: &str) -> Vec<(u64, u64, u64)> {
        use std::os::unix::fs::FileExt;
        let f = File::open(path).unwrap();
        let entry = |sec: &[u8; 512], i: usize| {
            let e = &sec[446 + 16 * i..462 + 16 * i];
            (e[4], u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64, u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as u64)
        };
        let mut sec = [0u8; 512];
        f.read_exact_at(&mut sec, 0).unwrap();
        let ext = (0..4).map(|i| entry(&sec, i)).find(|e| matches!(e.0, 0x05 | 0x0f | 0x85)).unwrap().1;
        let mut out = Vec::new();
        let mut ebr = ext;
        loop {
            f.read_exact_at(&mut sec, ebr * 512).unwrap();
            let (kind, start, size) = entry(&sec, 0);
            if kind != 0 {
                out.push((ebr, ebr + start, size));
            }
            let (next_kind, next, _) = entry(&sec, 1);
            if next_kind == 0 || next == 0 || out.len() > 60 {
                break;
            }
            ebr = ext + next;
        }
        out
    }

    /// Ninguna lógica ocupa el sector de cabecera de otra.
    fn assert_headers_intact(path: &str) {
        let chain = ebr_chain(path);
        for (i, (_, start, size)) in chain.iter().enumerate() {
            for (j, (header, _, _)) in chain.iter().enumerate() {
                assert!(i == j || *header < *start || *header >= start + size, "la lógica {start}..{} pisa la cabecera del sector {header}", start + size);
            }
        }
    }

    #[test]
    fn logicals_never_overwrite_the_next_header() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("ebr");
        let img = tmp.image("disco.img", 300);
        run(&load(&img), &erase(Table::Mbr)).unwrap();
        run(&load(&img), &create(MIB, 10 * MIB, "")).unwrap();
        sfdisk_append(&img, &format!("start={}, size={}, type=5\n", 22 * 2048, 250 * 2048));
        run(&load(&img), &create(23 * MIB, 20 * MIB, "")).unwrap();
        run(&load(&img), &create(83 * MIB, 20 * MIB, "")).unwrap();
        let d = load(&img);
        let logicals = |d: &Disk| d.partitions.iter().filter(|p| p.kind == PartKind::Logical).map(|p| (p.number, p.start / MIB, p.size / MIB)).collect::<Vec<_>>();
        assert_eq!(logicals(&d), vec![(5, 23, 20), (6, 83, 20)]);
        assert_eq!(ebr_chain(&img).len(), 2);

        // Ampliar la primera hasta el máximo ofrecido.
        let i5 = d.partitions.iter().position(|p| p.number == 5).unwrap();
        let (_, max) = resize_limits(&d, i5).unwrap();
        assert_eq!(max, 59 * MIB);
        assert!(run(&d, &Op::Resize { number: 5, new_size: 60 * MIB }).is_err());
        run(&d, &Op::Resize { number: 5, new_size: max }).unwrap();
        assert_headers_intact(&img);
        // Llenar de datos su último MiB no se lleva por delante a la siguiente.
        let d = load(&img);
        let p5 = d.partitions.iter().find(|p| p.number == 5).unwrap();
        assert_eq!(p5.size, 59 * MIB);
        damage(&img, p5.end() - MIB, MIB);
        assert_eq!(logicals(&load(&img)), vec![(5, 23, 59), (6, 83, 20)]);

        // Volver a dejar el hueco y crear en él todo lo que se ofrece.
        run(&d, &Op::Resize { number: 5, new_size: 20 * MIB }).unwrap();
        let d = load(&img);
        let hole = usable_segments(&d).into_iter().find_map(|s| match s {
            Segment::Free { start, size, logical: true } if start < 83 * MIB => Some((start, size)),
            _ => None,
        });
        assert_eq!(hole, Some((44 * MIB, 38 * MIB)));
        assert!(run(&d, &create(44 * MIB, 39 * MIB, "")).unwrap_err().contains("1 MiB libre delante"));
        assert_eq!(load(&img).partitions.len(), d.partitions.len());
        run(&d, &create(44 * MIB, 38 * MIB, "")).unwrap();
        assert_headers_intact(&img);
        let d = load(&img);
        assert_eq!(d.partitions.iter().filter(|p| p.kind == PartKind::Logical).map(|p| (p.start / MIB, p.size / MIB)).collect::<Vec<_>>(), vec![(23, 20), (44, 38), (83, 20)]);
        let p = d.partitions.iter().find(|p| p.start == 44 * MIB).unwrap();
        damage(&img, p.end() - MIB, MIB);
        assert_eq!(load(&img).partitions.iter().filter(|p| p.kind == PartKind::Logical).count(), 3);
        assert_eq!(ebr_chain(&img).len(), 3);
    }

    #[test]
    fn deleting_a_logical_respects_the_ones_behind() {
        let mut d = logical_disk();
        d.partitions[2].vol.fs = "ext4".into();
        d.partitions[3] = Partition { kind: PartKind::Logical, ..with_fs(part(6, 83 * MIB, 20 * MIB), "ext4", &["/media/u/Fotos"]) };
        // La 6 cambiaría de número estando montada.
        let e = err(&d, &Op::Delete { number: 5 });
        assert!(e.contains("cambian de número") && e.contains("«Fotos»") && e.contains("Desmóntala"), "{e}");
        assert!(Op::Delete { number: 5 }.warning(&d).contains("cambiarán de número"));
        // Eliminar la última no renumera nada, y las primarias no dependen de las lógicas.
        d.partitions[3].vol.mountpoints.clear();
        d.partitions[2].vol.mountpoints = vec!["/media/u/Otra".into()];
        assert!(validate(&d, &Op::Delete { number: 6 }).is_ok());
        assert!(!Op::Delete { number: 6 }.warning(&d).contains("número"));
        assert!(validate(&d, &Op::Delete { number: 1 }).is_ok());
        assert!(!Op::Delete { number: 1 }.warning(&d).contains("número"));
        // Desmontada la de detrás, se puede.
        d.partitions[2].vol.mountpoints.clear();
        assert!(validate(&d, &Op::Delete { number: 5 }).is_ok());
        // Del sistema o con un cifrado abierto, tampoco.
        d.partitions[3].vol.mountpoints = vec!["/home".into()];
        let e = err(&d, &Op::Delete { number: 5 });
        assert!(e.contains("cambian de número") && e.contains("/home") && e.contains("otro disco"), "{e}");
        d.partitions[3].vol.mountpoints.clear();
        d.partitions[3].vol.holders = vec![Holder { name: "datos_cifrados".into(), kind: "crypt".into(), ..Default::default() }];
        let e = err(&d, &Op::Delete { number: 5 });
        assert!(e.contains("cambian de número") && e.contains("datos_cifrados"), "{e}");
        // Y no se ejecuta nada.
        let (res, fake) = simulate(&d, &Op::Delete { number: 5 });
        assert!(res.is_err() && fake.calls.is_empty());
    }

    // ── Otras correcciones ──

    #[test]
    fn exfat_takes_its_longest_label() {
        if !have(&["mkfs.exfat", "exfatlabel", "wipefs", "blkid"]) {
            return;
        }
        let tmp = Tmp::new("exfat-largo");
        let img = tmp.image("exfat.img", 64);
        let longest = "A".repeat(Fs::ExFat.max_label());
        run(&whole(&img, ""), &Op::Format { number: None, fs: Fs::ExFat, label: longest.clone() }).unwrap();
        assert_eq!((blkid(&img, "TYPE"), blkid(&img, "LABEL")), ("exfat".to_string(), longest.clone()));
        let d = whole(&img, "exfat");
        let other = "B".repeat(Fs::ExFat.max_label());
        run(&d, &Op::SetLabel { number: None, label: other.clone() }).unwrap();
        assert_eq!(blkid(&img, "LABEL"), other);
        // Un carácter más, o uno que exFAT no admite, se rechaza antes de tocar nada.
        for bad in [format!("{other}B"), "a?b".to_string(), "x y*z".to_string(), "a\"b".to_string()] {
            assert!(run(&d, &Op::SetLabel { number: None, label: bad.clone() }).is_err());
            assert!(run(&d, &Op::Format { number: None, fs: Fs::ExFat, label: bad }).is_err());
        }
        assert_eq!((blkid(&img, "TYPE"), blkid(&img, "LABEL")), ("exfat".to_string(), other));
    }

    #[test]
    fn new_table_on_a_blank_disk_is_noticed() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("tabla-nueva");
        let img = tmp.image("disco.img", 100);
        let stale = load(&img);
        assert_eq!(stale.table, Table::None);
        // Entretanto el disco recibe una tabla con una partición.
        run(&stale, &erase(Table::Gpt)).unwrap();
        run(&load(&img), &create(MIB, 50 * MIB, "x")).unwrap();
        for op in [Op::Format { number: None, fs: Fs::Unformatted, label: String::new() }, erase(Table::None), erase(Table::Mbr)] {
            assert_eq!(run(&stale, &op).unwrap_err(), CHANGED);
        }
        let d = load(&img);
        assert_eq!((d.table, layout(&d)), (Table::Gpt, vec![(1, 1, 50)]));
        // Una tabla vacía no tiene nada que proteger.
        run(&d, &Op::Delete { number: 1 }).unwrap();
        run(&stale, &Op::Format { number: None, fs: Fs::Unformatted, label: String::new() }).unwrap();
        assert_eq!(load(&img).table, Table::None);

        // Lo mismo con el ejecutor simulado: no se llega a escribir nada.
        let blank = disk(Table::None, 10 * G, vec![]);
        let mut fake = Fake::of(&blank);
        fake.label = "gpt";
        fake.parts = vec![(1, 2048, 4096)];
        assert_eq!(execute(&mut fake, &blank, &Op::Format { number: None, fs: Fs::Unformatted, label: String::new() }, &mut |_| {}).unwrap_err(), CHANGED);
        assert!(fake.writes().is_empty());
        let (res, fake) = simulate(&blank, &Op::Format { number: None, fs: Fs::Unformatted, label: String::new() });
        res.unwrap();
        assert_eq!(fake.calls, vec![VERIFY[0], VERIFY[1], "wipefs -a /dev/sdz", SETTLE]);
    }

    #[test]
    fn shrinking_never_ends_up_growing() {
        // Partición de 99,5 MiB con sitio detrás: pedir 99 MiB y un sector no la amplía.
        let d = disk(Table::Gpt, 10 * G, vec![part(1, MIB, 99 * MIB + MIB / 2)]);
        let op = Op::Resize { number: 1, new_size: 99 * MIB + 512 };
        assert!(err(&d, &op).contains("ya tiene ese tamaño"));
        let (res, fake) = simulate(&d, &op);
        assert!(res.is_err() && fake.calls.is_empty());
        // Una reducción de verdad se anuncia y se hace como reducción.
        let op = Op::Resize { number: 1, new_size: 98 * MIB + 512 };
        assert_eq!(op.title(&d), "Reducir «Volumen de 99,5 MB» a 99,0 MB");
        assert!(op.warning(&d).contains("antes de reducir"));
        let (res, fake) = simulate(&d, &op);
        assert_eq!(res.unwrap(), "«Volumen de 99,5 MB» se ha reducido a 99,0 MB.");
        assert_eq!(fake.writes()[0], format!("{SF} -N 1 /dev/sdz << start=2048, size={}", 99 * MIB / 512));
        // Y una ampliación, como ampliación con el tamaño ya redondeado.
        let op = Op::Resize { number: 1, new_size: 99 * MIB + MIB / 2 + 512 };
        assert_eq!(op.title(&d), "Ampliar «Volumen de 99,5 MB» a 100 MB");
        assert!(!op.warning(&d).contains("reducir"));
        let (res, _) = simulate(&d, &op);
        assert_eq!(res.unwrap(), "«Volumen de 99,5 MB» se ha ampliado a 100 MB.");
    }

    #[test]
    fn growing_btrfs_and_xfs_only_uses_permitted_commands() {
        for (fs, probe, grow) in [("btrfs", "btrfs filesystem label /media/b", "btrfs filesystem resize max /media/b"), ("xfs", "xfs_growfs -n /media/b", "xfs_growfs /media/b")] {
            let mut d = data_disk();
            d.partitions[1] = with_fs(part(2, 10 * G + MIB, 10 * G), fs, &["/media/b"]);
            let (res, fake) = simulate(&d, &Op::Resize { number: 2, new_size: 30 * G });
            res.unwrap();
            let w = fake.writes();
            // La consulta previa va antes de tocar la tabla, y nunca es «--version».
            assert_eq!(w[0], probe);
            assert!(w[1].starts_with(&format!("{SF} -N 2")));
            assert_eq!(w.last().copied(), Some(grow));
            assert!(!fake.calls.iter().any(|c| c.contains("--version") || c.ends_with(" -V")));
            // Las únicas funciones de btrfs que se usan son las que acepta el auxiliar.
            for c in fake.calls.iter().filter(|c| c.starts_with("btrfs ")) {
                assert!(c.starts_with("btrfs filesystem resize ") || c.starts_with("btrfs filesystem label ") || c.starts_with("btrfs check "), "{c}");
            }
        }
    }

    #[test]
    fn format_keeps_the_partition_name_when_no_label_is_given() {
        if !Fs::Ext4.available() {
            return;
        }
        // La partición 1 se llama «Datos» en la tabla GPT: formatear sin nombre no lo borra.
        let mut d = data_disk();
        d.partitions[0].vol.mountpoints.clear();
        let (res, fake) = simulate(&d, &Op::Format { number: Some(1), fs: Fs::Ext4, label: String::new() });
        res.unwrap();
        assert!(!fake.calls.iter().any(|c| c.contains("--part-label")), "{:?}", fake.calls);
        assert!(fake.calls.contains(&format!("{SF} --part-type /dev/sdz 1 {GPT_LINUX}")));
        // Con nombre nuevo sí se cambia.
        let (res, fake) = simulate(&d, &Op::Format { number: Some(1), fs: Fs::Ext4, label: "Fotos".into() });
        res.unwrap();
        assert!(fake.calls.contains(&format!("{SF} --part-label /dev/sdz 1 Fotos")));
    }

    #[test]
    fn already_unmounted_volumes_and_notes_on_failure() {
        let d = data_disk();
        // El usuario ya había desmontado uno de los puntos: no es un error.
        let mut fake = Fake::of(&d);
        fake.replies = vec![("umount /mnt/otro sitio", 32, "umount: /mnt/otro sitio: not mounted.")];
        let text = execute(&mut fake, &d, &Op::SetLabel { number: Some(1), label: "Trabajo".into() }, &mut |_| {}).unwrap();
        assert!(text.starts_with("«Datos» ahora se llama «Trabajo»."), "{text}");
        assert!(fake.calls.contains(&"umount /media/u/Datos".to_string()) && fake.calls.contains(&"ntfslabel -f /dev/sdz1 Trabajo".to_string()));
        // En uso de verdad: se explica y no se sigue.
        let mut fake = Fake::of(&d);
        fake.replies = vec![("umount /media/u/Datos", 32, "umount: /media/u/Datos: target is busy.")];
        let e = execute(&mut fake, &d, &Op::SetLabel { number: Some(1), label: "Trabajo".into() }, &mut |_| {}).unwrap_err();
        assert!(e.starts_with("No se ha podido desmontar «Datos» porque está en uso."), "{e}");
        // El otro punto sí se desmontó: el error lo dice.
        assert!(e.ends_with(NOTE_LEFT_UNMOUNTED), "{e}");
        assert!(!fake.calls.iter().any(|c| c.starts_with("ntfslabel")));

        // Si la operación falla después de desmontar, la nota no se pierde.
        let mut fake = Fake::of(&d);
        fake.failing = vec!["ntfslabel"];
        let e = execute(&mut fake, &d, &Op::SetLabel { number: Some(1), label: "Trabajo".into() }, &mut |_| {}).unwrap_err();
        assert!(e.starts_with("No se ha podido cambiar el nombre del volumen") && e.ends_with(NOTE_UNMOUNTED), "{e}");
        let mut fake = Fake::of(&d);
        fake.failing = vec!["wipefs"];
        let e = execute(&mut fake, &d, &Op::Format { number: Some(1), fs: Fs::Unformatted, label: String::new() }, &mut |_| {}).unwrap_err();
        assert!(e.starts_with("No se ha podido borrar el contenido anterior") && e.ends_with(NOTE_LEFT_UNMOUNTED), "{e}");
        // Tampoco la de que el sistema no ha podido releer la tabla.
        let mut fake = Fake::of(&d);
        fake.failing = vec!["partx", "partprobe", "resize2fs"];
        let e = execute(&mut fake, &d, &Op::Resize { number: 2, new_size: 30 * G }, &mut |_| {}).unwrap_err();
        assert!(e.starts_with("La partición se ha ampliado, pero") && e.contains("reinicia el equipo"), "{e}");
        // Sin nada desmontado ni notas, el error queda como estaba.
        let mut fake = Fake::of(&d);
        fake.failing = vec!["e2label"];
        let e = execute(&mut fake, &d, &Op::SetLabel { number: Some(2), label: "x".into() }, &mut |_| {}).unwrap_err();
        assert_eq!(e, "No se ha podido cambiar el nombre del volumen:\nsimulated failure");
    }

    #[test]
    fn check_tells_tool_failures_from_filesystem_errors() {
        // XFS con el registro sin cerrar: no es un volumen dañado.
        let mut x = data_disk();
        x.partitions[1] = with_fs(part(2, 10 * G + MIB, 10 * G), "xfs", &["/media/x"]);
        let repair = Op::Check { number: Some(2), repair: true };
        let mut fake = Fake::of(&x);
        fake.replies = vec![("xfs_repair -n", 1, "would have reset inode"), ("xfs_repair /dev", 2, "ERROR: The filesystem has valuable metadata changes in a log which needs to\nbe replayed.  Mount the filesystem to replay the log, and unmount it before\nre-running xfs_repair.")];
        let e = execute(&mut fake, &x, &repair, &mut |_| {}).unwrap_err();
        assert!(e.starts_with(XFS_DIRTY_LOG) && e.ends_with(NOTE_UNMOUNTED), "{e}");
        assert!(!e.contains("formatea"));
        assert_eq!(fake.writes(), vec!["umount /media/x", "xfs_repair -n /dev/sdz2", "xfs_repair /dev/sdz2"]);
        // Había errores y se han corregido.
        let mut fake = Fake::of(&x);
        fake.replies = vec![("xfs_repair -n", 1, "would have reset inode")];
        assert!(execute(&mut fake, &x, &repair, &mut |_| {}).unwrap().starts_with(CHECK_FIXED));
        // Cualquier otro fallo de la herramienta es un fallo, no «formatea el volumen».
        let mut fake = Fake::of(&x);
        fake.replies = vec![("xfs_repair -n", 1, "would have reset inode"), ("xfs_repair /dev", 1, "xfs_repair: cannot open /dev/sdz2: Device or resource busy")];
        let e = execute(&mut fake, &x, &repair, &mut |_| {}).unwrap_err();
        assert!(e.starts_with("No se ha podido reparar el sistema de archivos. El dispositivo está en uso"), "{e}");
        // Sin reparar: 1 son errores; otro código, que no se ha podido comprobar.
        let mut fake = Fake::of(&x);
        fake.replies = vec![("xfs_repair -n", 1, "would have reset inode")];
        assert!(execute(&mut fake, &x, &Op::Check { number: Some(2), repair: false }, &mut |_| {}).unwrap().starts_with(CHECK_ERRORS));

        // NTFS: no poder abrir el volumen no es «tiene errores».
        let d = data_disk();
        for repair in [false, true] {
            let mut fake = Fake::of(&d);
            fake.replies = vec![("ntfsfix", 1, "Failed to open '/dev/sdz1': Device or resource busy")];
            let e = execute(&mut fake, &d, &Op::Check { number: Some(1), repair }, &mut |_| {}).unwrap_err();
            assert!(e.starts_with("No se ha podido comprobar el sistema de archivos. El dispositivo está en uso"), "{e}");
            let mut fake = Fake::of(&d);
            fake.replies = vec![("ntfsfix", 1, "Volume is corrupt. You should run chkdsk.")];
            let res = execute(&mut fake, &d, &Op::Check { number: Some(1), repair }, &mut |_| {});
            if repair {
                assert!(res.unwrap_err().contains("No se han podido corregir"));
            } else {
                assert!(res.unwrap().starts_with(CHECK_ERRORS));
            }
        }

        // FAT: el código 1 sin resumen final es que no se ha podido leer.
        let mut f = data_disk();
        f.partitions[1] = with_fs(part(2, 10 * G + MIB, 10 * G), "vfat", &[]);
        for repair in [false, true] {
            let mut fake = Fake::of(&f);
            fake.replies = vec![("fsck.fat", 1, "Logical sector size is zero.")];
            let e = execute(&mut fake, &f, &Op::Check { number: Some(2), repair }, &mut |_| {}).unwrap_err();
            assert!(e.starts_with("No se ha podido comprobar el sistema de archivos"), "{e}");
            assert_eq!(fake.writes().len(), 1);
        }
        let mut fake = Fake::of(&f);
        fake.replies = vec![("fsck.fat -n", 1, "FATs differ but appear to be intact.\n/dev/sdz2: 12 files, 340/129022 clusters")];
        assert_eq!(execute(&mut fake, &f, &Op::Check { number: Some(2), repair: false }, &mut |_| {}).unwrap(), CHECK_ERRORS);
        let mut fake = Fake::of(&f);
        fake.replies = vec![("fsck.fat -a", 1, "FATs differ but appear to be intact.\n/dev/sdz2: 12 files, 340/129022 clusters")];
        assert_eq!(execute(&mut fake, &f, &Op::Check { number: Some(2), repair: true }, &mut |_| {}).unwrap(), CHECK_FIXED);
        assert_eq!(fake.writes(), vec!["fsck.fat -a /dev/sdz2", "fsck.fat -n /dev/sdz2"]);
    }

    #[test]
    fn check_on_something_that_is_not_fat_is_a_failure() {
        if !have(&["fsck.fat"]) {
            return;
        }
        // El modelo dice FAT, pero en el disco no hay tal cosa (se ha borrado entretanto).
        let tmp = Tmp::new("no-fat");
        let img = tmp.image("vacio.img", 64);
        let d = whole(&img, "vfat");
        for repair in [false, true] {
            let e = run(&d, &Op::Check { number: None, repair }).unwrap_err();
            assert!(e.starts_with("No se ha podido comprobar el sistema de archivos") && !e.contains("formatea"), "{e}");
        }
    }

    // ── Sector de arranque de Windows en un disco sin tabla ──

    fn real_part(number: u32, start: u64, size: u64) -> RealPart {
        RealPart { number, start: start * 512, size: size * 512, type_code: "0x83".into(), bootable: false }
    }

    #[test]
    fn tells_real_tables_from_boot_sector_text() {
        let size = 2_000_398_934_016;
        // Tablas de verdad.
        assert!(coherent_parts(&[], size));
        assert!(coherent_parts(&[real_part(1, 2048, 4096), real_part(2, 6144, 100)], size));
        // Lo que sfdisk lee en el sector de arranque NTFS de un disco de 2 TB: todo cabe,
        // pero se pisa.
        let ntfs = [real_part(1, 1936269394, 1836016416), real_part(2, 1917848077, 544437093), real_part(3, 1818575915, 544175136), real_part(4, 2844524554, 54974)];
        assert!(!coherent_parts(&ntfs, size));
        // Fuera del disco, vacía, en el sector 0 o con un tamaño que desborda.
        assert!(!coherent_parts(&[real_part(1, 1948285285, 1000)], 300 * MIB));
        assert!(!coherent_parts(&[real_part(1, 2048, 0)], size));
        assert!(!coherent_parts(&[real_part(1, 0, 4096)], size));
        assert!(!coherent_parts(&[RealPart { number: 1, start: MIB, size: u64::MAX, type_code: String::new(), bootable: false }], size));
    }

    #[test]
    fn whole_disk_filesystem_with_boot_text_is_not_a_new_table() {
        let mut whole = disk(Table::None, 2_000_398_934_016, vec![]);
        whole.vol.fs = "ntfs".into();
        let rename = Op::SetLabel { number: None, label: "Nuevo".into() };
        let garbage: [&[(u32, u64, u64)]; 3] = [
            &[(1, 1936269394, 1836016416), (2, 1917848077, 544437093), (3, 1818575915, 544175136), (4, 2844524554, 54974)],
            &[(1, 1948285285, 1948285285), (2, 0, 0)],
            &[(1, 0, 4096)],
        ];
        for parts in garbage {
            let mut fake = Fake::of(&whole);
            fake.label = "dos";
            fake.parts = parts.to_vec();
            execute(&mut fake, &whole, &rename, &mut |_| {}).unwrap();
            assert_eq!(fake.writes(), vec!["ntfslabel -f /dev/sdz Nuevo", SETTLE]);
        }
        // Una tabla coherente escrita entretanto sí es un cambio, y no se toca nada.
        let mut fake = Fake::of(&whole);
        fake.label = "dos";
        fake.parts = vec![(1, 2048, 102400)];
        assert_eq!(execute(&mut fake, &whole, &rename, &mut |_| {}).unwrap_err(), CHANGED);
        assert!(fake.writes().is_empty());
        // Sin sistema de archivos conocido en el disco entero no hay excusa que valga.
        let blank = disk(Table::None, 2_000_398_934_016, vec![]);
        let mut fake = Fake::of(&blank);
        fake.label = "dos";
        fake.parts = garbage[0].to_vec();
        assert_eq!(execute(&mut fake, &blank, &erase(Table::None), &mut |_| {}).unwrap_err(), CHANGED);
        assert!(fake.writes().is_empty());
    }

    #[test]
    fn fat_disk_formatted_elsewhere_can_be_checked() {
        use std::os::unix::fs::FileExt;
        if !have(&["sfdisk", "mkfs.vfat", "fsck.fat"]) {
            return;
        }
        let tmp = Tmp::new("arranque");
        let img = tmp.image("disco.img", 300);
        assert!(tool("mkfs.vfat", &["-I", "-F", "32", &img]).ok());
        // Mensajes del arranque donde una tabla MBR tendría sus cuatro entradas.
        let text = b"\r\nDisk error\xff\r\nPress any key to restart\r\n".repeat(3);
        let f = File::options().write(true).open(&img).unwrap();
        f.write_all_at(&text[..0x1fe - 0x1ac], 0x1ac).unwrap();
        drop(f);
        if load(&img).partitions.is_empty() {
            // Esta versión de sfdisk no ve particiones ahí: no hay nada que probar.
            return;
        }
        let d = whole(&img, "vfat");
        for repair in [false, true] {
            if let Err(e) = run(&d, &Op::Check { number: None, repair }) {
                assert_ne!(e, CHANGED);
            }
        }
        // Si después alguien escribe una tabla de verdad, el modelo antiguo ya no vale.
        let out = Local.run("sfdisk", &["--quiet".to_string(), img.clone()], Some("label: dos\nstart=2048, size=102400, type=83\n"), &mut |_| {}).unwrap();
        assert!(out.ok(), "{}", out.message());
        assert_eq!(run(&d, &Op::Check { number: None, repair: false }).unwrap_err(), CHANGED);
    }

    // ── Restaurar la tabla en un disco mayor ──

    #[test]
    fn restore_script_drops_only_the_last_lba_header() {
        let dump = "label: gpt\nlabel-id: 1234\ndevice: /dev/sdz\nunit: sectors\nfirst-lba: 2048\nlast-lba: 262110\nsector-size: 512\n\n/dev/sdz1 : start=        2048, size=      204800, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=\"last-lba: 7\"\n";
        let script = restore_script(dump);
        assert_eq!(script, dump.replace("last-lba: 262110\n", ""));
        assert!(script.contains("name=\"last-lba: 7\""));
        // Con espacios delante de los dos puntos, como admite la validación.
        assert_eq!(restore_script("label: gpt\n  last-lba : 99\nfirst-lba: 2048\n"), "label: gpt\nfirst-lba: 2048\n");
        // Un volcado MBR no lleva esa cabecera y pasa tal cual.
        let mbr = "label: dos\nunit: sectors\n\n/dev/sdz1 : start=2048, size=4096, type=83\n";
        assert_eq!(restore_script(mbr), mbr);
    }

    #[test]
    fn restored_table_uses_all_of_a_larger_disk() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("mayor");
        let img = tmp.image("origen.img", 128);
        run(&load(&img), &erase(Table::Gpt)).unwrap();
        run(&load(&img), &create(MIB, 100 * MIB, "Uno")).unwrap();
        let copy = tmp.file("tabla.txt");
        run(&load(&img), &Op::BackupTable { file: copy.clone() }).unwrap();
        assert!(std::fs::read_to_string(&copy).unwrap().contains("last-lba: 262110"));

        let big = tmp.image("destino.img", 512);
        run(&load(&big), &Op::RestoreTable { file: copy.clone() }).unwrap();
        assert_eq!(layout(&load(&big)), vec![(1, 1, 100)]);
        // El final utilizable es el del disco nuevo, no el del pequeño…
        assert!(dump(&big).contains("last-lba: 1048542"), "{}", dump(&big));
        // …así que el espacio de más se puede usar: crear al final y ampliar.
        run(&load(&big), &create(400 * MIB, 111 * MIB, "Dos")).unwrap();
        run(&load(&big), &Op::Resize { number: 1, new_size: 399 * MIB }).unwrap();
        assert_eq!(layout(&load(&big)), vec![(1, 1, 399), (2, 400, 111)]);
        // En un disco igual la tabla restaurada sigue siendo idéntica a la original.
        let same = tmp.image("igual.img", 128);
        run(&load(&same), &Op::RestoreTable { file: copy }).unwrap();
        assert_eq!(dump(&same).replace(&same, "X"), dump(&img).replace(&img, "X"));
    }

    // ── Hueco primario delante de una lógica sin alinear ──

    fn usable_free(disk: &Disk) -> Vec<(u64, u64, bool)> {
        usable_segments(disk).into_iter().filter_map(|s| if let Segment::Free { start, size, logical } = s { Some((start / MIB, size / MIB, logical)) } else { None }).collect()
    }

    /// Disco MBR de estilo antiguo: primaria en el sector 63, extendida en 50 MiB y la
    /// primera lógica `gap` bytes después del inicio de la extendida.
    fn old_style_disk(gap: u64) -> Disk {
        let mut first = part(1, 63 * 512, 20 * MIB);
        first.type_code = "0x83".into();
        let ext = Partition { kind: PartKind::Extended, type_code: "0x05".into(), ..part(2, 50 * MIB, 150 * MIB) };
        disk(Table::Mbr, 200 * MIB, vec![first, ext, logical(5, 50 * MIB + gap, 20 * MIB)])
    }

    #[test]
    fn primary_hole_leaves_room_before_an_unaligned_logical() {
        let d = old_style_disk(63 * 512);
        // El modelo da el hueco entero hasta la extendida, pero sfdisk no deja llegar.
        assert!(free_segments(&d).contains(&(21 * MIB, 29 * MIB, false)));
        assert_eq!(usable_free(&d)[0], (21, 28, false));
        let e = err(&d, &create(41 * MIB, 9 * MIB, ""));
        assert!(e.starts_with("Hay que dejar 1 MiB libre delante de la partición lógica siguiente") && e.contains("8,00 MB"), "{e}");
        assert!(validate(&d, &create(41 * MIB, 8 * MIB, "")).is_ok());
        assert!(err(&d, &create(49 * MIB, MIB, "")).contains("no queda sitio"));
        // Con la lógica a 1 MiB del inicio de la extendida, el hueco no se recorta.
        let aligned = old_style_disk(MIB);
        assert_eq!(usable_free(&aligned)[0], (21, 29, false));
        assert!(validate(&aligned, &create(41 * MIB, 9 * MIB, "")).is_ok());
        // Los huecos primarios de detrás de la extendida tampoco cambian.
        let mut tail_hole = old_style_disk(63 * 512);
        tail_hole.size = 300 * MIB;
        assert!(usable_free(&tail_hole).contains(&(200, 100, false)));
    }

    #[test]
    fn creating_before_an_old_style_extended_partition_works() {
        if !have(&["sfdisk", "wipefs"]) {
            return;
        }
        let tmp = Tmp::new("ext-antigua");
        let img = tmp.image("disco.img", 200);
        let script = "label: dos\nstart=63, size=40960, type=83\nstart=102400, size=307200, type=5\nstart=102463, size=40960, type=83\n";
        let out = Local.run("sfdisk", &["--quiet".to_string(), img.clone()], Some(script), &mut |_| {}).unwrap();
        assert!(out.ok(), "{}", out.message());
        let d = load(&img);
        let (start, size, _) = *usable_free(&d).iter().find(|(start, _, logical)| !logical && *start < 50).unwrap();
        assert_eq!(start + size, 49);
        // Todo el hueco que se ofrece se puede ocupar de verdad.
        run(&d, &create(start * MIB, size * MIB, "")).unwrap();
        let after = load(&img);
        assert!(after.partitions.iter().any(|p| p.start == start * MIB && p.size == size * MIB));
        assert!(after.partitions.iter().any(|p| p.kind == PartKind::Logical && p.start == 102463 * 512));
    }

    // ── Etiqueta de XFS ──

    #[test]
    fn xfs_label_goes_through_xfs_db() {
        let xfs_disk = |mounts: &[&str]| {
            let mut x = data_disk();
            x.table = Table::Mbr;
            x.partitions[1] = with_fs(part(2, 10 * G + MIB, 10 * G), "xfs", mounts);
            x
        };
        let rename = Op::SetLabel { number: Some(2), label: "datos".into() };
        // Montado: primero se desmonta, y la orden va en un solo argumento.
        let mut fake = Fake::of(&xfs_disk(&["/media/x"]));
        let res = execute(&mut fake, &xfs_disk(&["/media/x"]), &rename, &mut |_| {});
        assert_eq!(res.unwrap(), "«x» ahora se llama «datos». El volumen ha quedado desmontado.");
        assert_eq!(fake.writes(), vec!["umount /media/x", "xfs_db -x -c label datos /dev/sdz2", SETTLE]);
        assert!(!fake.calls.iter().any(|c| c.starts_with("xfs_admin")));
        // El nombre no puede partir la orden de xfs_db ni cambiarle el sentido.
        for bad in ["dos palabras", "con\"comillas", "con'apostrofo", "con\\barra", "-x"] {
            let op = Op::SetLabel { number: Some(2), label: bad.into() };
            let (res, fake) = simulate(&xfs_disk(&[]), &op);
            assert!(res.is_err(), "{bad}");
            assert!(fake.writes().is_empty(), "{bad}");
        }
        assert!(clean_label(Fs::Xfs, "con\"comillas").unwrap_err().contains("«\"»"));
        assert_eq!(clean_label(Fs::Xfs, "copia_2-b.ñ").unwrap(), "copia_2-b.ñ");
        // xfs_db termina bien aunque no haya escrito nada: sin su confirmación, es un fallo.
        let mut fake = Fake::of(&xfs_disk(&[]));
        fake.replies.push(("xfs_db", 0, "ERROR: The filesystem has valuable metadata changes in a log which needs to be replayed."));
        let e = execute(&mut fake, &xfs_disk(&[]), &rename, &mut |_| {}).unwrap_err();
        assert_eq!(e, format!("No se ha podido cambiar el nombre del volumen. {XFS_DIRTY_LOG}"));
        let mut fake = Fake::of(&xfs_disk(&[]));
        fake.replies.push(("xfs_db", 0, "label: cannot set label"));
        let e = execute(&mut fake, &xfs_disk(&[]), &rename, &mut |_| {}).unwrap_err();
        assert_eq!(e, "No se ha podido cambiar el nombre del volumen:\nlabel: cannot set label");
        assert_eq!(package_of("xfs_db"), "xfsprogs");
    }

    // ── Desmontar el disco entero ──

    struct Dev {
        path: &'static str,
        kind: &'static str,
        parent: Option<usize>,
        mounts: Vec<&'static str>,
    }

    /// Ejecutor simulado con su propia tabla de montajes: lsblk la enseña, y umount y
    /// swapoff la van vaciando.
    #[derive(Default)]
    struct Mounts {
        calls: Vec<String>,
        devs: Vec<Dev>,
        /// Puntos de montaje que no se dejan desmontar.
        busy: Vec<&'static str>,
        /// lsblk antiguo: no conoce la columna «MOUNTPOINTS».
        old_lsblk: bool,
    }

    impl Mounts {
        /// Disco /dev/sdz con una partición por cada lista de puntos de montaje.
        fn with_parts(parts: &[&[&'static str]]) -> Mounts {
            const NODES: [&str; 4] = ["/dev/sdz1", "/dev/sdz2", "/dev/sdz3", "/dev/sdz4"];
            let mut devs = vec![Dev { path: "/dev/sdz", kind: "disk", parent: None, mounts: Vec::new() }];
            for (i, mounts) in parts.iter().enumerate() {
                devs.push(Dev { path: NODES[i], kind: "part", parent: Some(0), mounts: mounts.to_vec() });
            }
            Mounts { devs, ..Default::default() }
        }
        fn json(&self, i: usize, plural: bool) -> String {
            let d = &self.devs[i];
            let quote = |m: &&str| format!("\"{m}\"");
            let mounts = if plural {
                let list: Vec<String> = d.mounts.iter().map(quote).collect();
                format!("\"mountpoints\": [{}]", if list.is_empty() { "null".to_string() } else { list.join(",") })
            } else {
                format!("\"mountpoint\": {}", d.mounts.first().map(quote).unwrap_or("null".into()))
            };
            let children: Vec<String> = (0..self.devs.len()).filter(|c| self.devs[*c].parent == Some(i)).map(|c| self.json(c, plural)).collect();
            let name = d.path.rsplit('/').next().unwrap();
            format!("{{\"name\": \"{name}\", \"path\": \"{}\", \"type\": \"{}\", {mounts}, \"children\": [{}]}}", d.path, d.kind, children.join(","))
        }
        /// Órdenes que cambian algo (todo menos las consultas).
        fn writes(&self) -> Vec<&str> {
            self.calls.iter().map(String::as_str).filter(|c| !c.starts_with("lsblk")).collect()
        }
        fn mounted(&self) -> usize {
            self.devs.iter().map(|d| d.mounts.len()).sum()
        }
    }

    impl Runner for Mounts {
        fn run(&mut self, program: &str, args: &[String], _stdin: Option<&str>, _on_line: &mut dyn FnMut(&str)) -> Result<Output, String> {
            crate::helper::assert_sendable(program, args);
            self.calls.push(format!("{program} {}", args.join(" ")));
            let fail = |code: i32, text: String| Ok(Output { code, stdout: String::new(), stderr: text });
            let arg = args.last().map(String::as_str).unwrap_or("");
            match program {
                "lsblk" => {
                    assert_eq!((args[0].as_str(), args[1].as_str(), arg), ("--json", "-o", "/dev/sdz"));
                    if self.devs.is_empty() {
                        return fail(32, "lsblk: /dev/sdz: not a block device\n".into());
                    }
                    let plural = args[2].ends_with("MOUNTPOINTS");
                    if plural && self.old_lsblk {
                        return fail(1, "lsblk: unknown column: MOUNTPOINTS\n".into());
                    }
                    Ok(Output { code: 0, stdout: format!("{{\"blockdevices\": [{}]}}", self.json(0, plural)), stderr: String::new() })
                }
                "umount" => {
                    if self.busy.contains(&arg) {
                        return fail(32, format!("umount: {arg}: target is busy.\n"));
                    }
                    for d in self.devs.iter_mut().rev() {
                        if let Some(i) = d.mounts.iter().rposition(|m| *m == arg) {
                            d.mounts.remove(i);
                            return Ok(Output::default());
                        }
                    }
                    fail(32, format!("umount: {arg}: not mounted.\n"))
                }
                "swapoff" => match self.devs.iter_mut().find(|d| d.path == arg).and_then(|d| d.mounts.iter().position(|m| *m == "[SWAP]").map(|i| d.mounts.remove(i))) {
                    Some(_) => Ok(Output::default()),
                    None => fail(255, format!("swapoff: {arg}: swapoff failed: Invalid argument\n")),
                },
                other => Err(format!("orden inesperada: {other}")),
            }
        }
        fn open(&mut self, path: &str, _mode: OpenMode) -> Result<File, String> {
            Err(format!("no se abre {path} en las pruebas"))
        }
    }

    const LSBLK: &str = "lsblk --json -o NAME,PATH,TYPE,MOUNTPOINTS /dev/sdz";

    fn three_parts(mounts: [&[&str]; 3]) -> Disk {
        let fs = ["ntfs", "ext4", "swap"];
        let parts = (0..3).map(|i| with_fs(part(i as u32 + 1, MIB + i as u64 * 10 * G, 10 * G), fs[i], mounts[i])).collect();
        disk(Table::Gpt, 100 * G, parts)
    }

    #[test]
    fn unmount_all_releases_every_mount_and_swap() {
        let d = three_parts([&["/media/u/Datos", "/media/u/Copia/dentro"], &["/media/u/Copia"], &["[SWAP]"]]);
        let mut fake = Mounts::with_parts(&[&["/media/u/Datos", "/media/u/Copia/dentro"], &["/media/u/Copia"], &["[SWAP]"]]);
        let mut steps = Vec::new();
        unmount_all(&mut fake, &d, &mut |e| {
            if let Event::Step(s) = e {
                steps.push(s.to_string());
            }
        })
        .unwrap()
        .then_some(())
        .expect("debe decir que ha desmontado algo");
        // Primero lo más profundo (un montaje dentro de otro), y el intercambio con swapoff.
        assert_eq!(fake.calls, vec![LSBLK, "umount /media/u/Copia/dentro", "umount /media/u/Datos", "umount /media/u/Copia", "swapoff /dev/sdz3", LSBLK]);
        assert_eq!(fake.mounted(), 0);
        assert_eq!(steps.len(), 3);
        assert!(steps.iter().all(|s| s.starts_with("Desmontando «") && s.ends_with("»…")), "{steps:?}");
        // Sin nada montado solo se consulta.
        let idle = three_parts([&[], &[], &[]]);
        let mut fake = Mounts::with_parts(&[&[], &[], &[]]);
        assert_eq!(unmount_all(&mut fake, &idle, &mut |_| {}), Ok(false));
        assert_eq!(fake.calls, vec![LSBLK]);
    }

    #[test]
    fn unmount_all_trusts_the_system_over_the_model() {
        // El modelo no sabe de ningún montaje, pero los hay: uno repetido en la misma
        // carpeta, otro en el disco entero sin partición y un intercambio recién activado.
        let stale = three_parts([&[], &[], &[]]);
        let mut fake = Mounts::with_parts(&[&["/mnt/a", "/mnt/a"], &[], &["[SWAP]"]]);
        fake.devs[0].mounts = vec!["/mnt/entero"];
        unmount_all(&mut fake, &stale, &mut |_| {}).unwrap();
        assert_eq!(fake.mounted(), 0);
        assert_eq!(fake.writes(), vec!["umount /mnt/entero", "umount /mnt/a", "swapoff /dev/sdz3", "umount /mnt/a"]);
        // Y al revés: lo que el modelo cree montado y ya no lo está no es un problema.
        let old = three_parts([&["/mnt/a"], &[], &[]]);
        let mut fake = Mounts::with_parts(&[&[], &[], &[]]);
        unmount_all(&mut fake, &old, &mut |_| {}).unwrap();
        assert!(fake.writes().is_empty());
        // Con un lsblk antiguo, que da un solo punto de montaje cada vez, se llega igual.
        let mut fake = Mounts::with_parts(&[&["/mnt/a", "/mnt/b"], &["/mnt/c"], &[]]);
        fake.old_lsblk = true;
        unmount_all(&mut fake, &stale, &mut |_| {}).unwrap();
        assert_eq!(fake.mounted(), 0);
        assert_eq!(fake.calls[..2], [LSBLK, "lsblk --json -o NAME,PATH,TYPE,MOUNTPOINT /dev/sdz"]);
    }

    #[test]
    fn unmount_all_refuses_system_disks_and_open_containers() {
        // Del sistema según el modelo: no se lanza ni una orden.
        for place in ["/", "/boot/efi", "/home"] {
            let d = three_parts([&["/media/u/Datos"], &[place], &[]]);
            let mut fake = Mounts::with_parts(&[&["/media/u/Datos"], &[place], &[]]);
            let e = unmount_all(&mut fake, &d, &mut |_| {}).unwrap_err();
            assert!(e.starts_with("No se puede desmontar «Disco de prueba» porque su partición"), "{e}");
            assert!(fake.calls.is_empty());
        }
        // Del sistema según el propio sistema (el modelo está anticuado): se consulta,
        // pero no se desmonta nada, tampoco lo que sí se podría.
        let stale = three_parts([&["/media/u/Datos"], &[], &[]]);
        let mut fake = Mounts::with_parts(&[&["/media/u/Datos"], &["/var"], &["[SWAP]"]]);
        let e = unmount_all(&mut fake, &stale, &mut |_| {}).unwrap_err();
        assert_eq!(e, "No se puede desmontar «Volumen de 10,0 GB»: el sistema lo está usando en /var.");
        assert_eq!(fake.calls, vec![LSBLK]);
        // Volumen cifrado abierto según el modelo.
        let mut locked = three_parts([&[], &[], &[]]);
        locked.partitions[1].vol.fs = "crypto_LUKS".into();
        locked.partitions[1].vol.holders = vec![Holder { name: "luks-1234".into(), kind: "crypt".into(), mountpoints: vec!["/media/u/Secreto".into()], ..Default::default() }];
        let mut fake = Mounts::with_parts(&[&[], &[], &[]]);
        let e = unmount_all(&mut fake, &locked, &mut |_| {}).unwrap_err();
        assert!(e.contains("un volumen cifrado abierto (luks-1234)") && e.ends_with("Ciérralo o desactívalo antes."), "{e}");
        assert!(fake.calls.is_empty());
        // LVM activo que el modelo no conocía: lo delata el sistema.
        let mut fake = Mounts::with_parts(&[&["/media/u/Datos"], &[], &[]]);
        fake.devs.push(Dev { path: "/dev/mapper/vg-datos", kind: "lvm", parent: Some(2), mounts: vec!["/srv"] });
        let e = unmount_all(&mut fake, &stale, &mut |_| {}).unwrap_err();
        assert_eq!(e, "No se puede desmontar «Disco de prueba» porque contiene volúmenes LVM activos (vg-datos). Ciérralo o desactívalo antes.");
        assert_eq!(fake.calls, vec![LSBLK]);
        // Un disco de demostración no se toca.
        let mut demo = three_parts([&[], &[], &[]]);
        demo.demo = true;
        let mut fake = Mounts::with_parts(&[&[], &[], &[]]);
        assert!(unmount_all(&mut fake, &demo, &mut |_| {}).unwrap_err().contains("demostración"));
        assert!(fake.calls.is_empty());
    }

    #[test]
    fn unmount_all_reports_what_stays_busy() {
        let d = three_parts([&["/media/u/Datos"], &["/media/u/Copia"], &[]]);
        let mut fake = Mounts::with_parts(&[&["/media/u/Datos"], &["/media/u/Copia"], &[]]);
        fake.busy = vec!["/media/u/Copia"];
        let e = unmount_all(&mut fake, &d, &mut |_| {}).unwrap_err();
        // Lo que sí se pudo desmontar antes del tropiezo queda desmontado, y se dice.
        assert_eq!(e, format!("No se ha podido desmontar «Copia» porque está en uso. Cierra los programas y las carpetas que lo estén usando y vuelve a intentarlo.\numount: /media/u/Copia: target is busy.\n{NOTE_LEFT_UNMOUNTED}"));
        assert_eq!(fake.mounted(), 1);
        // Si no se llegó a desmontar nada, no se dice lo contrario.
        let mut fake = Mounts::with_parts(&[&["/media/u/Datos"], &[], &[]]);
        fake.busy = vec!["/media/u/Datos"];
        let e = unmount_all(&mut fake, &d, &mut |_| {}).unwrap_err();
        assert!(!e.contains(NOTE_LEFT_UNMOUNTED), "{e}");
        // Otros fallos se cuentan tal cual, sin achacarlos a que esté en uso.
        struct Denied;
        impl Runner for Denied {
            fn run(&mut self, program: &str, _args: &[String], _stdin: Option<&str>, _on_line: &mut dyn FnMut(&str)) -> Result<Output, String> {
                Ok(match program {
                    "lsblk" => Output { code: 0, stdout: r#"{"blockdevices": [{"name": "sdz", "path": "/dev/sdz", "type": "disk", "mountpoints": ["[SWAP]"]}]}"#.into(), stderr: String::new() },
                    _ => Output { code: 255, stdout: String::new(), stderr: "swapoff: /dev/sdz: swapoff failed: Cannot allocate memory\n".into() },
                })
            }
            fn open(&mut self, path: &str, _mode: OpenMode) -> Result<File, String> {
                Err(format!("no se abre {path} en las pruebas"))
            }
        }
        let e = unmount_all(&mut Denied, &disk(Table::None, 10 * G, vec![]), &mut |_| {}).unwrap_err();
        assert_eq!(e, "No se ha podido desactivar el intercambio de «Disco de prueba»:\nswapoff: /dev/sdz: swapoff failed: Cannot allocate memory");
        // Si las órdenes dicen que no hay nada montado pero el sistema insiste, no se
        // da por bueno ni se repite sin fin.
        struct Stuck(usize);
        impl Runner for Stuck {
            fn run(&mut self, program: &str, _args: &[String], _stdin: Option<&str>, _on_line: &mut dyn FnMut(&str)) -> Result<Output, String> {
                self.0 += 1;
                Ok(match program {
                    "lsblk" => Output { code: 0, stdout: r#"{"blockdevices": [{"name": "sdz", "path": "/dev/sdz", "type": "disk", "mountpoints": ["/mnt/fantasma"]}]}"#.into(), stderr: String::new() },
                    _ => Output { code: 32, stdout: String::new(), stderr: "umount: /mnt/fantasma: not mounted.\n".into() },
                })
            }
            fn open(&mut self, path: &str, _mode: OpenMode) -> Result<File, String> {
                Err(format!("no se abre {path} en las pruebas"))
            }
        }
        let mut stuck = Stuck(0);
        let e = unmount_all(&mut stuck, &disk(Table::None, 10 * G, vec![]), &mut |_| {}).unwrap_err();
        assert!(e.starts_with("No se ha podido desmontar todo lo que hay montado en «Disco de prueba»."), "{e}");
        assert_eq!(stuck.0, 2);
        // Si no se puede consultar, tampoco se da por desmontado.
        let mut broken = Mounts::default();
        let e = unmount_all(&mut broken, &d, &mut |_| {}).unwrap_err();
        assert!(e.starts_with("No se ha podido comprobar qué hay montado en el disco"), "{e}");
        assert_eq!(broken.calls, vec![LSBLK]);
    }

    #[test]
    fn unmount_all_has_nothing_to_do_on_an_image_file() {
        let tmp = Tmp::new("desmontar-imagen");
        let img = tmp.image("disco.img", 16);
        let mut fake = Mounts::default();
        assert_eq!(unmount_all(&mut fake, &load_blank(&img), &mut |_| {}), Ok(false));
        assert!(fake.calls.is_empty());
    }

    fn load_blank(path: &str) -> Disk {
        Disk { path: path.to_string(), name: "imagen".into(), size: std::fs::metadata(path).unwrap().len(), ..Default::default() }
    }

    #[test]
    fn reads_the_live_device_tree() {
        let json = r#"{"blockdevices": [{"name": "sdz", "path": "/dev/sdz", "type": "disk", "mountpoints": [null], "children": [
            {"name": "sdz1", "path": "/dev/sdz1", "type": "part", "mountpoints": ["/mnt/con espacio", "/mnt/b"]},
            {"name": "sdz2", "path": "/dev/sdz2", "type": "part", "mountpoints": [null], "children": [
                {"name": "luks-1", "path": "/dev/mapper/luks-1", "type": "crypt", "mountpoint": "/srv"}]},
            {"name": "md0", "path": "/dev/md0", "type": "raid1", "mountpoints": []}]}]}"#;
        let live = parse_live(json).unwrap();
        let brief: Vec<(&str, bool, Vec<&str>)> = live.iter().map(|d| (d.path.as_str(), d.holder, d.mountpoints.iter().map(String::as_str).collect())).collect();
        assert_eq!(
            brief,
            vec![("/dev/sdz", false, vec![]), ("/dev/sdz1", false, vec!["/mnt/con espacio", "/mnt/b"]), ("/dev/sdz2", false, vec![]), ("/dev/mapper/luks-1", true, vec!["/srv"]), ("/dev/md0", true, vec![])]
        );
        assert_eq!((live[3].name.as_str(), live[3].kind.as_str()), ("luks-1", "crypt"));
        assert!(parse_live("no es json").is_none());
        assert!(parse_live(r#"{"blockdevices": [{"name": "sdz"}]}"#).is_none());
        assert!(parse_live(r#"{"otra": []}"#).is_none());
    }
}
