//! Prueba de extremo a extremo de las operaciones de disco sobre un dispositivo de bucle.
//! Solo acepta rutas /dev/loopN: nunca toca un disco real. La lanza pruebas/prueba-disco-virtual.sh.

use nucleo::model::{Disk, Table};
use nucleo::ops::{self, Event, Fs, Op};
use nucleo::runner::Local;
use nucleo::{i18n, sys, MIB};

fn disk(path: &str) -> Disk {
    let all = sys::scan().expect("no se pudieron leer los discos");
    all.into_iter().find(|d| d.path == path).unwrap_or_else(|| panic!("{path} no aparece en la lista de discos"))
}

fn run(path: &str, op: Op) -> String {
    let d = disk(path);
    let title = op.title(&d);
    println!("\n▶ {title}");
    if let Err(e) = ops::validate(&d, &op) {
        panic!("validación rechazada: {e}");
    }
    let out = ops::execute(&mut Local, &d, &op, &mut |ev| {
        if let Event::Step(s) = ev {
            println!("   · {s}");
        }
    });
    match out {
        Ok(text) => {
            if !text.is_empty() {
                println!("   = {text}");
            }
            text
        }
        Err(e) => panic!("«{title}» ha fallado: {e}"),
    }
}

fn free(path: &str) -> (u64, u64) {
    let d = disk(path);
    ops::usable_segments(&d)
        .into_iter()
        .filter_map(|s| if let nucleo::model::Segment::Free { start, size, .. } = s { Some((start, size)) } else { None })
        .max_by_key(|f| f.1)
        .expect("no queda espacio libre")
}

fn check(cond: bool, what: &str) {
    if cond {
        println!("   ✔ {what}");
    } else {
        panic!("✖ {what}");
    }
}

fn main() {
    // Las comprobaciones leen el texto de los resultados: se fija el español, el idioma
    // de origen, para que no dependan del idioma del entorno ni de los ajustes.
    i18n::set_lang(i18n::Lang::Es);
    let path = std::env::args().nth(1).expect("uso: prueba_bucle /dev/loopN");
    let name = path.strip_prefix("/dev/loop").unwrap_or("");
    assert!(!name.is_empty() && name.chars().all(|c| c.is_ascii_digit()), "por seguridad solo se aceptan dispositivos /dev/loopN");
    let d = disk(&path);
    assert!(d.image_file.is_some(), "{path} no es una imagen conectada como bucle");
    assert!(!d.system() && !d.busy(), "{path} está en uso");
    println!("Disco de prueba: {} ({})", d.display_name(), nucleo::fmt_size(d.size));

    // 1. Borrar con GPT y una partición ext4 que lo ocupa todo.
    run(&path, Op::EraseDisk { table: Table::Gpt, fs: Fs::Ext4, label: "Prueba".into() });
    let d = disk(&path);
    check(d.table == Table::Gpt && d.partitions.len() == 1, "tabla GPT con una partición");
    check(d.partitions[0].vol.fs == "ext4" && d.partitions[0].vol.label == "Prueba", "ext4 con nombre «Prueba»");

    // 2. Encoger la partición ext4 y comprobar que el sistema de archivos sigue sano.
    run(&path, Op::Resize { number: 1, new_size: 200 * MIB });
    let d = disk(&path);
    check(d.partitions[0].size == 200 * MIB, "partición encogida a 200 MB");
    let res = run(&path, Op::Check { number: Some(1), repair: false });
    check(!res.to_lowercase().contains("requieren"), "ext4 sin errores tras encoger");

    // 3. Crear particiones con los formatos disponibles en el hueco libre.
    for (fs, label, size) in [(Fs::Fat32, "FAT", 100 * MIB), (Fs::ExFat, "EXFAT", 100 * MIB), (Fs::Ntfs, "NTFS", 100 * MIB), (Fs::Swap, "swap", 64 * MIB)] {
        if !fs.available() {
            println!("\n(se omite {}: falta el programa de formato)", fs.name());
            continue;
        }
        let (start, max) = free(&path);
        run(&path, Op::Create { start, size: size.min(max), fs, label: label.into() });
        let d = disk(&path);
        let p = d.partitions.iter().find(|p| p.start == start).expect("la partición nueva no aparece");
        check(p.vol.fs == fs.id(), &format!("partición {} creada como {}", p.number, fs.id()));
        if fs != Fs::Swap {
            let res = run(&path, Op::Check { number: Some(p.number), repair: false });
            check(!res.to_lowercase().contains("requieren"), "sin errores");
        }
    }

    // 4. Ampliar la ext4 no es posible (tiene vecinas pegadas): debe rechazarse con un motivo.
    let d = disk(&path);
    check(ops::validate(&d, &Op::Resize { number: 1, new_size: 300 * MIB }).is_err(), "ampliar sobre una partición vecina se rechaza");

    // 5. Cambiar nombre, eliminar la segunda y volver a ampliar la primera.
    run(&path, Op::SetLabel { number: Some(1), label: "Datos".into() });
    check(disk(&path).partitions[0].vol.label == "Datos", "nombre cambiado a «Datos»");
    let n_before = disk(&path).partitions.len();
    run(&path, Op::Delete { number: 2 });
    check(disk(&path).partitions.len() == n_before - 1, "partición 2 eliminada");
    let d = disk(&path);
    let (_, max) = ops::resize_limits(&d, 0).expect("límites de la partición 1");
    run(&path, Op::Resize { number: 1, new_size: max });
    let d = disk(&path);
    check(d.partitions[0].size == max, "partición 1 ampliada sobre el hueco");
    let res = run(&path, Op::Check { number: Some(1), repair: true });
    check(!res.to_lowercase().contains("requieren"), "ext4 sin errores tras ampliar");

    // 6. Copia y restauración de la tabla de particiones.
    let file = std::env::temp_dir().join(format!("disknova-prueba-{}.tabla", std::process::id()));
    run(&path, Op::BackupTable { file: file.clone() });
    let before: Vec<(u64, u64)> = disk(&path).partitions.iter().map(|p| (p.start, p.size)).collect();
    run(&path, Op::Delete { number: 1 });
    run(&path, Op::RestoreTable { file: file.clone() });
    let after: Vec<(u64, u64)> = disk(&path).partitions.iter().map(|p| (p.start, p.size)).collect();
    let _ = std::fs::remove_file(&file);
    check(before == after, "tabla restaurada idéntica a la guardada");
    check(disk(&path).partitions[0].vol.fs == "ext4", "los datos de la partición 1 siguen ahí");

    // 7. Disco MBR con marca de arranque y formato de una partición existente.
    run(&path, Op::EraseDisk { table: Table::Mbr, fs: Fs::Fat32, label: "USB".into() });
    let d = disk(&path);
    check(d.table == Table::Mbr && d.partitions.len() == 1 && d.partitions[0].vol.fs == "vfat", "MBR con una partición FAT32");
    run(&path, Op::SetBootable { number: 1, on: true });
    check(disk(&path).partitions[0].bootable, "marca de arranque puesta");
    run(&path, Op::Format { number: Some(1), fs: Fs::Ext4, label: "Linux".into() });
    let d = disk(&path);
    check(d.partitions[0].vol.fs == "ext4" && d.partitions[0].vol.label == "Linux", "partición reformateada como ext4");

    println!("\n✔ Todas las pruebas han pasado.");
}
