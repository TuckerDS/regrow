//! Capa de interfaz viva (feature `ui`): ÚNICA capa del binario que puede
//! depender de crossterm. El motor y todo lo demás siguen siendo std puro.
//!
//! Aquí solo hay puente: detección de capacidad (decide la máquina, no el
//! usuario), teclas normalizadas, frames y la vista viva que consume la
//! MISMA máquina de estados y el mismo bucle de sesión de `menucore`.

use std::io::IsTerminal;
use std::process::ExitCode;

pub mod guard;
pub mod keys;
pub mod layout;
pub mod live;
pub mod runpanel;
pub mod vigia;

/// Dimensiones mínimas para la interfaz viva (RNF-4).
pub const MIN_ANCHO: u16 = 80;
pub const MIN_ALTO: u16 = 24;

/// Decisión PURA de capacidad (testeable sin terminal): hace falta TTY en
/// ambas direcciones, un TERM que no sea tonto y tamaño suficiente.
/// Cualquier fallo degrada al menú de texto con aviso, sin corromper salida.
pub fn terminal_capaz(stdin_tty: bool, stdout_tty: bool, term: Option<&str>, size: (u16, u16)) -> bool {
    if !stdin_tty || !stdout_tty {
        return false; // pipe, nohup, script, ssh sin -t
    }
    match term {
        None => return false,   // TERM ausente: terminal sin carácter
        Some(t) if t == "dumb" || t.is_empty() => return false,
        Some(_) => {}
    }
    vivo_posible(size.0, size.1)
}

/// T35 (RF-12): los mismos mínimos del arranque medidos EN CALIENTE. Lo usa
/// el renderer vivo en cada trazo para decidir: repintar, degradar a plano
/// sin restos o recuperar el panel. Un solo umbral en toda la casa.
pub fn vivo_posible(w: u16, h: u16) -> bool {
    w >= MIN_ANCHO && h >= MIN_ALTO
}

/// Tamaño desde `COLUMNS`/`LINES` cuando el ioctl de tamaño falla (algunos
/// entornos y wrappers solo publican el ambiente). (0,0) = desconocido.
pub fn tamano_env(cols: Option<&str>, lines: Option<&str>) -> (u16, u16) {
    let parse = |s: Option<&str>| s.and_then(|v| v.trim().parse::<u16>().ok()).unwrap_or(0);
    (parse(cols), parse(lines))
}

/// Punto de entrada del verbo `menu` cuando la capa está compilada.
pub fn menu_entry(o: &crate::CommonOpts) -> ExitCode {
    // El hook restaurador se instala siempre: si algo vivo fallara, la
    // terminal vuelve a estado utilizable ANTES de imprimir el error (RF-7).
    guard::install_panic_hook();

    let stdin_tty = std::io::stdin().is_terminal();
    let stdout_tty = std::io::stdout().is_terminal();
    let term = std::env::var("TERM").ok();
    let size = crossterm::terminal::size().unwrap_or_else(|_| {
        tamano_env(
            std::env::var("COLUMNS").ok().as_deref(),
            std::env::var("LINES").ok().as_deref(),
        )
    });
    if !terminal_capaz(stdin_tty, stdout_tty, term.as_deref(), size) {
        // aviso de una línea y semántica 0.7.0 (RF-2 / RNF-4)
        println_safe!("{}", crate::textos::t("degrade_notice"));
        return crate::menucore::render_text::run(o);
    }
    let _guard = guard::TermGuard::enter();
    live::run(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacidad_decide_la_maquina_no_el_usuario() {
        // terminal válida: TTY en ambos lados, TERM decente, ≥80×24
        assert!(terminal_capaz(true, true, Some("xterm-256color"), (80, 24)));
        assert!(terminal_capaz(true, true, Some("xterm"), (120, 40)));
        // pipe / nohup / script: sin TTY no hay interfaz viva
        assert!(!terminal_capaz(false, true, Some("xterm"), (120, 40)));
        assert!(!terminal_capaz(true, false, Some("xterm"), (120, 40)));
        // TERM tonto o ausente
        assert!(!terminal_capaz(true, true, Some("dumb"), (120, 40)));
        assert!(!terminal_capaz(true, true, None, (120, 40)));
        // terminal diminuta (umbral exacto del plan: 80×24)
        assert!(!terminal_capaz(true, true, Some("xterm"), (79, 24)));
        assert!(!terminal_capaz(true, true, Some("xterm"), (80, 23)));
        // size() fallido (0,0): degradar, no pintar a ciegas
        assert!(!terminal_capaz(true, true, Some("xterm"), (0, 0)));
    }

    #[test]
    fn vivo_posible_mide_lo_mismo_que_la_puerta_de_arranque() {
        // T35 (RF-12): el gate EN CALIENTE usa exactamente los mínimos de la
        // puerta de arranque — no puede haber dos umbrales en la casa.
        assert!(vivo_posible(MIN_ANCHO, MIN_ALTO));
        assert!(!vivo_posible(MIN_ANCHO - 1, MIN_ALTO));
        assert!(!vivo_posible(MIN_ANCHO, MIN_ALTO - 1));
        assert!(!vivo_posible(40, 10), "la talla del campo A7 debe degradar");
        assert!(vivo_posible(200, 60));
        assert!(!vivo_posible(0, 0), "tamaño desconocido no es vivo");
        // paridad con la decisión de arranque: mismo tamaño, mismo veredicto
        for (w, h) in [(80, 24), (79, 24), (80, 23), (120, 40)] {
            assert_eq!(
                terminal_capaz(true, true, Some("xterm"), (w, h)),
                vivo_posible(w, h)
            );
        }
    }

    #[test]
    fn tamano_env_respalda_cuando_el_ioctl_falla() {
        assert_eq!(tamano_env(Some("100"), Some("40")), (100, 40));
        assert_eq!(tamano_env(Some(" 80 "), Some("24")), (80, 24));
        assert_eq!(tamano_env(Some("abc"), Some("40")), (0, 40), "basura ⇒ desconocido, no 0 útil");
        assert_eq!(tamano_env(None, None), (0, 0));
        // y el respaldo alimenta la misma decisión: 40 columnas degradan
        assert!(!terminal_capaz(true, true, Some("xterm"), tamano_env(Some("40"), Some("10"))));
        assert!(terminal_capaz(true, true, Some("xterm"), tamano_env(Some("90"), Some("30"))));
    }
}
