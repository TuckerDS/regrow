//! Tecla normalizada desde eventos de crossterm (spec 006, RF-1/RF-3).
//! Cada evento de teclado se traduce a la MISMA `Key` que produce el
//! renderer de texto; el ratón llega en T8 (`from_mouse`). Ningún flujo
//! requiere ratón: esto es el puente teclado→máquina.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::menucore::app::Key;

/// Evento de terminal → tecla de la máquina. None = ignorar (mouse hasta
/// T8, teclas sin papel en el menú, repeticiones y liberaciones).
pub fn key_from_event(ev: &Event) -> Option<Key> {
    if let Event::Key(k) = ev {
        if k.kind == KeyEventKind::Press {
            return key_from_key_event(k);
        }
    }
    None
}

/// Tecla física → tecla de la máquina (Ctrl+C equivale a `q`: salir con
/// checkpoint garantizado por el contrato de la app).
pub fn key_from_key_event(k: &KeyEvent) -> Option<Key> {
    if k.modifiers.contains(KeyModifiers::CONTROL) {
        // Ctrl+C: la salida honesta por la puerta de siempre (Salir ⇒
        // checkpoint antes de salir). Cualquier otro Ctrl+x se ignora.
        if let KeyCode::Char('c') = k.code {
            return Some(Key::Char('q'));
        }
        return None;
    }
    if !k.modifiers.is_empty() && !k.modifiers.contains(KeyModifiers::SHIFT) {
        return None; // Alt/Meta/Super no tienen papel en el menú
    }
    match k.code {
        KeyCode::Char(c) if c.is_ascii_digit() => Some(Key::Num((c as u8) - b'0')),
        // Un cruce plano/cocido puede colar \n, \r o \t como Char sin
        // modificadores: Enter ya es KeyCode::Enter y el control no es tecla
        // de menú (si no, cada byte rezagado redibujaría la pantalla).
        KeyCode::Char(c) if c.is_control() => None,
        KeyCode::Char(c) => Some(Key::Char(c.to_ascii_lowercase())),
        KeyCode::Enter => Some(Key::Enter),
        KeyCode::Esc => Some(Key::Esc),
        _ => None, // flechas, F-n, backspace… sin efecto en el menú
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, mods))
    }

    #[test]
    fn digitos_numeros_y_letras_minusculas() {
        assert_eq!(key_from_event(&key(KeyCode::Char('4'), KeyModifiers::NONE)), Some(Key::Num(4)));
        assert_eq!(key_from_event(&key(KeyCode::Char('0'), KeyModifiers::NONE)), Some(Key::Num(0)));
        assert_eq!(key_from_event(&key(KeyCode::Char('O'), KeyModifiers::NONE)), Some(Key::Char('o')));
        assert_eq!(key_from_event(&key(KeyCode::Char('q'), KeyModifiers::NONE)), Some(Key::Char('q')));
        assert_eq!(key_from_event(&key(KeyCode::Enter, KeyModifiers::NONE)), Some(Key::Enter));
        assert_eq!(key_from_event(&key(KeyCode::Esc, KeyModifiers::NONE)), Some(Key::Esc));
    }

    #[test]
    fn los_caracteres_de_control_no_son_teclas_de_menu() {
        // Con cruce plano/cocido el lector crudo puede recibir \n o \t como
        // Char sin modificadores: Enter ya es KeyCode::Enter, y un control
        // jamás debe producir una tecla que redibuje la pantalla.
        assert_eq!(key_from_event(&key(KeyCode::Char('\n'), KeyModifiers::NONE)), None);
        assert_eq!(key_from_event(&key(KeyCode::Char('\r'), KeyModifiers::NONE)), None);
        assert_eq!(key_from_event(&key(KeyCode::Char('\t'), KeyModifiers::NONE)), None);
        assert_eq!(key_from_event(&key(KeyCode::Char('\u{1b}'), KeyModifiers::NONE)), None);
    }

    #[test]
    fn ctrl_c_sale_como_q_y_lo_demas_se_ignora() {
        assert_eq!(key_from_event(&key(KeyCode::Char('c'), KeyModifiers::CONTROL)), Some(Key::Char('q')));
        // teclas sin papel en el menú: None (no rompen la sesión)
        assert_eq!(key_from_event(&key(KeyCode::Up, KeyModifiers::NONE)), None);
        assert_eq!(key_from_event(&key(KeyCode::Backspace, KeyModifiers::NONE)), None);
        assert_eq!(key_from_event(&key(KeyCode::Char('f'), KeyModifiers::ALT)), None);
    }

    #[test]
    fn repeticiones_y_mouse_no_generan_tecla() {
        let mut k = KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE);
        k.kind = KeyEventKind::Repeat;
        assert_eq!(key_from_event(&Event::Key(k)), None, "la repetición no duplica la orden");
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let m = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(key_from_event(&m), None, "el ratón llega en su propia tarea (T8)");
    }
}
