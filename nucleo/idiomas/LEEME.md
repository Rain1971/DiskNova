# Idiomas de DiskNova

El idioma de origen es el **español**: cada texto del código es lo que se ve en español
y, a la vez, la clave (`msgid`) de su traducción. Los catálogos `en.po`, `fr.po`,
`de.po`, `zh.po`, `ja.po` y `ko.po` (formato PO de gettext) van incrustados en el
programa; no hay `es.po`. Un texto sin traducción se muestra en español.

## Cómo se marca un texto

| Forma | Devuelve | Para qué |
|---|---|---|
| `t("Texto fijo")` | `&'static str` | Etiquetas, títulos, botones. |
| `tr!("Disco «{name}» de {size}", name = n, size = s)` | `String` | Frases con datos. Marcadores `{}` y `{nombre}`. |
| `trn!(n, "{n} archivo", "{n} archivos")` | `String` | Singular y plural; `{n}` es el número. Admite más argumentos, como `tr!`. |
| `tkey("Texto")` | el mismo texto | Marca un texto de una constante o tabla; se traduce al usarlo con `t()`. |

- En el motor (`nucleo/src`): `use crate::{t, tkey, tr, trn};`
- En la interfaz (`src`): `use nucleo::{t, tkey, tr, trn};`
- Lo demás está en `crate::i18n` / `nucleo::i18n`: `lang()`, `set_lang()`, `Lang`,
  `fmt_decimal(valor, decimales)`, `fmt_date(…)`, `decimal_sep()`.

El argumento de `t`, `tkey`, `tr!` y `trn!` tiene que ser un **literal** escrito ahí
mismo: el extractor lee el código, no lo ejecuta. `t(variable)` compila, pero solo
traduce si ese texto se marcó en otro sitio con `tkey("…")`.

## Qué se traduce y qué no

**Sí**: todo lo que ve el usuario: etiquetas, títulos, botones, menús, textos de ayuda
al pasar el ratón, avisos, errores (`Err(tr!(…))`), pasos de progreso, títulos de
diálogos de archivos y nombres de sus filtros.

**No**: rutas y nombres de archivo; nombres de programas y órdenes (`mkfs.ext4`,
`pkexec`); identificadores (de controles de egui, de hojas, pasos del guion de
pruebas); claves y valores del archivo de ajustes (`tema=claro`); nombres propios de
sistemas de archivos y esquemas (ext4, NTFS, FAT32, GPT, MBR, LUKS); siglas y unidades
(USB, NVMe, SATA, GB, MB); atajos como `Ctrl+O`; la salida literal de los programas;
los textos de los tests (`assert!`, `expect`, `panic!`) y las trazas de depuración.

## Recetas

**`format!` con capturas en línea.** `tr!` no captura variables: cada marcador con
nombre lleva su argumento. Si falta o sobra alguno, no compila.

```rust
format!("No se pudo abrir {device}: {e}")                           // antes
tr!("No se pudo abrir {device}: {error}", device = device, error = e) // después
```

Usa marcadores con nombre (en inglés, como los identificadores) en cuanto haya más de
uno: el traductor puede cambiarlos de orden. No hay opciones de formato (`{:.2}`,
`{:>8}`): formatea antes y pasa el resultado.

```rust
tr!("Velocidad: {speed} MB/s", speed = nucleo::i18n::fmt_decimal(v, 1))
```

Los decimales se escriben siempre con `fmt_decimal` (coma en es/fr/de, punto en
en/zh/ja/ko), nunca con `.replace('.', ",")`. Los tamaños, con `fmt_size`; las fechas,
con `files::format_time` o `i18n::fmt_date`.

`tr!("Texto")` sin argumentos equivale a `t("Texto").to_string()`. Para una llave
literal en una plantilla, `{{` y `}}`.

**Constantes y tablas.** Una `const`, un `static` o una tabla no pueden llamar a `t()`
(el idioma cambia mientras el programa funciona). Guardan el español, marcado con
`tkey`, y se traducen al usarse:

```rust
const NOTES: [&str; 2] = [tkey("Primera nota"), tkey("Segunda nota")];
ui.label(t(NOTES[i]));
```

Una función que devuelve `&'static str` traduce en cada rama:
`Table::None => t("Sin tabla")`. No se guarda en una estructura un texto ya traducido
si va a durar más que un cambio de idioma; si no hay más remedio (como
`Partition::type_name`), se vuelve a generar al cambiar de idioma (la interfaz relee
los discos).

**Textos que se comparan.** Ningún `==`, `match`, `contains()` o `starts_with()` puede
depender de un texto traducido. Compara antes de traducir (con la clave en español o,
mejor, con un código o un enumerado) y traduce solo para mostrar. Ejemplo:
`model::type_key(code)` da la clave fija y `model::type_name(code, …)` el nombre
traducido; `display_name()` decide con la primera. Si un error se reconoce después por
su texto, sustitúyelo por un enumerado o comprueba la condición en su origen. Los
tests se ejecutan en español y pueden seguir comparando con el texto español.

**Frases hechas de trozos.** El orden de las palabras cambia con el idioma: nada de
`format!("{} {}", t("Borrar"), nombre)` ni de `push_str` con fragmentos. Una frase
entera con marcadores por cada variante:

```rust
// antes: let mut s = fmt_size(old); s.push_str(&format!(" · {} ocupados", fmt_size(u)));
tr!("{size} · {used} ocupados", size = fmt_size(old), used = fmt_size(u))
```

Si una frase tiene dos variantes («disco» / «partición»), son dos `tr!` completos, no
una frase con una palabra intercambiable. Los plurales, siempre con `trn!` (en francés
el 0 es singular; chino, japonés y coreano no tienen plural: no lo resuelvas a mano
con `if n == 1`).

**Variables llamadas `t`.** Si en el archivo hay una variable local `t`, tapa a la
función: renómbrala.

## Flujo de trabajo

```sh
# Tras convertir código: regenera la plantilla y pone al día los seis catálogos
# (conserva lo traducido, añade lo nuevo vacío y retira con «#~» lo que ya no se usa).
cargo run -p disknova-nucleo --example extraer_textos -- --actualizar

# Qué falta por traducir: el control «every_text_is_translated» forma parte de «cargo test».
cargo test -p disknova-nucleo --test idiomas -- --nocapture
```

`plantilla.pot` se genera: no se edita. En los `.po` solo se rellena `msgstr`,
respetando los marcadores del original (`{}` y `{nombre}`, los mismos y sin traducir
su nombre) y los `\n`; `cargo test` falla si una traducción tiene marcadores distintos.
Los meses abreviados («ene», «feb»…) y el orden de la fecha
(`{day} {month} {year} {time}`) son textos traducibles más; chino, japonés y coreano
usan fecha numérica.

**Anchos.** Los nombres de las pestañas de vista y de los botones de la barra de
herramientas («Nueva partición», «Borrar disco», «Primeros auxilios»…) tienen que ser
cortos: con la ventana inicial (1180 px) deben caber todos sin que ninguno pase al botón
«Más». Lo comprueba `default_width_shows_every_tool_in_every_language` (en `src/app.rs`)
con las traducciones de cada catálogo; si falla, se acorta la traducción del botón (en
francés, «Effacer» en la barra y «Effacer le disque…» en el menú). La única excepción
admitida es «Desconectar imagen».

Para añadir un idioma nuevo, véase «Añadir un idioma» en el `README.md` del proyecto.

Para probar un idioma: menú Ver → Idioma, `idioma=xx` en `ajustes.conf`, o el paso
`idioma=xx` del guion `DISKNOVA_PRUEBA`.
