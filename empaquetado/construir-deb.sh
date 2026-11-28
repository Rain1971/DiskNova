#!/usr/bin/env bash
# Compila DiskNova y genera el paquete .deb en dist/.
# No necesita privilegios: los archivos del paquete se registran como root:root
# al empaquetar, sin cambiar el propietario en el disco.
set -euo pipefail
# Permisos independientes de la umask de quien lo ejecute: 755 en directorios
# y programas, 644 en el resto.
umask 022
export LC_ALL=C
cd "$(dirname "$0")/.."

fallo() { echo "construir-deb: $*" >&2; exit 1; }
for orden in cargo dpkg dpkg-deb objdump md5sum; do
    command -v "$orden" >/dev/null 2>&1 || fallo "falta la orden «$orden»"
done

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$version" ] || fallo "no se ha podido leer la versión en Cargo.toml"
arch=$(dpkg --print-architecture)
pkg="disknova_${version}_${arch}"
raiz="target/deb/$pkg"
bin="target/release/disknova"

# Se compila siempre en target/ del proyecto, aunque quien lo ejecute tenga
# configurado otro directorio: el resto del script busca ahí el binario.
export CARGO_TARGET_DIR="$PWD/target"
# Las rutas del equipo donde se compila no deben quedar dentro del binario.
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$rustup_home=/rustup --remap-path-prefix=$PWD=."
cargo build --release --locked

# --- Dependencias de bibliotecas, calculadas a partir del binario ------------
#
# El binario exige la versión de glibc con la que se ha compilado, así que la
# dependencia no se puede escribir a mano: se obtiene del propio ejecutable.
# Para que el paquete sirva en sistemas más antiguos hay que construirlo en el
# más antiguo que se quiera admitir.

# Con dpkg-shlibdeps (paquete dpkg-dev), que es la herramienta de referencia.
shlib_deps_dpkg() {
    local tmp out
    tmp=$(mktemp -d)
    mkdir "$tmp/debian"
    printf 'Source: disknova\n\nPackage: disknova\nArchitecture: any\n' > "$tmp/debian/control"
    out=$(cd "$tmp" && dpkg-shlibdeps -O -e "$1" 2>/dev/null) || out=""
    rm -rf "$tmp"
    printf '%s\n' "$out" | sed -n 's/^shlibs:Depends=//p'
}

# Sin dpkg-shlibdeps: se deduce de las bibliotecas enlazadas y de la versión
# GLIBC_ más alta entre los símbolos obligatorios (los débiles no impiden
# arrancar con una glibc anterior).
shlib_deps_objdump() {
    local needed lib glibc deps="" gcc=""
    needed=$(objdump -p "$1" | awk '$1 == "NEEDED" { print $2 }')
    for lib in $needed; do
        case "$lib" in
            libc.so.6 | libm.so.6 | libdl.so.2 | libpthread.so.0 | librt.so.1 | libutil.so.1 | ld-linux*.so.*) ;;
            libgcc_s.so.1) gcc="libgcc-s1" ;;
            *) fallo "biblioteca enlazada sin paquete conocido: $lib (instala dpkg-dev para calcularlo)" ;;
        esac
    done
    glibc=$(objdump -T "$1" | awk '/\*UND\*/ && $2 != "w"' | grep -o 'GLIBC_[0-9][0-9.]*' \
        | sed 's/^GLIBC_//' | sort -uV | tail -1)
    [ -n "$glibc" ] || fallo "no se ha podido leer la versión de glibc que exige $1"
    deps="libc6 (>= $glibc)"
    [ -z "$gcc" ] || deps="$deps, $gcc"
    printf '%s\n' "$deps"
}

shlibs=""
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
    shlibs=$(shlib_deps_dpkg "$PWD/$bin")
fi
[ -n "$shlibs" ] || shlibs=$(shlib_deps_objdump "$bin")
[ -n "$shlibs" ] || fallo "no se han podido calcular las dependencias de $bin"

# Bibliotecas que el programa abre al arrancar (ventana, teclado y gráficos) y
# que por eso no figuran como enlazadas. Cada una se traduce a su paquete; si
# una versión nueva de las dependencias abre otra distinta, el script se
# detiene en lugar de generar un paquete al que le falte.
runtime_package() {
    case "$1" in
        libEGL.so.1) echo libegl1 ;;
        libGL.so.1) echo libgl1 ;;
        libwayland-client.so.0) echo libwayland-client0 ;;
        libwayland-egl.so.1) echo libwayland-egl1 ;;
        libxkbcommon.so.0) echo libxkbcommon0 ;;
        libxkbcommon-x11.so.0) echo libxkbcommon-x11-0 ;;
        libX11.so.6) echo libx11-6 ;;
        libX11-xcb.so.1) echo libx11-xcb1 ;;
        libxcb.so.1) echo libxcb1 ;;
        libXcursor.so.1) echo libxcursor1 ;;
        libXi.so.6) echo libxi6 ;;
        libXrender.so.1) echo libxrender1 ;;
        *) return 1 ;;
    esac
}
enlazadas=$(objdump -p "$bin" | awk '$1 == "NEEDED" { print $2 }')
runtime_deps=""
for lib in $(grep -aoE 'lib[A-Za-z0-9_+-]+\.so\.[0-9]+' "$bin" | sort -u); do
    if printf '%s\n' "$enlazadas" | grep -qxF "$lib"; then continue; fi
    # Un nombre pegado a otro texto del binario puede arrastrar un prefijo:
    # se prueba también con la parte final que empieza en cada «lib».
    paquete=""
    resto="$lib"
    while :; do
        if paquete=$(runtime_package "$resto"); then break; fi
        paquete=""
        case "${resto#lib}" in
            *lib*) resto="lib${resto#lib*lib}" ;;
            *) break ;;
        esac
    done
    [ -n "$paquete" ] || fallo "el binario abre $lib y no se sabe a qué paquete pertenece: añádelo a runtime_package"
    case ", $runtime_deps," in
        *", $paquete,"*) ;;
        *) runtime_deps="$runtime_deps, $paquete" ;;
    esac
done
[ -n "$runtime_deps" ] || fallo "no se han encontrado en $bin las bibliotecas gráficas que abre al arrancar"

# --- Contenido del paquete ---------------------------------------------------

rm -rf "$raiz"
install -Dm755 "$bin" "$raiz/usr/bin/disknova"
install -Dm644 empaquetado/es.rsalas.disknova.desktop "$raiz/usr/share/applications/es.rsalas.disknova.desktop"
install -Dm644 empaquetado/es.rsalas.disknova.policy "$raiz/usr/share/polkit-1/actions/es.rsalas.disknova.policy"
install -Dm644 empaquetado/es.rsalas.disknova.metainfo.xml "$raiz/usr/share/metainfo/es.rsalas.disknova.metainfo.xml"
install -Dm644 LICENSE "$raiz/usr/share/doc/disknova/copyright"
install -Dm644 README.md "$raiz/usr/share/doc/disknova/README.md"
for n in 32 48 64 128 256 512; do
    dir="$raiz/usr/share/icons/hicolor/${n}x${n}/apps"
    mkdir -p "$dir"
    "$bin" --icono "$n" "$dir/es.rsalas.disknova.png"
    chmod 644 "$dir/es.rsalas.disknova.png"
done

tam=$(du -sk "$raiz" | cut -f1)
mkdir -p "$raiz/DEBIAN"
(cd "$raiz" && find usr -type f -print0 | sort -z | xargs -0 md5sum) > "$raiz/DEBIAN/md5sums"
cat > "$raiz/DEBIAN/control" <<CONTROL
Package: disknova
Version: $version
Section: admin
Priority: optional
Architecture: $arch
Maintainer: Rafael Salas <61752351+Rain1971@users.noreply.github.com>
Installed-Size: $tam
Depends: $shlibs, util-linux, fdisk, udisks2, pkexec | policykit-1, polkitd | policykit-1, e2fsprogs$runtime_deps
Recommends: dosfstools, exfatprogs, ntfs-3g, smartmontools, parted, xdg-desktop-portal, zenity, xdg-utils, fonts-ubuntu, fonts-noto-cjk
Suggests: btrfs-progs, xfsprogs
Homepage: https://github.com/Rain1971/DiskNova
Description: Utilidad de discos de cristal
 DiskNova reúne en una ventana sencilla lo necesario para trabajar con discos:
 crear, formatear, redimensionar y eliminar particiones; comprobar y reparar
 sistemas de archivos; crear, restaurar y clonar imágenes de disco; ver el
 estado de salud, medir la velocidad, explorar la superficie, recuperar
 archivos borrados y analizar qué ocupa el espacio.
CONTROL

cat > "$raiz/DEBIAN/postinst" <<'POST'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then update-desktop-database -q /usr/share/applications || true; fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true; fi
exit 0
POST
cp "$raiz/DEBIAN/postinst" "$raiz/DEBIAN/postrm"
chmod 755 "$raiz/DEBIAN/postinst" "$raiz/DEBIAN/postrm"
chmod 644 "$raiz/DEBIAN/control" "$raiz/DEBIAN/md5sums"

# Nada dentro del paquete puede quedar con escritura para el grupo o para
# otros, ni con un modo que no sea 755 o 644.
raros=$(find "$raiz" \( -type d ! -perm 755 \) -o \( -type f ! -perm 755 ! -perm 644 \) -o \( ! -type d ! -type f \))
[ -z "$raros" ] || fallo "permisos inesperados en el paquete:"$'\n'"$raros"

mkdir -p dist
# --root-owner-group registra todo como root:root sin necesitar privilegios.
dpkg-deb --root-owner-group --build "$raiz" "dist/$pkg.deb" >/dev/null
echo "Paquete creado: dist/$pkg.deb"
dpkg-deb --info "dist/$pkg.deb" | sed -n '1,4p'
dpkg-deb --field "dist/$pkg.deb" Depends | sed 's/^/ Dependencias: /'
