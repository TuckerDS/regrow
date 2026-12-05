//! Live interface layer (the `ui` feature): the ONLY layer of the binary that
//! may depend on crossterm. The engine and everything else stay pure std.
//!
//! Only a bridge lives here: capability detection (the machine decides, not the
//! user), normalized keys, frames, and the live view that consumes the SAME
//! state machine and the SAME session loop as `menucore`.

#![warn(missing_docs)]
use std::io::IsTerminal;
use std::process::ExitCode;

pub mod guard;
pub mod keys;
pub mod layout;
pub mod live;
pub mod runpanel;
pub mod watch;

/// Minimum dimensions for the live interface (RNF-4).
pub const MIN_WIDTH: u16 = 80;
/// Minimum live-interface height (RNF-4).
pub const MIN_HEIGHT: u16 = 24;

/// PURE capability decision (testable without a terminal): a TTY in both
/// directions, a TERM that is not dumb, and enough size.
/// Any failure degrades to the text menu with a notice, without corrupting
/// output.
pub fn terminal_capable(stdin_tty: bool, stdout_tty: bool, term: Option<&str>, size: (u16, u16)) -> bool {
    if !stdin_tty || !stdout_tty {
        return false; // pipe, nohup, script, ssh sin -t
    }
    match term {
        None => return false,   // TERM ausente: terminal sin carácter
        Some(t) if t == "dumb" || t.is_empty() => return false,
        Some(_) => {}
    }
    live_possible(size.0, size.1)
}

/// T35 (RF-12): the same boot minimums measured HOT. The live renderer uses it
/// on every stroke to decide: repaint, degrade to plain without leftovers, or
/// recover the panel. One single threshold in the whole house.
pub fn live_possible(w: u16, h: u16) -> bool {
    w >= MIN_WIDTH && h >= MIN_HEIGHT
}

/// Size from `COLUMNS`/`LINES` when the size ioctl fails (some environments
/// and wrappers only publish the environment). (0,0) = unknown.
pub fn size_from_env(cols: Option<&str>, lines: Option<&str>) -> (u16, u16) {
    let parse = |s: Option<&str>| s.and_then(|v| v.trim().parse::<u16>().ok()).unwrap_or(0);
    (parse(cols), parse(lines))
}

/// Entry point of the `menu` verb when the layer is compiled in.
pub fn menu_entry(o: &crate::CommonOpts) -> ExitCode {
    // El hook restaurador se instala siempre: si algo vivo fallara, la
    // terminal vuelve a estado utilizable ANTES de imprimir el error (RF-7).
    guard::install_panic_hook();

    let stdin_tty = std::io::stdin().is_terminal();
    let stdout_tty = std::io::stdout().is_terminal();
    let term = std::env::var("TERM").ok();
    let size = crossterm::terminal::size().unwrap_or_else(|_| {
        size_from_env(
            std::env::var("COLUMNS").ok().as_deref(),
            std::env::var("LINES").ok().as_deref(),
        )
    });
    if !terminal_capable(stdin_tty, stdout_tty, term.as_deref(), size) {
        // aviso de una línea y semántica 0.7.0 (RF-2 / RNF-4)
        println_safe!("{}", crate::catalog::t("degrade_notice"));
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
        assert!(terminal_capable(true, true, Some("xterm-256color"), (80, 24)));
        assert!(terminal_capable(true, true, Some("xterm"), (120, 40)));
        // pipe / nohup / script: sin TTY no hay interfaz viva
        assert!(!terminal_capable(false, true, Some("xterm"), (120, 40)));
        assert!(!terminal_capable(true, false, Some("xterm"), (120, 40)));
        // TERM tonto o ausente
        assert!(!terminal_capable(true, true, Some("dumb"), (120, 40)));
        assert!(!terminal_capable(true, true, None, (120, 40)));
        // terminal diminuta (umbral exacto del plan: 80×24)
        assert!(!terminal_capable(true, true, Some("xterm"), (79, 24)));
        assert!(!terminal_capable(true, true, Some("xterm"), (80, 23)));
        // size() fallido (0,0): degradar, no pintar a ciegas
        assert!(!terminal_capable(true, true, Some("xterm"), (0, 0)));
    }

    #[test]
    fn vivo_posible_mide_lo_mismo_que_la_puerta_de_arranque() {
        // T35 (RF-12): el gate EN CALIENTE usa exactamente los mínimos de la
        // puerta de arranque — no puede haber dos umbrales en la casa.
        assert!(live_possible(MIN_WIDTH, MIN_HEIGHT));
        assert!(!live_possible(MIN_WIDTH - 1, MIN_HEIGHT));
        assert!(!live_possible(MIN_WIDTH, MIN_HEIGHT - 1));
        assert!(!live_possible(40, 10), "la talla del campo A7 debe degradar");
        assert!(live_possible(200, 60));
        assert!(!live_possible(0, 0), "tamaño desconocido no es vivo");
        // paridad con la decisión de arranque: mismo tamaño, mismo veredicto
        for (w, h) in [(80, 24), (79, 24), (80, 23), (120, 40)] {
            assert_eq!(
                terminal_capable(true, true, Some("xterm"), (w, h)),
                live_possible(w, h)
            );
        }
    }

    #[test]
    fn tamano_env_respalda_cuando_el_ioctl_falla() {
        assert_eq!(size_from_env(Some("100"), Some("40")), (100, 40));
        assert_eq!(size_from_env(Some(" 80 "), Some("24")), (80, 24));
        assert_eq!(size_from_env(Some("abc"), Some("40")), (0, 40), "basura ⇒ desconocido, no 0 útil");
        assert_eq!(size_from_env(None, None), (0, 0));
        // y el respaldo alimenta la misma decisión: 40 columnas degradan
        assert!(!terminal_capable(true, true, Some("xterm"), size_from_env(Some("40"), Some("10"))));
        assert!(terminal_capable(true, true, Some("xterm"), size_from_env(Some("90"), Some("30"))));
    }
}
