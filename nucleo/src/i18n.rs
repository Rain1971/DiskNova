//! Idiomas de la aplicación. El español es el idioma de origen: cada texto del código es
//! a la vez lo que se muestra en español y la clave (`msgid`) con la que se busca su
//! traducción en los catálogos `nucleo/idiomas/<código>.po`, que van incrustados en el
//! programa.
//!
//! * [`t`] traduce un texto fijo al idioma actual.
//! * [`tr!`](crate::tr) traduce una plantilla y sustituye sus marcadores.
//! * [`trn!`](crate::trn) elige entre singular y plural según el idioma.
//! * [`tkey`] marca, sin traducirlo, un texto guardado en una constante o una tabla, que
//!   se traduce al usarse con [`t`].
//!
//! Si un texto no tiene traducción (o está vacía) se muestra en español.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    Es,
    En,
    Fr,
    De,
    Zh,
    Ja,
    Ko,
}

impl Lang {
    pub const ALL: [Lang; 7] = [Lang::Es, Lang::En, Lang::Fr, Lang::De, Lang::Zh, Lang::Ja, Lang::Ko];

    /// Código de dos letras: el del nombre del catálogo y el del archivo de ajustes.
    pub fn code(self) -> &'static str {
        match self {
            Lang::Es => "es",
            Lang::En => "en",
            Lang::Fr => "fr",
            Lang::De => "de",
            Lang::Zh => "zh",
            Lang::Ja => "ja",
            Lang::Ko => "ko",
        }
    }

    /// Idioma de un código exacto («es», «en»…). Cualquier otra cosa no es un idioma.
    pub fn from_code(code: &str) -> Option<Lang> {
        Lang::ALL.into_iter().find(|l| l.code() == code)
    }

    /// Idioma de una configuración regional: «zh_CN.UTF-8», «pt-BR», «de»…
    pub fn from_locale(locale: &str) -> Option<Lang> {
        let prefix: String = locale.trim().chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_lowercase();
        Lang::from_code(&prefix)
    }

    /// Nombre del idioma escrito en ese mismo idioma.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::Es => "Español",
            Lang::En => "English",
            Lang::Fr => "Français",
            Lang::De => "Deutsch",
            Lang::Zh => "简体中文",
            Lang::Ja => "日本語",
            Lang::Ko => "한국어",
        }
    }

    /// Chino, japonés o coreano: sin espacios entre palabras, sin plural y con fechas
    /// numéricas.
    pub fn cjk(self) -> bool {
        matches!(self, Lang::Zh | Lang::Ja | Lang::Ko)
    }

    fn index(self) -> usize {
        self as usize
    }
}

// ---------------------------------------------------------------------------------------
// Idioma actual
// ---------------------------------------------------------------------------------------

static CURRENT: AtomicU8 = AtomicU8::new(Lang::Es as u8);

/// Fija el idioma de todo el proceso.
pub fn set_lang(lang: Lang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

/// Idioma actual. Mientras nadie lo cambie, español.
pub fn lang() -> Lang {
    Lang::ALL.get(CURRENT.load(Ordering::Relaxed) as usize).copied().unwrap_or(Lang::Es)
}

/// Idioma del usuario según el entorno: LANGUAGE, LC_ALL, LC_MESSAGES y LANG.
pub fn detect() -> Lang {
    let var = |name: &str| std::env::var(name).ok();
    detect_from(var("LANGUAGE").as_deref(), var("LC_ALL").as_deref(), var("LC_MESSAGES").as_deref(), var("LANG").as_deref())
}

/// Lo mismo que [`detect`], con los valores de las variables dados a mano.
///
/// Manda la configuración regional (la primera no vacía de LC_ALL, LC_MESSAGES y LANG);
/// LANGUAGE es una lista de preferencias separadas por «:» que va por delante, salvo que
/// la configuración sea «C» o «POSIX». Un idioma que no se conoce da inglés.
pub fn detect_from(language: Option<&str>, lc_all: Option<&str>, lc_messages: Option<&str>, lang: Option<&str>) -> Lang {
    let locale = [lc_all, lc_messages, lang].into_iter().flatten().map(str::trim).find(|v| !v.is_empty());
    let plain = |v: &str| v == "C" || v == "POSIX" || v.starts_with("C.") || v.starts_with("POSIX.");
    if locale.is_some_and(plain) {
        return Lang::En;
    }
    if let Some(found) = language.unwrap_or("").split(':').find_map(Lang::from_locale) {
        return found;
    }
    locale.and_then(Lang::from_locale).unwrap_or(Lang::En)
}

// ---------------------------------------------------------------------------------------
// Catálogos
// ---------------------------------------------------------------------------------------

/// Una entrada de un catálogo PO.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoEntry {
    /// Comentarios del traductor y marcas («# …», «#, fuzzy»), tal como están escritos.
    pub comments: Vec<String>,
    /// Procedencia: lo que sigue a «#:» («src/sheets.rs:120»).
    pub refs: Vec<String>,
    pub msgid: String,
    pub msgstr: String,
    /// Entrada retirada («#~»): el texto ya no está en el código.
    pub obsolete: bool,
}

/// Lee un catálogo PO. Es tolerante: lo que no entiende lo ignora. La cabecera (la
/// entrada con `msgid` vacío), si existe, se devuelve como una entrada más.
pub fn parse_po(text: &str) -> Vec<PoEntry> {
    #[derive(Clone, Copy, PartialEq)]
    enum Field {
        None,
        Id,
        Str,
        Other,
    }
    fn flush(out: &mut Vec<PoEntry>, entry: &mut PoEntry, field: &mut Field, has_id: &mut bool) {
        let done = std::mem::take(entry);
        if *has_id {
            out.push(done);
        }
        *field = Field::None;
        *has_id = false;
    }
    let mut out = Vec::new();
    let mut entry = PoEntry::default();
    let mut field = Field::None;
    let mut has_id = false;
    for raw in text.lines() {
        let mut line = raw.trim();
        if line.is_empty() {
            flush(&mut out, &mut entry, &mut field, &mut has_id);
            continue;
        }
        let obsolete = line.starts_with("#~");
        if obsolete {
            line = line[2..].trim();
        } else if line.starts_with('#') {
            // Un comentario detrás de un texto abre la entrada siguiente.
            if field != Field::None {
                flush(&mut out, &mut entry, &mut field, &mut has_id);
            }
            match line.strip_prefix("#:") {
                Some(refs) => entry.refs.extend(refs.split_whitespace().map(str::to_string)),
                None => entry.comments.push(line.to_string()),
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("msgid").filter(|r| r.starts_with([' ', '\t', '"'])) {
            if field != Field::None {
                flush(&mut out, &mut entry, &mut field, &mut has_id);
            }
            field = Field::Id;
            has_id = true;
            entry.obsolete = obsolete;
            entry.msgid = po_unquote(rest);
        } else if let Some(rest) = line.strip_prefix("msgstr").filter(|r| r.starts_with([' ', '\t', '"']) || r.starts_with("[0]")) {
            field = Field::Str;
            entry.msgstr = po_unquote(rest);
        } else if line.starts_with('"') {
            match field {
                Field::Id => entry.msgid.push_str(&po_unquote(line)),
                Field::Str => entry.msgstr.push_str(&po_unquote(line)),
                _ => {}
            }
        } else {
            // msgctxt, msgid_plural, msgstr[1]…: no se usan.
            field = if has_id { Field::Other } else { Field::None };
        }
    }
    flush(&mut out, &mut entry, &mut field, &mut has_id);
    out
}

/// Contenido de la primera cadena entre comillas de `text`, con sus escapes resueltos.
fn po_unquote(text: &str) -> String {
    let mut out = String::new();
    let Some(start) = text.find('"') else { return out };
    let mut chars = text[start + 1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => break,
            },
            other => out.push(other),
        }
    }
    out
}

/// Un texto escrito como cadena de un archivo PO, comillas incluidas.
pub fn po_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Texto de los catálogos incrustados. El español no tiene: es el propio código.
pub fn po_source(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => "",
        Lang::En => include_str!("../idiomas/en.po"),
        Lang::Fr => include_str!("../idiomas/fr.po"),
        Lang::De => include_str!("../idiomas/de.po"),
        Lang::Zh => include_str!("../idiomas/zh.po"),
        Lang::Ja => include_str!("../idiomas/ja.po"),
        Lang::Ko => include_str!("../idiomas/ko.po"),
    }
}

type Catalog = HashMap<&'static str, &'static str>;

/// Catálogo de un idioma, leído la primera vez que hace falta.
fn catalog(lang: Lang) -> &'static Catalog {
    static CATALOGS: [OnceLock<Catalog>; 7] = [const { OnceLock::new() }; 7];
    CATALOGS[lang.index()].get_or_init(|| {
        let mut map = Catalog::new();
        for e in parse_po(po_source(lang)) {
            if !e.obsolete && !e.msgid.is_empty() && !e.msgstr.is_empty() {
                // Los textos viven lo que el programa: se leen una sola vez por idioma.
                let id: &'static str = Box::leak(e.msgid.into_boxed_str());
                let text: &'static str = Box::leak(e.msgstr.into_boxed_str());
                map.insert(id, text);
            }
        }
        map
    })
}

/// Traducción de `key` en `lang`, si la hay y no está vacía.
pub fn lookup(lang: Lang, key: &str) -> Option<&'static str> {
    if lang == Lang::Es {
        return None;
    }
    catalog(lang).get(key).copied()
}

/// Traducción de `key` en `lang`; a falta de ella, el propio texto en español.
pub fn translate(lang: Lang, key: &'static str) -> &'static str {
    lookup(lang, key).unwrap_or(key)
}

/// Traducción de `key` en el idioma actual.
pub fn t(key: &'static str) -> &'static str {
    translate(lang(), key)
}

/// Marca un texto para que se traduzca, sin traducirlo todavía. Es para constantes y
/// tablas, que guardan el texto en español y lo pasan por [`t`] al usarlo.
pub const fn tkey(key: &'static str) -> &'static str {
    key
}

// ---------------------------------------------------------------------------------------
// Plantillas
// ---------------------------------------------------------------------------------------

/// ¿Es `template` una plantilla válida? Solo se admiten los marcadores «{}» y
/// «{nombre}» (sin opciones de formato) y las llaves literales «{{» y «}}».
pub const fn template_ok(template: &str) -> bool {
    let b = template.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'{' {
            if i + 1 < b.len() && b[i + 1] == b'{' {
                i += 2;
                continue;
            }
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            if i >= b.len() || b[i] != b'}' {
                return false;
            }
        } else if b[i] == b'}' {
            if i + 1 < b.len() && b[i + 1] == b'}' {
                i += 2;
                continue;
            }
            return false;
        }
        i += 1;
    }
    true
}

/// Número de marcadores de una plantilla válida.
pub const fn marker_count(template: &str) -> usize {
    let b = template.as_bytes();
    let (mut i, mut n) = (0, 0);
    while i < b.len() {
        if b[i] == b'{' || b[i] == b'}' {
            if i + 1 < b.len() && b[i + 1] == b[i] {
                i += 1;
            } else if b[i] == b'{' {
                n += 1;
            }
        }
        i += 1;
    }
    n
}

/// Marcadores de una plantilla, ordenados: «» por cada posicional y el nombre de cada
/// uno con nombre. Dos textos son intercambiables si dan la misma lista.
pub fn markers(template: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            if chars.peek() == Some(&'{') {
                chars.next();
                continue;
            }
            let mut name = String::new();
            for d in chars.by_ref() {
                if d == '}' {
                    break;
                }
                name.push(d);
            }
            out.push(name);
        } else if c == '}' && chars.peek() == Some(&'}') {
            chars.next();
        }
    }
    out.sort();
    out
}

/// Sustituye los marcadores de `template`: cada «{}» por el siguiente valor de
/// `positional` y cada «{nombre}» por el suyo en `named`, estén en el orden que estén.
/// «{{» y «}}» dan una llave. Un marcador sin valor se deja como está.
pub fn fill(template: &str, positional: &[String], named: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut next = 0;
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let mut name = String::new();
                let mut closed = false;
                for d in chars.by_ref() {
                    if d == '}' {
                        closed = true;
                        break;
                    }
                    name.push(d);
                }
                let value = if !closed {
                    None
                } else if name.is_empty() {
                    next += 1;
                    positional.get(next - 1)
                } else if let Ok(index) = name.parse::<usize>() {
                    positional.get(index)
                } else {
                    named.iter().find(|(n, _)| *n == name).map(|(_, v)| v)
                };
                match value {
                    Some(v) => out.push_str(v),
                    None => {
                        out.push('{');
                        out.push_str(&name);
                        if closed {
                            out.push('}');
                        }
                    }
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Traduce una plantilla y sustituye sus marcadores:
/// `tr!("Texto con {} y {nombre}", valor, nombre = otro)` da un `String`.
///
/// Los argumentos se convierten con `to_string()`; un decimal se formatea antes (véase
/// [`fmt_decimal`](crate::i18n::fmt_decimal)). No hay capturas en línea: «{disco}»
/// necesita `disco = disco`. La plantilla y sus argumentos se comprueban al compilar.
#[macro_export]
macro_rules! tr {
    ($template:literal $(,)?) => {{
        const _: () = assert!($crate::i18n::template_ok($template) && $crate::i18n::marker_count($template) == 0, "tr!: la plantilla tiene marcadores sin argumento (o llaves sueltas)");
        $crate::i18n::fill($crate::i18n::t($template), &[], &[])
    }};
    ($template:literal, $($args:tt)+) => {{
        const _: () = assert!($crate::i18n::template_ok($template), "tr!: solo se admiten marcadores posicionales y con nombre, sin formato");
        // Nunca se ejecuta: hace que el compilador coteje marcadores y argumentos.
        if false {
            let _ = ::std::format!($template, $($args)+);
        }
        #[allow(unused_mut)]
        let mut positional: ::std::vec::Vec<::std::string::String> = ::std::vec::Vec::new();
        #[allow(unused_mut)]
        let mut named: ::std::vec::Vec<(&'static str, ::std::string::String)> = ::std::vec::Vec::new();
        $crate::__tr_args!(positional, named; $($args)+);
        $crate::i18n::fill($crate::i18n::t($template), &positional, &named)
    }};
}

/// Traduce eligiendo singular o plural según `n` y el idioma:
/// `trn!(n, "{n} archivo", "{n} archivos")`. «{n}» se sustituye por el número; admite
/// además los mismos argumentos que [`tr!`](crate::tr), sin coma final. En el catálogo
/// son dos textos independientes.
#[macro_export]
macro_rules! trn {
    ($n:expr, $one:literal, $many:literal $(, $($args:tt)*)?) => {{
        const _: () = assert!($crate::i18n::template_ok($one) && $crate::i18n::template_ok($many), "trn!: solo se admiten marcadores posicionales y con nombre, sin formato");
        let n = $n;
        // Nunca se ejecuta: hace que el compilador coteje marcadores y argumentos.
        if false {
            let _ = ::std::format!(concat!($one, "{n}") $(, $($args)*)?, n = n);
            let _ = ::std::format!(concat!($many, "{n}") $(, $($args)*)?, n = n);
        }
        #[allow(unused_mut)]
        let mut positional: ::std::vec::Vec<::std::string::String> = ::std::vec::Vec::new();
        #[allow(unused_mut)]
        let mut named: ::std::vec::Vec<(&'static str, ::std::string::String)> = ::std::vec![("n", ::std::string::ToString::to_string(&n))];
        $($crate::__tr_args!(positional, named; $($args)*);)?
        $crate::i18n::fill($crate::i18n::tn(u64::try_from(n).unwrap_or(u64::MAX), $one, $many), &positional, &named)
    }};
}

/// Reparte los argumentos de `tr!` y `trn!` en posicionales y con nombre.
#[doc(hidden)]
#[macro_export]
macro_rules! __tr_args {
    ($positional:ident, $named:ident; ) => {};
    ($positional:ident, $named:ident; $name:ident = $value:expr $(, $($rest:tt)*)?) => {
        $named.push((stringify!($name), ::std::string::ToString::to_string(&$value)));
        $crate::__tr_args!($positional, $named; $($($rest)*)?);
    };
    ($positional:ident, $named:ident; $value:expr $(, $($rest:tt)*)?) => {
        $positional.push(::std::string::ToString::to_string(&$value));
        $crate::__tr_args!($positional, $named; $($($rest)*)?);
    };
}

// ---------------------------------------------------------------------------------------
// Plurales
// ---------------------------------------------------------------------------------------

/// ¿Se usa el singular para `n` en `lang`? En español, inglés y alemán solo con 1; en
/// francés también con 0; en chino, japonés y coreano nunca (no distinguen número).
pub fn singular(lang: Lang, n: u64) -> bool {
    match lang {
        Lang::Es | Lang::En | Lang::De => n == 1,
        Lang::Fr => n <= 1,
        Lang::Zh | Lang::Ja | Lang::Ko => false,
    }
}

/// Traducción de la forma (singular o plural) que corresponde a `n` en `lang`.
pub fn translate_n(lang: Lang, n: u64, one: &'static str, many: &'static str) -> &'static str {
    translate(lang, if singular(lang, n) { one } else { many })
}

/// Lo mismo que [`translate_n`] en el idioma actual.
pub fn tn(n: u64, one: &'static str, many: &'static str) -> &'static str {
    translate_n(lang(), n, one, many)
}

// ---------------------------------------------------------------------------------------
// Números y fechas
// ---------------------------------------------------------------------------------------

/// Separador decimal de `lang`: coma en español, francés y alemán; punto en los demás.
pub fn decimal_sep_in(lang: Lang) -> char {
    match lang {
        Lang::Es | Lang::Fr | Lang::De => ',',
        Lang::En | Lang::Zh | Lang::Ja | Lang::Ko => '.',
    }
}

/// Separador decimal del idioma actual.
pub fn decimal_sep() -> char {
    decimal_sep_in(lang())
}

/// Número con `decimals` decimales y el separador de `lang`: 1,50 o 1.50.
pub fn fmt_decimal_in(lang: Lang, value: f64, decimals: usize) -> String {
    let text = format!("{value:.decimals$}");
    match decimal_sep_in(lang) {
        '.' => text,
        sep => text.replace('.', &sep.to_string()),
    }
}

/// Número con `decimals` decimales y el separador del idioma actual.
pub fn fmt_decimal(value: f64, decimals: usize) -> String {
    fmt_decimal_in(lang(), value, decimals)
}

/// Meses abreviados, en español; se traducen al usarse.
pub const MONTHS: [&str; 12] = [tkey("ene"), tkey("feb"), tkey("mar"), tkey("abr"), tkey("may"), tkey("jun"), tkey("jul"), tkey("ago"), tkey("sep"), tkey("oct"), tkey("nov"), tkey("dic")];

/// Fecha y hora en formato corto. `month` va de 0 a 11. En español, «28 nov 2026 14:05»;
/// en chino, japonés y coreano, numérica: «2026-11-28 14:05». En los demás idiomas el
/// orden y el nombre del mes los pone la traducción.
pub fn fmt_date_in(lang: Lang, year: i64, month: usize, day: u32, hour: u32, minute: u32) -> String {
    let time = format!("{hour:02}:{minute:02}");
    if lang.cjk() {
        return format!("{year:04}-{:02}-{day:02} {time}", month + 1);
    }
    let name = MONTHS.get(month).map_or("?", |m| translate(lang, m));
    let named = [("day", day.to_string()), ("month", name.to_string()), ("year", year.to_string()), ("time", time)];
    fill(translate(lang, tkey("{day} {month} {year} {time}")), &[], &named)
}

/// Fecha y hora en formato corto, en el idioma actual.
pub fn fmt_date(year: i64, month: usize, day: u32, hour: u32, minute: u32) -> String {
    fmt_date_in(lang(), year, month, day, hour, minute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_names() {
        assert_eq!(Lang::ALL.len(), 7);
        for l in Lang::ALL {
            assert_eq!(Lang::from_code(l.code()), Some(l));
            assert!(!l.native_name().is_empty());
        }
        assert_eq!(Lang::ALL.map(Lang::code), ["es", "en", "fr", "de", "zh", "ja", "ko"]);
        assert_eq!(Lang::from_code("zh_CN"), None);
        assert_eq!(Lang::from_code(""), None);
        assert_eq!(Lang::from_code("ES"), None);
        assert_eq!(Lang::Zh.native_name(), "简体中文");
        assert_eq!(Lang::from_locale("zh_CN.UTF-8"), Some(Lang::Zh));
        assert_eq!(Lang::from_locale("pt-BR"), None);
        assert_eq!(Lang::from_locale("DE"), Some(Lang::De));
        // Sin que nadie lo cambie, el idioma es el de origen.
        assert_eq!(lang(), Lang::Es);
    }

    #[test]
    fn detection() {
        let d = detect_from;
        assert_eq!(d(None, None, None, Some("es_ES.UTF-8")), Lang::Es);
        assert_eq!(d(None, None, None, Some("zh_TW.UTF-8")), Lang::Zh);
        assert_eq!(d(None, None, None, Some("ja_JP.eucJP")), Lang::Ja);
        assert_eq!(d(None, None, None, Some("ko_KR")), Lang::Ko);
        assert_eq!(d(None, None, None, Some("pt_BR.UTF-8")), Lang::En);
        assert_eq!(d(None, None, None, None), Lang::En);
        assert_eq!(d(Some(""), Some(""), Some(""), Some("")), Lang::En);
        // El orden: LANGUAGE, LC_ALL, LC_MESSAGES, LANG.
        assert_eq!(d(Some("fr:en"), Some("de_DE.UTF-8"), None, Some("es_ES.UTF-8")), Lang::Fr);
        assert_eq!(d(None, Some("de_DE.UTF-8"), Some("fr_FR"), Some("es_ES.UTF-8")), Lang::De);
        assert_eq!(d(None, None, Some("fr_FR"), Some("es_ES.UTF-8")), Lang::Fr);
        assert_eq!(d(None, Some(""), Some("fr_FR"), Some("es_ES.UTF-8")), Lang::Fr);
        // De la lista de LANGUAGE vale el primero que se conoce.
        assert_eq!(d(Some("ca:es:en"), None, None, Some("ca_ES.UTF-8")), Lang::Es);
        assert_eq!(d(Some("ca:gl"), None, None, Some("de_AT")), Lang::De);
        // Con la configuración «C», LANGUAGE no cuenta.
        assert_eq!(d(Some("es"), None, None, Some("C")), Lang::En);
        assert_eq!(d(Some("es"), Some("C.UTF-8"), None, Some("es_ES.UTF-8")), Lang::En);
        assert_eq!(d(None, None, None, Some("POSIX")), Lang::En);
    }

    #[test]
    fn po_is_parsed() {
        let text = concat!(
            "# Comentario suelto\n",
            "msgid \"\"\n",
            "msgstr \"\"\n",
            "\"Content-Type: text/plain; charset=UTF-8\\n\"\n",
            "\n",
            "#. nota automática\n",
            "#: src/a.rs:10 src/b.rs:20\n",
            "#: nucleo/src/c.rs:3\n",
            "#, fuzzy\n",
            "msgid \"Hola «{nombre}»\"\n",
            "msgstr \"Hello “{nombre}”\"\n",
            "\n",
            "msgid \"\"\n",
            "\"Dos líneas:\\n\"\n",
            "\"la \\\"segunda\\\" con \\\\ barra\"\n",
            "msgstr \"\"\n",
            "\"Two lines:\\n\"\n",
            "\"the second\\tone\"\n",
            "# sin línea en blanco antes\n",
            "msgid \"Sin traducir\"\n",
            "msgstr \"\"\n",
            "\n",
            "msgctxt \"menú\"\n",
            "msgid \"Archivo\"\n",
            "msgid_plural \"Archivos\"\n",
            "msgstr[0] \"File\"\n",
            "msgstr[1] \"Files\"\n",
            "\n",
            "esto no es nada\n",
            "#~ msgid \"Retirado\"\n",
            "#~ msgstr \"Removed\"\n",
        );
        let e = parse_po(text);
        assert_eq!(e.len(), 6, "{e:#?}");
        assert_eq!(e[0].msgid, "");
        assert_eq!(e[0].msgstr, "Content-Type: text/plain; charset=UTF-8\n");
        assert_eq!(e[0].comments, ["# Comentario suelto"]);
        assert_eq!(e[1].msgid, "Hola «{nombre}»");
        assert_eq!(e[1].msgstr, "Hello “{nombre}”");
        assert_eq!(e[1].refs, ["src/a.rs:10", "src/b.rs:20", "nucleo/src/c.rs:3"]);
        assert_eq!(e[1].comments, ["#. nota automática", "#, fuzzy"]);
        assert_eq!(e[2].msgid, "Dos líneas:\nla \"segunda\" con \\ barra");
        assert_eq!(e[2].msgstr, "Two lines:\nthe second\tone");
        assert_eq!(e[3].msgid, "Sin traducir");
        assert_eq!(e[3].msgstr, "");
        assert_eq!(e[3].comments, ["# sin línea en blanco antes"]);
        assert_eq!((e[4].msgid.as_str(), e[4].msgstr.as_str()), ("Archivo", "File"));
        assert_eq!((e[5].msgid.as_str(), e[5].msgstr.as_str(), e[5].obsolete), ("Retirado", "Removed", true));
        assert!(e[..5].iter().all(|x| !x.obsolete));
        // Texto estropeado: no hay nada que leer, pero tampoco falla.
        assert!(parse_po("msgstr \"suelto\"\n\"y más\"\n\\\\\n\"").is_empty());
        assert_eq!(parse_po("msgid \"sin cerrar\nmsgstr \"a\\").len(), 1);
    }

    #[test]
    fn po_quoting_round_trips() {
        for s in ["", "simple", "con \"comillas\" y \\ barra", "dos\nlíneas\ty tabulador", "简体中文 «ñ»"] {
            let quoted = po_quote(s);
            assert!(!quoted.contains('\n'));
            assert_eq!(po_unquote(&quoted), s, "{quoted}");
        }
    }

    #[test]
    fn missing_translations_fall_back_to_spanish() {
        const KEY: &str = "Un texto que no está en ningún catálogo";
        for l in Lang::ALL {
            assert_eq!(translate(l, KEY), KEY);
            assert_eq!(lookup(l, KEY), None);
        }
        assert_eq!(t(KEY), KEY);
        assert_eq!(tkey(KEY), KEY);
        // El español nunca consulta un catálogo.
        assert_eq!(po_source(Lang::Es), "");
    }

    #[test]
    fn embedded_catalogs_are_readable() {
        for l in Lang::ALL {
            for e in parse_po(po_source(l)) {
                if !e.obsolete && !e.msgid.is_empty() && !e.msgstr.is_empty() {
                    assert_eq!(translate(l, Box::leak(e.msgid.clone().into_boxed_str())), e.msgstr);
                }
            }
        }
    }

    #[test]
    fn templates() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(fill("Sin marcadores", &[], &[]), "Sin marcadores");
        assert_eq!(fill("{} y {}", &s(&["a", "b"]), &[]), "a y b");
        assert_eq!(fill("{1} antes que {0}", &s(&["a", "b"]), &[]), "b antes que a");
        let named = [("disco", "sda".to_string()), ("n", "3".to_string())];
        assert_eq!(fill("{n} en «{disco}»", &[], &named), "3 en «sda»");
        // Una traducción puede cambiar el orden de los marcadores con nombre.
        assert_eq!(fill("“{disco}” has {n}", &[], &named), "“sda” has 3");
        assert_eq!(fill("{{}} {{{n}}} }}{{", &[], &named), "{} {3} }{");
        // Lo que no tiene valor se deja a la vista.
        assert_eq!(fill("{otro} {} {", &[], &named), "{otro} {} {");

        assert!(template_ok("Texto con {} y {nombre_2} y {{llaves}}"));
        assert!(!template_ok("{:.2}"));
        assert!(!template_ok("{a:>4}"));
        assert!(!template_ok("suelta } aquí"));
        assert!(!template_ok("sin cerrar {a"));
        assert_eq!(marker_count("{} {a} {{b}} }}"), 2);
        assert_eq!(marker_count("nada"), 0);
        assert_eq!(markers("{b} {} {{x}} {a} {}"), ["", "", "a", "b"]);
        assert_eq!(markers("{a} {b}"), markers("{b} … {a}"));
    }

    #[test]
    fn macros() {
        assert_eq!(crate::tr!("Hola"), "Hola");
        assert_eq!(crate::tr!("Entre {{llaves}}"), "Entre {llaves}");
        let (device, size) = ("/dev/sda", 12u64);
        assert_eq!(crate::tr!("Disco {}", device), "Disco /dev/sda");
        assert_eq!(crate::tr!("Disco {device} de {size} GB", device = device, size = size), "Disco /dev/sda de 12 GB");
        assert_eq!(crate::tr!("{} en {donde} y {}", 1, 2 + 1, donde = String::from("casa"),), "1 en casa y 3");
        assert_eq!(crate::tr!("{a}{a}", a = 'x'), "xx");
        // Los argumentos no se consumen.
        let owned = String::from("mío");
        assert_eq!(crate::tr!("Es {}", owned), "Es mío");
        assert_eq!(owned, "mío");

        assert_eq!(crate::trn!(1, "{n} archivo", "{n} archivos"), "1 archivo");
        assert_eq!(crate::trn!(0, "{n} archivo", "{n} archivos"), "0 archivos");
        assert_eq!(crate::trn!(2usize, "{n} archivo", "{n} archivos"), "2 archivos");
        let items: Vec<u8> = vec![1, 2, 3];
        assert_eq!(crate::trn!(items.len(), "Un elemento en «{dir}»", "{n} elementos en «{dir}»", dir = "casa"), "3 elementos en «casa»");
        assert_eq!(crate::trn!(1u32, "Un elemento en «{}»", "{n} elementos en «{}»", "casa"), "Un elemento en «casa»");
    }

    #[test]
    fn plurals() {
        for l in [Lang::Es, Lang::En, Lang::De] {
            assert!(!singular(l, 0) && singular(l, 1) && !singular(l, 2));
        }
        assert!(singular(Lang::Fr, 0) && singular(Lang::Fr, 1) && !singular(Lang::Fr, 2));
        for l in [Lang::Zh, Lang::Ja, Lang::Ko] {
            assert!(!singular(l, 0) && !singular(l, 1) && !singular(l, 5));
        }
        const ONE: &str = "{n} cosa que no está en los catálogos";
        const MANY: &str = "{n} cosas que no están en los catálogos";
        assert_eq!(translate_n(Lang::Es, 1, ONE, MANY), ONE);
        assert_eq!(translate_n(Lang::Fr, 0, ONE, MANY), ONE);
        assert_eq!(translate_n(Lang::En, 0, ONE, MANY), MANY);
        assert_eq!(translate_n(Lang::Ja, 1, ONE, MANY), MANY);
    }

    #[test]
    fn numbers_and_dates() {
        assert_eq!(fmt_decimal_in(Lang::Es, 1.5, 2), "1,50");
        assert_eq!(fmt_decimal_in(Lang::Fr, 12.34, 1), "12,3");
        assert_eq!(fmt_decimal_in(Lang::De, 0.5, 1), "0,5");
        for l in [Lang::En, Lang::Zh, Lang::Ja, Lang::Ko] {
            assert_eq!(fmt_decimal_in(l, 1.5, 2), "1.50");
        }
        assert_eq!(fmt_decimal_in(Lang::Es, 476.0, 0), "476");
        assert_eq!(fmt_decimal(1.5, 2), "1,50");
        assert_eq!(decimal_sep(), ',');

        assert_eq!(fmt_date_in(Lang::Es, 2026, 10, 28, 14, 5), "28 nov 2026 14:05");
        assert_eq!(fmt_date(2026, 0, 1, 0, 0), "1 ene 2026 00:00");
        for l in [Lang::Zh, Lang::Ja, Lang::Ko] {
            assert_eq!(fmt_date_in(l, 2026, 10, 28, 14, 5), "2026-11-28 14:05");
            assert_eq!(fmt_date_in(l, 2027, 0, 3, 9, 30), "2027-01-03 09:30");
        }
        assert_eq!(fmt_date_in(Lang::Es, 2026, 99, 1, 0, 0), "1 ? 2026 00:00");
    }
}
