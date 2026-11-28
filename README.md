# DiskNova

**Utilidad de discos de cristal para Linux.** Una sola ventana, sencilla, para todo lo que se hace con un disco: ver qué tiene, crear y redimensionar particiones, formatear, comprobar y reparar, crear y restaurar imágenes, medir su salud y su velocidad, recuperar archivos borrados, averiguar qué ocupa el espacio y copiar archivos de un sitio a otro.

Está escrita en Rust. La ventana es translúcida: en compositores que desenfocan el fondo (como Hyprland) se ve como vidrio esmerilado; en los demás usa un fondo casi opaco con el mismo diseño.

![Vista general](docs/capturas/resumen.png)
![Archivos](docs/capturas/archivos.png)

> **Aviso.** DiskNova modifica tablas de particiones y sistemas de archivos: un error o un corte de corriente durante una operación puede hacer perder datos. Haz copia de seguridad antes de borrar, formatear, redimensionar o restaurar una imagen. El programa se distribuye sin garantía de ningún tipo y su autor no se hace responsable de los daños que pueda causar su uso (véase [Descargo de responsabilidad](#descargo-de-responsabilidad)).

---

## Índice

- [Características](#características)
- [Seguridad](#seguridad)
- [Requisitos](#requisitos)
- [Instalación](#instalación)
- [Compilar desde el código](#compilar-desde-el-código)
- [Uso](#uso)
- [Menús](#menús)
- [Atajos de teclado](#atajos-de-teclado)
- [Idiomas](#idiomas)
- [Cómo funciona](#cómo-funciona)
- [Estructura del código](#estructura-del-código)
- [Pruebas](#pruebas)
- [Solución de problemas](#solución-de-problemas)
- [Descargo de responsabilidad](#descargo-de-responsabilidad)
- [Licencia](#licencia)
- [Autor](#autor)

---

## Características

### Vista de discos
- **Barra lateral** con los discos agrupados en *Internos*, *Externos* e *Imágenes de disco*, cada uno con sus volúmenes. Un punto verde indica que el volumen está montado.
- **Mapa del disco**: cada partición es un tramo de color proporcional a su tamaño, con la parte ocupada más intensa; el espacio sin asignar aparece rayado. Se puede pulsar cualquier tramo.
- **Ficha de información** del disco (modelo, número de serie, firmware, conexión, tabla de particiones, sectores) o del volumen (sistema de archivos, punto de montaje, capacidad usada y libre, tipo, UUID, posición exacta).
- La lista se actualiza sola al conectar o desconectar un disco, o al montar algo.

### Particiones
| Acción | Qué hace |
|--------|----------|
| **Borrar disco** | Tabla de particiones nueva (GPT o MBR) y, si se quiere, una partición que ocupa todo el disco ya formateada |
| **Nueva partición** | En cualquier hueco libre, con el tamaño y el formato elegidos |
| **Formatear** | ext4, FAT32, exFAT, NTFS, Btrfs, XFS o intercambio |
| **Redimensionar** | Amplía o reduce conservando los datos (ext2/3/4 y NTFS en ambos sentidos; Btrfs y XFS solo ampliar) |
| **Cambiar nombre** | Etiqueta del volumen |
| **Eliminar** | Borra la partición y deja su espacio libre |
| **Montar / Desmontar / Expulsar / Desconectar imagen** | Sin contraseña para discos externos |
| **Comprobar y reparar** | Comprueba el sistema de archivos y, si hace falta, lo repara |
| **Marcar como arranque / Quitar marca de arranque** | Solo en discos MBR |
| **Guardar / restaurar la tabla** | Copia de seguridad de la tabla de particiones en un archivo |

Solo se ofrecen los formatos cuyo programa está instalado; los demás aparecen desactivados indicando qué paquete falta.

### Imágenes de disco
- **Crear imagen** de un disco o de una partición en un archivo.
- **Restaurar imagen** en un disco, con verificación opcional por relectura.
- **Clonar** un disco en otro.
- **Abrir una imagen** (`.img`, `.iso`, `.raw`…) como si fuera un disco más: aparece en la barra lateral y se puede montar, examinar y particionar.
- Progreso con velocidad y tiempo restante, y botón para detener.

### Herramientas
- **Estado de salud (SMART)**: veredicto del disco, temperatura, horas de uso, desgaste, datos escritos y sectores reasignados (discos SATA, NVMe y SAS).
- **Prueba de velocidad**: lectura secuencial y aleatoria. Solo lee; no escribe nada en el disco.
- **Explorar la superficie**: lee el disco entero y dibuja un mapa con las zonas lentas y los sectores ilegibles.
- **Recuperar archivos borrados**: busca por contenido fotos (JPEG, PNG, GIF, BMP, WebP, HEIC), documentos (PDF, DOCX, XLSX, PPTX, ODT), archivos comprimidos (ZIP, 7z, RAR), vídeo y audio (MP4, MOV, AVI, MP3, WAV) y bases de datos SQLite.

### Uso del espacio
Analiza un volumen montado (o cualquier carpeta) y lo muestra como un mapa de cuadros en el que cada carpeta ocupa un área proporcional a su tamaño. Incluye la lista de carpetas, los archivos más grandes y el reparto por tipo de archivo. No cruza a otros sistemas de archivos montados dentro.

### Archivos
Dos paneles, uno junto al otro, para copiar o mover archivos de una carpeta a otra, dentro de una partición o de una partición a otra.
- Cada panel tiene un **desplegable de lugares** (la carpeta personal y todos los volúmenes montados, con su espacio libre; los que están sin montar se pueden montar desde ahí), la **ruta** en migas que se pueden pulsar y el botón de subir un nivel.
- La lista muestra nombre, tamaño y fecha. Un clic selecciona, `Ctrl`+clic añade o quita, `Mayús`+clic selecciona un tramo y el doble clic entra en la carpeta.
- El panel activo lleva el borde de color. **Copiar** y **Mover** llevan lo seleccionado a la carpeta del otro panel; la flecha del botón indica hacia cuál.
- **Nueva carpeta**, **Cambiar nombre**, **Eliminar**, **Mostrar ocultos** y **Actualizar**, también con el botón derecho sobre la lista.
- Si en el destino ya hay elementos con el mismo nombre, se pregunta: **Reemplazar** (las carpetas se fusionan), **Conservar ambos** u **Omitir**.
- Mientras se cuentan los archivos y se comprueba el destino se puede **cancelar**; después, progreso con el archivo actual, la velocidad y botón para detener. Al terminar se resume lo hecho y, si algo no se pudo copiar, se dice qué y por qué.
- Un archivo se copia primero con un nombre provisional y solo recibe el definitivo cuando está completo: una copia interrumpida no deja archivos a medias. Al mover a otra partición, el original solo se quita si su copia ha terminado bien.
- El origen y el destino se comparan por lo que son, no solo por su ruta: si resultan ser el mismo elemento (un volumen visible por dos rutas, un enlace duro) se deja como está y se avisa. Nunca se copia nada sobre sí mismo ni dentro de la carpeta que se está copiando.
- **Eliminar es definitivo** (no hay papelera) y siempre pide confirmación. No se puede eliminar la carpeta personal entera, ni la raíz, ni un punto de montaje.
- Todo se hace como el propio usuario, sin pedir contraseña: donde no hay permiso, se avisa.
- Al seleccionar un volumen montado en la barra lateral, el panel activo salta a él.

### Sectores
Visor hexadecimal del disco o de la partición, sector a sector. Solo lectura.

### Aspecto
- Tema oscuro y claro, y seis colores de acento.
- Iconos de línea propios.
- En siete idiomas: español, inglés, francés, alemán, chino simplificado, japonés y coreano (véase [Idiomas](#idiomas)).
- Las acciones peligrosas van siempre en rojo y explican qué se va a perder.

---

## Seguridad

- **Nunca se toca el sistema en uso.** Las acciones destructivas quedan desactivadas sobre la partición raíz, las de arranque, el intercambio activo y los discos que las contienen.
- **Confirmación explícita** antes de cualquier operación que borre datos. La tecla Intro no confirma las acciones destructivas: hay que pulsar el botón.
- **Comprobación previa**: justo antes de escribir, DiskNova vuelve a leer el disco y comprueba que la partición sigue donde estaba. Si algo ha cambiado, se detiene.
- **Privilegios mínimos**: la ventana se ejecuta como tu usuario. Solo las operaciones que lo necesitan pasan por un pequeño proceso auxiliar autorizado con `pkexec`, que únicamente acepta ejecutar una lista cerrada de programas del sistema (`sfdisk`, `mkfs.*`, `e2fsck`…), y de cada uno solo las formas de uso que la aplicación necesita, y abrir dispositivos de bloques. El sistema pide la contraseña una vez por sesión; DiskNova nunca la ve ni la guarda.
- **Cada hoja vale solo para su disco**: si el disco cambia o se desconecta mientras una hoja de confirmación está abierta, la hoja se cierra y no se ejecuta nada.
- **No se cierra a medias**: mientras hay algo escribiendo (una operación de disco, una imagen, una copia de archivos o el guardado de archivos recuperados), la ventana no se cierra; avisa de que hay que esperar a que termine o detenerla.
- **Sin conexión**: no se conecta a Internet ni envía ningún dato.
- **Las herramientas de diagnóstico y recuperación solo leen** el disco analizado. Los archivos recuperados no se pueden guardar en el mismo disco del que se recuperan.

> Trabajar con particiones siempre conlleva riesgo. Haz una copia de seguridad de lo importante antes de redimensionar o borrar.

---

## Requisitos

### Para ejecutar

- Linux con **Wayland o X11**.
- `util-linux` y `fdisk` (`lsblk`, `sfdisk`, `partx`), `udisks2`, `polkit` con `pkexec` y un agente de autenticación en la sesión, `e2fsprogs`.
- Las bibliotecas gráficas del escritorio, que el programa abre al arrancar: EGL y OpenGL, Wayland o X11 y xkbcommon. En Debian y Ubuntu son los paquetes `libegl1`, `libgl1`, `libwayland-client0`, `libwayland-egl1`, `libxkbcommon0`, `libxkbcommon-x11-0`, `libx11-6`, `libx11-xcb1`, `libxcb1`, `libxcursor1`, `libxi6` y `libxrender1`. Están en cualquier escritorio.

El paquete `.deb` instala esos programas y bibliotecas como dependencias. El agente de autenticación lo aporta el escritorio (véase [Solución de problemas](#solución-de-problemas)).

Opcionales, según lo que quieras usar:

| Paquete (Debian/Ubuntu) | Para qué |
|-------------------------|----------|
| `dosfstools`     | FAT32 |
| `exfatprogs`     | exFAT |
| `ntfs-3g`        | NTFS |
| `btrfs-progs`    | Btrfs |
| `xfsprogs`       | XFS |
| `smartmontools`  | Estado de salud (SMART) |
| `parted`         | Releer la tabla tras restaurar una imagen (`partprobe`) |
| `xdg-desktop-portal` o `zenity` | Diálogos para elegir archivos |
| `xdg-utils`      | Abrir la carpeta de un volumen montado (`xdg-open`) |
| `fonts-ubuntu`   | Tipografía de la interfaz (si falta se usa Noto Sans o DejaVu Sans) |
| `fonts-noto-cjk` | Interfaz en chino, japonés y coreano |

### Para compilar

Rust 1.89 o superior y el paquete `build-essential`. El detalle está en [Compilar desde el código](#compilar-desde-el-código).

---

## Instalación

Hay dos caminos: instalar el paquete ya compilado o compilar el programa a partir del código.

### Paquete .deb ya compilado

Descarga `disknova_2.0.0_amd64.deb` de la página de [versiones publicadas](https://github.com/Rain1971/DiskNova/releases) e instálalo desde la carpeta en la que lo hayas guardado:

```bash
sudo apt install ./disknova_2.0.0_amd64.deb
```

El paquete instala el programa en `/usr/bin/disknova`, el lanzador, los iconos y la política de autorización, y trae como dependencias lo necesario para ejecutarlo.

El paquete publicado es para la arquitectura amd64 y necesita la biblioteca de C (glibc) 2.43 o posterior, es decir, Ubuntu 26.04 o una distribución equivalente. En un sistema más antiguo, o en otra arquitectura, hay que construir el paquete en ese mismo sistema, como se explica en [Crear el paquete .deb](#crear-el-paquete-deb).

Para desinstalarlo:

```bash
sudo apt remove disknova
```

### Desde el código

Sirve para cualquier distribución. Los pasos están en [Compilar desde el código](#compilar-desde-el-código).

### Efecto cristal

En Hyprland se activa automáticamente; para que se vea como vidrio esmerilado, el desenfoque del compositor debe estar encendido (`decoration:blur:enabled = true`). En otros compositores que desenfoquen el fondo se puede forzar con la variable de entorno `DISKNOVA_CRISTAL=1`; `DISKNOVA_CRISTAL=0` lo desactiva y deja el fondo casi opaco.

---

## Compilar desde el código

### Requisitos de compilación

- **Rust 1.89 o superior**, con `cargo` (lo exigen las dependencias anotadas en `Cargo.lock`).
- Un compilador de C, que hace de enlazador, y las cabeceras de la biblioteca de C: en Debian y Ubuntu, el paquete `build-essential`.
- `git` para clonar el repositorio y conexión a Internet la primera vez (Cargo descarga las dependencias).
- Unos 4 GB libres en disco si además se ejecutan las pruebas.

No hace falta `pkg-config` ni ninguna biblioteca `-dev`: el programa solo enlaza con la biblioteca de C. Las bibliotecas gráficas (Wayland, X11, EGL, OpenGL, xkbcommon) se abren al arrancar, así que solo se necesitan para ejecutar y ya están en cualquier escritorio.

Paquetes del sistema:

```bash
sudo apt install build-essential git curl
```

Rust con `rustup` (vale para cualquier distribución):

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

```bash
. "$HOME/.cargo/env"
```

Si tu distribución ya ofrece Rust 1.89 o superior (Ubuntu 26.04 trae la 1.93), sirve el de los repositorios en lugar de `rustup`:

```bash
sudo apt install cargo
```

Comprueba la versión antes de seguir:

```bash
cargo --version
```

### Obtener el código

```bash
git clone https://github.com/Rain1971/DiskNova.git
```

```bash
cd DiskNova
```

### Compilar

```bash
cargo build --release --locked
```

El ejecutable queda en `target/release/disknova`. La opción `--locked` usa exactamente las versiones de las dependencias anotadas en `Cargo.lock`.

### Probar sin tocar ningún disco

```bash
target/release/disknova --demo
```

En ese modo todos los discos son ficticios. La pestaña Archivos sí trabaja sobre las carpetas reales del usuario.

### Pruebas automáticas

```bash
cargo test --workspace --locked
```

No necesitan privilegios ni programas adicionales: las que escriben usan archivos de imagen y carpetas temporales. La prueba real sobre un disco virtual se describe en [Pruebas](#pruebas).

### Crear el paquete .deb

Además de lo anterior, el script usa `dpkg-deb`, `objdump` y `md5sum`, que ya están en una Debian o Ubuntu con `build-essential` (que incluye también `dpkg-dev`, con el que se calculan las dependencias del paquete). No necesita `sudo` ni `fakeroot`.

```bash
empaquetado/construir-deb.sh
```

El script compila en modo de publicación y deja el paquete en `dist/` con el nombre `disknova_<versión>_<arquitectura>.deb`:

```bash
sudo apt install ./dist/disknova_2.0.0_amd64.deb
```

El paquete exige, como mínimo, la versión de la biblioteca de C del sistema en el que se ha construido: para que sirva en un sistema más antiguo hay que construirlo en ese sistema. El script compila siempre en la carpeta `target/` del proyecto y sustituye las rutas del equipo por otras neutras, para que no queden dentro del ejecutable.

### Instalar sin paquete

**Solo para tu usuario.** No requiere permisos de administrador:

```bash
install -Dm755 target/release/disknova ~/.local/bin/disknova
```

Comprueba que `~/.local/bin` está en tu `PATH`. Instalado así, la autorización es la genérica de `pkexec`: funciona igual, pero el mensaje no nombra a DiskNova y la contraseña se pide cada vez que arranca el proceso auxiliar.

**Para todo el sistema, con la política de autorización.** La política solo se aplica si el programa está exactamente en `/usr/bin/disknova`:

```bash
sudo install -Dm755 target/release/disknova /usr/bin/disknova
```

```bash
sudo install -Dm644 empaquetado/es.rsalas.disknova.policy /usr/share/polkit-1/actions/es.rsalas.disknova.policy
```

```bash
sudo install -Dm644 empaquetado/es.rsalas.disknova.desktop /usr/share/applications/es.rsalas.disknova.desktop
```

```bash
sudo install -Dm644 empaquetado/es.rsalas.disknova.metainfo.xml /usr/share/metainfo/es.rsalas.disknova.metainfo.xml
```

El icono del lanzador lo genera el propio programa (tamaño en píxeles y archivo de destino):

```bash
target/release/disknova --icono 256 /tmp/es.rsalas.disknova.png
```

```bash
sudo install -Dm644 /tmp/es.rsalas.disknova.png /usr/share/icons/hicolor/256x256/apps/es.rsalas.disknova.png
```

Con la política instalada, la petición de contraseña lleva el nombre de DiskNova y la autorización se conserva unos minutos. Para ejecutar el programa hacen falta además los paquetes de la sección [Requisitos](#requisitos); el `.deb` los instala solo, y por eso es la forma recomendada en Debian, Ubuntu y derivadas.

Para desinstalar lo instalado a mano, borra esos mismos archivos.

---

## Uso

```
disknova [opciones] [imagen]

  imagen       Archivo de imagen de disco que se abre al arrancar
  --demo       Muestra discos de demostración (no toca ningún disco real)
  --version    Muestra la versión
  --help       Muestra esta ayuda
```

También se admiten las formas cortas `-V` (versión) y `-h` (ayuda).

1. Elige un disco o un volumen en la barra lateral, o pulsa un tramo del mapa.
2. Usa la barra de herramientas, el menú o el botón derecho: las tres vías ofrecen las mismas acciones con los mismos nombres. Si la ventana es estrecha, las herramientas que no caben en la barra pasan al botón **Más**.
3. Cada operación se confirma en una hoja y se aplica al momento. No hay cola de cambios pendientes.

Las pestañas **Resumen**, **Espacio** (uso del espacio) y **Sectores** cambian la vista del elemento seleccionado. La cuarta, **Archivos**, abre los dos paneles para copiar y mover archivos: el de la izquierda empieza en el volumen seleccionado, si está montado, y el de la derecha en la carpeta personal.

`disknova --demo` es la forma de probar la aplicación sin riesgo: todos los discos son ficticios. La pestaña Archivos funciona igual en ese modo, sobre las carpetas reales del usuario.

---

## Menús

| Menú | Contenido |
|------|-----------|
| **Archivo** | Abrir imagen de disco · Actualizar · Salir |
| **Disco** | Borrar disco · Crear imagen del disco (o de la partición seleccionada) · Restaurar imagen en el disco · Clonar en otro disco · Guardar tabla de particiones · Restaurar tabla de particiones · Expulsar (o Desconectar imagen) |
| **Partición** | Nueva partición · Formatear · Redimensionar · Cambiar nombre · Eliminar · Montar (o Desmontar) · Abrir carpeta · Comprobar y reparar · Marcar como arranque (o Quitar marca de arranque; solo en discos MBR) |
| **Herramientas** | Estado de salud (SMART) · Prueba de velocidad · Explorar la superficie · Recuperar archivos borrados |
| **Ver** | Resumen · Uso del espacio · Sectores · Archivos · Tema claro (o Tema oscuro) · Color de acento · Idioma |
| **Ayuda** | Atajos de teclado · Acerca de DiskNova |

Una acción que no se puede hacer aparece desactivada y, al pasar el ratón, explica el motivo.

En la pestaña **Archivos**, el botón derecho sobre la lista ofrece: Copiar · Mover · Nueva carpeta · Cambiar nombre · Eliminar · Mostrar ocultos · Actualizar.

---

## Atajos de teclado

| Tecla | Acción |
|-------|--------|
| `F5` · `Ctrl+R` | Actualizar la lista de discos |
| `Ctrl+O` | Abrir una imagen de disco |
| `Ctrl+I` | Crear imagen del disco o de la partición seleccionada |
| `Ctrl+E` | Expulsar el disco o desconectar la imagen |
| `Ctrl+N` | Nueva partición |
| `Ctrl+F` | Formatear |
| `Ctrl+D` | Redimensionar |
| `F2` | Cambiar nombre |
| `Supr` | Eliminar la partición |
| `Ctrl+M` | Montar o desmontar |
| `Ctrl+K` | Comprobar y reparar |
| `Ctrl+1` · `2` · `3` · `4` | Resumen, Uso del espacio, Sectores y Archivos |
| `↑` · `↓` | Recorrer discos y particiones |
| `Re Pág` · `Av Pág` | Sector anterior o siguiente |
| `Esc` | Cerrar la hoja abierta (si hay un campo en edición o una lista desplegada, primero la cierra) |
| `F1` | Ver la lista de atajos |
| `Ctrl+Q` | Salir |

En la pestaña **Archivos** los atajos de discos y particiones (`Ctrl+F`, `Ctrl+D`, `Ctrl+K`, `Ctrl+I`, `Ctrl+E`, `Ctrl+M`) no actúan: ahí el teclado trabaja solo con los archivos. Siguen valiendo los generales (`F5` · `Ctrl+R`, `Ctrl+O`, `Ctrl+1`…`4`, `F1`, `Ctrl+Q`) y estas teclas:

| Tecla | Acción |
|-------|--------|
| `Tab` | Pasar al otro panel |
| `↑` · `↓` | Recorrer la lista (con `Mayús`, ampliar la selección) |
| `Intro` | Entrar en la carpeta seleccionada |
| `Retroceso` | Subir un nivel |
| `Ctrl+A` | Seleccionar todo |
| `Ctrl+N` | Nueva carpeta |
| `F2` | Cambiar nombre |
| `Supr` | Eliminar lo seleccionado (pide confirmación) |
| `F5` | Actualizar los dos paneles |

---

## Idiomas

DiskNova está en siete idiomas:

| Código | Idioma |
|--------|--------|
| `es` | Español (idioma de origen) |
| `en` | English |
| `fr` | Français |
| `de` | Deutsch |
| `zh` | 简体中文 (chino simplificado) |
| `ja` | 日本語 (japonés) |
| `ko` | 한국어 (coreano) |

Se traduce todo lo que ve el usuario: menús, botones, hojas, avisos, errores y pasos de progreso, tanto de la ventana como del motor y del proceso auxiliar. También siguen al idioma el separador decimal (1,5 GB o 1.5 GB), los plurales y el formato de las fechas. No se traducen los nombres de formatos y esquemas (ext4, NTFS, GPT…), las unidades, las rutas ni la salida literal de los programas del sistema.

### Cómo se elige

- **Automático** (lo normal): el idioma del sistema. Manda `LANGUAGE` (una lista de preferencias separadas por «:») y, si no da ninguno conocido, la primera no vacía de `LC_ALL`, `LC_MESSAGES` y `LANG`. Con la configuración regional `C` o `POSIX`, o con un idioma que DiskNova no tiene, se usa el inglés.
- **A mano**: menú **Ver → Idioma**. Cada idioma aparece con su nombre en ese idioma. El cambio se aplica al momento, sin reiniciar, y se recuerda.
- **En las preferencias**: la línea `idioma=` de `~/.config/disknova/ajustes.conf` admite `auto` o uno de los códigos de la tabla (`idioma=de`).
- **Para una sola vez**, sin tocar las preferencias (con `idioma=auto`): `LANGUAGE=fr disknova` (no vale si la configuración regional es `C` o `POSIX`).

El proceso auxiliar con privilegios arranca con el entorno limpio y no puede averiguar el idioma por su cuenta: la ventana se lo pasa al lanzarlo y se lo vuelve a comunicar si el usuario lo cambia, de modo que sus mensajes salen en el mismo idioma que el resto.

Para chino, japonés y coreano hace falta una fuente con esos caracteres. Se usa Noto Sans CJK (paquete `fonts-noto-cjk` en Debian y Ubuntu) con la variante regional del idioma elegido; si no está, WenQuanYi o Droid Sans Fallback.

### Cómo están hechas las traducciones

El español es el idioma de origen: cada texto del código es lo que se ve en español y, a la vez, la clave de su traducción. Los demás idiomas son catálogos en formato PO de gettext (`nucleo/idiomas/en.po`, `fr.po`, `de.po`, `zh.po`, `ja.po` y `ko.po`) que van incrustados en el ejecutable: no se instala ningún archivo aparte ni hace falta gettext. Un texto sin traducción se mostraría en español.

En el código los textos se marcan con `t("…")`, `tr!("… {nombre} …", nombre = valor)`, `trn!(n, "singular", "plural")` y `tkey("…")`. Un extractor propio lee el código, regenera la plantilla y pone al día los seis catálogos conservando lo ya traducido:

```bash
cargo run -p disknova-nucleo --example extraer_textos -- --actualizar
```

`cargo test --workspace` comprueba que todos los textos del código están traducidos en los seis catálogos, que cada traducción conserva los marcadores (`{name}`, `{}`…) de su original y que, con el tamaño inicial de la ventana, los nombres de las pestañas y de los botones de la barra de herramientas caben en todos los idiomas. Las normas para escribir y traducir textos están en [`nucleo/idiomas/LEEME.md`](nucleo/idiomas/LEEME.md).

### Añadir un idioma

Con el portugués (`pt`) como ejemplo:

1. En `nucleo/src/i18n.rs`, añade `Pt` al enumerado `Lang` y a `Lang::ALL` (en el mismo orden), y complétalo en los métodos `Lang::code()` (`"pt"`) y `Lang::native_name()` (`"Português"`) y en las funciones `po_source()` (`include_str!("../idiomas/pt.po")`), `singular()` (con qué números se usa el singular) y `decimal_sep_in()` (coma o punto) del mismo archivo. El compilador señala cada sitio que falte. Si el idioma no separa las palabras con espacios o usa fecha numérica, añádelo también a `Lang::cjk()`; si necesita una fuente que no sea latina ni CJK, a la lista de `src/theme.rs`.
2. Crea el catálogo `nucleo/idiomas/pt.po` vacío y ejecuta el extractor con `--actualizar`: lo rellena con todos los textos, sin traducir, y con su cabecera.
3. Traduce los `msgstr` siguiendo `nucleo/idiomas/LEEME.md`: mismos marcadores que el original, mismos `\n`, un término siempre igual, y nombres cortos en las pestañas y en la barra de herramientas. El orden de la fecha (`{day} {month} {year} {time}`) y los meses abreviados son textos más del catálogo.
4. Ejecuta `cargo test --workspace`: dice qué falta por traducir, qué marcadores no coinciden y qué botones no caben en la barra.
5. Pruébalo con `disknova --demo` y **Ver → Idioma**. El menú, la detección automática, las preferencias y el proceso auxiliar lo reconocen sin más cambios, porque todos parten de `Lang::ALL`.

---

## Cómo funciona

- **Lectura**: los discos se leen con `lsblk` en formato JSON, completado con `/sys` y `/proc`. No hacen falta privilegios.
- **Montar, expulsar e imágenes**: a través de `udisksctl`, igual que el explorador de archivos.
- **Tabla de particiones**: con `sfdisk`, en sectores exactos y alineado a 1 MiB; después se avisa al núcleo con `partx`.
- **Sistemas de archivos**: con los programas de cada formato (`mkfs.*`, `resize2fs`, `ntfsresize`, `e2fsck`, `fsck.fat`…). Al reducir se reduce primero el sistema de archivos y después la partición; al ampliar, al revés.
- **Proceso auxiliar**: `disknova --helper` se lanza con `pkexec` y se comunica con la ventana por un socket privado del usuario. Recibe de ella el idioma, para que sus mensajes salgan en el del usuario. Ejecuta los programas permitidos y, para las tareas que leen o escriben el disco directamente (imágenes, sectores, diagnóstico), abre el dispositivo y entrega el descriptor a la ventana.
- **Imágenes**: copia en bloques sin caché del sistema, sincronización real al terminar y verificación por relectura. Si la copia se corta, se informa del error en lugar de darla por buena.

---

## Estructura del código

```
src/                 Interfaz (egui)
├── main.rs          Arranque y opciones de la línea de órdenes
├── app.rs           Ventana, barra lateral, menús, barra de herramientas y acciones
├── overview.rs      Vista Resumen: mapa del disco y fichas
├── usage_view.rs    Vista Uso del espacio
├── sectors.rs       Vista Sectores
├── files_view.rs    Vista Archivos: los dos paneles y sus hojas
├── sheets.rs        Hojas de las operaciones de disco
├── image_sheet.rs   Hoja de imágenes: crear, restaurar y clonar
├── tool_sheets.rs   Hojas de salud, velocidad, superficie y recuperación
├── jobs.rs          Trabajos en segundo plano y proceso auxiliar
├── widgets.rs       Botones, filas, barras y demás piezas
├── icons.rs         Iconos de línea e icono de la aplicación
├── theme.rs         Colores, tipografía y fuentes de cada idioma
└── settings.rs      Preferencias (tema, color, barra lateral e idioma)

nucleo/src/          Motor, sin interfaz
├── lib.rs           Raíz del motor: módulos, unidades y formato de tamaños
├── model.rs         Discos, particiones, volúmenes y huecos libres
├── sys.rs           Lectura del sistema, montaje e imágenes
├── ops.rs           Operaciones de disco: validación y ejecución
├── helper.rs        Proceso auxiliar con privilegios
├── runner.rs        Ejecución de programas del sistema
├── imaging.rs       Crear, restaurar y clonar imágenes
├── tools.rs         Velocidad, superficie, recuperación, sectores y SMART
├── files.rs         Archivos: listar, copiar, mover, cambiar nombre y eliminar
├── usage.rs         Análisis de uso del espacio
└── i18n.rs          Idiomas: catálogos, traducción, plurales, números y fechas

nucleo/idiomas/      Traducciones
├── plantilla.pot    Todos los textos del código (se genera; no se edita)
├── en.po … ko.po    Un catálogo por idioma: en, fr, de, zh, ja y ko
└── LEEME.md         Normas para marcar y traducir textos

nucleo/examples/
├── extraer_textos.rs  Extractor: lee el código y actualiza plantilla y catálogos
└── prueba_bucle.rs    Prueba real de las operaciones sobre un disco virtual

nucleo/tests/
└── idiomas.rs       Control de los catálogos y del extractor: nada sin traducir, marcadores iguales

empaquetado/         Lanzador, metadatos de la aplicación, política de polkit y script del .deb
pruebas/             Prueba real sobre un disco virtual
docs/capturas/       Capturas de pantalla de este documento
Cargo.toml · Cargo.lock · LICENSE
```

Las preferencias se guardan en `~/.config/disknova/ajustes.conf`.

---

## Pruebas

Pruebas automáticas del motor y de la ventana (sin privilegios; las de escritura usan archivos de imagen temporales y las de archivos, carpetas temporales):

```bash
cargo test --workspace --locked
```

No hacen falta programas adicionales. Entre la compilación de publicación y la de pruebas, la carpeta `target/` llega a ocupar unos 3,5 GB. Cómo preparar el entorno está en [Compilar desde el código](#compilar-desde-el-código).

Prueba real de extremo a extremo sobre un **disco virtual** de 1 GB (un archivo conectado como dispositivo de bucle; no toca ningún disco del equipo). Borra, crea, formatea en todos los formatos instalados, redimensiona, comprueba, cambia el nombre, elimina, guarda y restaura la tabla y pone la marca de arranque:

```bash
cargo build --release -p disknova-nucleo --example prueba_bucle
```

```bash
sudo pruebas/prueba-disco-virtual.sh
```

El guion necesita `losetup` (de `util-linux`), espera el ejecutable en `target/release/examples/` (no definas `CARGO_TARGET_DIR` al compilarlo) y se niega a trabajar con nada que no sea un dispositivo `/dev/loopN`.

---

## Solución de problemas

**No aparece la petición de contraseña.** Hace falta un agente de autenticación de polkit en la sesión (en Hyprland, `hyprpolkitagent`; en otros escritorios viene incluido).

**«El programa … no está instalado».** Instala el paquete que indica el mensaje; la tabla de requisitos dice cuál corresponde a cada formato.

**No se puede desmontar: está en uso.** Algún programa tiene abierto un archivo del volumen (a menudo un terminal o el explorador situado en esa carpeta). Ciérralo y repite.

**La ventana no es translúcida.** El efecto solo se activa por sí mismo en Hyprland. Si tu compositor desenfoca el fondo, prueba con `DISKNOVA_CRISTAL=1`.

**No se abre el diálogo para elegir archivos.** Instala `xdg-desktop-portal` con el complemento de tu escritorio, o `zenity`.

**El estado de salud no está disponible.** Instala `smartmontools`. Muchas memorias USB y lectores de tarjetas no ofrecen esa información.

---

## Descargo de responsabilidad

DiskNova se ofrece **«tal cual», sin garantía de ningún tipo**, ni expresa ni implícita, incluidas las de comerciabilidad, idoneidad para un fin concreto y ausencia de errores.

**El autor no se hace responsable de ningún daño derivado del uso del programa**, ni del mal uso ni de la imposibilidad de usarlo: pérdida o corrupción de datos, particiones o sistemas de archivos dañados, equipos que no arrancan, tiempo perdido o cualquier otro perjuicio directo o indirecto. Esto vale también para los paquetes ya compilados que se publican en este repositorio.

Quien usa DiskNova lo hace por su cuenta y riesgo, y es responsable de tener una copia de seguridad de sus datos antes de modificar un disco.

---

## Licencia

Distribuido bajo la licencia MIT, sin garantía de ningún tipo. Consulta el archivo [LICENSE](LICENSE).

---

## Autor

**Rafael Salas**
