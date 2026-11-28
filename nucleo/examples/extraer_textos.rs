//! Extrae del código los textos que hay que traducir.
//!
//! Recorre `src/` y `nucleo/src/` (sin los bloques `#[cfg(test)]`), recoge el texto de
//! cada `t("…")`, `tkey("…")`, `tr!("…", …)` y `trn!(n, "…", "…", …)` y escribe la
//! plantilla `nucleo/idiomas/plantilla.pot`.
//!
//! ```text
//! cargo run -p disknova-nucleo --example extraer_textos                 # solo la plantilla
//! cargo run -p disknova-nucleo --example extraer_textos -- --actualizar # y cada <código>.po
//! ```
//!
//! Con `--actualizar`, cada catálogo conserva las traducciones que ya tiene, recibe
//! vacíos los textos nuevos y guarda al final, marcados como retirados («#~»), los
//! traducidos que ya no están en el código, por si vuelven.
//!
//! La prueba `nucleo/tests/idiomas.rs` incluye este mismo archivo para saber qué textos
//! hay en el código.

use nucleo::i18n::{parse_po, po_quote, Lang, PoEntry};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Un texto del código con los sitios donde aparece («src/sheets.rs:120»).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub msgid: String,
    pub refs: Vec<String>,
}

// ---------------------------------------------------------------------------------------
// Lectura del código
// ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Ident(String),
    Str(String),
    Punct(char),
}

/// Parte el código en identificadores, cadenas y signos, cada uno con su línea. Los
/// comentarios, los caracteres sueltos y las vidas («'a») desaparecen.
fn tokenize(source: &str) -> Vec<(Token, usize)> {
    let c: Vec<char> = source.chars().collect();
    let mut out = Vec::new();
    let mut line = 1;
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        let next = c.get(i + 1).copied();
        if ch == '\n' {
            line += 1;
            i += 1;
        } else if ch.is_whitespace() {
            i += 1;
        } else if ch == '/' && next == Some('/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && next == Some('*') {
            // Los comentarios de bloque se pueden anidar.
            let mut depth = 0;
            while i < c.len() {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if c[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
        } else if ch == '"' {
            let start = line;
            let (text, end) = read_string(&c, i + 1, &mut line);
            out.push((Token::Str(text), start));
            i = end;
        } else if ch == '\'' {
            // Carácter ('a', '\n', '\u{1F600}') o vida ('a, 'static).
            if next == Some('\\') {
                i += 3;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if c.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
            }
        } else if ch.is_alphanumeric() || ch == '_' {
            let from = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_') {
                i += 1;
            }
            let word: String = c[from..i].iter().collect();
            // Prefijos de cadena: r"…", r#"…"#, b"…", br"…", c"…".
            let raw = matches!(word.as_str(), "r" | "br" | "cr");
            let hashes = c[i..].iter().take_while(|x| **x == '#').count();
            if raw && c.get(i + hashes) == Some(&'"') {
                let start = line;
                let (text, end) = read_raw_string(&c, i + hashes + 1, hashes, &mut line);
                out.push((Token::Str(text), start));
                i = end;
            } else if matches!(word.as_str(), "b" | "c") && c.get(i) == Some(&'"') {
                let start = line;
                let (text, end) = read_string(&c, i + 1, &mut line);
                out.push((Token::Str(text), start));
                i = end;
            } else {
                out.push((Token::Ident(word), line));
            }
        } else {
            out.push((Token::Punct(ch), line));
            i += 1;
        }
    }
    out
}

/// Lee una cadena normal desde detrás de su comilla inicial. Devuelve su valor, con los
/// escapes resueltos, y la posición que sigue a la comilla final.
fn read_string(c: &[char], mut i: usize, line: &mut usize) -> (String, usize) {
    let mut text = String::new();
    while i < c.len() {
        match c[i] {
            '"' => return (text, i + 1),
            '\\' => {
                i += 1;
                match c.get(i).copied() {
                    Some('n') => text.push('\n'),
                    Some('r') => text.push('\r'),
                    Some('t') => text.push('\t'),
                    Some('0') => text.push('\0'),
                    Some('x') => {
                        let hex: String = c[(i + 1).min(c.len())..(i + 3).min(c.len())].iter().collect();
                        if let Some(v) = u8::from_str_radix(&hex, 16).ok().filter(|v| v.is_ascii()) {
                            text.push(v as char);
                        }
                        i += 2;
                    }
                    Some('u') => {
                        let close = c[i..].iter().position(|x| *x == '}').map_or(c.len() - 1, |p| i + p);
                        let hex: String = c[(i + 2).min(close)..close].iter().filter(|x| **x != '_').collect();
                        if let Some(v) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                            text.push(v);
                        }
                        i = close;
                    }
                    Some('\n') => {
                        // Barra al final de la línea: la cadena sigue en la siguiente,
                        // sin el salto ni la sangría.
                        *line += 1;
                        while c.get(i + 1).is_some_and(|x| x.is_whitespace()) {
                            i += 1;
                            if c[i] == '\n' {
                                *line += 1;
                            }
                        }
                    }
                    Some(other) => text.push(other),
                    None => {}
                }
                i += 1;
            }
            other => {
                if other == '\n' {
                    *line += 1;
                }
                text.push(other);
                i += 1;
            }
        }
    }
    (text, i)
}

/// Lee una cadena sin escapes (`r#"…"#`) desde detrás de su comilla inicial.
fn read_raw_string(c: &[char], mut i: usize, hashes: usize, line: &mut usize) -> (String, usize) {
    let mut text = String::new();
    while i < c.len() {
        if c[i] == '"' && c[i + 1..].iter().take(hashes).filter(|x| **x == '#').count() == hashes {
            return (text, i + 1 + hashes);
        }
        if c[i] == '\n' {
            *line += 1;
        }
        text.push(c[i]);
        i += 1;
    }
    (text, i)
}

/// Posición que sigue al cierre del paréntesis, corchete o llave abierto en `open`.
fn skip_group(tokens: &[(Token, usize)], open: usize) -> usize {
    let mut depth = 0;
    let mut i = open;
    while i < tokens.len() {
        match tokens[i].0 {
            Token::Punct('(' | '[' | '{') => depth += 1,
            Token::Punct(')' | ']' | '}') => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    i
}

/// Si en `i` empieza un atributo (`#[…]` o `#![…]`), sus elementos interiores y la
/// posición que le sigue.
fn attribute(tokens: &[(Token, usize)], i: usize) -> Option<(&[(Token, usize)], usize)> {
    if tokens.get(i)?.0 != Token::Punct('#') {
        return None;
    }
    let open = if tokens.get(i + 1)?.0 == Token::Punct('!') { i + 2 } else { i + 1 };
    if tokens.get(open)?.0 != Token::Punct('[') {
        return None;
    }
    let end = skip_group(tokens, open);
    Some((&tokens[open + 1..end.saturating_sub(1).max(open + 1)], end))
}

/// Posición que sigue al elemento (función, módulo, constante…) que empieza en `i`,
/// con sus atributos.
fn skip_item(tokens: &[(Token, usize)], mut i: usize) -> usize {
    while let Some((_, end)) = attribute(tokens, i) {
        i = end;
    }
    while i < tokens.len() {
        match tokens[i].0 {
            Token::Punct(';') => return i + 1,
            Token::Punct('{') => return skip_group(tokens, i),
            Token::Punct('(' | '[') => i = skip_group(tokens, i),
            _ => i += 1,
        }
    }
    i
}

/// Textos traducibles de un archivo de código, con su línea, en orden de aparición.
pub fn extract(source: &str) -> Vec<(String, usize)> {
    let tokens = tokenize(source);
    let ident = |i: usize, name: &str| matches!(tokens.get(i), Some((Token::Ident(w), _)) if w == name);
    let punct = |i: usize, p: char| matches!(tokens.get(i), Some((Token::Punct(x), _)) if *x == p);
    let string = |i: usize| match tokens.get(i) {
        Some((Token::Str(s), line)) => Some((s.clone(), *line)),
        _ => None,
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        // Lo que solo existe en las pruebas no se traduce.
        if let Some((inner, end)) = attribute(&tokens, i) {
            let text: String = inner.iter().map(|(t, _)| match t {
                Token::Ident(w) => w.clone(),
                Token::Str(_) => "\"\"".to_string(),
                Token::Punct(p) => p.to_string(),
            }).collect();
            i = if text == "cfg(test)" { skip_item(&tokens, end) } else { end };
            continue;
        }
        // Una llamada a un método (`x.t(…)`) o una definición (`fn t(…)`) no cuentan.
        let free = i == 0 || !(punct(i - 1, '.') || ident(i - 1, "fn"));
        if free && (ident(i, "t") || ident(i, "tkey")) && punct(i + 1, '(') {
            out.extend(string(i + 2));
        } else if free && ident(i, "tr") && punct(i + 1, '!') && punct(i + 2, '(') {
            out.extend(string(i + 3));
        } else if free && ident(i, "trn") && punct(i + 1, '!') && punct(i + 2, '(') {
            // El primer argumento es el número: se salta hasta su coma.
            let mut j = i + 3;
            while j < tokens.len() && !punct(j, ',') && !punct(j, ')') {
                j = if punct(j, '(') || punct(j, '[') || punct(j, '{') { skip_group(&tokens, j) } else { j + 1 };
            }
            if let (Some(one), true, Some(many)) = (string(j + 1), punct(j + 2, ','), string(j + 3)) {
                out.push(one);
                out.push(many);
            }
        }
        i += 1;
    }
    out
}

/// Carpeta del proyecto: la que contiene `src/` y `nucleo/`.
pub fn project_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Todos los textos traducibles de `src/` y `nucleo/src/`, sin repetir, en orden de
/// archivo y de línea.
pub fn collect(root: &Path) -> Vec<Message> {
    let mut files = Vec::new();
    for dir in ["src", "nucleo/src"] {
        let mut found = Vec::new();
        rust_files(&root.join(dir), &mut found);
        found.sort();
        files.extend(found);
    }
    let mut out: Vec<Message> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for file in files {
        let Ok(source) = std::fs::read_to_string(&file) else { continue };
        let name = file.strip_prefix(root).unwrap_or(&file).to_string_lossy().into_owned();
        for (msgid, line) in extract(&source) {
            if msgid.is_empty() {
                continue;
            }
            let at = format!("{name}:{line}");
            match index.get(&msgid) {
                Some(&i) => out[i].refs.push(at),
                None => {
                    index.insert(msgid.clone(), out.len());
                    out.push(Message { msgid, refs: vec![at] });
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Escritura de los catálogos
// ---------------------------------------------------------------------------------------

/// Un campo (`msgid` o `msgstr`) tal como se escribe en un archivo PO. Un texto de
/// varias líneas va partido en una cadena por línea.
fn po_field(keyword: &str, text: &str, prefix: &str) -> String {
    let pieces: Vec<&str> = text.split_inclusive('\n').collect();
    if pieces.len() <= 1 {
        return format!("{prefix}{keyword} {}\n", po_quote(text));
    }
    let mut out = format!("{prefix}{keyword} \"\"\n");
    for piece in pieces {
        out.push_str(&format!("{prefix}{}\n", po_quote(piece)));
    }
    out
}

fn po_entry(comments: &[String], refs: &[String], msgid: &str, msgstr: &str) -> String {
    let mut out = String::new();
    for c in comments {
        out.push_str(c);
        out.push('\n');
    }
    for r in refs {
        out.push_str(&format!("#: {r}\n"));
    }
    out.push_str(&po_field("msgid", msgid, ""));
    out.push_str(&po_field("msgstr", msgstr, ""));
    out
}

fn header(language: &str) -> String {
    format!("Project-Id-Version: DiskNova\nLanguage: {language}\nMIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\nContent-Transfer-Encoding: 8bit\n")
}

/// Plantilla con todos los textos y las traducciones vacías.
pub fn template(messages: &[Message]) -> String {
    let comments = ["# Textos de DiskNova. El idioma de origen (msgid) es el español.".to_string(), "# Archivo generado por nucleo/examples/extraer_textos.rs: no se edita a mano.".to_string()];
    let mut out = po_entry(&comments, &[], "", &header(""));
    for m in messages {
        out.push('\n');
        out.push_str(&po_entry(&[], &m.refs, &m.msgid, ""));
    }
    out
}

/// Catálogo de `lang` puesto al día: los textos de `messages` con la traducción que
/// tuvieran en `existing` (el contenido actual del archivo, quizá vacío) y, al final,
/// retirados, los que estaban traducidos y ya no se usan.
pub fn merge(existing: &str, messages: &[Message], lang: Lang) -> String {
    let old = parse_po(existing);
    let by_id: HashMap<&str, &PoEntry> = old.iter().filter(|e| !e.msgid.is_empty()).map(|e| (e.msgid.as_str(), e)).collect();
    let mut out = match old.iter().find(|e| e.msgid.is_empty() && !e.obsolete) {
        Some(h) => po_entry(&h.comments, &[], "", &h.msgstr),
        None => po_entry(&[format!("# Traducción de DiskNova: {} ({}).", lang.native_name(), lang.code())], &[], "", &header(lang.code())),
    };
    let mut used = HashSet::new();
    for m in messages {
        let previous = by_id.get(m.msgid.as_str());
        used.insert(m.msgid.as_str());
        out.push('\n');
        out.push_str(&po_entry(previous.map_or(&[][..], |e| &e.comments), &m.refs, &m.msgid, previous.map_or("", |e| &e.msgstr)));
    }
    let mut seen = HashSet::new();
    for e in &old {
        if e.msgid.is_empty() || e.msgstr.is_empty() || used.contains(e.msgid.as_str()) || !seen.insert(e.msgid.as_str()) {
            continue;
        }
        out.push('\n');
        for c in &e.comments {
            out.push_str(c);
            out.push('\n');
        }
        out.push_str(&po_field("msgid", &e.msgid, "#~ "));
        out.push_str(&po_field("msgstr", &e.msgstr, "#~ "));
    }
    out
}

/// Cuántos textos de `messages` tienen traducción en el catálogo `po`.
pub fn translated(po: &str, messages: &[Message]) -> usize {
    let done: HashSet<String> = parse_po(po).into_iter().filter(|e| !e.obsolete && !e.msgstr.is_empty()).map(|e| e.msgid).collect();
    messages.iter().filter(|m| done.contains(&m.msgid)).count()
}

fn main() {
    let update = std::env::args().any(|a| a == "--actualizar");
    let root = project_root();
    let dir = root.join("nucleo/idiomas");
    let messages = collect(&root);
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join("plantilla.pot"), template(&messages))) {
        eprintln!("No se pudo escribir la plantilla: {e}");
        std::process::exit(1);
    }
    println!("plantilla.pot: {} textos", messages.len());
    for lang in Lang::ALL.into_iter().filter(|l| *l != Lang::Es) {
        let file = dir.join(format!("{}.po", lang.code()));
        let mut text = std::fs::read_to_string(&file).unwrap_or_default();
        if update {
            text = merge(&text, &messages, lang);
            if let Err(e) = std::fs::write(&file, &text) {
                eprintln!("No se pudo escribir {}: {e}", file.display());
                std::process::exit(1);
            }
        }
        let done = translated(&text, &messages);
        println!("{}.po: {done} de {} traducidos{}", lang.code(), messages.len(), if update { " (actualizado)" } else { "" });
    }
    if !update {
        println!("Los catálogos no se han tocado: usa «--actualizar» para ponerlos al día.");
    }
}
