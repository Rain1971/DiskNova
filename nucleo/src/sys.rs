//! Lectura del sistema sin privilegios: discos y particiones (con `lsblk`), puntos de
//! montaje, espacio libre y programas instalados. También las acciones que cualquier
//! usuario puede hacer sin ser administrador: montar, desmontar, expulsar un disco
//! externo, conectar una imagen de disco y abrir una carpeta.

use crate::model::{type_name, Bus, Disk, Holder, PartKind, Partition, Table, Volume};
use crate::runner::{self, Output};
use crate::{t, tr, GIB, MIB};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Columnas que se piden a `lsblk`. Si una versión antigua no conoce alguna, se quita
/// y se vuelve a intentar (ver `scan`).
pub const LSBLK_COLUMNS: [&str; 30] = [
    "NAME",
    "PATH",
    "TYPE",
    "SIZE",
    "FSTYPE",
    "LABEL",
    "MOUNTPOINTS",
    "MODEL",
    "VENDOR",
    "REV",
    "SERIAL",
    "TRAN",
    "RM",
    "RO",
    "ROTA",
    "HOTPLUG",
    "PTTYPE",
    "PARTTYPE",
    "PARTTYPENAME",
    "PARTLABEL",
    "UUID",
    "PARTUUID",
    "PARTFLAGS",
    "START",
    "PHY-SEC",
    "LOG-SEC",
    "FSUSED",
    "FSSIZE",
    "PARTN",
    "PKNAME",
];

/// GUID del tipo «Sistema EFI» en GPT.
const EFI_SYSTEM: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";

/// Puntos de montaje de los que depende el sistema en marcha.
const CRITICAL_MOUNTS: [&str; 8] = ["/", "/boot", "/boot/efi", "/boot/firmware", "/efi", "/usr", "/var", "/home"];

// ---------------------------------------------------------------------------------------
// Discos
// ---------------------------------------------------------------------------------------

/// Lee los discos del equipo. No necesita privilegios.
pub fn scan() -> Result<Vec<Disk>, String> {
    let json = run_lsblk()?;
    parse_with(&json, &Live)
}

/// Interpreta la salida de `lsblk -J -b -o …`. No consulta el sistema: los datos que
/// `lsblk` no da (archivo de respaldo de un bucle, tamaño real de una partición
/// extendida, uso de un volumen montado) se quedan sin rellenar; `scan` sí los completa.
pub fn parse_lsblk(json: &str) -> Result<Vec<Disk>, String> {
    parse_with(json, &Offline)
}

fn run_lsblk() -> Result<String, String> {
    let path = runner::find_program("lsblk").ok_or_else(|| {
        tr!("No se encuentra el programa «lsblk», necesario para leer los discos. Instala el paquete util-linux.")
    })?;
    let mut columns: Vec<&str> = LSBLK_COLUMNS.to_vec();
    loop {
        let args = vec!["-J".to_string(), "-b".to_string(), "-o".to_string(), columns.join(",")];
        let out = runner::run_process(&path, &args, None, &mut |_| {})?;
        if !out.stdout.trim().is_empty() && (out.ok() || out.stdout.contains("\"blockdevices\"")) {
            return Ok(out.stdout);
        }
        // Una versión antigua puede no conocer alguna columna: se quita y se repite.
        if let Some(unknown) = unknown_column(&out.stderr) {
            let essential = ["NAME", "TYPE", "SIZE"].iter().any(|c| c.eq_ignore_ascii_case(&unknown));
            if let Some(pos) = columns.iter().position(|c| c.eq_ignore_ascii_case(&unknown)) {
                if !essential {
                    columns.remove(pos);
                    if unknown.eq_ignore_ascii_case("MOUNTPOINTS") {
                        columns.push("MOUNTPOINT");
                    }
                    continue;
                }
            }
        }
        let detail = last_line(&out.message());
        return Err(if detail.is_empty() {
            tr!("No se ha podido leer la lista de discos: lsblk ha terminado con el código {code}.", code = out.code)
        } else {
            tr!("No se ha podido leer la lista de discos: {detail}", detail = detail)
        });
    }
}

/// Nombre de la columna que `lsblk` ha rechazado, si el error es ese.
fn unknown_column(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        if let Some(pos) = line.find("unknown column") {
            let rest = line[pos + "unknown column".len()..].trim_start_matches([':', ' ']);
            let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '%')).collect();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

fn last_line(text: &str) -> String {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").to_string()
}

/// Datos que `lsblk` no da y hay que mirar en el sistema.
trait Host {
    /// Archivo de respaldo de un dispositivo de bucle. `None`: no se sabe;
    /// `Some(None)`: el bucle no tiene archivo conectado.
    fn backing_file(&self, name: &str) -> Option<Option<String>>;
    /// Tamaño en bytes de una partición según la tabla de particiones (el núcleo solo
    /// expone 1 KiB de las particiones extendidas).
    fn table_size(&self, name: &str) -> Option<u64>;
    /// Sector inicial (de 512 bytes) de una partición.
    fn start_sector(&self, name: &str) -> Option<u64>;
    /// (tamaño del sistema de archivos, bytes usados) de un punto de montaje.
    fn usage(&self, mountpoint: &str) -> Option<(u64, u64)>;
    /// Si un lector óptico tiene un disco dentro. `None`: no se sabe.
    fn has_media(&self, name: &str) -> Option<bool>;
}

/// Sin acceso al sistema: para interpretar un texto de `lsblk` tal cual.
struct Offline;

impl Host for Offline {
    fn backing_file(&self, _: &str) -> Option<Option<String>> {
        None
    }
    fn table_size(&self, _: &str) -> Option<u64> {
        None
    }
    fn start_sector(&self, _: &str) -> Option<u64> {
        None
    }
    fn usage(&self, _: &str) -> Option<(u64, u64)> {
        None
    }
    fn has_media(&self, _: &str) -> Option<bool> {
        None
    }
}

/// El equipo real: `/sys`, la base de datos de udev y `statvfs`.
struct Live;

/// En `/sys` las barras de un nombre de dispositivo se escriben «!».
fn sys_name(name: &str) -> String {
    name.replace('/', "!")
}

fn read_trimmed(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Lo que el sistema ha anotado sobre un dispositivo (base de datos de udev).
fn udev_data(name: &str) -> Option<String> {
    let dev = read_trimmed(&format!("/sys/class/block/{}/dev", sys_name(name)))?;
    std::fs::read_to_string(format!("/run/udev/data/b{dev}")).ok()
}

/// Valor de una propiedad («E:CLAVE=valor») de la base de datos de udev.
fn udev_value<'a>(data: &'a str, key: &str) -> Option<&'a str> {
    data.lines().find_map(|l| l.strip_prefix("E:")?.strip_prefix(key)?.strip_prefix('=')).map(str::trim)
}

/// Tamaño en bytes de una partición según la tabla: udev lo anota en sectores de 512.
fn parse_udev_entry_size(data: &str) -> Option<u64> {
    udev_value(data, "ID_PART_ENTRY_SIZE")?.parse::<u64>().ok().map(|sectors| sectors.saturating_mul(512))
}

/// Sistema de archivos que el sistema ha reconocido en un dispositivo («swap», «ext4»…).
fn detected_fs(name: &str) -> Option<String> {
    let data = udev_data(name)?;
    udev_value(&data, "ID_FS_TYPE").map(str::to_string)
}

/// El núcleo añade « (deleted)» a la ruta de un archivo borrado. Solo se quita si no
/// existe un archivo que se llame así de verdad.
fn strip_deleted(text: &str, exists: &dyn Fn(&str) -> bool) -> String {
    match text.strip_suffix(" (deleted)") {
        Some(short) if !exists(text) => short.to_string(),
        _ => text.to_string(),
    }
}

/// Ruta del archivo de respaldo tal como la da el núcleo (con « (deleted)» si se ha borrado).
fn loop_backing_raw(name: &str) -> Option<String> {
    let text = std::fs::read_to_string(format!("/sys/block/{}/loop/backing_file", sys_name(name))).ok()?;
    // Solo se quita el salto de línea final: un nombre de archivo puede acabar en espacio.
    let text = text.strip_suffix('\n').unwrap_or(&text);
    (!text.is_empty()).then(|| text.to_string())
}

fn loop_backing_file(name: &str) -> Option<String> {
    let raw = loop_backing_raw(name)?;
    let text = strip_deleted(&raw, &|p| Path::new(p).is_file());
    (!text.is_empty()).then_some(text)
}

/// Los dos nombres llevan al mismo archivo (también si son enlaces distintos a él).
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

impl Host for Live {
    fn backing_file(&self, name: &str) -> Option<Option<String>> {
        if !Path::new("/sys/block").is_dir() {
            return None;
        }
        Some(loop_backing_file(name))
    }
    fn table_size(&self, name: &str) -> Option<u64> {
        parse_udev_entry_size(&udev_data(name)?)
    }
    fn start_sector(&self, name: &str) -> Option<u64> {
        read_trimmed(&format!("/sys/class/block/{}/start", sys_name(name)))?.parse().ok()
    }
    fn usage(&self, mountpoint: &str) -> Option<(u64, u64)> {
        let s = statvfs_raw(mountpoint)?;
        (s.total > 0).then(|| (s.total, s.total.saturating_sub(s.free)))
    }
    fn has_media(&self, name: &str) -> Option<bool> {
        let data = udev_data(name)?;
        Some(udev_value(&data, "ID_CDROM_MEDIA") == Some("1"))
    }
}

fn parse_with(json: &str, host: &dyn Host) -> Result<Vec<Disk>, String> {
    let root: Value = serde_json::from_str(json).map_err(|e| tr!("No se ha podido interpretar la lista de discos que da lsblk: {error}", error = e))?;
    let devices = root
        .get("blockdevices")
        .and_then(Value::as_array)
        .ok_or_else(|| tr!("No se ha podido interpretar la lista de discos: la respuesta de lsblk no tiene el formato esperado."))?;
    let mut disks: Vec<Disk> = devices.iter().filter_map(|d| disk_from(d, host)).collect();
    disks.sort_by(|a, b| group(a).cmp(&group(b)).then_with(|| natural_cmp(&a.name, &b.name)));
    Ok(disks)
}

/// Orden de la lista: internos, externos e imágenes.
fn group(d: &Disk) -> u8 {
    if d.bus == Bus::Image {
        2
    } else if d.external() {
        1
    } else {
        0
    }
}

/// Compara nombres tratando los números como números: «sda» < «sdb», «nvme2n1» < «nvme10n1».
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (si, sj) = (i, j);
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let strip = |s: &[u8]| -> Vec<u8> {
                let z = s.iter().take_while(|c| **c == b'0').count();
                s[z.min(s.len().saturating_sub(1))..].to_vec()
            };
            let (na, nb) = (strip(&a[si..i]), strip(&b[sj..j]));
            let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(&nb));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            if a[i] != b[j] {
                return a[i].cmp(&b[j]);
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j)).then_with(|| a.cmp(b))
}

// --- Lectura tolerante de los campos: según la versión, lsblk da números y booleanos
// --- como tales o como texto.

fn text(node: &Value, key: &str) -> String {
    match node.get(key) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn number(node: &Value, key: &str) -> Option<u64> {
    match node.get(key)? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn flag(node: &Value, key: &str) -> bool {
    match node.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_u64().is_some_and(|v| v != 0),
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
        _ => false,
    }
}

/// Puntos de montaje: lista (con posibles `null`) o, en versiones antiguas, un solo texto.
fn mountpoints(node: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |v: &Value| {
        if let Value::String(s) = v {
            if !s.is_empty() && !out.iter().any(|m| m == s) {
                out.push(s.clone());
            }
        }
    };
    match node.get("mountpoints") {
        Some(Value::Array(list)) => list.iter().for_each(&mut add),
        Some(other) => add(other),
        None => {}
    }
    if let Some(v) = node.get("mountpoint") {
        add(v);
    }
    out
}

fn children(node: &Value) -> &[Value] {
    node.get("children").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn device_path(node: &Value, name: &str, kind: &str) -> String {
    let path = text(node, "path");
    if !path.is_empty() {
        return path;
    }
    // Sin columna PATH: los dispositivos del mapeador viven en /dev/mapper.
    if matches!(kind, "crypt" | "lvm" | "dm" | "mpath") {
        format!("/dev/mapper/{name}")
    } else {
        format!("/dev/{name}")
    }
}

/// Uso del sistema de archivos: lo que diga lsblk y, si falta y está montado, el sistema.
fn usage(node: &Value, mounts: &[String], host: &dyn Host) -> (Option<u64>, Option<u64>) {
    let (mut used, mut fs_size) = (number(node, "fsused"), number(node, "fssize"));
    if used.is_none() || fs_size.is_none() {
        if let Some((total, in_use)) = mounts.iter().find(|m| m.starts_with('/')).and_then(|m| host.usage(m)) {
            fs_size = fs_size.or(Some(total));
            used = used.or(Some(in_use));
        }
    }
    (used, fs_size)
}

/// Dispositivos que dependen de uno dado (cifrado abierto, LVM, RAID…), en una lista plana.
fn holders(nodes: &[&Value], host: &dyn Host, out: &mut Vec<Holder>) {
    for node in nodes {
        let name = text(node, "name");
        let kind = text(node, "type");
        let path = device_path(node, &name, &kind);
        if !out.iter().any(|h| h.path == path) {
            let mounts = mountpoints(node);
            let (used, fs_size) = usage(node, &mounts, host);
            out.push(Holder {
                path,
                name,
                kind,
                fs: text(node, "fstype"),
                label: text(node, "label"),
                size: number(node, "size").unwrap_or(0),
                mountpoints: mounts,
                used,
                fs_size,
            });
        }
        let below: Vec<&Value> = children(node).iter().collect();
        holders(&below, host, out);
    }
}

fn volume(node: &Value, dependents: &[&Value], host: &dyn Host) -> Volume {
    let mounts = mountpoints(node);
    let (used, fs_size) = usage(node, &mounts, host);
    let mut list = Vec::new();
    holders(dependents, host, &mut list);
    Volume { fs: text(node, "fstype"), label: text(node, "label"), uuid: text(node, "uuid"), mountpoints: mounts, used, fs_size, holders: list }
}

/// Código de tipo en minúsculas; los de MBR, con dos cifras: «0xc» → «0x0c».
fn normalize_type(code: &str) -> String {
    let c = code.trim().to_ascii_lowercase();
    if let Some(hex) = c.strip_prefix("0x") {
        if let Ok(v) = u32::from_str_radix(hex, 16) {
            return format!("0x{v:02x}");
        }
    }
    c
}

fn hex_flags(textual: &str) -> u64 {
    let digits = textual.trim();
    let digits = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")).unwrap_or(digits);
    u64::from_str_radix(digits, 16).unwrap_or(0)
}

/// Número de partición a partir del nombre: «nvme0n1p12» → 12.
fn trailing_number(name: &str) -> u32 {
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    name[name.len() - digits..].parse().unwrap_or(0)
}

fn bus_from(tran: &str, name: &str) -> Bus {
    match tran.to_ascii_lowercase().as_str() {
        "nvme" => Bus::Nvme,
        "sata" | "ata" => Bus::Sata,
        "usb" => Bus::Usb,
        "mmc" => Bus::Mmc,
        _ if name.starts_with("mmcblk") => Bus::Mmc,
        _ => Bus::Other,
    }
}

/// Memoria comprimida y discos en memoria: no son discos del usuario.
fn is_memory_device(name: &str) -> bool {
    let numbered = |prefix: &str| name.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
    numbered("zram") || numbered("ram")
}

/// Zonas de servicio de una memoria eMMC (arranque y claves): «mmcblk0boot1»,
/// «mmcblk0rpmb». No son discos del usuario.
fn is_card_service_area(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("mmcblk") else { return false };
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if rest.len() + "mmcblk".len() == name.len() {
        // Sin número de tarjeta no es un nombre de este tipo.
        return false;
    }
    match rest.strip_prefix("boot") {
        Some(n) => !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()),
        None => rest == "rpmb",
    }
}

/// Tipo de tabla deducido de los tipos de las particiones, para cuando lsblk no lo dice.
fn infer_table(parts: &[&Value]) -> Table {
    for p in parts {
        let code = text(p, "parttype");
        if code.starts_with("0x") || code.starts_with("0X") {
            return Table::Mbr;
        }
        if code.len() == 36 && code.bytes().filter(|b| *b == b'-').count() == 4 {
            return Table::Gpt;
        }
    }
    Table::None
}

fn disk_from(node: &Value, host: &dyn Host) -> Option<Disk> {
    let name = text(node, "name");
    let kind = text(node, "type");
    if name.is_empty() || !matches!(kind.as_str(), "disk" | "loop" | "rom") || is_memory_device(&name) || is_card_service_area(&name) {
        return None;
    }
    let size = number(node, "size").unwrap_or(0);
    if size == 0 {
        // Bucle sin conectar, lector de tarjetas vacío…
        return None;
    }
    let fs = text(node, "fstype");
    if kind == "rom" {
        // Un lector óptico vacío no da tamaño 0 (el núcleo informa de 1 GiB): solo se
        // lista si el sistema dice que hay disco o si se ve contenido en él.
        let loaded = host.has_media(&name) == Some(true) || !fs.is_empty() || !children(node).is_empty();
        if !loaded {
            return None;
        }
    }
    let mut read_only = flag(node, "ro") || kind == "rom";
    let mut image_file = None;
    if kind == "loop" {
        let backing = host.backing_file(&name);
        if fs == "squashfs" && read_only {
            // Paquetes del sistema montados como imagen: no son discos del usuario. Una
            // imagen de este formato que haya conectado el usuario sí se lista.
            let package = match &backing {
                Some(Some(file)) => file.starts_with("/var/lib/snapd/") || mountpoints(node).iter().any(|m| m.starts_with("/snap/") || m.starts_with("/var/lib/snapd/")),
                _ => true,
            };
            if package {
                return None;
            }
        }
        match backing {
            Some(None) => return None,
            Some(Some(file)) => image_file = Some(file),
            None => {}
        }
    }

    let sector = number(node, "log-sec").filter(|s| *s > 0).unwrap_or(512);
    let (parts, others): (Vec<&Value>, Vec<&Value>) = children(node).iter().partition(|c| text(c, "type") == "part");

    let mut table = match text(node, "pttype").to_ascii_lowercase().as_str() {
        "gpt" => Table::Gpt,
        "dos" => Table::Mbr,
        // Una versión antigua de lsblk no da el tipo de tabla: se deduce de las particiones.
        "" => infer_table(&parts),
        _ => Table::None,
    };
    if !fs.is_empty() && parts.is_empty() {
        // Formateado entero: el sector de arranque de FAT o NTFS se parece a una tabla MBR.
        table = Table::None;
    }
    if parts.is_empty() && others.iter().any(|o| children(o).iter().any(|c| text(c, "type") == "part")) {
        // Las particiones cuelgan de un dispositivo intermedio (varias rutas al mismo
        // disco, RAID…): la tabla es suya y este disco no se debe tocar por separado.
        table = Table::None;
        read_only = true;
    }
    if table == Table::None && !parts.is_empty() {
        // Tabla de un tipo que no se sabe modificar: se enseña, pero no se toca.
        read_only = true;
    }

    let mut partitions: Vec<Partition> = parts.iter().map(|p| partition_from(p, table, read_only, host)).collect();
    partitions.sort_by(|a, b| a.start.cmp(&b.start).then(a.number.cmp(&b.number)));
    fix_extended(&mut partitions, size, host);

    Some(Disk {
        path: device_path(node, &name, &kind),
        model: text(node, "model"),
        vendor: text(node, "vendor"),
        serial: text(node, "serial"),
        firmware: text(node, "rev"),
        bus: if kind == "loop" { Bus::Image } else { bus_from(&text(node, "tran"), &name) },
        size,
        sector,
        phys_sector: number(node, "phy-sec").filter(|s| *s > 0).unwrap_or(sector),
        table,
        removable: flag(node, "rm"),
        read_only,
        rotational: flag(node, "rota"),
        image_file,
        partitions,
        vol: volume(node, &others, host),
        demo: false,
        name,
    })
}

fn partition_from(node: &Value, table: Table, disk_read_only: bool, host: &dyn Host) -> Partition {
    let name = text(node, "name");
    let number = number(node, "partn").and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0).unwrap_or_else(|| trailing_number(&name));
    // START va siempre en sectores de 512 bytes, también en discos de 4 KiB.
    let start = self::number(node, "start").or_else(|| host.start_sector(&name)).unwrap_or(0).saturating_mul(512);
    let type_code = normalize_type(&text(node, "parttype"));
    let kind = if table != Table::Mbr {
        PartKind::Primary
    } else if matches!(type_code.as_str(), "0x05" | "0x0f" | "0x85") {
        PartKind::Extended
    } else if number >= 5 {
        PartKind::Logical
    } else {
        PartKind::Primary
    };
    let bootable = match table {
        Table::Mbr => hex_flags(&text(node, "partflags")) & 0x80 != 0,
        Table::Gpt => type_code == EFI_SYSTEM,
        Table::None => false,
    };
    let dependents: Vec<&Value> = children(node).iter().collect();
    Partition {
        path: device_path(node, &name, "part"),
        number,
        start,
        size: self::number(node, "size").unwrap_or(0),
        kind,
        type_name: type_name(&type_code, &text(node, "parttypename")),
        type_code,
        part_label: text(node, "partlabel"),
        part_uuid: text(node, "partuuid"),
        bootable,
        read_only: disk_read_only || flag(node, "ro"),
        vol: volume(node, &dependents, host),
        name,
    }
}

/// El núcleo solo expone 1 KiB de una partición extendida (un sector si son de 4 KiB).
/// Se recupera su tamaño real de la tabla. Si no se puede saber, se da por ocupado todo
/// lo que hay detrás de ella hasta la siguiente partición primaria o el final del disco:
/// así ese espacio nunca se ofrece como libre para una partición primaria, que podría
/// quedar encima de la extendida.
fn fix_extended(partitions: &mut [Partition], disk_size: u64, host: &dyn Host) {
    let Some(i) = partitions.iter().position(|p| p.kind == PartKind::Extended) else { return };
    let start = partitions[i].start;
    let mut size = partitions[i].size;
    let mut known = size > 4096;
    if let Some(real) = host.table_size(&partitions[i].name) {
        size = size.max(real);
        known = true;
    }
    let logical_end = partitions.iter().filter(|p| p.kind == PartKind::Logical).map(Partition::end).max().unwrap_or(0);
    size = size.max(logical_end.saturating_sub(start));
    if !known {
        let limit = partitions.iter().filter(|p| p.kind == PartKind::Primary && p.start > start).map(|p| p.start).min().unwrap_or(disk_size);
        size = size.max(limit.saturating_sub(start));
    }
    if disk_size > start {
        size = size.min(disk_size - start);
    }
    partitions[i].size = size;
}

// ---------------------------------------------------------------------------------------
// Discos de demostración
// ---------------------------------------------------------------------------------------

/// `name` es el nombre del dispositivo de la partición: «sda1», «nvme0n1p2».
fn demo_part(name: &str, start: u64, size: u64, type_code: &str, fs: &str, label: &str) -> Partition {
    let name = name.to_string();
    let number = trailing_number(&name);
    Partition {
        path: format!("/dev/demo/{name}"),
        name,
        number,
        start,
        size,
        kind: PartKind::Primary,
        type_code: type_code.to_string(),
        type_name: type_name(type_code, ""),
        vol: Volume { fs: fs.to_string(), label: label.to_string(), ..Default::default() },
        ..Default::default()
    }
}

fn demo_mounted(mut p: Partition, mountpoint: &str, used: u64) -> Partition {
    p.vol.mountpoints = vec![mountpoint.to_string()];
    // Un sistema de archivos ocupa algo menos que su partición.
    let fs_size = p.size - p.size / 64;
    p.vol.fs_size = Some(fs_size);
    p.vol.used = Some(used.min(fs_size));
    p
}

/// Tres discos ficticios para enseñar el programa sin tocar nada: un disco interno con
/// el sistema, un disco de datos con espacio sin asignar y una memoria USB. Sus rutas no
/// existen y llevan `demo: true`, así que ninguna operación los toca. Los nombres de
/// modelo y las etiquetas salen en el idioma actual: la interfaz vuelve a pedir los
/// discos cuando cambia el idioma.
pub fn demo_disks() -> Vec<Disk> {
    const EFI: &str = EFI_SYSTEM;
    const LINUX: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
    const HOME: &str = "933ac7e1-2eb4-4f13-b844-0e14e2aef915";
    const SWAP: &str = "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f";
    const DATA: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";

    // Disco interno NVMe de 512 GB con el sistema.
    let mut efi = demo_mounted(demo_part("nvme0n1p1", MIB, 512 * MIB, EFI, "vfat", ""), "/boot/efi", 6 * MIB);
    efi.bootable = true;
    efi.part_label = "EFI".into();
    let mut root = demo_mounted(demo_part("nvme0n1p2", 513 * MIB, 120 * GIB, LINUX, "ext4", ""), "/", 38 * GIB);
    root.part_label = t("Sistema").into();
    let home = demo_mounted(demo_part("nvme0n1p3", 513 * MIB + 120 * GIB, 340 * GIB, HOME, "ext4", t("Personal")), "/home", 187 * GIB);
    let mut swap = demo_part("nvme0n1p4", 513 * MIB + 460 * GIB, 16 * GIB, SWAP, "swap", "");
    swap.vol.mountpoints = vec!["[SWAP]".into()];
    let internal = Disk {
        path: "/dev/demo/nvme0n1".into(),
        name: "nvme0n1".into(),
        model: t("Nova NV512 de demostración").into(),
        serial: "DEMO0001".into(),
        firmware: "1.0".into(),
        bus: Bus::Nvme,
        size: 512_110_190_592,
        table: Table::Gpt,
        partitions: vec![efi, root, home, swap],
        demo: true,
        ..Default::default()
    };

    // Disco de datos SATA de 2 TB, giratorio, con un hueco sin asignar.
    // Cada volumen se monta en una carpeta con el nombre de su etiqueta.
    let labelled = |part: Partition, used: u64| {
        let folder = format!("/media/demo/{}", part.vol.label);
        demo_mounted(part, &folder, used)
    };
    let media = labelled(demo_part("sda1", MIB, 900 * GIB, DATA, "ntfs", t("Multimedia")), 612 * GIB);
    let backup = labelled(demo_part("sda2", MIB + 900 * GIB, 600 * GIB, LINUX, "ext4", t("Copias")), 233 * GIB);
    let data = Disk {
        path: "/dev/demo/sda".into(),
        name: "sda".into(),
        model: t("Nova HD2000 de demostración").into(),
        serial: "DEMO0002".into(),
        firmware: "2.1".into(),
        bus: Bus::Sata,
        size: 2_000_398_934_016,
        phys_sector: 4096,
        table: Table::Gpt,
        rotational: true,
        partitions: vec![media, backup],
        demo: true,
        ..Default::default()
    };

    // Memoria USB de 32 GB con tabla MBR y una partición FAT32.
    let mut stick = labelled(demo_part("sdb1", MIB, 28 * GIB, "0x0c", "vfat", t("FOTOS")), 9 * GIB + 300 * MIB);
    stick.bootable = true;
    let usb = Disk {
        path: "/dev/demo/sdb".into(),
        name: "sdb".into(),
        model: t("Memoria USB de demostración").into(),
        serial: "DEMO0003".into(),
        firmware: "1.00".into(),
        bus: Bus::Usb,
        size: 30_752_636_928,
        table: Table::Mbr,
        removable: true,
        partitions: vec![stick],
        demo: true,
        ..Default::default()
    };

    vec![internal, data, usb]
}

// ---------------------------------------------------------------------------------------
// Programas instalados
// ---------------------------------------------------------------------------------------

/// Programas del sistema que DiskNova puede usar y el paquete que trae cada uno.
const PROGRAMS: [(&str, &str); 44] = [
    ("lsblk", "util-linux"),
    ("blkid", "util-linux"),
    ("sfdisk", "fdisk"),
    ("partx", "util-linux"),
    ("blockdev", "util-linux"),
    ("wipefs", "util-linux"),
    ("mkswap", "util-linux"),
    ("swapon", "mount"),
    ("swapoff", "mount"),
    ("swaplabel", "util-linux"),
    ("umount", "mount"),
    ("sync", "coreutils"),
    ("partprobe", "parted"),
    ("udevadm", "udev"),
    ("mkfs.ext4", "e2fsprogs"),
    ("mkfs.ext3", "e2fsprogs"),
    ("mkfs.ext2", "e2fsprogs"),
    ("e2fsck", "e2fsprogs"),
    ("resize2fs", "e2fsprogs"),
    ("e2label", "e2fsprogs"),
    ("tune2fs", "e2fsprogs"),
    ("mkfs.vfat", "dosfstools"),
    ("mkfs.fat", "dosfstools"),
    ("fsck.fat", "dosfstools"),
    ("fsck.vfat", "dosfstools"),
    ("fatlabel", "dosfstools"),
    ("mkfs.exfat", "exfatprogs"),
    ("fsck.exfat", "exfatprogs"),
    ("exfatlabel", "exfatprogs"),
    ("mkfs.ntfs", "ntfs-3g"),
    ("ntfsresize", "ntfs-3g"),
    ("ntfsfix", "ntfs-3g"),
    ("ntfslabel", "ntfs-3g"),
    ("mkfs.btrfs", "btrfs-progs"),
    ("btrfs", "btrfs-progs"),
    ("mkfs.xfs", "xfsprogs"),
    ("xfs_repair", "xfsprogs"),
    ("xfs_db", "xfsprogs"),
    ("xfs_admin", "xfsprogs"),
    ("xfs_growfs", "xfsprogs"),
    ("smartctl", "smartmontools"),
    ("udisksctl", "udisks2"),
    ("pkexec", "pkexec"),
    ("xdg-open", "xdg-utils"),
];

/// Qué programas del sistema hay instalados, mirado una sola vez.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tools {
    present: BTreeSet<String>,
}

impl Tools {
    /// Busca en las carpetas del sistema todos los programas que DiskNova puede usar.
    pub fn detect() -> Tools {
        Tools { present: PROGRAMS.iter().filter(|(p, _)| runner::find_program(p).is_some()).map(|(p, _)| p.to_string()).collect() }
    }

    /// Indica si el programa está instalado. Los que no están en la lista de conocidos
    /// se buscan en el momento.
    pub fn has(&self, program: &str) -> bool {
        if PROGRAMS.iter().any(|(p, _)| *p == program) {
            self.present.contains(program)
        } else {
            runner::find_program(program).is_some()
        }
    }

    /// Paquete que hay que instalar para tener un programa.
    pub fn package(program: &str) -> Option<&'static str> {
        PROGRAMS.iter().find(|(p, _)| *p == program).map(|(_, pkg)| *pkg)
    }

    /// Frase para el usuario cuando falta un programa.
    pub fn install_hint(program: &str) -> String {
        match Tools::package(program) {
            Some(pkg) => tr!("Falta el programa «{program}». Instala el paquete {package}.", program = program, package = pkg),
            None => tr!("Falta el programa «{program}».", program = program),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Puntos de montaje y espacio
// ---------------------------------------------------------------------------------------

/// Un sistema de archivos montado.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mount {
    /// Origen: «/dev/nvme0n1p2», «tmpfs», «servidor:/carpeta»…
    pub device: String,
    pub mountpoint: String,
    pub fstype: String,
    /// Opciones del montaje y del sistema de archivos, sin repetir: «rw», «relatime»…
    pub options: Vec<String>,
    /// Carpeta del sistema de archivos que se ve en el punto de montaje; «/» si es entero.
    pub root: String,
    /// Número de dispositivo «mayor:menor» («259:2»). Identifica el dispositivo aunque
    /// el origen no sea una ruta que exista, como «/dev/root».
    pub dev: String,
}

impl Mount {
    pub fn read_only(&self) -> bool {
        self.options.iter().any(|o| o == "ro")
    }
    /// El sistema en marcha depende de este punto de montaje.
    pub fn system(&self) -> bool {
        CRITICAL_MOUNTS.contains(&self.mountpoint.as_str())
    }
}

/// Sistemas de archivos montados ahora mismo, en el orden en que se montaron.
pub fn mounts() -> Vec<Mount> {
    std::fs::read("/proc/self/mountinfo").map(|bytes| parse_mountinfo(&String::from_utf8_lossy(&bytes))).unwrap_or_default()
}

/// Interpreta el contenido de `/proc/self/mountinfo`.
pub fn parse_mountinfo(content: &str) -> Vec<Mount> {
    let mut out = Vec::new();
    for line in content.lines() {
        // id padre mayor:menor raíz punto opciones [campos opcionales…] - tipo origen opciones
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let left: Vec<&str> = left.split(' ').collect();
        let right: Vec<&str> = right.split(' ').collect();
        if left.len() < 6 || right.len() < 2 {
            continue;
        }
        let mut options: Vec<String> = Vec::new();
        for o in left[5].split(',').chain(right.get(2).copied().unwrap_or("").split(',')) {
            if !o.is_empty() && !options.iter().any(|x| x == o) {
                options.push(o.to_string());
            }
        }
        out.push(Mount { device: unescape_mount(right[1]), mountpoint: unescape_mount(left[4]), fstype: right[0].to_string(), options, root: unescape_mount(left[3]), dev: left[2].to_string() });
    }
    out
}

/// Deshace las secuencias «\040» (espacio), «\011», «\012» y «\134» de mountinfo.
fn unescape_mount(field: &str) -> String {
    let b = field.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            let v = (b[i + 1] - b'0') as u32 * 64 + (b[i + 2] - b'0') as u32 * 8 + (b[i + 3] - b'0') as u32;
            if v <= 255 {
                out.push(v as u8);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct FsStat {
    total: u64,
    /// Bloques libres, incluidos los reservados al administrador.
    free: u64,
    /// Espacio que puede usar un usuario normal.
    available: u64,
}

fn statvfs_raw(path: &str) -> Option<FsStat> {
    let c_path = std::ffi::CString::new(path).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c_path` es una cadena C válida y `st` apunta a memoria reservada del
    // tamaño de `libc::statvfs`, que la llamada rellena si devuelve 0.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), st.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: la llamada ha terminado bien, así que la estructura está inicializada.
    let st = unsafe { st.assume_init() };
    let unit = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
    Some(FsStat {
        total: (st.f_blocks as u64).saturating_mul(unit),
        free: (st.f_bfree as u64).saturating_mul(unit),
        available: (st.f_bavail as u64).saturating_mul(unit),
    })
}

/// Tamaño total y espacio disponible para el usuario, en bytes, del sistema de archivos
/// que contiene `path`. `None` si la ruta no existe o no se puede consultar.
pub fn statvfs(path: &str) -> Option<(u64, u64)> {
    statvfs_raw(path).map(|s| (s.total, s.available))
}

// ---------------------------------------------------------------------------------------
// Montar, desmontar, expulsar e imágenes (como usuario, con udisksctl)
// ---------------------------------------------------------------------------------------

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn udisks(list: &[&str]) -> Result<Output, String> {
    let path = runner::find_program("udisksctl")
        .ok_or_else(|| tr!("Falta el servicio de discos del sistema (programa «udisksctl»). Instala el paquete udisks2."))?;
    runner::run_process(&path, &args(list), None, &mut |_| {})
}

/// Comprueba que el texto es la ruta de un dispositivo conectado.
fn check_device(device: &str) -> Result<(), String> {
    let valid = device.starts_with("/dev/") && device.len() > 5 && !device.split('/').any(|s| s == "..") && !device.chars().any(char::is_control);
    if !valid {
        return Err(tr!("«{device}» no es un dispositivo válido.", device = device));
    }
    if !Path::new(device).exists() {
        return Err(tr!("{device} ya no está conectado.", device = device));
    }
    Ok(())
}

/// Nombre del dispositivo para el núcleo: «/dev/mapper/datos» → «dm-3».
fn kernel_name(device: &str) -> String {
    let real = std::fs::canonicalize(device).unwrap_or_else(|_| Path::new(device).to_path_buf());
    real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// De todos los montajes, los de los dispositivos `names` (nombres del núcleo). Se
/// reconocen por el nombre del origen y también por el número de dispositivo (`numbers`:
/// pares «mayor:menor» y nombre), porque el origen no siempre es una ruta que exista
/// (la raíz puede figurar como «/dev/root»). En ese caso se devuelve con la ruta real
/// del dispositivo como origen.
fn select_mounts(all: Vec<Mount>, names: &[String], numbers: &[(String, String)], kernel: &dyn Fn(&str) -> String) -> Vec<Mount> {
    all.into_iter()
        .filter_map(|mut m| {
            if m.device.starts_with("/dev/") && names.contains(&kernel(&m.device)) {
                return Some(m);
            }
            let (_, name) = numbers.iter().find(|(number, _)| !m.dev.is_empty() && *number == m.dev)?;
            m.device = format!("/dev/{name}");
            Some(m)
        })
        .collect()
}

/// Montajes de alguno de los dispositivos dados (nombres del núcleo).
fn mounts_of(names: &[String]) -> Vec<Mount> {
    let numbers: Vec<(String, String)> =
        names.iter().filter_map(|n| read_trimmed(&format!("/sys/class/block/{}/dev", sys_name(n))).map(|d| (d, n.clone()))).collect();
    select_mounts(mounts(), names, &numbers, &kernel_name)
}

/// Dispositivos usados ahora mismo como memoria de intercambio (nombres del núcleo).
fn active_swaps() -> Vec<String> {
    let text = std::fs::read_to_string("/proc/swaps").unwrap_or_default();
    text.lines().skip(1).filter_map(|l| l.split_whitespace().next()).filter(|p| p.starts_with("/dev/")).map(|p| kernel_name(&unescape_mount(p))).collect()
}

/// El dispositivo y todo lo que depende de él: sus particiones y lo que haya abierto
/// encima (cifrado, LVM, RAID), de dentro afuera.
fn device_tree(name: &str) -> Vec<String> {
    fn visit(name: &str, out: &mut Vec<String>) {
        if out.iter().any(|n| n == name) || out.len() > 4096 {
            return;
        }
        out.push(name.to_string());
        let base = format!("/sys/class/block/{}", sys_name(name));
        let mut below: Vec<String> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&base) {
            for e in entries.flatten() {
                if e.path().join("partition").is_file() {
                    below.push(e.file_name().to_string_lossy().replace('!', "/"));
                }
            }
        }
        if let Ok(entries) = std::fs::read_dir(format!("{base}/holders")) {
            below.extend(entries.flatten().map(|e| e.file_name().to_string_lossy().replace('!', "/")));
        }
        below.sort_by(|a, b| natural_cmp(a, b));
        for b in below {
            visit(&b, out);
        }
    }
    let mut out = Vec::new();
    visit(name, &mut out);
    out
}

/// Dispositivos del árbol que tienen un volumen cifrado abierto encima.
fn unlocked_containers(tree: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for name in tree {
        let Ok(entries) = std::fs::read_dir(format!("/sys/class/block/{}/holders", sys_name(name))) else { continue };
        for e in entries.flatten() {
            let holder = e.file_name().to_string_lossy().into_owned();
            let uuid = read_trimmed(&format!("/sys/class/block/{holder}/dm/uuid")).unwrap_or_default();
            if uuid.starts_with("CRYPT-") && !out.contains(name) {
                out.push(name.clone());
            }
        }
    }
    out
}

/// Tipo de fallo de udisks, a partir de su mensaje (siempre en inglés: se ejecuta con LC_ALL=C).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Dismissed,
    NotAuthorized,
    /// El sistema lo impide y no es cuestión de autorizarse (permisos de un archivo…).
    Denied,
    Busy,
    AlreadyMounted,
    NotMounted,
    Gone,
    NotMountable,
    UnknownFs,
    Damaged,
    NoService,
    TimedOut,
    NotSupported,
    Other,
}

/// Línea del mensaje que lleva el error (el programa puede escribir avisos alrededor).
fn error_line(message: &str) -> &str {
    let lines: Vec<&str> = message.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines
        .iter()
        .rfind(|l| l.contains("GDBus.Error:"))
        .or_else(|| lines.iter().rfind(|l| l.starts_with("Error")))
        .or(lines.last())
        .copied()
        .unwrap_or("")
}

/// Nombre del error que da el servicio («NotMounted» en «GDBus.Error:….Error.NotMounted: …»)
/// y el texto que le sigue. Se toma el primero de la línea: va antes de cualquier ruta
/// o etiqueta de volumen, que podrían contener un texto parecido.
fn service_error(line: &str) -> Option<(&str, &str)> {
    let rest = &line[line.find("GDBus.Error:")? + "GDBus.Error:".len()..];
    let (full, detail) = rest.split_once(':').unwrap_or((rest, ""));
    let name = full.trim().rsplit('.').next().unwrap_or("");
    (!name.is_empty()).then_some((name, detail.trim()))
}

fn failure_by_name(name: &str) -> Option<Failure> {
    Some(match name.to_ascii_lowercase().as_str() {
        "notauthorizeddismissed" => Failure::Dismissed,
        "notauthorized" | "notauthorizedcanobtain" | "accessdenied" | "authfailed" => Failure::NotAuthorized,
        "alreadymounted" => Failure::AlreadyMounted,
        "notmounted" => Failure::NotMounted,
        "devicebusy" | "alreadyunmounting" => Failure::Busy,
        "timedout" | "timeout" | "noreply" => Failure::TimedOut,
        "notsupported" => Failure::NotSupported,
        "serviceunknown" | "namehasnoowner" => Failure::NoService,
        _ => return None,
    })
}

fn classify(message: &str) -> Failure {
    let line = error_line(message);
    // 1. El nombre del error, si el servicio da uno concreto.
    let service = service_error(line);
    if let Some(found) = service.and_then(|(name, _)| failure_by_name(name)) {
        return found;
    }
    // 2. El principio de la línea, que escribe el propio programa.
    let head = line.to_ascii_lowercase();
    if head.starts_with("error connecting to the udisks daemon") {
        return Failure::NoService;
    }
    if head.starts_with("error looking up object") {
        return Failure::Gone;
    }
    // 3. El motivo, que va al final, tras los últimos dos puntos. Lo anterior puede
    // llevar rutas de archivos y carpetas con el nombre que el usuario haya puesto a un
    // volumen, y no se mira para no confundirlo con el motivo.
    let detail = service.map(|(_, d)| d).unwrap_or(line);
    let m = detail.rsplit_once(": ").map(|(_, tail)| tail).unwrap_or(detail).to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| m.contains(n));
    if has(&["authentication dialog was dismissed"]) {
        Failure::Dismissed
    } else if has(&["not authorized"]) {
        Failure::NotAuthorized
    } else if has(&["permission denied", "operation not permitted"]) {
        Failure::Denied
    } else if has(&["already mounted"]) {
        Failure::AlreadyMounted
    } else if has(&["not mounted"]) {
        Failure::NotMounted
    } else if has(&["target is busy", "device or resource busy", "device is busy", "resource busy", "still in use"]) {
        Failure::Busy
    } else if has(&["name has no owner", "could not connect", "was not provided by any .service"]) {
        Failure::NoService
    } else if has(&["no such device", "no such file or directory", "no medium found"]) {
        Failure::Gone
    } else if has(&["unknown filesystem type"]) {
        Failure::UnknownFs
    } else if has(&["wrong fs type", "bad superblock", "can't read superblock", "structure needs cleaning", "input/output error"]) {
        Failure::Damaged
    } else if has(&["not a mountable filesystem", "is not a filesystem", "no filesystem"]) {
        Failure::NotMountable
    } else if has(&["timed out"]) {
        Failure::TimedOut
    } else if has(&["not supported", "no usb device", "is not a drive", "not hot-pluggable", "cannot be powered off"]) {
        Failure::NotSupported
    } else {
        Failure::Other
    }
}

/// Mensaje del programa sin los prefijos internos del servicio.
fn clean_message(message: &str) -> String {
    let mut line = error_line(message).to_string();
    while let Some(pos) = line.find("GDBus.Error:") {
        let rest = &line[pos + "GDBus.Error:".len()..];
        line = rest.split_once(": ").map(|(_, r)| r).unwrap_or(rest).trim().to_string();
    }
    line
}

/// Lo que se estaba haciendo cuando falló el servicio de discos. Cada acción tiene sus
/// propias frases completas, para que se puedan traducir sin recomponerlas por trozos.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Mount,
    Unmount,
    /// Cerrar el volumen cifrado que hay abierto sobre el dispositivo.
    Lock,
    Eject,
    /// Conectar una imagen: el «dispositivo» es el nombre del archivo, ya entre comillas.
    Attach,
    Detach,
}

/// Explica al usuario por qué ha fallado una acción y qué puede hacer.
fn explain(action: Action, device: &str, message: &str) -> String {
    match classify(message) {
        Failure::Dismissed => match action {
            Action::Mount => tr!("No se ha podido montar {device}: se ha cancelado la autorización.", device = device),
            Action::Unmount => tr!("No se ha podido desmontar {device}: se ha cancelado la autorización.", device = device),
            Action::Lock => tr!("No se ha podido cerrar el volumen cifrado de {device}: se ha cancelado la autorización.", device = device),
            Action::Eject => tr!("No se ha podido expulsar {device}: se ha cancelado la autorización.", device = device),
            Action::Attach => tr!("No se ha podido conectar la imagen {device}: se ha cancelado la autorización.", device = device),
            Action::Detach => tr!("No se ha podido desconectar la imagen {device}: se ha cancelado la autorización.", device = device),
        },
        Failure::NotAuthorized => match action {
            Action::Mount => tr!("No tienes permiso para montar {device}. Escribe la contraseña de administrador cuando se pida o habla con quien administra el equipo.", device = device),
            Action::Unmount => tr!("No tienes permiso para desmontar {device}. Escribe la contraseña de administrador cuando se pida o habla con quien administra el equipo.", device = device),
            Action::Lock => tr!("No tienes permiso para cerrar el volumen cifrado de {device}. Escribe la contraseña de administrador cuando se pida o habla con quien administra el equipo.", device = device),
            Action::Eject => tr!("No tienes permiso para expulsar {device}. Escribe la contraseña de administrador cuando se pida o habla con quien administra el equipo.", device = device),
            Action::Attach => tr!("No tienes permiso para conectar la imagen {device}. Escribe la contraseña de administrador cuando se pida o habla con quien administra el equipo.", device = device),
            Action::Detach => tr!("No tienes permiso para desconectar la imagen {device}. Escribe la contraseña de administrador cuando se pida o habla con quien administra el equipo.", device = device),
        },
        Failure::Denied => match action {
            Action::Mount => tr!("No se ha podido montar {device}: el sistema no lo permite (permiso denegado).", device = device),
            Action::Unmount => tr!("No se ha podido desmontar {device}: el sistema no lo permite (permiso denegado).", device = device),
            Action::Lock => tr!("No se ha podido cerrar el volumen cifrado de {device}: el sistema no lo permite (permiso denegado).", device = device),
            Action::Eject => tr!("No se ha podido expulsar {device}: el sistema no lo permite (permiso denegado).", device = device),
            Action::Attach => tr!("No se ha podido conectar la imagen {device}: el sistema no lo permite (permiso denegado).", device = device),
            Action::Detach => tr!("No se ha podido desconectar la imagen {device}: el sistema no lo permite (permiso denegado).", device = device),
        },
        Failure::Busy => tr!("{device} está en uso. Cierra los programas y las ventanas que tengan abiertos archivos suyos y vuelve a intentarlo.", device = device),
        Failure::AlreadyMounted => tr!("{device} ya está montado.", device = device),
        Failure::NotMounted => tr!("{device} no está montado.", device = device),
        Failure::Gone => tr!("{device} ya no está conectado o no tiene ningún medio. Actualiza la lista de discos.", device = device),
        Failure::NotMountable => tr!("{device} no contiene un sistema de archivos que se pueda montar. Si está cifrado, desbloquéalo antes; si está vacío, formatéalo.", device = device),
        Failure::UnknownFs => {
            tr!("El sistema no sabe leer el formato de {device}. Puede que falte instalar su soporte (por ejemplo, los paquetes ntfs-3g o exfatprogs).", device = device)
        }
        Failure::Damaged => match action {
            Action::Mount => tr!("No se ha podido montar {device}: el sistema de archivos parece dañado. Prueba a comprobarlo y repararlo.", device = device),
            Action::Unmount => tr!("No se ha podido desmontar {device}: el sistema de archivos parece dañado. Prueba a comprobarlo y repararlo.", device = device),
            Action::Lock => tr!("No se ha podido cerrar el volumen cifrado de {device}: el sistema de archivos parece dañado. Prueba a comprobarlo y repararlo.", device = device),
            Action::Eject => tr!("No se ha podido expulsar {device}: el sistema de archivos parece dañado. Prueba a comprobarlo y repararlo.", device = device),
            Action::Attach => tr!("No se ha podido conectar la imagen {device}: el sistema de archivos parece dañado. Prueba a comprobarlo y repararlo.", device = device),
            Action::Detach => tr!("No se ha podido desconectar la imagen {device}: el sistema de archivos parece dañado. Prueba a comprobarlo y repararlo.", device = device),
        },
        Failure::NoService => tr!("El servicio de discos del sistema (udisks2) no responde. Comprueba que está instalado y en marcha."),
        Failure::TimedOut => match action {
            Action::Mount => tr!("No se ha podido montar {device}: el dispositivo ha tardado demasiado en responder. Vuelve a intentarlo.", device = device),
            Action::Unmount => tr!("No se ha podido desmontar {device}: el dispositivo ha tardado demasiado en responder. Vuelve a intentarlo.", device = device),
            Action::Lock => tr!("No se ha podido cerrar el volumen cifrado de {device}: el dispositivo ha tardado demasiado en responder. Vuelve a intentarlo.", device = device),
            Action::Eject => tr!("No se ha podido expulsar {device}: el dispositivo ha tardado demasiado en responder. Vuelve a intentarlo.", device = device),
            Action::Attach => tr!("No se ha podido conectar la imagen {device}: el dispositivo ha tardado demasiado en responder. Vuelve a intentarlo.", device = device),
            Action::Detach => tr!("No se ha podido desconectar la imagen {device}: el dispositivo ha tardado demasiado en responder. Vuelve a intentarlo.", device = device),
        },
        Failure::NotSupported => match action {
            Action::Mount => tr!("No se ha podido montar {device}: el dispositivo no lo admite.", device = device),
            Action::Unmount => tr!("No se ha podido desmontar {device}: el dispositivo no lo admite.", device = device),
            Action::Lock => tr!("No se ha podido cerrar el volumen cifrado de {device}: el dispositivo no lo admite.", device = device),
            Action::Eject => tr!("No se ha podido expulsar {device}: el dispositivo no lo admite.", device = device),
            Action::Attach => tr!("No se ha podido conectar la imagen {device}: el dispositivo no lo admite.", device = device),
            Action::Detach => tr!("No se ha podido desconectar la imagen {device}: el dispositivo no lo admite.", device = device),
        },
        Failure::Other => {
            let detail = clean_message(message);
            if detail.is_empty() {
                match action {
                    Action::Mount => tr!("No se ha podido montar {device}.", device = device),
                    Action::Unmount => tr!("No se ha podido desmontar {device}.", device = device),
                    Action::Lock => tr!("No se ha podido cerrar el volumen cifrado de {device}.", device = device),
                    Action::Eject => tr!("No se ha podido expulsar {device}.", device = device),
                    Action::Attach => tr!("No se ha podido conectar la imagen {device}.", device = device),
                    Action::Detach => tr!("No se ha podido desconectar la imagen {device}.", device = device),
                }
            } else {
                match action {
                    Action::Mount => tr!("No se ha podido montar {device}: {detail}", device = device, detail = detail),
                    Action::Unmount => tr!("No se ha podido desmontar {device}: {detail}", device = device, detail = detail),
                    Action::Lock => tr!("No se ha podido cerrar el volumen cifrado de {device}: {detail}", device = device, detail = detail),
                    Action::Eject => tr!("No se ha podido expulsar {device}: {detail}", device = device, detail = detail),
                    Action::Attach => tr!("No se ha podido conectar la imagen {device}: {detail}", device = device, detail = detail),
                    Action::Detach => tr!("No se ha podido desconectar la imagen {device}: {detail}", device = device, detail = detail),
                }
            }
        }
    }
}

/// Carpeta de un mensaje «Mounted /dev/sdb1 at /media/usuario/DATOS».
fn parse_mounted_at(output: &str) -> Option<String> {
    let line = output.lines().find(|l| l.trim_start().starts_with("Mounted "))?;
    // Sin recortar espacios: el nombre de la carpeta puede acabar en uno.
    let path = line.split_once(" at ")?.1;
    let path = match path.strip_suffix('.') {
        // Algunas versiones terminan la frase con un punto.
        Some(short) if !Path::new(path).is_dir() => short,
        _ => path,
    };
    path.starts_with('/').then(|| path.to_string())
}

/// Carpeta de un mensaje «… is already mounted at `/media/usuario/DATOS'.».
fn parse_already_mounted(message: &str) -> Option<String> {
    let rest = message.split_once("already mounted at ")?.1.trim();
    let rest = rest.lines().next().unwrap_or(rest).trim();
    let rest = rest.strip_suffix('.').unwrap_or(rest);
    let path = rest.trim_matches(|c| matches!(c, '`' | '\'' | '"' | '‘' | '’'));
    path.starts_with('/').then(|| path.to_string())
}

/// Dispositivo de un mensaje «Mapped file /ruta/disco.img as /dev/loop7.».
fn parse_mapped(output: &str) -> Option<String> {
    let line = output.lines().find(|l| l.trim_start().starts_with("Mapped file "))?;
    let dev = line.rsplit_once(" as ")?.1.trim().trim_end_matches('.');
    (dev.starts_with("/dev/") && dev.len() > 5).then(|| dev.to_string())
}

/// Primer punto de montaje del dispositivo, si está montado.
fn mountpoint_of(device: &str) -> Option<String> {
    mounts_of(&[kernel_name(device)]).into_iter().next().map(|m| m.mountpoint)
}

/// Monta el volumen en una carpeta del usuario y devuelve el punto de montaje. Si ya
/// estaba montado, devuelve dónde. Puede tardar si el sistema pide autorización: no debe
/// llamarse desde el hilo de la interfaz.
pub fn mount(device: &str) -> Result<String, String> {
    check_device(device)?;
    let name = kernel_name(device);
    if active_swaps().contains(&name) || detected_fs(&name).as_deref() == Some("swap") {
        return Err(tr!("{device} es memoria de intercambio: no contiene archivos y no se puede montar.", device = device));
    }
    let out = udisks(&["mount", "-b", device])?;
    if out.ok() {
        // Lo que dice el sistema es más fiable que el texto del programa.
        return mountpoint_of(device)
            .or_else(|| parse_mounted_at(&out.stdout))
            .ok_or_else(|| tr!("{device} se ha montado, pero no se ha podido averiguar en qué carpeta. Actualiza la lista de discos.", device = device));
    }
    let message = out.message();
    if classify(&message) == Failure::AlreadyMounted {
        if let Some(path) = mountpoint_of(device).or_else(|| parse_already_mounted(&message)) {
            return Ok(path);
        }
    }
    Err(explain(Action::Mount, device, &message))
}

/// Como `mount`, pero si el volumen no se puede montar para escribir lo intenta en solo
/// lectura, que es lo que permite al menos ver y copiar su contenido. Pasa con sistemas
/// de archivos que no se cerraron bien (Windows hibernado o apagado a medias, un ext4 con
/// el diario pendiente) y con adaptadores USB que rechazan órdenes de escritura.
/// Devuelve el punto de montaje y, si quedó en solo lectura, una nota para el usuario.
pub fn mount_or_read_only(device: &str) -> Result<(String, Option<String>), String> {
    let first = match mount(device) {
        Ok(path) => return Ok((path, None)),
        Err(e) => e,
    };
    let name = kernel_name(device);
    let fs = detected_fs(&name).unwrap_or_default();
    // «noload» evita reproducir el diario de ext3/ext4, que exigiría escribir en el disco.
    let attempts: &[&str] = if fs.starts_with("ext") { &["ro", "ro,noload"] } else { &["ro"] };
    for options in attempts {
        let Ok(out) = udisks(&["mount", "-b", device, "-o", options]) else { break };
        if out.ok() {
            if let Some(path) = mountpoint_of(device).or_else(|| parse_mounted_at(&out.stdout)) {
                let note = tr!("Montado en solo lectura: el volumen no admite escritura ahora mismo (no se cerró bien la última vez o el adaptador rechaza las escrituras). Puedes ver y copiar su contenido.");
                return Ok((path, Some(note)));
            }
        }
    }
    Err(first)
}

/// Motivo por el que un volumen no se puede desmontar, si lo hay. `mounted` son los
/// montajes del propio dispositivo y `swaps` los nombres de los intercambios activos.
fn unmount_blocker(device: &str, name: &str, mounted: &[Mount], swaps: &[String]) -> Option<String> {
    if swaps.iter().any(|s| s == name) {
        return Some(tr!("{device} se está usando como memoria de intercambio y no se puede desmontar desde aquí.", device = device));
    }
    mounted.iter().find(|m| m.system()).map(|m| tr!("{device} está montado en «{mountpoint}» y el sistema lo necesita para funcionar: no se puede desmontar.", device = device, mountpoint = m.mountpoint))
}

/// Aviso para cuando se pide desmontar un disco o un contenedor que no está montado
/// como tal, pero sí lo están volúmenes suyos (`below`).
fn still_mounted_below(device: &str, below: &[Mount]) -> Option<String> {
    let mut places: Vec<&str> = Vec::new();
    for m in below {
        if !places.contains(&m.mountpoint.as_str()) {
            places.push(&m.mountpoint);
        }
    }
    if places.is_empty() {
        return None;
    }
    let list = places.iter().map(|p| format!("«{p}»")).collect::<Vec<_>>().join(", ");
    Some(tr!("{device} no está montado como tal, pero tiene volúmenes montados ({list}). Desmóntalos uno a uno.", device = device, list = list))
}

/// Desmonta el volumen de todos sus puntos de montaje. Si no estaba montado, no hace
/// nada. Solo actúa sobre el propio volumen: si se indica un disco con particiones
/// montadas, avisa en lugar de darlo por desmontado.
pub fn unmount(device: &str) -> Result<(), String> {
    check_device(device)?;
    let name = kernel_name(device);
    if let Some(reason) = unmount_blocker(device, &name, &mounts_of(std::slice::from_ref(&name)), &active_swaps()) {
        return Err(reason);
    }
    // Un mismo volumen puede estar montado en varias carpetas: se repite hasta soltarlas todas.
    for _ in 0..64 {
        let out = udisks(&["unmount", "-b", device])?;
        if !out.ok() {
            let message = out.message();
            let nothing_mounted = match classify(&message) {
                Failure::NotMounted => true,
                Failure::NotMountable => mountpoint_of(device).is_none(),
                _ => false,
            };
            if !nothing_mounted {
                return Err(explain(Action::Unmount, device, &message));
            }
            return match still_mounted_below(device, &mounts_of(&device_tree(&name))) {
                Some(warning) => Err(warning),
                None => Ok(()),
            };
        }
        if mountpoint_of(device).is_none() {
            return Ok(());
        }
    }
    Err(tr!("{device} sigue montado en varias carpetas. Ciérralas y vuelve a intentarlo.", device = device))
}

/// Motivo por el que no se puede soltar un disco entero: alguna parte suya la está
/// usando el sistema.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Blocker {
    /// Contiene memoria de intercambio en uso.
    Swap,
    /// Contiene este punto de montaje, que el sistema necesita para funcionar.
    System(String),
}

/// Para qué se quiere soltar un disco.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    Eject,
    Detach,
}

/// Motivo por el que no se puede soltar un disco entero, si lo hay. `tree` son los
/// nombres del disco y de todo lo que cuelga de él, `mounted` sus montajes y `swaps` los
/// nombres de los intercambios activos.
fn blockers(tree: &[String], mounted: &[Mount], swaps: &[String]) -> Option<Blocker> {
    if swaps.iter().any(|s| tree.contains(s)) {
        return Some(Blocker::Swap);
    }
    mounted.iter().find(|m| m.system()).map(|m| Blocker::System(m.mountpoint.clone()))
}

/// Frase para el usuario cuando no se puede soltar un disco.
fn release_refusal(disk: &str, purpose: Purpose, blocker: &Blocker) -> String {
    match (purpose, blocker) {
        (Purpose::Eject, Blocker::Swap) => tr!("No se puede expulsar {disk}: contiene memoria de intercambio en uso.", disk = disk),
        (Purpose::Detach, Blocker::Swap) => tr!("No se puede desconectar {disk}: contiene memoria de intercambio en uso.", disk = disk),
        (Purpose::Eject, Blocker::System(mountpoint)) => {
            tr!("No se puede expulsar {disk}: contiene «{mountpoint}», que el sistema necesita para funcionar.", disk = disk, mountpoint = mountpoint)
        }
        (Purpose::Detach, Blocker::System(mountpoint)) => {
            tr!("No se puede desconectar {disk}: contiene «{mountpoint}», que el sistema necesita para funcionar.", disk = disk, mountpoint = mountpoint)
        }
    }
}

/// Desmonta todo lo que cuelga de un disco y cierra sus volúmenes cifrados, para poder
/// retirarlo. No toca nada si alguna parte la usa el sistema.
fn release(disk: &str, purpose: Purpose) -> Result<(), String> {
    let tree = device_tree(&kernel_name(disk));
    let mut mounted = mounts_of(&tree);
    if let Some(blocker) = blockers(&tree, &mounted, &active_swaps()) {
        return Err(release_refusal(disk, purpose, &blocker));
    }
    // Primero las carpetas más profundas, por si hay montajes dentro de otros.
    mounted.sort_by(|a, b| b.mountpoint.len().cmp(&a.mountpoint.len()));
    for m in &mounted {
        let out = udisks(&["unmount", "-b", &m.device])?;
        if !out.ok() {
            let message = out.message();
            if classify(&message) != Failure::NotMounted {
                return Err(explain(Action::Unmount, &m.device, &message));
            }
        }
    }
    for name in unlocked_containers(&tree) {
        let device = format!("/dev/{name}");
        let out = udisks(&["lock", "-b", &device])?;
        if !out.ok() {
            return Err(explain(Action::Lock, &device, &out.message()));
        }
    }
    Ok(())
}

/// Indica si un disco se puede expulsar: va por USB, su medio es extraíble o es una
/// tarjeta de memoria. `sys_path` es su ruta real en `/sys`; `card_type`, el tipo de
/// tarjeta que da el sistema («SD», o «MMC» para la memoria soldada a la placa).
fn ejectable(sys_path: &str, removable: bool, name: &str, card_type: Option<&str>) -> bool {
    let usb = sys_path.split('/').any(|part| part.strip_prefix("usb").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())));
    if usb || removable {
        return true;
    }
    name.starts_with("mmcblk") && !card_type.is_some_and(|kind| kind.eq_ignore_ascii_case("MMC"))
}

/// Motivo por el que un dispositivo no se puede expulsar, mirado ANTES de tocar nada.
fn eject_refusal(disk: &str, name: &str) -> Option<String> {
    if name.starts_with("loop") {
        return Some(tr!("{disk} es una imagen de disco: desconéctala en lugar de expulsarla.", disk = disk));
    }
    let sys = sys_name(name);
    if Path::new(&format!("/sys/class/block/{sys}/partition")).exists() {
        return Some(tr!("{disk} es una partición. Para expulsar, indica el disco entero.", disk = disk));
    }
    let base = format!("/sys/block/{sys}");
    let sys_path = std::fs::canonicalize(&base).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let removable = read_trimmed(&format!("{base}/removable")).is_some_and(|v| v == "1");
    let card_type = read_trimmed(&format!("{base}/device/type"));
    if !ejectable(&sys_path, removable, name, card_type.as_deref()) {
        return Some(tr!("{disk} es un disco interno y no se puede expulsar.", disk = disk));
    }
    None
}

/// Expulsa un disco externo: desmonta sus volúmenes y lo apaga para retirarlo con
/// seguridad. Hay que indicar el disco entero, no una partición. Los discos internos se
/// rechazan sin tocar nada. Si el dispositivo es extraíble pero no admite el apagado
/// (lectores de tarjetas, por ejemplo), basta con haberlo desmontado y se da por bueno.
pub fn power_off(disk: &str) -> Result<(), String> {
    check_device(disk)?;
    if let Some(reason) = eject_refusal(disk, &kernel_name(disk)) {
        return Err(reason);
    }
    release(disk, Purpose::Eject)?;
    let out = udisks(&["power-off", "-b", disk])?;
    if out.ok() {
        return Ok(());
    }
    let message = out.message();
    match classify(&message) {
        Failure::NotSupported => Ok(()),
        // Si ya ha desaparecido, es que se ha apagado.
        Failure::Gone if !Path::new(disk).exists() => Ok(()),
        _ => Err(explain(Action::Eject, disk, &message)),
    }
}

/// Dispositivo de bucle que ya tiene conectado ese archivo, si lo hay. Se compara el
/// archivo en sí y no su ruta: así se reconoce también por otro nombre (un enlace) y no
/// se confunde con un archivo ya borrado que se llamaba igual.
fn loop_for_file(file: &Path) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir("/sys/block").ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("loop")).collect();
    names.sort_by(|a, b| natural_cmp(a, b));
    names.into_iter().find(|n| loop_backing_raw(n).is_some_and(|backing| same_file(Path::new(&backing), file))).map(|n| format!("/dev/{n}"))
}

/// Si la imagen ya está conectada de un modo distinto del que se pide, el aviso.
fn mode_conflict(device: &str, is_read_only: bool, wanted_read_only: bool) -> Option<String> {
    if is_read_only == wanted_read_only {
        return None;
    }
    Some(if is_read_only {
        tr!("La imagen ya está conectada en modo de solo lectura como {device}. Desconéctala y vuelve a conectarla.", device = device)
    } else {
        tr!("La imagen ya está conectada en modo de lectura y escritura como {device}. Desconéctala y vuelve a conectarla.", device = device)
    })
}

/// Comprueba que el archivo se puede abrir como hace falta. Abrirlo no lo modifica.
fn check_image_access(path: &Path, file: &str, read_only: bool) -> Result<(), String> {
    let denied = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(libc::EROFS);
    if let Err(e) = std::fs::File::open(path) {
        return Err(if denied(&e) { tr!("No tienes permiso para leer «{file}».", file = file) } else { tr!("No se puede abrir «{file}»: {error}", file = file, error = e) });
    }
    if !read_only {
        if let Err(e) = std::fs::OpenOptions::new().read(true).write(true).open(path) {
            return Err(if denied(&e) {
                tr!("No tienes permiso de escritura sobre «{file}». Conéctala en modo de solo lectura.", file = file)
            } else {
                tr!("No se puede abrir «{file}» para escribir en él: {error}", file = file, error = e)
            });
        }
    }
    Ok(())
}

/// Conecta un archivo de imagen como si fuera un disco y devuelve su dispositivo
/// («/dev/loop7»). Si la imagen ya estaba conectada del mismo modo, devuelve el
/// dispositivo que tiene; si lo estaba de otro modo, es un error.
pub fn attach_image(file: &str, read_only: bool) -> Result<String, String> {
    let path = std::fs::canonicalize(file).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => tr!("No existe el archivo «{file}».", file = file),
        std::io::ErrorKind::PermissionDenied => tr!("No tienes permiso para leer «{file}».", file = file),
        _ => tr!("No se puede abrir «{file}»: {error}", file = file, error = e),
    })?;
    let meta = std::fs::metadata(&path).map_err(|e| tr!("No se puede abrir «{file}»: {error}", file = file, error = e))?;
    if meta.is_dir() {
        return Err(tr!("«{file}» es una carpeta, no una imagen de disco.", file = file));
    }
    if !meta.is_file() {
        return Err(tr!("«{file}» no es un archivo de imagen de disco.", file = file));
    }
    if meta.len() == 0 {
        return Err(tr!("El archivo «{file}» está vacío: no es una imagen de disco.", file = file));
    }
    if let Some(device) = loop_for_file(&path) {
        let name = kernel_name(&device);
        let current = read_trimmed(&format!("/sys/block/{}/ro", sys_name(&name))).map(|v| v == "1");
        return match current.and_then(|ro| mode_conflict(&device, ro, read_only)) {
            Some(conflict) => Err(conflict),
            None => Ok(device),
        };
    }
    check_image_access(&path, file, read_only)?;
    let Some(path_text) = path.to_str() else {
        return Err(tr!("El nombre de «{file}» tiene caracteres que no se pueden usar. Cámbiale el nombre y vuelve a intentarlo.", file = file));
    };
    let mut list = vec!["loop-setup", "-f", path_text];
    if read_only {
        list.push("-r");
    }
    let out = udisks(&list)?;
    if out.ok() {
        return parse_mapped(&out.stdout)
            .or_else(|| loop_for_file(&path))
            .ok_or_else(|| tr!("La imagen se ha conectado, pero no se ha podido averiguar con qué dispositivo. Actualiza la lista de discos."));
    }
    Err(explain(Action::Attach, &format!("«{file}»"), &out.message()))
}

/// Desconecta una imagen de disco: desmonta sus volúmenes y libera el dispositivo. Si ya
/// estaba desconectada, no hace nada.
pub fn detach_image(device: &str) -> Result<(), String> {
    check_device(device)?;
    let name = kernel_name(device);
    let is_loop = name.strip_prefix("loop").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if !is_loop {
        return Err(tr!("{device} no es una imagen de disco conectada.", device = device));
    }
    if loop_backing_file(&name).is_none() && Path::new("/sys/block").is_dir() {
        // Ya estaba desconectada.
        return Ok(());
    }
    release(device, Purpose::Detach)?;
    let out = udisks(&["loop-delete", "-b", device])?;
    if out.ok() {
        return Ok(());
    }
    Err(explain(Action::Detach, device, &out.message()))
}

/// Abre una carpeta en el explorador de archivos del escritorio.
pub fn open_folder(path: &str) -> Result<(), String> {
    let folder = Path::new(path);
    if !folder.is_absolute() || !folder.is_dir() {
        return Err(tr!("La carpeta «{path}» no existe o ya no está montada.", path = path));
    }
    let program = runner::find_program("xdg-open").ok_or_else(|| tr!("No se puede abrir la carpeta: falta el programa «xdg-open». Instala el paquete xdg-utils."))?;
    // Necesita el entorno del escritorio (pantalla, sesión), así que lo hereda.
    let mut child = std::process::Command::new(program)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| tr!("No se ha podido abrir la carpeta «{path}»: {error}", path = path, error = e))?;
    // Suele terminar enseguida; se espera un momento para poder avisar si falla y, si
    // tarda (porque se queda abierto el explorador), se deja acabar por su cuenta.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(600);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(match status.code() {
                    Some(3) => tr!("No hay ningún explorador de archivos instalado para abrir «{path}».", path = path),
                    Some(2) => tr!("La carpeta «{path}» ya no existe.", path = path),
                    _ => tr!("No se ha podido abrir la carpeta «{path}».", path = path),
                });
            }
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(15)),
            _ => break,
        }
    }
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Segment;
    use std::collections::HashMap;

    /// Sistema simulado para las pruebas.
    #[derive(Default)]
    struct Fake {
        backing: HashMap<String, Option<String>>,
        sizes: HashMap<String, u64>,
        starts: HashMap<String, u64>,
        usage: HashMap<String, (u64, u64)>,
        media: HashMap<String, bool>,
    }

    impl Host for Fake {
        fn backing_file(&self, name: &str) -> Option<Option<String>> {
            Some(self.backing.get(name).cloned().flatten())
        }
        fn table_size(&self, name: &str) -> Option<u64> {
            self.sizes.get(name).copied()
        }
        fn start_sector(&self, name: &str) -> Option<u64> {
            self.starts.get(name).copied()
        }
        fn usage(&self, mountpoint: &str) -> Option<(u64, u64)> {
            self.usage.get(mountpoint).copied()
        }
        fn has_media(&self, name: &str) -> Option<bool> {
            self.media.get(name).copied()
        }
    }

    const GPT: &str = r#"{
      "blockdevices": [
        {"name":"nvme0n1","path":"/dev/nvme0n1","type":"disk","size":512110190592,"fstype":null,"label":null,
         "mountpoints":[null],"model":"ACME NV512  ","vendor":null,"rev":"BX75","serial":"S123","tran":"nvme",
         "rm":false,"ro":false,"rota":false,"hotplug":false,"pttype":"gpt","parttype":null,"parttypename":null,
         "partlabel":null,"uuid":null,"partuuid":null,"partflags":null,"start":null,"phy-sec":4096,"log-sec":512,
         "fsused":null,"fssize":null,"partn":null,"pkname":null,
         "children":[
           {"name":"nvme0n1p2","path":"/dev/nvme0n1p2","type":"part","size":510980521984,"fstype":"ext4","label":null,
            "mountpoints":["/"],"tran":"nvme","rm":false,"ro":false,"rota":false,"pttype":"gpt",
            "parttype":"0FC63DAF-8483-4772-8E79-3D69D8477DE4","parttypename":"Linux filesystem","partlabel":null,
            "uuid":"1111-aaaa","partuuid":"2222-bbbb","partflags":null,"start":2203648,"phy-sec":4096,"log-sec":512,
            "fsused":53637103616,"fssize":501809635328,"partn":2,"pkname":"nvme0n1"},
           {"name":"nvme0n1p1","path":"/dev/nvme0n1p1","type":"part","size":1127219200,"fstype":"vfat","label":null,
            "mountpoints":["/boot/efi"],"tran":"nvme","rm":false,"ro":false,"rota":false,"pttype":"gpt",
            "parttype":"c12a7328-f81f-11d2-ba4b-00a0c93ec93b","parttypename":"EFI System","partlabel":"EFI system partition",
            "uuid":"ABCD-1234","partuuid":"3333-cccc","partflags":"0x8000000000000000","start":2048,"phy-sec":4096,
            "log-sec":512,"fsused":6627328,"fssize":1124999168,"partn":1,"pkname":"nvme0n1"}
         ]}
      ]}"#;

    #[test]
    fn gpt_with_efi_and_ext4() {
        let disks = parse_lsblk(GPT).unwrap();
        assert_eq!(disks.len(), 1);
        let d = &disks[0];
        assert_eq!((d.path.as_str(), d.name.as_str()), ("/dev/nvme0n1", "nvme0n1"));
        assert_eq!(d.model, "ACME NV512");
        assert_eq!(d.firmware, "BX75");
        assert_eq!(d.serial, "S123");
        assert_eq!(d.bus, Bus::Nvme);
        assert_eq!(d.table, Table::Gpt);
        assert_eq!((d.sector, d.phys_sector), (512, 4096));
        assert!(!d.removable && !d.read_only && !d.rotational && !d.demo);
        assert!(d.vol.mountpoints.is_empty() && d.vol.fs.is_empty());
        // Ordenadas por posición, no por el orden de llegada.
        assert_eq!(d.partitions.len(), 2);
        let (efi, root) = (&d.partitions[0], &d.partitions[1]);
        assert_eq!((efi.number, efi.start, efi.size), (1, 2048 * 512, 1127219200));
        assert_eq!(efi.type_name, "Sistema EFI");
        assert!(efi.bootable);
        assert_eq!(efi.part_label, "EFI system partition");
        assert_eq!(efi.vol.fs, "vfat");
        assert_eq!(efi.vol.uuid, "ABCD-1234");
        assert_eq!(efi.part_uuid, "3333-cccc");
        assert_eq!((efi.vol.used, efi.vol.fs_size), (Some(6627328), Some(1124999168)));
        assert_eq!((root.number, root.start), (2, 2203648 * 512));
        assert_eq!(root.type_code, "0fc63daf-8483-4772-8e79-3d69d8477de4");
        assert_eq!(root.type_name, "Linux");
        assert_eq!(root.kind, PartKind::Primary);
        assert!(!root.bootable);
        assert_eq!(root.vol.mountpoint(), Some("/"));
        assert!(root.vol.system() && d.system());
        assert_eq!(root.display_name(), "Sistema");
        assert_eq!(root.vol.free(), Some(501809635328 - 53637103616));
    }

    const MBR: &str = r#"{"blockdevices":[
      {"name":"sda","path":"/dev/sda","type":"disk","size":"53687091200","fstype":null,"mountpoints":[null],
       "model":"DISCO 50G","vendor":"ATA     ","tran":"sata","rm":"0","ro":"0","rota":"1","pttype":"dos",
       "phy-sec":"512","log-sec":"512",
       "children":[
         {"name":"sda1","type":"part","size":"10737418240","fstype":"ntfs","label":"Windows","mountpoints":[null],
          "parttype":"0x7","parttypename":"HPFS/NTFS/exFAT","partflags":"0x80","start":"2048","partn":"1"},
         {"name":"sda2","type":"part","size":"1024","fstype":null,"mountpoints":[null],
          "parttype":"0x5","parttypename":"Extended","partflags":null,"start":"20973568","partn":"2"},
         {"name":"sda6","type":"part","size":"2147483648","fstype":"swap","mountpoints":["[SWAP]"],
          "parttype":"0x82","parttypename":"Linux swap / Solaris","start":"31461376","partn":"6"},
         {"name":"sda5","type":"part","size":"5368709120","fstype":"ext4","label":"Datos","mountpoints":["/mnt/datos", null],
          "parttype":"0x83","parttypename":"Linux","start":"20975616","partn":"5","fsused":"1000000","fssize":"5000000000"},
         {"name":"sda3","type":"part","size":"1073741824","fstype":"vfat","mountpoints":[],
          "parttype":"0xc","parttypename":"W95 FAT32 (LBA)","start":"83888128"}
       ]}
    ]}"#;

    #[test]
    fn mbr_with_extended_and_logicals_and_text_values() {
        let d = &parse_lsblk(MBR).unwrap()[0];
        assert_eq!(d.size, 53687091200);
        assert_eq!(d.table, Table::Mbr);
        assert_eq!(d.bus, Bus::Sata);
        assert!(d.rotational && !d.removable && !d.read_only);
        assert_eq!(d.display_name(), "ATA DISCO 50G");
        // Sin columna PATH se deduce la ruta.
        assert_eq!(d.partitions.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), ["/dev/sda1", "/dev/sda2", "/dev/sda5", "/dev/sda6", "/dev/sda3"]);
        let p = &d.partitions;
        assert_eq!(p[0].kind, PartKind::Primary);
        assert_eq!(p[0].type_code, "0x07");
        assert_eq!(p[0].type_name, "NTFS / exFAT");
        assert!(p[0].bootable);
        assert_eq!(p[1].kind, PartKind::Extended);
        assert_eq!(p[1].type_code, "0x05");
        assert_eq!(p[1].type_name, "Extendida");
        assert!(!p[1].bootable);
        assert_eq!((p[2].kind, p[2].number), (PartKind::Logical, 5));
        assert_eq!(p[2].vol.mountpoints, ["/mnt/datos"]);
        assert_eq!((p[2].vol.used, p[2].vol.fs_size), (Some(1000000), Some(5000000000)));
        assert_eq!((p[3].kind, p[3].number), (PartKind::Logical, 6));
        assert!(p[3].vol.swap_active() && p[3].vol.system());
        assert_eq!(p[3].type_name, "Intercambio de Linux");
        // Sin PARTN el número sale del nombre.
        assert_eq!((p[4].kind, p[4].number, p[4].type_code.as_str()), (PartKind::Primary, 3, "0x0c"));
        // Sin datos del sistema no se sabe dónde acaba la extendida: se da por suya todo
        // lo que hay hasta la siguiente primaria, y el hueco sale como lógico.
        assert_eq!(p[1].end(), p[4].start);
        assert!(p[1].end() >= p[3].end());
        assert!(d.segments().iter().all(|s| !matches!(s, Segment::Free { start, logical: false, .. } if *start < p[4].start)));
        assert_eq!(d.mbr_primary_slots(), 1);
    }

    #[test]
    fn extended_real_size_from_the_system() {
        let mut host = Fake::default();
        // El sistema da el tamaño real de la extendida, ya en bytes.
        host.sizes.insert("sda2".into(), 30 * GIB);
        let d = &parse_with(MBR, &host).unwrap()[0];
        let ext = d.extended().unwrap();
        assert_eq!(ext.size, 30 * GIB);
        // Con el tamaño real aparece el hueco lógico que queda dentro de la extendida.
        let logical_free: u64 = d.segments().iter().map(|s| if let Segment::Free { size, logical: true, .. } = s { *size } else { 0 }).sum();
        assert!(logical_free > 20 * GIB, "hueco lógico: {logical_free}");
        // Nunca más allá del final del disco.
        host.sizes.insert("sda2".into(), 500 * GIB);
        let d = &parse_with(MBR, &host).unwrap()[0];
        assert_eq!(d.extended().unwrap().end(), d.size);
    }

    #[test]
    fn usb_formatted_whole_without_table() {
        let json = r#"{"blockdevices":[
          {"name":"sdb","path":"/dev/sdb","type":"disk","size":31914983424,"fstype":"vfat","label":"FOTOS",
           "mountpoints":["/media/ana/FOTOS"],"model":"Cruzer Blade","vendor":"SanDisk ","rev":"1.00","serial":"4C53","tran":"usb",
           "rm":true,"ro":false,"rota":true,"hotplug":true,"pttype":"dos","uuid":"1A2B-3C4D",
           "phy-sec":512,"log-sec":512,"fsused":null,"fssize":null}
        ]}"#;
        let mut host = Fake::default();
        host.usage.insert("/media/ana/FOTOS".into(), (31_000_000_000, 12_000_000_000));
        let d = &parse_with(json, &host).unwrap()[0];
        // El sector de arranque de FAT parece una tabla MBR, pero no hay particiones.
        assert_eq!(d.table, Table::None);
        assert!(d.partitions.is_empty());
        assert_eq!(d.bus, Bus::Usb);
        assert!(d.removable && d.external());
        assert_eq!(d.vol.fs, "vfat");
        assert_eq!(d.vol.label, "FOTOS");
        assert_eq!(d.vol.uuid, "1A2B-3C4D");
        assert_eq!(d.vol.mountpoint(), Some("/media/ana/FOTOS"));
        // Sin FSUSED/FSSIZE se pregunta al sistema.
        assert_eq!((d.vol.fs_size, d.vol.used), (Some(31_000_000_000), Some(12_000_000_000)));
        assert_eq!(d.display_name(), "SanDisk Cruzer Blade");
        assert!(d.busy() && !d.system());
        // Sin acceso al sistema el uso se queda sin rellenar.
        let d = &parse_lsblk(json).unwrap()[0];
        assert_eq!((d.vol.fs_size, d.vol.used), (None, None));
    }

    #[test]
    fn luks_and_lvm_become_holders() {
        let json = r#"{"blockdevices":[
          {"name":"sdc","path":"/dev/sdc","type":"disk","size":256060514304,"tran":"sata","rm":false,"ro":false,"rota":false,
           "pttype":"gpt","mountpoints":[null],"phy-sec":512,"log-sec":512,
           "children":[
             {"name":"sdc1","path":"/dev/sdc1","type":"part","size":255000000000,"fstype":"crypto_LUKS","mountpoints":[null],
              "parttype":"0fc63daf-8483-4772-8e79-3d69d8477de4","start":2048,"partn":1,"uuid":"luks-uuid",
              "children":[
                {"name":"sdc1_crypt","path":"/dev/mapper/sdc1_crypt","type":"crypt","size":254983222784,"fstype":"LVM2_member","mountpoints":[null],
                 "children":[
                   {"name":"vg-root","path":"/dev/mapper/vg-root","type":"lvm","size":200000000000,"fstype":"ext4","label":"raiz",
                    "mountpoints":["/"],"fsused":"1234","fssize":"5678"},
                   {"name":"vg-swap","type":"lvm","size":8000000000,"fstype":"swap","mountpoints":["[SWAP]"]}
                 ]}
              ]}
           ]}
        ]}"#;
        let d = &parse_lsblk(json).unwrap()[0];
        let p = &d.partitions[0];
        assert_eq!(p.vol.fs, "crypto_LUKS");
        assert_eq!(p.vol.fs_name(), "Cifrado LUKS");
        assert!(!p.vol.mounted());
        let h = &p.vol.holders;
        assert_eq!(h.iter().map(|h| h.kind.as_str()).collect::<Vec<_>>(), ["crypt", "lvm", "lvm"]);
        assert_eq!(h[0].path, "/dev/mapper/sdc1_crypt");
        assert_eq!(h[0].fs, "LVM2_member");
        assert_eq!((h[1].name.as_str(), h[1].label.as_str(), h[1].size), ("vg-root", "raiz", 200000000000));
        assert_eq!((h[1].used, h[1].fs_size), (Some(1234), Some(5678)));
        assert_eq!(h[1].mountpoints, ["/"]);
        // Sin columna PATH, los dispositivos del mapeador van a /dev/mapper.
        assert_eq!(h[2].path, "/dev/mapper/vg-swap");
        assert!(p.vol.busy() && p.vol.system() && d.system());
    }

    #[test]
    fn whole_disk_encryption_goes_to_the_disk_volume() {
        let json = r#"{"blockdevices":[
          {"name":"sdd","type":"disk","size":1000000000,"fstype":"crypto_LUKS","tran":"usb","rm":false,"hotplug":true,
           "children":[{"name":"luks-1","type":"crypt","size":990000000,"fstype":"ext4","mountpoints":["/media/u/x"]}]}
        ]}"#;
        let d = &parse_lsblk(json).unwrap()[0];
        assert_eq!(d.table, Table::None);
        assert!(d.partitions.is_empty());
        assert_eq!(d.vol.holders.len(), 1);
        assert_eq!(d.vol.holders[0].path, "/dev/mapper/luks-1");
        assert!(d.busy() && d.external());
    }

    const LOOPS: &str = r#"{"blockdevices":[
      {"name":"loop0","path":"/dev/loop0","type":"loop","size":4096,"fstype":"squashfs","mountpoints":["/snap/bare/5"],"rm":false,"ro":true},
      {"name":"loop3","path":"/dev/loop3","type":"loop","size":70049792,"fstype":"squashfs","mountpoints":["/snap/core24/1643"],"ro":"1"},
      {"name":"loop12","path":"/dev/loop12","type":"loop","size":268435456,"fstype":null,"mountpoints":[null],"rm":false,"ro":false,
       "pttype":"gpt","phy-sec":512,"log-sec":512,
       "children":[{"name":"loop12p1","path":"/dev/loop12p1","type":"part","size":266338304,"fstype":"ext4","label":"prueba",
                    "mountpoints":[null],"parttype":"0fc63daf-8483-4772-8e79-3d69d8477de4","start":2048,"partn":1}]},
      {"name":"loop9","path":"/dev/loop9","type":"loop","size":734003200,"fstype":"iso9660","label":"INSTALADOR","mountpoints":[null],"ro":true},
      {"name":"loop20","path":"/dev/loop20","type":"loop","size":1048576,"fstype":null,"mountpoints":[null],"ro":false},
      {"name":"zram0","path":"/dev/zram0","type":"disk","size":8589934592,"fstype":"swap","mountpoints":["[SWAP]"]},
      {"name":"ram1","path":"/dev/ram1","type":"disk","size":67108864,"mountpoints":[null]},
      {"name":"sr0","path":"/dev/sr0","type":"rom","size":1073741312,"tran":"sata","rm":true,"ro":false,"fstype":null,"mountpoints":[null]},
      {"name":"sr1","path":"/dev/sr1","type":"rom","size":0,"tran":"usb","rm":true,"mountpoints":[null]},
      {"name":"mmcblk0boot0","path":"/dev/mmcblk0boot0","type":"disk","size":4194304,"ro":true,"mountpoints":[null]},
      {"name":"mmcblk0boot1","path":"/dev/mmcblk0boot1","type":"disk","size":4194304,"ro":true,"mountpoints":[null]},
      {"name":"mmcblk0rpmb","path":"/dev/mmcblk0rpmb","type":"disk","size":4194304,"mountpoints":[null]},
      {"name":"sde","path":"/dev/sde","type":"disk","size":0,"tran":"usb","rm":true,"mountpoints":[null]},
      {"name":"md0","path":"/dev/md0","type":"raid1","size":1000000000,"mountpoints":[null]}
    ]}"#;

    #[test]
    fn loop_images_kept_and_snaps_excluded() {
        let mut host = Fake::default();
        host.backing.insert("loop0".into(), Some("/var/lib/snapd/snaps/bare_5.snap".into()));
        host.backing.insert("loop3".into(), Some("/var/lib/snapd/snaps/core24_1643.snap".into()));
        host.backing.insert("loop12".into(), Some("/home/ana/Discos/prueba.img".into()));
        host.backing.insert("loop9".into(), Some("/home/ana/Descargas/instalador.iso".into()));
        // El lector sr0 está vacío: el núcleo le da 1 GiB de tamaño, pero no hay disco.
        host.media.insert("sr0".into(), false);
        // loop20 no tiene archivo de respaldo: se excluye.
        let disks = parse_with(LOOPS, &host).unwrap();
        assert_eq!(disks.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["loop9", "loop12"]);
        let iso = &disks[0];
        assert_eq!(iso.bus, Bus::Image);
        assert!(iso.read_only);
        assert_eq!(iso.table, Table::None);
        assert_eq!(iso.vol.fs, "iso9660");
        assert_eq!(iso.display_name(), "instalador.iso");
        let img = &disks[1];
        assert_eq!(img.image_file.as_deref(), Some("/home/ana/Discos/prueba.img"));
        assert_eq!(img.table, Table::Gpt);
        assert_eq!(img.partitions.len(), 1);
        assert_eq!(img.partitions[0].path, "/dev/loop12p1");
        assert_eq!(img.partitions[0].vol.label, "prueba");
        assert!(!img.external());
        // Sin acceso al sistema no se sabe el archivo: los bucles que no son paquetes se conservan.
        let offline = parse_lsblk(LOOPS).unwrap();
        assert_eq!(offline.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["loop9", "loop12", "loop20"]);
        assert!(offline.iter().all(|d| d.bus == Bus::Image && d.image_file.is_none()));
    }

    #[test]
    fn order_internal_external_images() {
        let json = r#"{"blockdevices":[
          {"name":"loop1","type":"loop","size":1000000,"ro":false},
          {"name":"sdb","type":"disk","size":1000000,"tran":"usb","rm":true},
          {"name":"mmcblk0","type":"disk","size":1000000,"rm":false},
          {"name":"nvme10n1","type":"disk","size":1000000,"tran":"nvme"},
          {"name":"sda","type":"disk","size":1000000,"tran":"ata"},
          {"name":"nvme2n1","type":"disk","size":1000000,"tran":"nvme"},
          {"name":"vda","type":"disk","size":1000000,"tran":"virtio"},
          {"name":"sr0","type":"rom","size":700000000,"tran":"sata","rm":true,"fstype":"iso9660","label":"CD"}
        ]}"#;
        let disks = parse_lsblk(json).unwrap();
        assert_eq!(disks.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["nvme2n1", "nvme10n1", "sda", "vda", "mmcblk0", "sdb", "sr0", "loop1"]);
        let by = |n: &str| disks.iter().find(|d| d.name == n).unwrap();
        assert_eq!(by("mmcblk0").bus, Bus::Mmc);
        assert_eq!(by("sda").bus, Bus::Sata);
        assert_eq!(by("vda").bus, Bus::Other);
        assert_eq!(by("sda").path, "/dev/sda");
        assert_eq!((by("sda").sector, by("sda").phys_sector), (512, 512));
        // Un disco óptico con medio se lista, siempre de solo lectura.
        assert!(by("sr0").read_only && by("sr0").external());
    }

    #[test]
    fn old_format_single_mountpoint_and_sysfs_start() {
        let json = r#"{"blockdevices":[
          {"name":"sda","type":"disk","size":"8000000000","rm":"1","ro":"1","mountpoint":null,"pttype":"dos","log-sec":"4096","phy-sec":"4096",
           "children":[{"name":"sda1","type":"part","size":"7000000000","fstype":"ext4","mountpoint":"/mnt/x","parttype":"0x83","partflags":"0x80"}]}
        ]}"#;
        let mut host = Fake::default();
        host.starts.insert("sda1".into(), 2048);
        let d = &parse_with(json, &host).unwrap()[0];
        assert!(d.removable && d.read_only);
        assert_eq!((d.sector, d.phys_sector), (4096, 4096));
        let p = &d.partitions[0];
        assert_eq!(p.vol.mountpoints, ["/mnt/x"]);
        assert_eq!((p.number, p.start), (1, MIB));
        assert!(p.bootable && p.read_only);
    }

    #[test]
    fn unknown_table_types_and_bad_input() {
        let json = r#"{"blockdevices":[{"name":"sdx","type":"disk","size":1000000,"pttype":"mac"}]}"#;
        assert_eq!(parse_lsblk(json).unwrap()[0].table, Table::None);
        assert!(parse_lsblk(r#"{"blockdevices":[]}"#).unwrap().is_empty());
        assert!(parse_lsblk("").unwrap_err().contains("lsblk"));
        assert!(parse_lsblk("{}").is_err());
        assert!(parse_lsblk("[1,2]").is_err());
        // Entradas rotas o inesperadas se ignoran sin fallar.
        let odd = r#"{"blockdevices":[null, 7, {"type":"disk","size":5}, {"name":"sdz","type":"disk","size":-5}, {"name":"sdy","type":"disk","size":1.5e9,"children":"x"}]}"#;
        let disks = parse_lsblk(odd).unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!((disks[0].name.as_str(), disks[0].size), ("sdy", 1_500_000_000));
    }

    #[test]
    fn field_helpers() {
        assert_eq!(normalize_type("0xC"), "0x0c");
        assert_eq!(normalize_type("0x83"), "0x83");
        assert_eq!(normalize_type("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"), "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7");
        assert_eq!(normalize_type(""), "");
        assert_eq!(hex_flags("0x80"), 0x80);
        assert_eq!(hex_flags("0x8000000000000001"), 0x8000000000000001);
        assert_eq!(hex_flags("nada"), 0);
        assert_eq!(trailing_number("nvme0n1p12"), 12);
        assert_eq!(trailing_number("sda"), 0);
        assert!(is_memory_device("zram0") && is_memory_device("ram15"));
        assert!(!is_memory_device("ramdisk") && !is_memory_device("sda"));
        assert_eq!(natural_cmp("sda2", "sda10"), Ordering::Less);
        assert_eq!(natural_cmp("sda", "sdb"), Ordering::Less);
        assert_eq!(natural_cmp("loop7", "loop7"), Ordering::Equal);
        assert_eq!(natural_cmp("sda", "sda1"), Ordering::Less);
        assert_eq!(natural_cmp("a01", "a1"), Ordering::Less);
        assert_eq!(unknown_column("lsblk: unknown column: PARTN\n").as_deref(), Some("PARTN"));
        assert_eq!(unknown_column("lsblk: unknown column: PHY-SEC,LOG-SEC").as_deref(), Some("PHY-SEC"));
        assert_eq!(unknown_column("lsblk: failed to access sysfs"), None);
    }

    #[test]
    fn demo_disks_are_consistent() {
        let disks = demo_disks();
        assert_eq!(disks.len(), 3);
        assert_eq!(disks.iter().map(|d| d.bus).collect::<Vec<_>>(), [Bus::Nvme, Bus::Sata, Bus::Usb]);
        for d in &disks {
            assert!(d.demo);
            assert!(!Path::new(&d.path).exists(), "{} no debe existir", d.path);
            assert!(d.table != Table::None && !d.partitions.is_empty());
            let (first, last) = d.usable();
            let mut cursor = first;
            for p in &d.partitions {
                assert!(p.path.starts_with("/dev/demo/") && p.path.ends_with(&p.name));
                assert_eq!(p.start % MIB, 0);
                assert_eq!(p.size % MIB, 0);
                assert!(p.start >= cursor && p.end() <= last, "{} fuera de sitio", p.path);
                assert!(!p.type_name.is_empty());
                if let (Some(used), Some(total)) = (p.vol.used, p.vol.fs_size) {
                    assert!(used <= total && total <= p.size);
                }
                cursor = p.end();
            }
        }
        assert!(disks[0].system() && !disks[0].external());
        assert!(disks[1].unallocated() > 300 * GIB && disks[1].rotational);
        assert!(disks[2].external() && disks[2].table == Table::Mbr && disks[2].partitions[0].bootable);
        assert_eq!(disks[0].partitions[0].type_name, "Sistema EFI");
    }

    #[test]
    fn mountinfo_parsing() {
        let text = "44 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw,errors=remount-ro\n\
                    34 44 0:29 / /run rw,nosuid,nodev shared:13 - tmpfs tmpfs rw,size=12896100k\n\
                    90 44 8:17 / /media/ana/Mis\\040fotos\\134x ro,nosuid shared:50 master:3 - vfat /dev/sdb1 ro,uid=1000\n\
                    91 44 0:40 /@home /home rw - btrfs /dev/mapper/datos rw,subvol=/@home\n\
                    línea rota\n\
                    92 44 0:41 / /sin/campos rw - \n";
        let m = parse_mountinfo(text);
        assert_eq!(m.len(), 4);
        assert_eq!(m[0], Mount { device: "/dev/nvme0n1p2".into(), mountpoint: "/".into(), fstype: "ext4".into(), options: vec!["rw".into(), "relatime".into(), "errors=remount-ro".into()], root: "/".into(), dev: "259:2".into() });
        assert!(m[0].system() && !m[0].read_only());
        assert_eq!(m[1].device, "tmpfs");
        assert_eq!(m[2].mountpoint, "/media/ana/Mis fotos\\x");
        assert!(m[2].read_only() && !m[2].system());
        assert_eq!(m[2].options, ["ro", "nosuid", "uid=1000"]);
        assert_eq!((m[3].root.as_str(), m[3].fstype.as_str()), ("/@home", "btrfs"));
        assert!(m[3].system());
        assert_eq!(unescape_mount("a\\040b\\011c\\"), "a b\tc\\");
        assert_eq!(unescape_mount("\\04"), "\\04");
        assert_eq!(m.iter().map(|x| x.dev.as_str()).collect::<Vec<_>>(), ["259:2", "0:29", "8:17", "0:40"]);
    }

    #[test]
    fn live_mounts_and_statvfs() {
        let m = mounts();
        assert!(m.iter().any(|x| x.mountpoint == "/"), "la raíz siempre está montada");
        let (total, free) = statvfs("/").unwrap();
        assert!(total > 0 && free <= total);
        assert!(statvfs("/no/existe/esta/carpeta").is_none());
        assert!(statvfs("con\0nulo").is_none());
    }

    #[test]
    fn live_scan_matches_the_system() {
        if runner::find_program("lsblk").is_none() {
            return;
        }
        let disks = scan().unwrap();
        for d in &disks {
            assert!(d.size > 0 && d.sector >= 512, "{d:?}");
            assert!(d.path.starts_with("/dev/"));
            assert!(!is_memory_device(&d.name));
            if d.bus == Bus::Image {
                assert!(d.image_file.is_some(), "un bucle listado siempre tiene archivo");
            }
            for w in d.partitions.windows(2) {
                assert!(w[0].start <= w[1].start);
            }
            for p in &d.partitions {
                assert!(p.number > 0 && p.size > 0 && p.end() <= d.size, "{p:?}");
                if let (Some(u), Some(t)) = (p.vol.used, p.vol.fs_size) {
                    assert!(u <= t);
                }
            }
        }
        // El disco de donde arranca el sistema tiene que aparecer marcado como tal,
        // salvo en entornos aislados donde la raíz no es un disco.
        let root_on_disk = mounts().iter().any(|m| m.mountpoint == "/" && m.device.starts_with("/dev/"));
        if root_on_disk && !disks.is_empty() {
            assert!(disks.iter().any(Disk::system));
        }
    }

    #[test]
    fn tools_detection() {
        let t = Tools::detect();
        assert_eq!(t.has("lsblk"), runner::find_program("lsblk").is_some());
        assert_eq!(t.has("mkfs.ext4"), runner::find_program("mkfs.ext4").is_some());
        // Programas fuera de la lista se buscan al momento; nunca rutas.
        assert_eq!(t.has("sh"), runner::find_program("sh").is_some());
        assert!(!t.has("programa-que-no-existe"));
        assert!(!t.has("/bin/sh") && !t.has(""));
        assert!(!Tools::default().has("lsblk"));
        assert_eq!(Tools::package("mkfs.vfat"), Some("dosfstools"));
        assert_eq!(Tools::package("mkfs.ntfs"), Some("ntfs-3g"));
        assert_eq!(Tools::package("desconocido"), None);
        // Cada programa, en el paquete que de verdad lo trae.
        assert_eq!(Tools::package("pkexec"), Some("pkexec"));
        for program in ["swapon", "swapoff", "umount"] {
            assert_eq!(Tools::package(program), Some("mount"));
        }
        assert_eq!(Tools::package("mkswap"), Some("util-linux"));
        assert_eq!(Tools::install_hint("mkfs.exfat"), "Falta el programa «mkfs.exfat». Instala el paquete exfatprogs.");
        // Sin nombres repetidos en la lista.
        let names: BTreeSet<&str> = PROGRAMS.iter().map(|(p, _)| *p).collect();
        assert_eq!(names.len(), PROGRAMS.len());
    }

    #[test]
    fn udisks_messages_are_translated() {
        let dev = "/dev/sdb1";
        let busy = "Error unmounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.DeviceBusy: Error unmounting /dev/sdb1: target is busy";
        assert_eq!(classify(busy), Failure::Busy);
        let text = explain(Action::Unmount, dev, busy);
        assert!(text.contains("está en uso") && text.contains("Cierra los programas"), "{text}");

        let denied = "Error mounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.NotAuthorized: Not authorized to perform operation";
        assert_eq!(classify(denied), Failure::NotAuthorized);
        assert!(explain(Action::Mount, dev, denied).starts_with("No tienes permiso para montar /dev/sdb1."));
        let dismissed = "Error mounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.NotAuthorizedDismissed: The authentication dialog was dismissed";
        assert_eq!(classify(dismissed), Failure::Dismissed);
        assert!(explain(Action::Mount, dev, dismissed).contains("cancelado"));
        assert_eq!(classify("GDBus.Error:org.freedesktop.UDisks2.Error.NotAuthorizedCanObtain: Not authorized to perform operation"), Failure::NotAuthorized);

        let already = "Error mounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.AlreadyMounted: Device /dev/sdb1 is already mounted at `/media/ana/Mis fotos'.\n";
        assert_eq!(classify(already), Failure::AlreadyMounted);
        assert_eq!(parse_already_mounted(already).as_deref(), Some("/media/ana/Mis fotos"));
        assert_eq!(parse_already_mounted("Device /dev/sdb1 is already mounted at '/mnt/a.b'").as_deref(), Some("/mnt/a.b"));
        assert_eq!(parse_already_mounted("otra cosa"), None);

        assert_eq!(classify("Error unmounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.NotMounted: Device `/dev/sdb1' is not mounted"), Failure::NotMounted);
        assert_eq!(classify("Error looking up object for device /dev/sdq1"), Failure::Gone);
        assert_eq!(classify("Object /org/freedesktop/UDisks2/block_devices/sdb is not a mountable filesystem."), Failure::NotMountable);
        assert_eq!(classify("Error mounting /dev/sdb1 at /media/x: unknown filesystem type 'exfat'"), Failure::UnknownFs);
        assert_eq!(classify("Error mounting: wrong fs type, bad option, bad superblock on /dev/sdb1, missing codepage"), Failure::Damaged);
        assert_eq!(classify("Error connecting to the udisks daemon: Could not connect: No such file or directory"), Failure::NoService);
        assert_eq!(classify("Error powering off drive: GDBus.Error:org.freedesktop.UDisks2.Error.Failed: No usb device"), Failure::NotSupported);
        assert_eq!(classify("GDBus.Error:org.freedesktop.UDisks2.Error.Timedout: Timed out waiting"), Failure::TimedOut);
        assert!(explain(Action::Mount, dev, "unknown filesystem type 'exfat'").contains("exfatprogs"));
        assert!(explain(Action::Mount, dev, "Error connecting to the udisks daemon").contains("udisks2"));

        let odd = "Error mounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.Failed: algo raro ha pasado";
        assert_eq!(classify(odd), Failure::Other);
        assert_eq!(explain(Action::Mount, dev, odd), "No se ha podido montar /dev/sdb1: algo raro ha pasado");
        assert_eq!(explain(Action::Mount, dev, ""), "No se ha podido montar /dev/sdb1.");
        // Ningún mensaje deja ver los nombres internos del servicio.
        for m in [busy, denied, dismissed, already, odd] {
            assert!(!explain(Action::Mount, dev, m).contains("GDBus"));
        }
    }

    #[test]
    fn udisks_output_parsing() {
        assert_eq!(parse_mounted_at("Mounted /dev/sdb1 at /media/ana/Mis fotos\n").as_deref(), Some("/media/ana/Mis fotos"));
        assert_eq!(parse_mounted_at("Mounted /dev/sdb1 at /media/ana/DATOS-inexistente.\n").as_deref(), Some("/media/ana/DATOS-inexistente"));
        assert_eq!(parse_mounted_at("nada"), None);
        // Una etiqueta puede acabar en espacio: la carpeta se llama igual y no se recorta.
        assert_eq!(parse_mounted_at("Mounted /dev/sdb1 at /run/media/ana/x \n").as_deref(), Some("/run/media/ana/x "));
        assert_eq!(parse_mapped("Mapped file /home/ana/un disco as raro.img as /dev/loop7.\n").as_deref(), Some("/dev/loop7"));
        assert_eq!(parse_mapped("Mapped file x.img as /dev/loop12").as_deref(), Some("/dev/loop12"));
        assert_eq!(parse_mapped("Mapped file x.img as otra-cosa."), None);
        assert_eq!(clean_message("a\nError: GDBus.Error:org.x.Y: Error doing: GDBus.Error:org.x.Z: motivo final\n"), "motivo final");
    }

    #[test]
    fn actions_reject_bad_arguments() {
        for bad in ["", "sdb1", "/dev/", "/dev/../etc/passwd", "-b", "/etc/passwd", "/dev/sd\nb"] {
            assert!(mount(bad).unwrap_err().contains("no es un dispositivo válido"), "{bad:?}");
            assert!(unmount(bad).is_err() && power_off(bad).is_err() && detach_image(bad).is_err());
        }
        let gone = "/dev/disknova-no-existe";
        assert!(mount(gone).unwrap_err().contains("ya no está conectado"));
        assert!(unmount(gone).unwrap_err().contains("ya no está conectado"));
        assert!(power_off(gone).is_err() && detach_image(gone).is_err());
        // /dev/null existe, pero no es una imagen conectada.
        assert!(detach_image("/dev/null").unwrap_err().contains("no es una imagen"));

        let dir = std::env::temp_dir().join(format!("disknova-sys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("vacia.img");
        std::fs::write(&empty, b"").unwrap();
        assert!(attach_image(dir.join("no-existe.img").to_str().unwrap(), true).unwrap_err().contains("No existe"));
        assert!(attach_image(dir.to_str().unwrap(), true).unwrap_err().contains("carpeta"));
        assert!(attach_image(empty.to_str().unwrap(), true).unwrap_err().contains("vacío"));
        assert!(attach_image("/dev/null", true).unwrap_err().contains("no es un archivo"));
        assert!(open_folder(empty.to_str().unwrap()).is_err());
        assert!(open_folder("relativa").is_err());
        assert!(open_folder(dir.join("no-existe").to_str().unwrap()).unwrap_err().contains("no existe"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn live_device_tree_and_swaps() {
        // Solo lectura de /sys y /proc: no debe fallar aunque no haya discos. Aquí no se
        // llama a ninguna acción (desmontar, expulsar) con dispositivos del equipo: las
        // decisiones se prueban con datos simulados en `release_and_unmount_guards`.
        let swaps = active_swaps();
        assert_eq!(device_tree("disknova-no-existe"), ["disknova-no-existe"]);
        if let Some(m) = mounts().into_iter().find(|m| m.mountpoint == "/" && m.device.starts_with("/dev/")) {
            let part = kernel_name(&m.device);
            let own = mounts_of(std::slice::from_ref(&part));
            assert!(!own.is_empty());
            assert_eq!(mountpoint_of(&m.device).as_deref().map(|p| p.starts_with('/')), Some(true));
            // La raíz se reconoce como intocable con los datos reales del equipo.
            assert!(unmount_blocker(&m.device, &part, &own, &swaps).unwrap().contains("el sistema lo necesita"));
            if let Some(disk) = std::fs::read_dir("/sys/block").unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).find(|d| device_tree(d).contains(&part)) {
                let tree = device_tree(&disk);
                assert!(blockers(&tree, &mounts_of(&tree), &swaps).is_some());
                if disk != part {
                    // Una partición no se expulsa: hay que indicar el disco.
                    assert!(eject_refusal(&m.device, &part).unwrap().contains("partición"));
                }
            }
        }
    }

    fn mounted(device: &str, mountpoint: &str, dev: &str) -> Mount {
        Mount { device: device.into(), mountpoint: mountpoint.into(), fstype: "ext4".into(), options: vec!["rw".into()], root: "/".into(), dev: dev.into() }
    }

    #[test]
    fn release_and_unmount_guards() {
        let tree: Vec<String> = ["sdb", "sdb1", "sdb2", "dm-3"].iter().map(|s| s.to_string()).collect();
        let data = mounted("/dev/sdb1", "/media/ana/DATOS", "8:17");
        let none: Vec<String> = Vec::new();
        // Nada del sistema: se puede soltar.
        assert_eq!(blockers(&tree, std::slice::from_ref(&data), &none), None);
        assert_eq!(blockers(&tree, &[], &["sda3".to_string()]), None);
        // Intercambio activo en cualquier parte del disco, también sobre un cifrado.
        assert_eq!(blockers(&tree, &[], &["dm-3".to_string()]), Some(Blocker::Swap));
        assert_eq!(release_refusal("/dev/sdb", Purpose::Eject, &Blocker::Swap), "No se puede expulsar /dev/sdb: contiene memoria de intercambio en uso.");
        assert_eq!(release_refusal("/dev/loop7", Purpose::Detach, &Blocker::Swap), "No se puede desconectar /dev/loop7: contiene memoria de intercambio en uso.");
        // Un montaje del sistema, aunque haya otros que no lo son.
        for critical in CRITICAL_MOUNTS {
            let blocker = blockers(&tree, &[data.clone(), mounted("/dev/sdb2", critical, "8:18")], &none).unwrap();
            assert_eq!(blocker, Blocker::System(critical.to_string()));
            for purpose in [Purpose::Eject, Purpose::Detach] {
                let reason = release_refusal("/dev/sdb", purpose, &blocker);
                assert!(reason.contains(&format!("«{critical}»")) && reason.contains("el sistema necesita"), "{reason}");
            }
        }
        assert!(mounted("/dev/mmcblk0p1", "/boot/firmware", "179:1").system());
        assert!(!data.system());

        assert_eq!(unmount_blocker("/dev/sdb1", "sdb1", std::slice::from_ref(&data), &none), None);
        assert!(unmount_blocker("/dev/sdb1", "sdb1", &[], &["sdb1".to_string()]).unwrap().contains("memoria de intercambio"));
        assert_eq!(unmount_blocker("/dev/sdb1", "sdb1", &[], &["sdb11".to_string()]), None);
        let text = unmount_blocker("/dev/sdb2", "sdb2", &[mounted("/dev/sdb2", "/home", "8:18")], &none).unwrap();
        assert!(text.contains("«/home»") && text.contains("no se puede desmontar"), "{text}");
    }

    #[test]
    fn mounts_are_matched_by_device_number_too() {
        // En equipos que arrancan sin disco RAM inicial la raíz figura como «/dev/root»,
        // que no existe: solo el número de dispositivo dice de qué partición se trata.
        let text = "36 35 179:2 / / rw,noatime shared:1 - ext4 /dev/root rw,errors=continue\n\
                    40 36 179:1 / /boot/firmware rw - vfat /dev/mmcblk0p1 rw\n\
                    41 36 0:40 /@datos /srv rw - btrfs /dev/sda1 rw\n\
                    42 36 8:33 / /media/ana/otro rw - ext4 /dev/sdc1 rw\n\
                    43 36 0:29 / /run rw - tmpfs tmpfs rw\n";
        let all = parse_mountinfo(text);
        assert_eq!(all[0].dev, "179:2");
        let kernel = |device: &str| device.rsplit('/').next().unwrap_or("").to_string();
        assert_eq!(kernel("/dev/root"), "root");
        let names: Vec<String> = ["mmcblk0", "mmcblk0p1", "mmcblk0p2"].iter().map(|s| s.to_string()).collect();
        let numbers = vec![("179:0".to_string(), "mmcblk0".to_string()), ("179:1".to_string(), "mmcblk0p1".to_string()), ("179:2".to_string(), "mmcblk0p2".to_string())];
        let found = select_mounts(all.clone(), &names, &numbers, &kernel);
        assert_eq!(found.iter().map(|m| m.mountpoint.as_str()).collect::<Vec<_>>(), ["/", "/boot/firmware"]);
        // El origen que no existía se cambia por la ruta real del dispositivo.
        assert_eq!(found[0].device, "/dev/mmcblk0p2");
        assert_eq!(found[1].device, "/dev/mmcblk0p1");
        assert_eq!(blockers(&names, &found, &[]), Some(Blocker::System("/".to_string())));
        // Solo con los nombres, la raíz no se habría visto.
        let by_name = select_mounts(all.clone(), &names, &[], &kernel);
        assert_eq!(by_name.iter().map(|m| m.mountpoint.as_str()).collect::<Vec<_>>(), ["/boot/firmware"]);
        // Los sistemas con número anónimo (btrfs) se siguen reconociendo por el nombre.
        let sda = select_mounts(all.clone(), &["sda1".to_string()], &[("8:1".to_string(), "sda1".to_string())], &kernel);
        assert_eq!(sda.iter().map(|m| m.mountpoint.as_str()).collect::<Vec<_>>(), ["/srv"]);
        // Sin número en el montaje no se empareja por número, y lo ajeno no entra.
        let mut blank = mounted("tmpfs", "/x", "");
        blank.fstype = "tmpfs".into();
        assert!(select_mounts(vec![blank], &names, &[(String::new(), "mmcblk0".to_string())], &kernel).is_empty());
    }

    #[test]
    fn unmount_warns_about_volumes_mounted_below() {
        assert_eq!(still_mounted_below("/dev/sdb", &[]), None);
        let below = [mounted("/dev/sdb1", "/media/ana/uno", "8:17"), mounted("/dev/sdb2", "/media/ana/dos", "8:18"), mounted("/dev/sdb2", "/media/ana/dos", "8:18")];
        let text = still_mounted_below("/dev/sdb", &below).unwrap();
        assert_eq!(text, "/dev/sdb no está montado como tal, pero tiene volúmenes montados («/media/ana/uno», «/media/ana/dos»). Desmóntalos uno a uno.");
    }

    #[test]
    fn eject_only_external_whole_disks() {
        let nvme = "/sys/devices/pci0000:00/0000:00:06.2/0000:03:00.0/nvme/nvme0/nvme0n1";
        let sata = "/sys/devices/pci0000:00/0000:00:17.0/ata1/host0/target0:0:0/0:0:0:0/block/sda";
        let usb = "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host4/target4:0:0/4:0:0:0/block/sdb";
        assert!(!ejectable(nvme, false, "nvme0n1", None));
        assert!(!ejectable(sata, false, "sda", Some("0")));
        assert!(ejectable(usb, false, "sdb", Some("0")));
        // Lector de tarjetas interno o unidad óptica: medio extraíble.
        assert!(ejectable(sata, true, "sr0", Some("5")));
        // Una carpeta que solo empieza por «usb» no cuenta.
        assert!(!ejectable("/sys/devices/platform/usbphy/block/sdz", false, "sdz", None));
        // Tarjeta SD sí; memoria soldada a la placa no.
        assert!(ejectable("/sys/devices/platform/mmc_host/mmc0/mmc0:aaaa/block/mmcblk0", false, "mmcblk0", Some("SD")));
        assert!(!ejectable("/sys/devices/platform/mmc_host/mmc1/mmc1:0001/block/mmcblk1", false, "mmcblk1", Some("MMC")));

        assert!(eject_refusal("/dev/loop7", "loop7").unwrap().contains("imagen de disco"));
        // Algo que no es un disco conocido se rechaza como interno, sin tocar nada.
        assert!(eject_refusal("/dev/disknova-no-existe", "disknova-no-existe").unwrap().contains("disco interno"));
        // Con los discos reales del equipo, solo lectura de /sys: los internos se rechazan
        // antes de desmontar nada y las particiones también.
        for entry in std::fs::read_dir("/sys/block").unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let device = format!("/dev/{name}");
            let base = entry.path();
            let real = std::fs::canonicalize(&base).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            let internal = !real.contains("/usb") && read_trimmed(&format!("{}/removable", base.display())).as_deref() == Some("0") && !name.starts_with("mmcblk");
            if internal || name.starts_with("loop") {
                assert!(eject_refusal(&device, &name).is_some(), "{name}");
            }
            for part in device_tree(&name).iter().skip(1).filter(|p| Path::new(&format!("/sys/class/block/{}/partition", sys_name(p))).exists()) {
                assert!(eject_refusal(&format!("/dev/{part}"), part).unwrap().contains("partición"), "{part}");
            }
        }
    }

    #[test]
    fn attached_images_are_recognised_by_file_identity() {
        let dir = std::env::temp_dir().join(format!("disknova-sys-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, link, other) = (dir.join("a.img"), dir.join("enlace.img"), dir.join("otro.img"));
        std::fs::write(&a, b"datos").unwrap();
        std::fs::write(&other, b"datos").unwrap();
        std::fs::hard_link(&a, &link).unwrap();
        // Dos nombres del mismo archivo son el mismo archivo; dos archivos iguales, no.
        assert!(same_file(&a, &link) && same_file(&a, &a));
        assert!(!same_file(&a, &other));
        assert!(!same_file(&a, &dir.join("no-existe.img")) && !same_file(&dir.join("x"), &dir.join("x")));
        // Un archivo que no está conectado no se encuentra entre los bucles del equipo.
        assert_eq!(loop_for_file(&a), None);

        // « (deleted)» solo se quita si no hay un archivo que se llame así.
        let odd = dir.join("g (deleted)");
        std::fs::write(&odd, b"x").unwrap();
        let exists = |p: &str| Path::new(p).is_file();
        let odd_text = odd.to_string_lossy().into_owned();
        assert_eq!(strip_deleted(&odd_text, &exists), odd_text);
        let gone = format!("{} (deleted)", dir.join("borrado.img").display());
        assert_eq!(strip_deleted(&gone, &exists), dir.join("borrado.img").to_string_lossy());
        assert_eq!(strip_deleted("/a/b.img", &exists), "/a/b.img");
        // Borrado y, además, con ese final en su nombre: solo se quita la marca del núcleo.
        assert_eq!(strip_deleted("/no/existe/g (deleted) (deleted)", &exists), "/no/existe/g (deleted)");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn attaching_checks_mode_and_permissions() {
        assert_eq!(mode_conflict("/dev/loop7", true, true), None);
        assert_eq!(mode_conflict("/dev/loop7", false, false), None);
        let text = mode_conflict("/dev/loop7", true, false).unwrap();
        assert!(text.contains("de solo lectura") && text.contains("/dev/loop7") && text.contains("Desconéctala"), "{text}");
        let text = mode_conflict("/dev/loop7", false, true).unwrap();
        assert!(text.contains("de lectura y escritura"), "{text}");

        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("disknova-sys-perm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("protegida.img");
        std::fs::write(&file, vec![0u8; 4096]).unwrap();
        assert_eq!(check_image_access(&file, "protegida.img", false), Ok(()));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(check_image_access(&file, "protegida.img", true), Ok(()));
        // El administrador puede escribir en cualquier archivo: ahí no hay nada que comprobar.
        let root = std::fs::metadata("/proc/self").map(|m| m.uid() == 0).unwrap_or(false);
        if !root {
            let text = check_image_access(&file, "protegida.img", false).unwrap_err();
            assert_eq!(text, "No tienes permiso de escritura sobre «protegida.img». Conéctala en modo de solo lectura.");
            // Y al conectar se avisa antes de llamar al servicio, sin hablar de contraseñas.
            let text = attach_image(file.to_str().unwrap(), false).unwrap_err();
            assert!(text.contains("permiso de escritura") && !text.contains("contraseña"), "{text}");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
            assert!(check_image_access(&file, "protegida.img", true).unwrap_err().contains("permiso para leer"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_optical_drives_and_card_service_areas_are_excluded() {
        // Un lector vacío da 1 GiB de tamaño, no 0.
        let empty = r#"{"blockdevices":[{"name":"sr0","type":"rom","size":1073741312,"tran":"sata","rm":true,"ro":false,"fstype":null,"mountpoints":[null]}]}"#;
        assert!(parse_lsblk(empty).unwrap().is_empty());
        let mut host = Fake::default();
        host.media.insert("sr0".into(), false);
        assert!(parse_with(empty, &host).unwrap().is_empty());
        // Con disco dentro (por ejemplo de música, sin sistema de archivos) sí se lista.
        host.media.insert("sr0".into(), true);
        let disks = parse_with(empty, &host).unwrap();
        assert_eq!(disks.len(), 1);
        assert!(disks[0].read_only && disks[0].external());
        // Sin dato del sistema, basta con que se vea contenido.
        let data = r#"{"blockdevices":[{"name":"sr0","type":"rom","size":700000000,"rm":true,"fstype":"iso9660","label":"CD"}]}"#;
        assert_eq!(parse_lsblk(data).unwrap().len(), 1);

        let emmc = r#"{"blockdevices":[
          {"name":"mmcblk0","type":"disk","size":31268536320,"pttype":"gpt"},
          {"name":"mmcblk0boot0","type":"disk","size":4194304,"ro":true},
          {"name":"mmcblk0boot1","type":"disk","size":4194304,"ro":true},
          {"name":"mmcblk0rpmb","type":"disk","size":4194304}]}"#;
        assert_eq!(parse_lsblk(emmc).unwrap().iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["mmcblk0"]);
        assert!(is_card_service_area("mmcblk0boot0") && is_card_service_area("mmcblk12boot1") && is_card_service_area("mmcblk0rpmb"));
        for name in ["mmcblk0", "mmcblk0p1", "mmcblkboot0", "mmcblk0boot", "mmcblk0bootx", "sdboot0", "mmcblk0rpmb1"] {
            assert!(!is_card_service_area(name), "{name}");
        }
    }

    #[test]
    fn extended_of_unknown_size_never_leaves_primary_space_behind() {
        // Extendida sin lógicas y sin datos del sistema: lo que hay detrás no se puede
        // ofrecer para una partición primaria, que quedaría encima de la extendida.
        let alone = r#"{"blockdevices":[{"name":"sda","type":"disk","size":10737418240,"pttype":"dos","children":[
          {"name":"sda1","type":"part","size":1073741824,"parttype":"0x83","start":2048},
          {"name":"sda2","type":"part","size":1024,"parttype":"0x5","start":2099200}]}]}"#;
        let d = &parse_lsblk(alone).unwrap()[0];
        let ext = d.extended().unwrap();
        assert_eq!(ext.end(), d.size);
        let frees: Vec<Segment> = d.segments().into_iter().filter(|s| matches!(s, Segment::Free { .. })).collect();
        assert!(!frees.is_empty());
        assert!(frees.iter().all(|s| matches!(s, Segment::Free { logical: true, .. })), "{frees:?}");

        // Con otra primaria detrás, la extendida llega como mucho hasta ella.
        let followed = r#"{"blockdevices":[{"name":"sda","type":"disk","size":10737418240,"pttype":"dos","children":[
          {"name":"sda1","type":"part","size":1073741824,"parttype":"0x83","start":2048},
          {"name":"sda2","type":"part","size":1024,"parttype":"0x5","start":2099200},
          {"name":"sda5","type":"part","size":1073741824,"parttype":"0x83","start":2101248},
          {"name":"sda3","type":"part","size":1073741824,"parttype":"0x83","start":12584960}]}]}"#;
        let d = &parse_lsblk(followed).unwrap()[0];
        let ext = d.extended().unwrap();
        let third = d.partitions.iter().find(|p| p.number == 3).unwrap();
        assert_eq!(ext.end(), third.start);
        for s in d.segments() {
            if let Segment::Free { start, logical, .. } = s {
                assert_eq!(logical, start < third.start, "hueco en {start}");
            }
        }
        // Si el sistema da el tamaño real, se respeta y el resto es espacio primario.
        let mut host = Fake::default();
        host.sizes.insert("sda2".into(), 2 * GIB);
        let d = &parse_with(alone, &host).unwrap()[0];
        assert_eq!(d.extended().unwrap().size, 2 * GIB);
        assert!(d.segments().iter().any(|s| matches!(s, Segment::Free { logical: false, .. })));
        // También si el propio listado ya trae un tamaño de verdad.
        let sized = alone.replace(r#""size":1024,"#, r#""size":3221225472,"#);
        assert_eq!(parse_lsblk(&sized).unwrap()[0].extended().unwrap().size, 3 * GIB);
    }

    #[test]
    fn own_squashfs_nested_tables_and_unknown_tables() {
        // Una imagen squashfs del usuario se lista; los paquetes del sistema, no.
        let squash = r#"{"blockdevices":[
          {"name":"loop40","type":"loop","size":2000000000,"fstype":"squashfs","ro":true,"mountpoints":["/run/media/ana/disk"]},
          {"name":"loop41","type":"loop","size":2000000000,"fstype":"squashfs","ro":true,"mountpoints":["/snap/cosa/1"]},
          {"name":"loop42","type":"loop","size":2000000000,"fstype":"squashfs","ro":true,"mountpoints":[null]}]}"#;
        let mut host = Fake::default();
        host.backing.insert("loop40".into(), Some("/home/ana/sistema.squashfs".into()));
        host.backing.insert("loop41".into(), Some("/opt/paquetes/cosa.snap".into()));
        host.backing.insert("loop42".into(), Some("/var/lib/snapd/snaps/otra_1.snap".into()));
        let disks = parse_with(squash, &host).unwrap();
        assert_eq!(disks.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["loop40"]);
        assert!(disks[0].read_only && disks[0].bus == Bus::Image);
        assert_eq!(disks[0].image_file.as_deref(), Some("/home/ana/sistema.squashfs"));
        // Sin saber el archivo de respaldo se mantiene la regla prudente: fuera todos.
        assert!(parse_lsblk(squash).unwrap().is_empty());

        // Varias rutas al mismo disco: las particiones cuelgan del dispositivo intermedio.
        let multipath = r#"{"blockdevices":[{"name":"sda","type":"disk","size":10737418240,"pttype":"gpt","children":[
          {"name":"mpatha","type":"mpath","size":10737418240,"pttype":"gpt","children":[
            {"name":"mpatha1","type":"part","size":10000000000,"fstype":"ext4","mountpoints":["/"],"start":2048}]}]}]}"#;
        let d = &parse_lsblk(multipath).unwrap()[0];
        assert!(d.read_only && d.busy() && d.system());
        assert_eq!(d.table, Table::None);
        assert!(d.partitions.is_empty() && d.segments().is_empty());
        assert_eq!(d.unallocated(), 0);
        assert_eq!(d.vol.holders.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), ["mpatha", "mpatha1"]);

        // Tabla de un tipo que no se maneja: se enseña con sus particiones, sin tocarla.
        let mac = r#"{"blockdevices":[{"name":"sdb","type":"disk","size":10737418240,"pttype":"mac","tran":"usb","ro":false,"children":[
          {"name":"sdb1","type":"part","size":32256,"start":1},
          {"name":"sdb2","type":"part","size":10000000000,"fstype":"hfsplus","start":64}]}]}"#;
        let d = &parse_lsblk(mac).unwrap()[0];
        assert_eq!((d.table, d.partitions.len()), (Table::None, 2));
        assert!(d.read_only && d.partitions.iter().all(|p| p.read_only));

        // Si lsblk no dice el tipo de tabla, se deduce de los tipos de partición.
        let old_mbr = r#"{"blockdevices":[{"name":"sdc","type":"disk","size":10737418240,"children":[
          {"name":"sdc1","type":"part","size":1073741824,"parttype":"0x83","start":2048}]}]}"#;
        let d = &parse_lsblk(old_mbr).unwrap()[0];
        assert!(d.table == Table::Mbr && !d.read_only);
        let old_gpt = old_mbr.replace("0x83", "0FC63DAF-8483-4772-8E79-3D69D8477DE4");
        let d = &parse_lsblk(&old_gpt).unwrap()[0];
        assert!(d.table == Table::Gpt && !d.read_only);
        // Sin ningún dato no se adivina: solo lectura.
        let unknown = old_mbr.replace(r#""parttype":"0x83","#, "");
        let d = &parse_lsblk(&unknown).unwrap()[0];
        assert!(d.table == Table::None && d.read_only);
    }

    #[test]
    fn udisks_messages_ignore_folder_names_and_labels() {
        let dev = "/dev/sdb1";
        // El nombre que el usuario pone a un volumen acaba en la ruta de montaje y no
        // debe confundirse con el motivo del fallo.
        let damaged = "Error mounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.Failed: Error mounting /dev/sdb1 at /run/media/ana/not mounted: mount() failed: Structure needs cleaning";
        assert_eq!(classify(damaged), Failure::Damaged);
        let wrong = "Error mounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.Failed: Error mounting /dev/sdb1 at /run/media/ana/not authorized: wrong fs type, bad option, bad superblock on /dev/sdb1, missing codepage or helper program, or other error";
        assert_eq!(classify(wrong), Failure::Damaged);
        let tricky = "Error mounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.Failed: Error mounting /dev/sdb1 at /run/media/ana/a: permission denied: target is busy: mount() failed: Structure needs cleaning";
        assert_eq!(classify(tricky), Failure::Damaged);
        assert!(explain(Action::Mount, dev, damaged).contains("parece dañado"));
        // El nombre del error manda sobre el texto.
        let busy = "Error powering off drive: GDBus.Error:org.freedesktop.UDisks2.Error.DeviceBusy: Error opening /dev/sdb2 for fsync: Device or resource busy";
        assert_eq!(classify(busy), Failure::Busy);
        let named = "Error unmounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.NotMounted: Device `/dev/sdb1' at /media/ana/permission denied: x";
        assert_eq!(classify(named), Failure::NotMounted);
        assert_eq!(classify("Error: GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown: The name org.freedesktop.UDisks2 was not provided by any .service files"), Failure::NoService);
        // Un permiso denegado sin más no es falta de autorización: no se habla de contraseñas.
        let file = "Error opening file /home/ana/a.img: Permission denied";
        assert_eq!(classify(file), Failure::Denied);
        let text = explain(Action::Attach, "«a.img»", file);
        assert!(text.contains("permiso denegado") && !text.contains("contraseña"), "{text}");
        let locked = "Error locking /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.Failed: Error locking /dev/dm-3: Command-line `cryptsetup luksClose' exited with non-zero exit status 5: Device luks-x is still in use.";
        assert_eq!(classify(locked), Failure::Busy);
        // Avisos alrededor del error: se busca la línea que lo lleva.
        let noisy = "(udisksctl:1): GLib-WARNING: algo\nError unmounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.DeviceBusy: target is busy\n\n";
        assert_eq!(error_line(noisy), "Error unmounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.DeviceBusy: target is busy");
        assert_eq!(classify(noisy), Failure::Busy);
        assert_eq!(service_error("x: GDBus.Error:org.freedesktop.UDisks2.Error.Failed: motivo: detalle"), Some(("Failed", "motivo: detalle")));
        assert_eq!(service_error("sin nada"), None);
        assert_eq!(error_line(""), "");
        assert_eq!(classify(""), Failure::Other);
    }

    #[test]
    fn udev_database_values() {
        let data = "S:disk/by-partuuid/0001\nI:123456\nE:ID_PART_ENTRY_SCHEME=dos\nE:ID_PART_ENTRY_SIZE=62914560\nE:ID_PART_ENTRY_SIZE_X=7\nE:ID_FS_TYPE=swap\nE:ID_CDROM_MEDIA=1\nG:systemd\n";
        // 62 914 560 sectores de 512 bytes son 30 GiB.
        assert_eq!(parse_udev_entry_size(data), Some(30 * GIB));
        assert_eq!(udev_value(data, "ID_FS_TYPE"), Some("swap"));
        assert_eq!(udev_value(data, "ID_CDROM_MEDIA"), Some("1"));
        // La clave entera, no un trozo.
        assert_eq!(udev_value(data, "ID_PART_ENTRY"), None);
        assert_eq!(udev_value(data, "ID_PART_ENTRY_SIZE_X"), Some("7"));
        assert_eq!(parse_udev_entry_size("E:ID_PART_ENTRY_SIZE=mucho\n"), None);
        assert_eq!(parse_udev_entry_size("E:ID_FS_TYPE=ext4\n"), None);
        assert_eq!(parse_udev_entry_size(""), None);

        // En el equipo real, lo que anota el sistema coincide con el tamaño de cada
        // partición normal (solo lectura de /sys y de la base de datos).
        for entry in std::fs::read_dir("/sys/class/block").unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().replace('!', "/");
            if !entry.path().join("partition").is_file() {
                continue;
            }
            let sectors: u64 = read_trimmed(&format!("{}/size", entry.path().display())).unwrap().parse().unwrap();
            if let (Some(bytes), true) = (Live.table_size(&name), sectors > 8) {
                assert_eq!(bytes, sectors * 512, "{name}");
                assert_eq!(Live.start_sector(&name), read_trimmed(&format!("{}/start", entry.path().display())).unwrap().parse().ok());
            }
        }
        assert_eq!(Live.table_size("disknova-no-existe"), None);
        assert_eq!(Live.has_media("disknova-no-existe"), None);
        assert_eq!(detected_fs("disknova-no-existe"), None);
    }
}
