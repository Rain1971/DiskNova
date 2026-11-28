#!/usr/bin/env bash
# Prueba real de las operaciones de DiskNova sobre un disco VIRTUAL (un archivo de 1 GB
# conectado como dispositivo de bucle). No toca ningún disco del equipo.
#
#   Uso:  sudo pruebas/prueba-disco-virtual.sh
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "$(id -u)" -ne 0 ]; then
    echo "Esta prueba necesita permisos de administrador: sudo $0" >&2
    exit 1
fi
bin=target/release/examples/prueba_bucle
if [ ! -x "$bin" ]; then
    echo "Compila antes la prueba (sin sudo): cargo build --release -p disknova-nucleo --example prueba_bucle" >&2
    exit 1
fi

img=$(mktemp /var/tmp/disknova-prueba-XXXXXX.img)
truncate -s 1G "$img"
dev=$(losetup --find --show --partscan "$img")
limpiar() {
    for p in "$dev"p*; do [ -e "$p" ] && umount "$p" 2>/dev/null || true; done
    losetup -d "$dev" 2>/dev/null || true
    rm -f "$img"
}
trap limpiar EXIT
echo "Disco virtual: $dev ($img)"
"$bin" "$dev"
