//! Normalized key from crossterm events (spec 006, RF-1/RF-3).
//! Every keyboard event translates into the SAME `Key` the text renderer
//! produces; the mouse arrives in T8 (`from_mouse`). No flow requires a mouse:
//! this is the keyboard→machine bridge.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::menucore::app::Key;

/// Terminal event → machine key. None = ignore (mouse until T8, keys with no
/// role in the menu, repeats and releases).
pub fn key_from_event(ev: &Event) -> Option<Key> {
    if let Event::Key(k) = ev {
        if k.kind == KeyEventKind::Press {
            return key_from_key_event(k);
        }
    }
    None
}

/// Physical key → machine key (Ctrl+C equals `q`: leave with the checkpoint the
/// app's contract guarantees).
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
        KeyCode::Char(c) if c.is_ascii_digit() => Some(Key::Num((c as u8 - b'0') as usize)),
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

/// Combo cooked by the terminal: if "Esc + key" arrived together while the
/// interface was repainting, crossterm cooks them into ONE ALT event (ESC+1 →
/// Alt+1). In regrow no Alt chord has a menu role, so the only possible meaning
/// is what the operator actually pressed: first Esc, then the key. The machine
/// separates them into two keys (field A2 / smoke `el_visor`: without separating,
/// the navigation Esc was swallowed whole and the menu stayed stuck repainting
/// the same group). None = a combo with no role (e.g. Alt+↑).
pub fn split_alt_combo(k: &KeyEvent) -> Option<(Key, Key)> {
    if !k.modifiers.contains(KeyModifiers::ALT) || k.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    let mut mods = k.modifiers;
    mods.remove(KeyModifiers::ALT);
    let tecla = key_from_key_event(&KeyEvent::new(k.code, mods))?;
    Some((Key::Esc, tecla))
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
    fn el_combo_alt_cocido_se_separa_en_esc_y_tecla() {
        // «Esc + 1» llegados juntos (redibujo en medio): crossterm los entrega
        // como un único Alt+1; la máquina los separa en las dos teclas reales.
        let alt1 = KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(split_alt_combo(&alt1), Some((Key::Esc, Key::Num(1))));
        let alt_shift_e = KeyEvent::new(KeyCode::Char('E'), KeyModifiers::ALT | KeyModifiers::SHIFT);
        assert_eq!(split_alt_combo(&alt_shift_e), Some((Key::Esc, Key::Char('e'))));
        // sin papel: combo sobre tecla sin menú, y Ctrl+Alt (Acorde real)
        let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
        assert_eq!(split_alt_combo(&alt_up), None);
        let ctrl_alt_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT | KeyModifiers::CONTROL);
        assert_eq!(split_alt_combo(&ctrl_alt_c), None);
        // un evento normal NO es un combo: nada que separar
        let suelto = KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE);
        assert_eq!(split_alt_combo(&suelto), None);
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
