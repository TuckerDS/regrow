//! Terminal guarantee (RF-7): if the live layer were to fail abruptly, the
//! user's terminal ALWAYS returns to a usable state BEFORE the error prints.
//! RAII guard + chained panic hook.
//!
//! Honesty note without a TTY (tests/CI): the crossterm calls fail and are
//! ignored; the flags machine and the hook chain remain verifiable, which is
//! what this task's tests prove.

// El guard entra en uso real cuando exista el renderer vivo (bloques B/C);
// hasta entonces el hook restaurador ya está instalado y probado.
#![allow(dead_code)]

use std::panic;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Global flag: a terminal is in live mode and must be restored.
pub static GUARD_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Counter of restorations performed (observable in tests).
pub static RESTORATIONS: AtomicUsize = AtomicUsize::new(0);

/// Panic-hook signature: a chain link that must restore before calling what it replaced.
pub type Hook = Box<dyn Fn(&panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

/// Restores the terminal best-effort and clears the flag. Only if it was active.
/// The order matters: release the mouse → leave the alternate screen → leave raw.
pub fn restore_if_active() -> bool {
    if GUARD_ACTIVE.swap(false, Ordering::SeqCst) {
        use crate::ui::guard::crossterm_io::{disable_raw_mode, EnterOrLeave};
        let _ = mouse_press_off(&mut std::io::stdout());
        let _ = EnterOrLeave::leave();
        // el cursor también vuelve: algunos terminales no lo re-visualizan
        // solos al salir de la pantalla alternativa
        let _ = crossterm_io::ShowCursor::on();
        let _ = disable_raw_mode();
        RESTORATIONS.fetch_add(1, Ordering::SeqCst);
        true
    } else {
        false
    }
}

/// RAII guard: it enters live mode and restores the terminal when dropped.
pub struct TermGuard {
    active: bool,
}

impl TermGuard {
    /// Enters live mode. Best-effort: if the terminal does not support it (or is
    /// not a terminal), it stays inactive and everything else degrades honestly.
    /// The mouse is convenience: its failure does NOT invalidate the guard.
    pub fn enter() -> Self {
        use crate::ui::guard::crossterm_io::{enable_raw_mode, disable_raw_mode, EnterOrLeave};
        // El raw mode es la puerta: sin él no hay modo vivo que guardar. Y no
        // se escribe pantalla alternativa sobre una salida que no es terminal
        // (en CI era ruido; en campo, basura en un pipe).
        if enable_raw_mode().is_err() {
            return TermGuard { active: false };
        }
        let alt_ok = EnterOrLeave::enter().is_ok();
        if !alt_ok {
            let _ = disable_raw_mode();
            return TermGuard { active: false };
        }
        let _ = mouse_press_on(&mut std::io::stdout()); // conveniencia, puede fallar
        GUARD_ACTIVE.store(true, Ordering::SeqCst);
        TermGuard { active: true }
    }
    /// Is a live terminal currently under this guard?
    pub fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        if self.active {
            restore_if_active();
        }
    }
}

/// Mouse mode of the live layer (T40): ask for PRESSES/RELEASES ONLY (DECSET
/// 1000) with SGR reporting (1006). Never 1002 (drag) nor 1003 (any-motion):
/// with motion tracking the terminal floods the input queue with sequences
/// crossterm cannot parse, and they end up landing in the live prompts as keys
/// (field C 2026-12-04: "moving it generates codes", the literal
/// `^[[M35;47;22M` inside a `Statistics [1-6]:`).
pub fn mouse_press_on<W: std::io::Write>(w: &mut W) -> std::io::Result<()> {
    // Solo pulsaciones/solturas (1000) con reporte SGR (1006). crossterm
    // además pediría 1002/1003/1015 — vetados por T40.
    w.write_all(b"\x1b[?1000h\x1b[?1006h")
}

/// Turns the press-only mouse mode off (the mirror of [`mouse_press_on`]).
pub fn mouse_press_off<W: std::io::Write>(w: &mut W) -> std::io::Result<()> {
    w.write_all(b"\x1b[?1000l\x1b[?1006l")
}

/// Builds the chained hook: restore first, print after (RF-7).
pub fn build_hook(prev: Hook) -> Hook {
    Box::new(move |info| {
        restore_if_active();
        prev(info);
    })
}

/// Installs the chained panic hook once: restore first, print after (RF-7).
pub fn install_panic_hook() {
    let prev = panic::take_hook();
    panic::set_hook(build_hook(prev));
}

/// Minimal facade over crossterm to keep the rest of the module testable.
mod crossterm_io {
    pub fn enable_raw_mode() -> std::io::Result<()> {
        // T31 (RF-13): con el relevo montado, el raw mode tiene que actuar
        // sobre el terminal real, no sobre el conducto de fd 0.
        super::super::watch::raw_on()
    }
    pub fn disable_raw_mode() -> std::io::Result<()> {
        super::super::watch::raw_off()
    }
    pub struct EnterOrLeave;
    impl EnterOrLeave {
        pub fn enter() -> std::io::Result<()> {
            use crossterm::{execute, terminal::EnterAlternateScreen};
            execute!(std::io::stdout(), EnterAlternateScreen)
        }
        pub fn leave() -> std::io::Result<()> {
            use crossterm::{execute, terminal::LeaveAlternateScreen};
            execute!(std::io::stdout(), LeaveAlternateScreen)
        }
    }
    pub struct ShowCursor;
    impl ShowCursor {
        pub fn on() -> std::io::Result<()> {
            use crossterm::{cursor::Show, execute};
            execute!(std::io::stdout(), Show)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::AssertUnwindSafe;
    use std::sync::Mutex;

    static IMPRESIONES: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    /// The flags are global: one single sequential test, no contamination
    /// between parallel tests. Steps in dependent order.
    #[test]
    fn guard_maquina_de_banderas_y_hook() {
        // 1) sin TTY (como en CI): enter degrada a inactivo, drop es seguro.
        let g = TermGuard::enter();
        assert!(!g.is_active(), "sin TTY el guard no debe declararse activo");
        drop(g);
        assert!(!GUARD_ACTIVE.load(Ordering::SeqCst));

        // 2) restaurar en inactivo: no actúa ni cuenta.
        GUARD_ACTIVE.store(false, Ordering::SeqCst);
        let before = RESTORATIONS.load(Ordering::SeqCst);
        assert!(!restore_if_active(), "inactivo: no restaura ni cuenta");
        assert_eq!(RESTORATIONS.load(Ordering::SeqCst), before);

        // 3) restaurar activo: actúa, cuenta y apaga la bandera (idempotente).
        GUARD_ACTIVE.store(true, Ordering::SeqCst);
        assert!(restore_if_active(), "activa: restaura");
        assert_eq!(RESTORATIONS.load(Ordering::SeqCst), before + 1);
        assert!(!GUARD_ACTIVE.load(Ordering::SeqCst), "la bandera queda apagada");
        assert!(!restore_if_active());
        assert_eq!(RESTORATIONS.load(Ordering::SeqCst), before + 1);

        // 4) hook encadenado: restaura ANTES de imprimir, y solo si había guard.
        let old = panic::take_hook();
        let prev: Hook = Box::new(|_| {
            IMPRESIONES.lock().unwrap().push("impresión del error");
        });
        panic::set_hook(build_hook(prev));

        GUARD_ACTIVE.store(true, Ordering::SeqCst);
        let before2 = RESTORATIONS.load(Ordering::SeqCst);
        let r = panic::catch_unwind(AssertUnwindSafe(|| panic!("panic de prueba")));
        assert!(r.is_err());
        assert_eq!(
            RESTORATIONS.load(Ordering::SeqCst),
            before2 + 1,
            "el hook debió restaurar la terminal antes de imprimir"
        );
        assert!(!GUARD_ACTIVE.load(Ordering::SeqCst));
        assert!(
            IMPRESIONES.lock().unwrap().iter().any(|s| *s == "impresión del error"),
            "el error debió imprimirse (después de restaurar)"
        );

        // 5) hook con guard inactivo: imprime sin contar restauraciones.
        GUARD_ACTIVE.store(false, Ordering::SeqCst);
        let before3 = RESTORATIONS.load(Ordering::SeqCst);
        let _ = panic::catch_unwind(AssertUnwindSafe(|| panic!("panic de prueba 2")));
        assert_eq!(RESTORATIONS.load(Ordering::SeqCst), before3);
        panic::set_hook(old);
    }

    /// T40 red→green: the mouse mode we ask for can never include drag
    /// tracking (1002) or motion tracking (1003). Red proven: crossterm 0.29's
    /// `EnableMouseCapture` emits `?1002h`/`?1003h`.
    #[test]
    fn el_raton_vivo_pide_solo_pulsaciones() {
        let mut buf: Vec<u8> = Vec::new();
        mouse_press_on(&mut buf).expect("encender el modo ratón");
        let encendido = String::from_utf8_lossy(&buf).to_string();
        assert!(encendido.contains("?1000h"), "debe pedir pulsaciones: {encendido}");
        assert!(encendido.contains("?1006h"), "debe pedir reporte SGR: {encendido}");
        assert!(!encendido.contains("1002"), "prohibido el arrastre: {encendido}");
        assert!(!encendido.contains("1003"), "prohibido el movimiento: {encendido}");

        let mut off: Vec<u8> = Vec::new();
        mouse_press_off(&mut off).expect("apagar el modo ratón");
        let apagado = String::from_utf8_lossy(&off).to_string();
        assert!(apagado.contains("?1000l"), "debe soltar pulsaciones: {apagado}");
        assert!(!apagado.contains("1002"), "prohibido el arrastre: {apagado}");
        assert!(!apagado.contains("1003"), "prohibido el movimiento: {apagado}");
    }
}
