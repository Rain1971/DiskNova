//! Modelo de discos y particiones tal como los ve Linux. Todas las posiciones y tamaños
//! van en bytes. Este módulo no toca el sistema: solo datos y cálculos.

use crate::{t, tkey, tr, MIB};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    Gpt,
    Mbr,
    /// Sin tabla de particiones (disco vacío o formateado entero).
    None,
}

impl Table {
    pub fn name(&self) -> &'static str {
        match self {
            Table::Gpt => "GPT",
            Table::Mbr => "MBR",
            Table::None => t("Sin tabla"),
        }
    }
    pub fn long_name(&self) -> &'static str {
        match self {
            Table::Gpt => t("Tabla de particiones GUID (GPT)"),
            Table::Mbr => t("Registro de arranque maestro (MBR)"),
            Table::None => t("Sin tabla de particiones"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bus {
    Nvme,
    Sata,
    Usb,
    Mmc,
    /// Imagen de disco conectada como dispositivo de bucle.
    Image,
    Other,
}

impl Bus {
    pub fn name(&self) -> &'static str {
        match self {
            Bus::Nvme => "NVMe",
            Bus::Sata => "SATA",
            Bus::Usb => "USB",
            Bus::Mmc => t("Tarjeta de memoria"),
            Bus::Image => t("Imagen de disco"),
            Bus::Other => t("Otro"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PartKind {
    /// Partición normal (GPT o primaria de MBR).
    #[default]
    Primary,
    /// Contenedor extendido de MBR.
    Extended,
    /// Partición lógica dentro de la extendida de MBR.
    Logical,
}

/// Dispositivo que depende de un volumen: cifrado LUKS abierto, volumen LVM, RAID…
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Holder {
    pub path: String,
    pub name: String,
    /// Tipo que da lsblk: «crypt», «lvm», «raid1»…
    pub kind: String,
    pub fs: String,
    pub label: String,
    pub size: u64,
    pub mountpoints: Vec<String>,
    pub used: Option<u64>,
    pub fs_size: Option<u64>,
}

/// Contenido de una partición (o de un disco entero sin tabla).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Volume {
    /// Sistema de archivos tal como lo nombra blkid: «ext4», «vfat», «ntfs», «exfat»,
    /// «btrfs», «xfs», «swap», «crypto_LUKS», «LVM2_member»… Vacío si no se reconoce.
    pub fs: String,
    pub label: String,
    pub uuid: String,
    /// Puntos de montaje activos; «[SWAP]» si es intercambio en uso.
    pub mountpoints: Vec<String>,
    /// Bytes usados y tamaño del sistema de archivos; solo se conocen si está montado.
    pub used: Option<u64>,
    pub fs_size: Option<u64>,
    pub holders: Vec<Holder>,
}

impl Volume {
    pub fn mounted(&self) -> bool {
        !self.mountpoints.is_empty()
    }
    /// Primer punto de montaje real (no «[SWAP]»).
    pub fn mountpoint(&self) -> Option<&str> {
        self.mountpoints.iter().map(String::as_str).find(|m| m.starts_with('/'))
    }
    pub fn swap_active(&self) -> bool {
        self.mountpoints.iter().any(|m| m == "[SWAP]")
    }
    /// En uso por el sistema: raíz, arranque, /usr, /var, /home, intercambio activo, o
    /// algún dispositivo dependiente (LUKS, LVM) en esas mismas condiciones.
    pub fn system(&self) -> bool {
        fn critical(m: &str) -> bool {
            matches!(m, "/" | "/boot" | "/boot/efi" | "/boot/firmware" | "/efi" | "/usr" | "/var" | "/home" | "[SWAP]")
        }
        self.mountpoints.iter().any(|m| critical(m)) || self.holders.iter().any(|h| h.mountpoints.iter().any(|m| critical(m)))
    }
    /// En uso de cualquier forma: montado, intercambio activo o con dependientes abiertos.
    pub fn busy(&self) -> bool {
        self.mounted() || !self.holders.is_empty()
    }
    pub fn free(&self) -> Option<u64> {
        match (self.fs_size, self.used) {
            (Some(t), Some(u)) => Some(t.saturating_sub(u)),
            _ => None,
        }
    }
    /// Nombre legible del sistema de archivos.
    pub fn fs_name(&self) -> String {
        fs_display(&self.fs)
    }
}

/// Nombre para mostrar de un sistema de archivos a partir del que da blkid. Los nombres
/// propios («FAT32», «NTFS»…) no se traducen.
pub fn fs_display(fs: &str) -> String {
    match fs {
        "" => t("Sin formato").into(),
        "vfat" => "FAT32".into(),
        "fat16" => "FAT16".into(),
        "fat12" => "FAT12".into(),
        "exfat" => "exFAT".into(),
        "ntfs" | "ntfs3" => "NTFS".into(),
        "swap" => t("Intercambio").into(),
        "crypto_LUKS" => t("Cifrado LUKS").into(),
        "LVM2_member" => t("Volumen físico LVM").into(),
        "linux_raid_member" => t("Miembro de RAID").into(),
        "iso9660" => "ISO 9660".into(),
        "squashfs" => "SquashFS".into(),
        "apfs" => "APFS".into(),
        "hfsplus" => "HFS+".into(),
        "BitLocker" => "BitLocker".into(),
        "zfs_member" => "ZFS".into(),
        other => other.to_string(),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Partition {
    /// «/dev/nvme0n1p2»
    pub path: String,
    /// «nvme0n1p2»
    pub name: String,
    pub number: u32,
    pub start: u64,
    pub size: u64,
    pub kind: PartKind,
    /// GUID de tipo en GPT (minúsculas) o código hexadecimal en MBR («0x83»).
    pub type_code: String,
    /// Nombre del tipo, ya en el idioma con el que se leyó el disco. Para decidir algo
    /// según el tipo se mira `type_code`, nunca este texto.
    pub type_name: String,
    /// Nombre de la partición en GPT.
    pub part_label: String,
    pub part_uuid: String,
    /// Marcada como de arranque (MBR) o partición de sistema EFI (GPT).
    pub bootable: bool,
    pub read_only: bool,
    pub vol: Volume,
}

impl Partition {
    pub fn end(&self) -> u64 {
        self.start + self.size
    }
    /// Nombre para mostrar: etiqueta del sistema de archivos, nombre GPT, punto de montaje
    /// o, a falta de todo, el tipo.
    pub fn display_name(&self) -> String {
        if !self.vol.label.is_empty() {
            return self.vol.label.clone();
        }
        // Los nombres GPT que ponen los instaladores por defecto no dicen nada: se tratan
        // como si no hubiera nombre y se usa el tipo, ya traducido.
        let generic = matches!(
            self.part_label.to_ascii_lowercase().as_str(),
            "basic data partition" | "efi system partition" | "microsoft reserved partition" | "linux filesystem" | "primary" | "linux swap" | "efi" | "msr"
        );
        if !self.part_label.is_empty() && !generic {
            return self.part_label.clone();
        }
        if self.vol.fs == "swap" {
            return t("Intercambio").into();
        }
        match self.vol.mountpoint() {
            Some("/") => return t("Sistema").into(),
            Some("/boot/efi") | Some("/efi") => return "EFI".into(),
            Some("/boot") => return t("Arranque").into(),
            Some("/home") => return t("Carpeta personal").into(),
            Some(m) => {
                // Sin etiqueta, el sistema monta el volumen en una carpeta con su UUID:
                // eso no es un nombre.
                if let Some(last) = m.rsplit('/').find(|s| !s.is_empty()) {
                    if !last.eq_ignore_ascii_case(&self.vol.uuid) {
                        return last.to_string();
                    }
                }
            }
            None => {}
        }
        if self.kind == PartKind::Extended {
            return t("Extendida").into();
        }
        // Los tipos genéricos no dicen nada que no diga ya el formato. Se reconocen por su
        // clave en español, no por el nombre ya traducido.
        let plain = matches!(type_key(&self.type_code), "Datos básicos" | "Linux" | "NTFS / exFAT" | "FAT32" | "FAT");
        if !self.type_name.is_empty() && (self.vol.fs.is_empty() || !plain) {
            return self.type_name.clone();
        }
        tr!("Volumen de {size}", size = crate::fmt_size(self.size))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Disk {
    /// «/dev/nvme0n1»
    pub path: String,
    /// «nvme0n1»
    pub name: String,
    pub model: String,
    pub vendor: String,
    pub serial: String,
    pub firmware: String,
    pub bus: Bus,
    pub size: u64,
    /// Tamaño de sector lógico y físico, en bytes.
    pub sector: u64,
    pub phys_sector: u64,
    pub table: Table,
    pub removable: bool,
    pub read_only: bool,
    pub rotational: bool,
    /// Archivo de respaldo si es una imagen conectada como bucle.
    pub image_file: Option<String>,
    pub partitions: Vec<Partition>,
    /// Contenido del disco entero cuando no tiene tabla de particiones.
    pub vol: Volume,
    /// Disco de demostración: ninguna operación lo toca.
    pub demo: bool,
}

impl Default for Disk {
    fn default() -> Self {
        Disk {
            path: String::new(),
            name: String::new(),
            model: String::new(),
            vendor: String::new(),
            serial: String::new(),
            firmware: String::new(),
            bus: Bus::Other,
            size: 0,
            sector: 512,
            phys_sector: 512,
            table: Table::None,
            removable: false,
            read_only: false,
            rotational: false,
            image_file: None,
            partitions: Vec::new(),
            vol: Volume::default(),
            demo: false,
        }
    }
}

/// Tramo del disco: una partición o un hueco libre.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Segment {
    /// Índice en `Disk::partitions`.
    Part(usize),
    /// Hueco utilizable, ya alineado a 1 MiB. `logical` indica que está dentro de la
    /// partición extendida de un disco MBR.
    Free { start: u64, size: u64, logical: bool },
}

impl Disk {
    pub fn display_name(&self) -> String {
        if let Some(f) = &self.image_file {
            if let Some(n) = f.rsplit('/').next() {
                return n.to_string();
            }
        }
        let m = self.model.trim();
        if !m.is_empty() {
            let v = self.vendor.trim();
            if !v.is_empty() && !m.to_lowercase().starts_with(&v.to_lowercase()) {
                return format!("{v} {m}");
            }
            return m.to_string();
        }
        match self.bus {
            Bus::Usb => t("Unidad USB").into(),
            Bus::Mmc => t("Tarjeta de memoria").into(),
            Bus::Image => t("Imagen de disco").into(),
            _ => tr!("Disco {name}", name = self.name),
        }
    }

    /// Externo: se puede desconectar (USB, tarjetas, medios extraíbles).
    pub fn external(&self) -> bool {
        self.removable || matches!(self.bus, Bus::Usb | Bus::Mmc)
    }

    /// Alguna parte del disco está en uso por el sistema (raíz, arranque, intercambio…).
    pub fn system(&self) -> bool {
        self.vol.system() || self.partitions.iter().any(|p| p.vol.system())
    }

    /// Alguna parte del disco está montada o en uso.
    pub fn busy(&self) -> bool {
        self.vol.busy() || self.partitions.iter().any(|p| p.vol.busy())
    }

    /// Primer y último byte (exclusivo) utilizables para particiones, alineados a 1 MiB.
    /// En GPT se reserva el final para la copia de la tabla.
    pub fn usable(&self) -> (u64, u64) {
        let first = MIB;
        let reserve = match self.table {
            Table::Gpt => 34 * self.sector.max(512),
            _ => 0,
        };
        let mut last = self.size.saturating_sub(reserve) / MIB * MIB;
        if self.table == Table::Mbr {
            // MBR no puede direccionar más allá de 2^32 sectores.
            let limit = (u32::MAX as u64) * self.sector.max(512) / MIB * MIB;
            last = last.min(limit);
        }
        (first, last.max(first))
    }

    pub fn extended(&self) -> Option<&Partition> {
        self.partitions.iter().find(|p| p.kind == PartKind::Extended)
    }

    /// Particiones y huecos en orden de posición. Los huecos menores de 1 MiB se omiten.
    /// La partición extendida no aparece como tramo: aparecen sus lógicas y sus huecos.
    pub fn segments(&self) -> Vec<Segment> {
        let mut out = Vec::new();
        if self.table == Table::None {
            return out;
        }
        let (first, last) = self.usable();
        let ext = self.extended().map(|e| (e.start, e.end()));
        let mut idx: Vec<usize> = (0..self.partitions.len()).filter(|&i| self.partitions[i].kind != PartKind::Extended).collect();
        idx.sort_by_key(|&i| self.partitions[i].start);

        let up = |v: u64| v.div_ceil(MIB) * MIB;
        let down = |v: u64| v / MIB * MIB;
        let push_free = |out: &mut Vec<Segment>, from: u64, to: u64| {
            // Parte el hueco en el borde de la extendida para marcar qué trozo es lógico.
            let mut cuts = vec![from, to];
            if let Some((es, ee)) = ext {
                for c in [es, ee] {
                    if c > from && c < to {
                        cuts.push(c);
                    }
                }
            }
            cuts.sort_unstable();
            for w in cuts.windows(2) {
                let logical = ext.is_some_and(|(es, ee)| w[0] >= es && w[1] <= ee);
                // Dentro de la extendida cada lógica necesita 1 MiB propio para su EBR.
                let a = up(if logical { w[0] + MIB } else { w[0] }.max(first));
                let b = down(w[1].min(last));
                if b > a && b - a >= MIB {
                    out.push(Segment::Free { start: a, size: b - a, logical });
                }
            }
        };

        let mut cursor = first;
        for i in idx {
            let p = &self.partitions[i];
            if p.start > cursor {
                push_free(&mut out, cursor, p.start);
            }
            out.push(Segment::Part(i));
            cursor = cursor.max(p.end());
        }
        if last > cursor {
            push_free(&mut out, cursor, last);
        }
        out
    }

    /// Espacio sin asignar total.
    pub fn unallocated(&self) -> u64 {
        if self.table == Table::None {
            return 0;
        }
        self.segments().iter().map(|s| if let Segment::Free { size, .. } = s { *size } else { 0 }).sum()
    }

    /// Hueco libre que empieza justo detrás de la partición `i` (para ampliarla).
    pub fn free_after(&self, i: usize) -> u64 {
        let segs = self.segments();
        let Some(pos) = segs.iter().position(|s| *s == Segment::Part(i)) else { return 0 };
        match segs.get(pos + 1) {
            Some(Segment::Free { start, size, logical }) => {
                let p = &self.partitions[i];
                let same_zone = *logical == (p.kind == PartKind::Logical);
                // El hueco debe empezar pegado (con el margen de alineación) al final.
                if same_zone && start.saturating_sub(p.end()) < 2 * MIB {
                    start + size - p.end()
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    /// Cuántas particiones primarias más admite un disco MBR (máximo 4 contando la extendida).
    pub fn mbr_primary_slots(&self) -> usize {
        4usize.saturating_sub(self.partitions.iter().filter(|p| p.kind != PartKind::Logical).count())
    }
}

/// Clave (el nombre en español) del tipo de partición a partir de su GUID (GPT) o código
/// (MBR); vacía si no se conoce. Sirve para comparar: para mostrar, [`type_name`].
pub fn type_key(code: &str) -> &'static str {
    let c = code.to_ascii_lowercase();
    match c.as_str() {
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b" | "0xef" => tkey("Sistema EFI"),
        "0fc63daf-8483-4772-8e79-3d69d8477de4" | "0x83" => "Linux",
        "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f" | "0x82" => tkey("Intercambio de Linux"),
        "e6d6d379-f507-44c2-a23c-238f2a3df928" | "0x8e" => "Linux LVM",
        "a19d880f-05fc-4d3b-a006-743f0f84911e" | "0xfd" => "Linux RAID",
        "933ac7e1-2eb4-4f13-b844-0e14e2aef915" => "Linux /home",
        "4f68bce3-e8cd-4db1-96e7-fbcaf984b709" => tkey("Raíz de Linux (x86-64)"),
        "bc13c2ff-59e6-4262-a352-b275fd6f7172" => tkey("Arranque de Linux"),
        "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7" => tkey("Datos básicos"),
        "e3c9e316-0b5c-4db8-817d-f92df00215ae" => tkey("Reservada de Microsoft"),
        "de94bba4-06d1-4d40-a16a-bfd50179d6ac" | "0x27" => tkey("Recuperación de Windows"),
        "21686148-6449-6e6f-744e-656564454649" => tkey("Arranque BIOS"),
        "48465300-0000-11aa-aa11-00306543ecac" | "0xaf" => "Apple HFS+",
        "7c3457ef-0000-11aa-aa11-00306543ecac" => "Apple APFS",
        "0x07" => "NTFS / exFAT",
        "0x0b" | "0x0c" => "FAT32",
        "0x01" | "0x04" | "0x06" | "0x0e" => "FAT",
        "0x05" | "0x0f" | "0x85" => tkey("Extendida"),
        "0xee" => tkey("Protección GPT"),
        _ => "",
    }
}

/// Nombre, en el idioma actual, del tipo de partición a partir de su GUID (GPT) o código
/// (MBR). Si no se conoce, `fallback` (el nombre que da el sistema, sin traducir).
pub fn type_name(code: &str, fallback: &str) -> String {
    match type_key(code) {
        "" => fallback.to_string(),
        key => t(key).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const G: u64 = 1024 * MIB;

    fn part(n: u32, start: u64, size: u64, kind: PartKind) -> Partition {
        Partition { number: n, start, size, kind, ..Default::default() }
    }

    #[test]
    fn gpt_segments_and_free() {
        let d = Disk {
            size: 100 * G,
            table: Table::Gpt,
            partitions: vec![part(1, MIB, 512 * MIB, PartKind::Primary), part(2, 10 * G, 20 * G, PartKind::Primary)],
            ..Default::default()
        };
        let s = d.segments();
        assert_eq!(s.len(), 4);
        assert_eq!(s[0], Segment::Part(0));
        assert_eq!(s[1], Segment::Free { start: 513 * MIB, size: 10 * G - 513 * MIB, logical: false });
        assert_eq!(s[2], Segment::Part(1));
        // El final reserva la copia de la tabla GPT: el último MiB no es utilizable.
        assert_eq!(s[3], Segment::Free { start: 30 * G, size: 70 * G - MIB, logical: false });
        assert_eq!(d.free_after(0), 10 * G - 513 * MIB);
        assert_eq!(d.free_after(1), 70 * G - MIB);
    }

    #[test]
    fn tiny_gaps_are_ignored() {
        let d = Disk {
            size: 10 * G,
            table: Table::Gpt,
            partitions: vec![part(1, MIB, G, PartKind::Primary), part(2, G + MIB + 4096, 8 * G, PartKind::Primary)],
            ..Default::default()
        };
        let frees = d.segments().iter().filter(|s| matches!(s, Segment::Free { .. })).count();
        assert_eq!(frees, 1);
        assert_eq!(d.free_after(0), 0);
    }

    #[test]
    fn mbr_logical_zone() {
        let d = Disk {
            size: 50 * G,
            table: Table::Mbr,
            partitions: vec![
                part(1, MIB, 10 * G, PartKind::Primary),
                part(2, 10 * G + MIB, 30 * G, PartKind::Extended),
                part(5, 10 * G + 2 * MIB, 5 * G, PartKind::Logical),
            ],
            ..Default::default()
        };
        let s = d.segments();
        assert_eq!(s[0], Segment::Part(0));
        assert_eq!(s[1], Segment::Part(2));
        assert!(matches!(s[2], Segment::Free { logical: true, .. }));
        assert!(matches!(s[3], Segment::Free { logical: false, .. }));
        assert_eq!(d.mbr_primary_slots(), 2);
        if let Segment::Free { start, size, .. } = s[2] {
            assert_eq!(start % MIB, 0);
            assert!(start + size <= 40 * G + MIB);
        }
    }

    #[test]
    fn mbr_limit_2tib() {
        let d = Disk { size: 3 * 1024 * G, table: Table::Mbr, ..Default::default() };
        let (_, last) = d.usable();
        assert!(last <= 2 * 1024 * G);
    }

    #[test]
    fn names() {
        let mut p = part(1, MIB, G, PartKind::Primary);
        assert_eq!(p.display_name(), "Volumen de 1,00 GB");
        p.vol.mountpoints = vec!["/".into()];
        assert_eq!(p.display_name(), "Sistema");
        assert!(p.vol.system());
        p.vol.label = "Datos".into();
        assert_eq!(p.display_name(), "Datos");
        assert_eq!(type_name("0x83", "x"), "Linux");
        assert_eq!(type_name("0xEF", "x"), "Sistema EFI");
        assert_eq!(type_name("0x99", "Otra cosa"), "Otra cosa");
        // Un tipo genérico no hace de nombre si ya hay formato; uno específico, sí.
        let mut q = part(2, MIB, G, PartKind::Primary);
        q.vol.fs = "ext4".into();
        q.type_code = "0x83".into();
        q.type_name = type_name("0x83", "");
        assert_eq!(q.display_name(), "Volumen de 1,00 GB");
        q.type_code = "0xef".into();
        q.type_name = type_name("0xef", "");
        assert_eq!(q.display_name(), "Sistema EFI");
        q.vol.fs.clear();
        q.type_code = "0x83".into();
        q.type_name = type_name("0x83", "");
        assert_eq!(q.display_name(), "Linux");
    }
}
