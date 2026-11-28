//! Control de los idiomas: que el extractor lee bien el código, que los catálogos se
//! actualizan sin perder nada y que las traducciones respetan los marcadores.

use nucleo::i18n::{markers, parse_po, po_source, Lang};

// El extractor es un ejemplo ejecutable; aquí se usa como módulo (su `main` no se llama).
#[allow(dead_code)]
#[path = "../examples/extraer_textos.rs"]
mod extractor;

use extractor::{collect, extract, merge, project_root, template, translated, Message};

fn translations() -> impl Iterator<Item = Lang> {
    Lang::ALL.into_iter().filter(|l| *l != Lang::Es)
}

#[test]
fn extractor_reads_every_form() {
    let source = r##"
        // t("en un comentario")
        /* tr!("en otro") /* anidado */ t("tampoco") */
        fn show(n: usize, name: &str) -> String {
            let a = t("Texto simple");
            let b = crate::i18n::t("Con ruta y \"comillas\"\ny salto");
            let c = tr!("Disco «{name}» de {}", size, name = name);
            let d = nucleo::tr!(
                "Varias líneas \
                 en el código",
            );
            let e = trn!(items.len(), "{n} archivo", "{n} archivos");
            let f = trn!(count(a, b), "Un elemento en {}", "{n} elementos en {}", dir);
            const TABLE: [&str; 2] = [tkey("En una tabla"), tkey(r#"Con "crudas""#)];
            let lifetime: &'static str = t(variable);
            let ch = '"'; let q = '\''; let g = t("Tras caracteres");
            let h = x.t("método"); let i = format("no es t"); let j = other_t("tampoco");
            let k = t ( "Con espacios" );
            let l = "t(\"dentro de una cadena\")";
            a
        }
        fn t(key: &'static str) -> &'static str { key }
        #[cfg(test)]
        mod tests {
            fn x() { t("En las pruebas"); }
        }
        #[cfg(test)]
        #[allow(dead_code)]
        fn only_tests() { tr!("También de pruebas"); }
        #[cfg(test)]
        use something::t;
        #[derive(Debug)]
        struct After;
        fn after() { t("Después de las pruebas"); }
    "##;
    let found: Vec<String> = extract(source).into_iter().map(|(text, _)| text).collect();
    assert_eq!(
        found,
        [
            "Texto simple",
            "Con ruta y \"comillas\"\ny salto",
            "Disco «{name}» de {}",
            "Varias líneas en el código",
            "{n} archivo",
            "{n} archivos",
            "Un elemento en {}",
            "{n} elementos en {}",
            "En una tabla",
            "Con \"crudas\"",
            "Tras caracteres",
            "Con espacios",
            "Después de las pruebas",
        ]
    );
    // Las líneas son las del código.
    let lines: Vec<usize> = extract("\n\nt(\"a\");\n/* \n */ t(\"b\");\nlet s = \"x\ny\"; t(\"c\");").into_iter().map(|(_, l)| l).collect();
    assert_eq!(lines, [3, 5, 7]);
}

#[test]
fn catalogs_are_updated_without_losing_anything() {
    let msg = |id: &str, at: &str| Message { msgid: id.to_string(), refs: vec![at.to_string()] };
    let first = [msg("Hola", "src/a.rs:1"), msg("Dos\nlíneas «{x}»", "src/a.rs:2"), msg("Adiós", "src/b.rs:9")];
    // Catálogo nuevo: todo vacío, con cabecera.
    let empty = merge("", &first, Lang::Fr);
    let parsed = parse_po(&empty);
    assert_eq!(parsed.len(), 4, "{empty}");
    assert!(parsed[0].msgid.is_empty() && parsed[0].msgstr.contains("charset=UTF-8") && parsed[0].msgstr.contains("Language: fr"));
    assert!(parsed[1..].iter().all(|e| e.msgstr.is_empty() && !e.obsolete));
    assert_eq!(parsed[2].msgid, "Dos\nlíneas «{x}»");
    assert_eq!(parsed[2].refs, ["src/a.rs:2"]);
    assert_eq!(translated(&empty, &first), 0);
    // Alguien traduce dos textos y deja una nota.
    let work = empty.replace("msgid \"Hola\"\nmsgstr \"\"", "# nota del traductor\nmsgid \"Hola\"\nmsgstr \"Bonjour\"").replace("msgid \"Adiós\"\nmsgstr \"\"", "msgid \"Adiós\"\nmsgstr \"Au revoir\"");
    assert_eq!(translated(&work, &first), 2);
    // El código cambia: desaparece «Adiós», llega «Nuevo» y «Hola» se mueve.
    let second = [msg("Nuevo", "src/a.rs:1"), msg("Hola", "src/a.rs:5"), msg("Dos\nlíneas «{x}»", "src/a.rs:6")];
    let updated = merge(&work, &second, Lang::Fr);
    let parsed = parse_po(&updated);
    let find = |id: &str| parsed.iter().find(|e| e.msgid == id).unwrap_or_else(|| panic!("falta «{id}» en:\n{updated}"));
    assert_eq!(find("Nuevo").msgstr, "");
    assert_eq!(find("Hola").msgstr, "Bonjour");
    assert_eq!(find("Hola").refs, ["src/a.rs:5"]);
    assert!(find("Hola").comments.iter().any(|c| c == "# nota del traductor"));
    assert!(find("Adiós").obsolete && find("Adiós").msgstr == "Au revoir");
    assert_eq!(parsed.iter().filter(|e| e.msgid.is_empty()).count(), 1);
    assert_eq!(translated(&updated, &second), 1);
    // Actualizar otra vez sin cambios no altera nada.
    assert_eq!(merge(&updated, &second, Lang::Fr), updated);
    // Un texto retirado que vuelve recupera su traducción; uno retirado sin traducir se olvida.
    let third = merge(&updated, &first, Lang::Fr);
    let parsed = parse_po(&third);
    assert!(parsed.iter().any(|e| e.msgid == "Adiós" && e.msgstr == "Au revoir" && !e.obsolete));
    assert!(parsed.iter().all(|e| e.msgid != "Nuevo"));
    // La plantilla lleva todos los textos, vacíos.
    let pot = parse_po(&template(&first));
    assert_eq!(pot.iter().filter(|e| !e.msgid.is_empty()).map(|e| e.msgid.as_str()).collect::<Vec<_>>(), ["Hola", "Dos\nlíneas «{x}»", "Adiós"]);
    assert!(pot.iter().filter(|e| !e.msgid.is_empty()).all(|e| e.msgstr.is_empty()));
}

/// Una traducción con otros marcadores que su original mostraría «{nombre}» tal cual o
/// perdería un dato. Vale para las traducciones que haya, sean muchas o pocas.
#[test]
fn translations_keep_their_markers() {
    let mut wrong = Vec::new();
    for lang in translations() {
        for e in parse_po(po_source(lang)) {
            if !e.obsolete && !e.msgid.is_empty() && !e.msgstr.is_empty() && markers(&e.msgid) != markers(&e.msgstr) {
                wrong.push(format!("{}.po: «{}» → «{}»", lang.code(), e.msgid, e.msgstr));
            }
        }
    }
    assert!(wrong.is_empty(), "traducciones con marcadores distintos de los del original:\n{}", wrong.join("\n"));
}

#[test]
fn the_code_has_texts_to_translate() {
    let messages = collect(&project_root());
    assert!(messages.iter().any(|m| m.msgid == "Sin tabla de particiones" && m.refs.iter().any(|r| r.starts_with("nucleo/src/model.rs:"))), "no se han leído los textos de nucleo/src");
    assert!(messages.iter().any(|m| m.refs.iter().any(|r| r.starts_with("src/sheets.rs:"))), "no se han leído los textos de src");
    assert!(messages.iter().all(|m| !m.msgid.is_empty() && !m.refs.is_empty()));
}

/// Todos los textos del código tienen traducción en todos los idiomas, y con los mismos
/// marcadores que el original. Es el control que impide publicar un texto sin traducir:
/// si falla tras cambiar el código, se ejecuta el extractor con `--actualizar` y se
/// rellenan en los seis `.po` las entradas nuevas.
#[test]
fn every_text_is_translated() {
    let messages = collect(&project_root());
    let mut missing = Vec::new();
    for lang in translations() {
        let po = parse_po(po_source(lang));
        let mut absent = 0;
        for m in &messages {
            let entry = po.iter().find(|e| !e.obsolete && e.msgid == m.msgid);
            match entry {
                Some(e) if e.msgstr.is_empty() => missing.push(format!("{}.po: sin traducir: «{}» ({})", lang.code(), m.msgid, m.refs[0])),
                Some(e) if markers(&e.msgid) != markers(&e.msgstr) => missing.push(format!("{}.po: marcadores distintos: «{}» → «{}»", lang.code(), e.msgid, e.msgstr)),
                Some(_) => {}
                None => {
                    absent += 1;
                    missing.push(format!("{}.po: no está: «{}» ({})", lang.code(), m.msgid, m.refs[0]));
                }
            }
        }
        if absent > 0 {
            missing.push(format!("{}.po: faltan {absent} textos; ejecuta «cargo run -p disknova-nucleo --example extraer_textos -- --actualizar»", lang.code()));
        }
        println!("{}.po: {} de {} textos traducidos", lang.code(), translated(po_source(lang), &messages), messages.len());
    }
    assert!(missing.is_empty(), "{} problemas en los catálogos:\n{}", missing.len(), missing.join("\n"));
}
