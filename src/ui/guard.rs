//! Garantía de terminal (RF-7): si la capa viva fallara de forma abrupta,
//! la terminal del usuario SIEMPRE vuelve a estado utilizable ANTES de
//! imprimir el error. Guard RAII + hook de panic encadenado.
//!
//! Nota de honestidad sin TTY (tests/CI): los calls a crossterm fallan y se
//! ignoran; la máquina de banderas y la cadena del hook siguen siendo
//! verificables, que es lo que prueban los tests de esta tarea.

// El guard entra en uso real cuando exista el renderer vivo (bloques B/C);
// hasta entonces el hook restaurador ya está instalado y probado.
#![allow(dead_code)]

use std::panic;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Bandera global: hay una terminal en modo vivo que debe restaurarse.
pub static GUARD_ACTIVO: AtomicBool = AtomicBool::new(false);
/// Contador de restauraciones ejecutadas (observable en tests).
pub static RESTAURACIONES: AtomicUsize = AtomicUsize::new(0);

pub type Hook = Box<dyn Fn(&panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

/// Restaura la terminal best-effort y apaga la bandera. Solo si estaba activa.
/// El orden importa: soltar ratón → salir de pantalla alternativa → salir de raw.
pub fn restaurar_si_activo() -> bool {
    if GUARD_ACTIVO.swap(false, Ordering::SeqCst) {
        use crate::ui::guard::crossterm_io::{disable_raw_mode, EnterOrLeave};
        let _ = mouse_press_off(&mut std::io::stdout());
        let _ = EnterOrLeave::leave();
        // el cursor también vuelve: algunos terminales no lo re-visualizan
        // solos al salir de la pantalla alternativa
        let _ = crossterm_io::ShowCursor::on();
        let _ = disable_raw_mode();
        RESTAURACIONES.fetch_add(1, Ordering::SeqCst);
        true
    } else {
        false
    }
}

pub struct TermGuard {
    activo: bool,
}

impl TermGuard {
    /// Entra al modo vivo. Best-effort: si la terminal no lo soporta (o no es
    /// terminal), queda inactivo y todo lo demás degrada con honestidad.
    /// El ratón es conveniencia: su fallo NO invalida el guard.
    pub fn enter() -> Self {
        use crate::ui::guard::crossterm_io::{enable_raw_mode, disable_raw_mode, EnterOrLeave};
        // El raw mode es la puerta: sin él no hay modo vivo que guardar. Y no
        // se escribe pantalla alternativa sobre una salida que no es terminal
        // (en CI era ruido; en campo, basura en un pipe).
        if enable_raw_mode().is_err() {
            return TermGuard { activo: false };
        }
        let alt_ok = EnterOrLeave::enter().is_ok();
        if !alt_ok {
            let _ = disable_raw_mode();
            return TermGuard { activo: false };
        }
        let _ = mouse_press_on(&mut std::io::stdout()); // conveniencia, puede fallar
        GUARD_ACTIVO.store(true, Ordering::SeqCst);
        TermGuard { activo: true }
    }
    pub fn esta_activo(&self) -> bool {
        self.activo
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        if self.activo {
            restaurar_si_activo();
        }
    }
}

/// Modo de ratón de la capa viva (T40): pedir SOLO pulsaciones/solturas
/// (DECSET 1000) con reporte SGR (1006). Jamás 1002 (arrastre) ni 1003
/// (any-motion): con tracking de movimiento la terminal inunda la cola de
/// entrada con secuencias que crossterm no llega a parsear y acaban
/// cayendo en los prompts vivos como teclas (campo C 2026-12-04: «moverlo
/// genera códigos», el `^[[M35;47;22M` literal en un `Statistics [1-6]:`).
pub fn mouse_press_on<W: std::io::Write>(w: &mut W) -> std::io::Result<()> {
    // Solo pulsaciones/solturas (1000) con reporte SGR (1006). crossterm
    // además pediría 1002/1003/1015 — vetados por T40.
    w.write_all(b"\x1b[?1000h\x1b[?1006h")
}

pub fn mouse_press_off<W: std::io::Write>(w: &mut W) -> std::io::Result<()> {
    w.write_all(b"\x1b[?1000l\x1b[?1006l")
}

/// Construye el hook encadenado: restaurar primero, imprimir después (RF-7).
pub fn build_hook(prev: Hook) -> Hook {
    Box::new(move |info| {
        restaurar_si_activo();
        prev(info);
    })
}

pub fn install_panic_hook() {
    let prev = panic::take_hook();
    panic::set_hook(build_hook(prev));
}

/// Facade mínima sobre crossterm para mantener el resto del módulo testeable.
mod crossterm_io {
    pub fn enable_raw_mode() -> std::io::Result<()> {
        // T31 (RF-13): con el relevo montado, el raw mode tiene que actuar
        // sobre el terminal real, no sobre el conducto de fd 0.
        super::super::vigia::raw_on()
    }
    pub fn disable_raw_mode() -> std::io::Result<()> {
        super::super::vigia::raw_off()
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

    /// Los flags son globales: un único test secuencial, sin contaminación
    /// entre pruebas paralelas. Pasos en orden dependiente.
    #[test]
    fn guard_maquina_de_banderas_y_hook() {
        // 1) sin TTY (como en CI): enter degrada a inactivo, drop es seguro.
        let g = TermGuard::enter();
        assert!(!g.esta_activo(), "sin TTY el guard no debe declararse activo");
        drop(g);
        assert!(!GUARD_ACTIVO.load(Ordering::SeqCst));

        // 2) restaurar en inactivo: no actúa ni cuenta.
        GUARD_ACTIVO.store(false, Ordering::SeqCst);
        let before = RESTAURACIONES.load(Ordering::SeqCst);
        assert!(!restaurar_si_activo(), "inactivo: no restaura ni cuenta");
        assert_eq!(RESTAURACIONES.load(Ordering::SeqCst), before);

        // 3) restaurar activo: actúa, cuenta y apaga la bandera (idempotente).
        GUARD_ACTIVO.store(true, Ordering::SeqCst);
        assert!(restaurar_si_activo(), "activa: restaura");
        assert_eq!(RESTAURACIONES.load(Ordering::SeqCst), before + 1);
        assert!(!GUARD_ACTIVO.load(Ordering::SeqCst), "la bandera queda apagada");
        assert!(!restaurar_si_activo());
        assert_eq!(RESTAURACIONES.load(Ordering::SeqCst), before + 1);

        // 4) hook encadenado: restaura ANTES de imprimir, y solo si había guard.
        let old = panic::take_hook();
        let prev: Hook = Box::new(|_| {
            IMPRESIONES.lock().unwrap().push("impresión del error");
        });
        panic::set_hook(build_hook(prev));

        GUARD_ACTIVO.store(true, Ordering::SeqCst);
        let before2 = RESTAURACIONES.load(Ordering::SeqCst);
        let r = panic::catch_unwind(AssertUnwindSafe(|| panic!("panic de prueba")));
        assert!(r.is_err());
        assert_eq!(
            RESTAURACIONES.load(Ordering::SeqCst),
            before2 + 1,
            "el hook debió restaurar la terminal antes de imprimir"
        );
        assert!(!GUARD_ACTIVO.load(Ordering::SeqCst));
        assert!(
            IMPRESIONES.lock().unwrap().iter().any(|s| *s == "impresión del error"),
            "el error debió imprimirse (después de restaurar)"
        );

        // 5) hook con guard inactivo: imprime sin contar restauraciones.
        GUARD_ACTIVO.store(false, Ordering::SeqCst);
        let before3 = RESTAURACIONES.load(Ordering::SeqCst);
        let _ = panic::catch_unwind(AssertUnwindSafe(|| panic!("panic de prueba 2")));
        assert_eq!(RESTAURACIONES.load(Ordering::SeqCst), before3);
        panic::set_hook(old);
    }

    /// T40 rojo→verde: el modo de ratón que pedimos jamás puede incluir
    /// tracking de arrastre (1002) ni de movimiento (1003). Rojo demostrado:
    /// el `EnableMouseCapture` de crossterm 0.29 emite `?1002h`/`?1003h`.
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
