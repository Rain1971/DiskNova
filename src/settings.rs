//! Preferencias del usuario, guardadas en ~/.config/disknova/ajustes.conf.

use crate::theme::Mode;
use nucleo::i18n::{self, Lang};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub mode: Mode,
    pub accent: usize,
    pub sidebar_width: f32,
    /// Idioma elegido; `None` es «automático»: el del sistema.
    pub lang: Option<Lang>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { mode: Mode::Dark, accent: 0, sidebar_width: 260.0, lang: None }
    }
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("disknova").join("ajustes.conf"))
}

impl Settings {
    pub fn load() -> Settings {
        path().and_then(|p| std::fs::read_to_string(p).ok()).map_or_else(Settings::default, |text| Settings::parse(&text))
    }

    /// Idioma que hay que usar: el elegido o, en automático, el del sistema.
    pub fn language(&self) -> Lang {
        self.lang.unwrap_or_else(i18n::detect)
    }

    fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match (k.trim(), v.trim()) {
                ("tema", "claro") => s.mode = Mode::Light,
                ("tema", _) => s.mode = Mode::Dark,
                ("acento", v) => s.accent = v.parse().unwrap_or(0) % crate::theme::ACCENTS.len(),
                ("lateral", v) => s.sidebar_width = v.parse::<f32>().unwrap_or(260.0).clamp(220.0, 380.0),
                // «auto» o cualquier cosa que no sea un código conocido: el del sistema.
                ("idioma", v) => s.lang = Lang::from_code(v),
                _ => {}
            }
        }
        s
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, self.text());
    }

    fn text(&self) -> String {
        format!("tema={}\nacento={}\nlateral={:.0}\nidioma={}\n", if self.mode == Mode::Light { "claro" } else { "oscuro" }, self.accent, self.sidebar_width, self.lang.map_or("auto", Lang::code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_is_saved_and_read() {
        assert_eq!(Settings::default().lang, None);
        assert!(Settings::default().text().ends_with("idioma=auto\n"));
        for l in Lang::ALL {
            let s = Settings { lang: Some(l), mode: Mode::Light, accent: 3, sidebar_width: 300.0 };
            assert!(s.text().contains(&format!("idioma={}\n", l.code())));
            assert_eq!(Settings::parse(&s.text()), s);
            assert_eq!(s.language(), l);
        }
        // Un archivo antiguo, sin idioma, o con uno que no existe: automático.
        assert_eq!(Settings::parse("tema=claro\nacento=2\n").lang, None);
        assert_eq!(Settings::parse("idioma=auto\n").lang, None);
        assert_eq!(Settings::parse("idioma=xx\n").lang, None);
        assert_eq!(Settings::parse("idioma = ja \n").lang, Some(Lang::Ja));
    }
}
