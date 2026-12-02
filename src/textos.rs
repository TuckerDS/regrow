//! Catálogo central de textos de interfaz: filas `clave → EN → ES` compiladas.
//! Std puro y siempre compilado: el menú degradado y la CLI lo usan incluso
//! sin la feature `ui`. La gramática máquina (log/mapfile/state/tokens) JAMÁS
//! pasa por aquí.
//!
//! Idioma: override `--lang` gana; si no, locale del entorno (LC_ALL tiene
//! precedencia POSIX sobre LANG; `es*` ⇒ español; cualquier otra cosa ⇒ inglés).

use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    En,
    Es,
}

/// Filas (clave, EN, ES). La fila EN es la fuente; ES su espejo.
pub const TEXTOS: &[(&str, &str, &str)] = &[
    (
        "flag_lang_usage",
        "  --lang es|en          language for interface text (default: en)",
        "  --lang es|en          idioma de los textos de interfaz (por defecto: en)",
    ),
    (
        "lang_err",
        "error: unsupported language '{x}' (use es or en)",
        "error: idioma no soportado '{x}' (use es o en)",
    ),
    (
        "degrade_notice",
        "note: non-interactive or tiny terminal: text menu (same engine, same guarantees)",
        "aviso: terminal no interactiva o diminuta: menú de texto (mismo motor, mismas garantías)",
    ),
];

static ENV_LANG: OnceLock<Lang> = OnceLock::new();
static OVERRIDE_LANG: OnceLock<Lang> = OnceLock::new();

pub fn parse_lang(v: &str) -> Option<Lang> {
    match v.trim().to_lowercase().as_str() {
        "es" => Some(Lang::Es),
        "en" => Some(Lang::En),
        _ => None,
    }
}

/// Precedencia POSIX: LC_ALL > LANG; `es*` ⇒ español; vacío o desconocido ⇒ inglés.
pub fn detect_lang(env: &dyn Fn(&str) -> Option<String>) -> Lang {
    for name in ["LC_ALL", "LANG"] {
        if let Some(v) = env(name) {
            let v = v.trim().to_lowercase();
            if v.is_empty() {
                continue;
            }
            if v.starts_with("es") {
                return Lang::Es;
            }
            if v.starts_with("en") {
                return Lang::En;
            }
        }
    }
    Lang::En
}

pub fn resolve_lang(ov: Option<Lang>, env: &dyn Fn(&str) -> Option<String>) -> Lang {
    ov.unwrap_or_else(|| detect_lang(env))
}

pub fn init_env() {
    let _ = ENV_LANG.set(detect_lang(&|k| std::env::var(k).ok()));
}

pub fn set_override(l: Lang) {
    let _ = OVERRIDE_LANG.set(l);
}

pub fn lang() -> Lang {
    OVERRIDE_LANG
        .get()
        .copied()
        .or_else(|| ENV_LANG.get().copied())
        .unwrap_or(Lang::En)
}

pub fn text_for(l: Lang, key: &str) -> std::borrow::Cow<'static, str> {
    for (k, en, es) in TEXTOS {
        if *k == key {
            return std::borrow::Cow::Borrowed(if l == Lang::Es { es } else { en });
        }
    }
    // sin fila: se devuelve la clave tal cual (visible en pantalla, detectable en tests)
    std::borrow::Cow::Owned(key.to_string())
}

pub fn t(key: &str) -> String {
    text_for(lang(), key).into_owned()
}
pub fn tf(key: &str, args: &[(&str, &str)]) -> String {
    let mut s = t(key);
    for (from, to) in args {
        s = s.replace(from, to);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(map: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> =
            map.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k: &str| owned.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone())
    }

    #[test]
    fn detect_tabla_de_entornos() {
        assert_eq!(detect_lang(&env(&[])), Lang::En, "sin nada: inglés");
        assert_eq!(detect_lang(&env(&[("LANG", "es_ES.UTF-8")])), Lang::Es);
        assert_eq!(detect_lang(&env(&[("LANG", "es_MX.UTF-8")])), Lang::Es);
        assert_eq!(detect_lang(&env(&[("LANG", "fr_FR.UTF-8")])), Lang::En, "desconocido: inglés");
        assert_eq!(detect_lang(&env(&[("LC_ALL", "en_US"), ("LANG", "es_MX")])), Lang::En,
                   "LC_ALL tiene precedencia POSIX");
        assert_eq!(detect_lang(&env(&[("LC_ALL", ""), ("LANG", "es")])), Lang::Es,
                   "LC_ALL vacío se ignora");
        assert_eq!(detect_lang(&env(&[("LC_ALL", "ES")])), Lang::Es, "mayúsculas");
    }

    #[test]
    fn parse_lang_acepta_es_en_rechaza_resto() {
        assert_eq!(parse_lang("es"), Some(Lang::Es));
        assert_eq!(parse_lang("en"), Some(Lang::En));
        assert_eq!(parse_lang("ES"), Some(Lang::Es), "case-insensitive");
        assert_eq!(parse_lang("fr"), None);
        assert_eq!(parse_lang(""), None);
        assert_eq!(parse_lang("español"), None);
    }

    #[test]
    fn override_gana_sobre_entorno() {
        assert_eq!(resolve_lang(Some(Lang::En), &env(&[("LANG", "es_MX")])), Lang::En);
        assert_eq!(resolve_lang(Some(Lang::Es), &env(&[])), Lang::Es);
        assert_eq!(resolve_lang(None, &env(&[("LANG", "es_MX")])), Lang::Es);
    }

    #[test]
    fn text_for_filas_completas_y_espejo() {
        // ninguna fila puede tener idioma vacío ni clave duplicada
        let mut seen = std::collections::HashSet::new();
        for (k, en, es) in TEXTOS {
            assert!(!en.trim().is_empty() && !es.trim().is_empty(), "fila incompleta: {k}");
            assert!(seen.insert(*k), "clave duplicada: {k}");
            assert_ne!(en, es, "la fila {k} no está realmente traducida");
        }
        assert_eq!(text_for(Lang::En, "degrade_notice"),
                   "note: non-interactive or tiny terminal: text menu (same engine, same guarantees)");
        assert!(text_for(Lang::Es, "degrade_notice").contains("menú de texto"));
        assert_eq!(text_for(Lang::En, "clave_inexistente"), "clave_inexistente",
                   "sin fila: se devuelve la clave (visible en pantallas, detectable en tests)");
    }

    #[test]
    fn tf_interpola() {
        // con override global fijado por main; aquí se prueba la mecánica por fila
        let s = tf("lang_err", &[("{x}", "fr")]);
        assert!(s.contains("fr"), "tf debe interpolar sobre la fila activa: {s}");
    }
}
