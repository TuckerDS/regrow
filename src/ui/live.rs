//! Live view (feature `ui`): alternate screen + raw mode, consuming the shared
//! session loop of `menucore::render_text` through the `KeyIO` (crossterm
//! events → Key) and `View` (`layout`'s frames) traits.
//!
//! Honesty rule (RNF-1/RNF-4): whatever is engine output or a long listing
//! (runs, statistics, fs) is printed DROPPING OUT of the alternate screen with
//! raw mode off: there the `\r` status bar, the grammar and the Ctrl+C with
//! checkpoint are exactly those of 0.7.0. The live progress panel with a thread
//! arrives in T12/T13.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use crossterm::cursor::MoveTo;
// T40: el modo ratón se pide desde el guard (solo pulsaciones 1000 + SGR
// 1006); jamás el EnableMouseCapture completo de crossterm (1002/1003/1015).
use crate::ui::guard::{mouse_press_off, mouse_press_on};
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{execute, queue};

use crate::ui::watch::{self, Pump};

/// Cadence of the live wait with the watch (T31, RF-13): the pumping step of
/// the read loop. A key wakes the fd's poll at once; the cadence only bounds how
/// long it waits before saying "quiet, I keep waiting".
const READ_CADENCE: Duration = Duration::from_millis(100);

use crate::menucore::app::{from_mouse, RunReport, FrameLayout, Key, MouseTap};
use crate::menucore::render_text::{key_from_line, prompt_gap, KeyIO, View};
use crate::CommonOpts;

use super::keys::{key_from_event, split_alt_combo};
use super::layout;
use super::runpanel;

/// A "plain" section is in progress (outside the alternate screen): prompts are
/// then read through cooked stdin, as in 0.7.0.
static PLAIN: AtomicBool = AtomicBool::new(false);

/// The view is DEGRADED by size (below the live minimum, RF-12). It tells apart
/// a hot plain from a `with_plain` section: the plain section goes back up when
/// it ends; the degraded one only goes back up when the minimum size returns.
static DEGRADED: AtomicBool = AtomicBool::new(false);

/// The degradation notice (RF-2) is said ONCE per session, not per resize.
static DEGRADE_SHOWN: AtomicBool = AtomicBool::new(false);

/// Is the session degraded by size (the hot path below the live minimum)?
pub fn degraded() -> bool {
    DEGRADED.load(Ordering::SeqCst)
}

/// T35 (RF-12): hot drop below the live minimum. Same ritual as the guard (mouse
/// → alt-screen → raw mode, in that order) so nothing is left behind, with the
/// RF-2 notice; the session keeps the 0.7.0 terminal semantics (canonical line,
/// Ctrl+C with checkpoint intact).
pub(crate) fn bajar_a_plano_hot() {
    let _ = mouse_press_off(&mut io::stdout());
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
    let _ = watch::raw_off();
    let _ = io::stdout().flush();
    PLAIN.store(true, Ordering::SeqCst);
    DEGRADED.store(true, Ordering::SeqCst);
    if !DEGRADE_SHOWN.swap(true, Ordering::SeqCst) {
        let _ = writeln!(io::stdout(), "{}", crate::catalog::t("degrade_notice"));
    }
}

/// T35 (RF-12): recovery once the minimum size returns — climb back to the live
/// screen (mirror of guard::enter). The caller repaints right after.
pub(crate) fn go_live() {
    let _ = watch::raw_on();
    let _ = execute!(io::stdout(), EnterAlternateScreen);
    // espejo del guard::enter: la sesión viva captura el ratón de nuevo
    let _ = mouse_press_on(&mut io::stdout());
    PLAIN.store(false, Ordering::SeqCst);
    DEGRADED.store(false, Ordering::SeqCst);
}

/// PTY-smoke latch (T27): counts emitted strokes. It only exists in debug
/// builds; in release the trigger is not compiled.
#[cfg(debug_assertions)]
static TRAZOS: AtomicUsize = AtomicUsize::new(0);

/// Is the session right now on the plain (non alternate) screen?
pub fn plain() -> bool {
    PLAIN.load(Ordering::SeqCst)
}

/// Entry point of the live menu: the relay before anything, then the shared
/// session loop driven by the live reader and painter.
pub fn run(o: &CommonOpts) -> ExitCode {
    // T31 (RF-13): el relevo antes que nada — crossterm jamás debe ver el fd
    // real; así una terminal caída no puede dejarlo girando sobre él.
    watch::install();
    let mut s = Live::new();
    crate::menucore::render_text::run_with(&mut s.keys, &mut s.screen, o)
}

/// The live renderer: key reader and screen painter, sharing the layout of the
/// last frame.
pub struct Live {
    keys: KeyReader,
    screen: ScreenPainter,
}

impl Live {
    /// Builds the pair; the click≡key parity needs the layout, so both parts
    /// share it.
    pub fn new() -> Self {
        // el painter publica el layout del último frame; el lector de
        // teclas lo consulta para la paridad click≡tecla (RF-3)
        let layout = Rc::new(RefCell::new(FrameLayout { body: Vec::new(), body_top: 1 }));
        Live {
            keys: KeyReader::new(layout.clone()),
            screen: ScreenPainter {
                layout,
                notice: RefCell::new(None),
            },
        }
    }
}

struct KeyReader {
    layout: Rc<RefCell<FrameLayout>>,
    /// Keys split from a cooked ALT combo (Esc+key) that are not consumed yet.
    pending_keys: VecDeque<Key>,
    /// The last key returned came from a click (T43): a click already brings the
    /// full number of its row and does not open the numeric row.
    last_click: bool,
}

impl KeyReader {
    fn new(layout: Rc<RefCell<FrameLayout>>) -> Self {
        KeyReader {
            layout,
            pending_keys: VecDeque::new(),
            last_click: false,
        }
    }

    /// Reads a menu key on the alternate screen. Blocks until a key with a role
    /// arrives (a poll timeout never closes the session: only the terminal's real
    /// close does that).
    fn read_key_live(&mut self, prompt: &str) -> Option<Key> {
        if let Some(k) = self.pending_keys.pop_front() {
            self.last_click = false;
            return Some(k);
        }
        self.draw_prompt(prompt, "")?;
        loop {
            let ev = match watch::next_step(READ_CADENCE) {
                Pump::Event(ev) => ev,
                Pump::Live => continue,
                // T31 (RF-13): terminal caída — igual que EOF en texto; la
                // detección es propia, jamás un read ciego sobre el fd muerto.
                Pump::Dead => return None,
            };
            if matches!(ev, crossterm::event::Event::Resize { .. }) {
                // T35 (RF-12): el resize no es una tecla del operador: viaja
                // al renderer como Key::Resize y él repinta al nuevo tamaño.
                self.last_click = false;
                return Some(Key::Resize);
            }
            if let crossterm::event::Event::Mouse(m) = ev {
                // paridad click≡tecla (RF-3): solo el botón izquierdo sobre
                // una fila de opción; lo demás se ignora sin romper la sesión
                if m.kind == crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) {
                    if let Some(k) = from_mouse(&MouseTap { col: m.column, row: m.row }, &self.layout.borrow()) {
                        self.last_click = true;
                        return Some(k);
                    }
                }
                continue;
            }
            if let Some(k) = key_from_event(&ev) {
                self.last_click = false;
                return Some(k);
            }
            if let crossterm::event::Event::Key(k) = &ev {
                if k.kind == crossterm::event::KeyEventKind::Press {
                    if let Some((esc, tecla)) = split_alt_combo(k) {
                        // «Esc + tecla» cocidos en un evento: la Esc manda
                        // primero (es lo que el operador pulsó), la tecla
                        // queda en cola para la siguiente lectura.
                        self.pending_keys.push_back(tecla);
                        self.last_click = false;
                        return Some(esc);
                    }
                }
            }
        }
    }

    /// Editable line on the alternate screen: Enter closes, Esc cancels (it
    /// returns the "esc" signal, which every gate reads as a refusal), Ctrl+C
    /// cancels the same way.
    fn ask_line_live(&mut self, prompt: &str, inicial: &str) -> Option<String> {
        // `inicial` llega a la fila ya escrita (T43: el dígito que el
        // operador tecleó antes de pasar a la fila numérica).
        let mut buf = inicial.to_string();
        loop {
            self.draw_prompt(prompt, &buf)?;
            let ev = match watch::next_step(READ_CADENCE) {
                Pump::Event(ev) => ev,
                Pump::Live => continue,
                Pump::Dead => return None, // terminal caída: como EOF (RF-13)
            };
            if matches!(ev, crossterm::event::Event::Resize { .. }) {
                // T35 (RF-12): la fila del prompt se redibuja al nuevo tamaño;
                // lo que el operador llevaba escrito no se pierde.
                self.draw_prompt(prompt, &buf)?;
                continue;
            }
            if let crossterm::event::Event::Key(k) = ev {
                use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                match k.code {
                    KeyCode::Enter => return Some(buf),
                    KeyCode::Esc => return Some("esc".into()),
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Some("esc".into())
                    }
                    KeyCode::Backspace => {
                        buf.pop();
                    }
                    KeyCode::Char(c)
                        if !k.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() =>
                    {
                        buf.push(c);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Draws the prompt on the row reserved under the frame.
    fn draw_prompt(&mut self, prompt: &str, buf: &str) -> Option<()> {
        let (_, h) = watch::size().ok()?;
        let mut out = io::stdout();
        queue!(out, MoveTo(0, h.saturating_sub(1)), Clear(ClearType::UntilNewLine)).ok()?;
        queue!(out, crossterm::style::Print(format!("{}{}", prompt_gap(prompt), buf))).ok()?;
        out.flush().ok()?;
        Some(())
    }

    /// Plain section: cooked line reading, same as the text renderer (statistics
    /// and the questions inside `with_plain` use it). It travels through the same
    /// crossterm events as the live screen (field A2 2026-12-03): with the
    /// terminal cooked, the line arrives whole at Enter and the tty does the echo;
    /// a different reader (BufReader over the fd) competed with crossterm for the
    /// bytes and cooked a free Enter — the sector question hung waiting for a key
    /// that had already been swallowed.
    fn read_line_plain(&mut self, prompt: &str) -> Option<String> {
        let _ = write!(io::stdout(), "{}", prompt_gap(prompt));
        let _ = io::stdout().flush();
        let mut buf = String::new();
        loop {
            use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
            let ev = match watch::next_step(Duration::from_millis(250)) {
                Pump::Event(ev) => ev,
                Pump::Live => continue,
                Pump::Dead => return None, // terminal caída: como EOF (RF-13)
            };
            if let Event::Key(k) = ev {
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                match k.code {
                    KeyCode::Enter => return Some(buf),
                    // Cancelar con la misma señal que la pantalla viva: todas
                    // las puertas entienden «esc» como declinación.
                    KeyCode::Esc => return Some("esc".into()),
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Some("esc".into())
                    }
                    KeyCode::Backspace => {
                        buf.pop();
                    }
                    KeyCode::Char(c)
                        if !k.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() =>
                    {
                        buf.push(c);
                    }
                    _ => {}
                }
            }
        }
    }
}

impl KeyIO for KeyReader {
    fn read_key(&mut self, prompt: &str) -> Option<Key> {
        if plain() {
            return self.read_line_plain(prompt).map(|l| key_from_line(&l));
        }
        self.read_key_live(prompt)
    }

    fn ask_line(&mut self, prompt: &str) -> Option<String> {
        if plain() {
            return self.read_line_plain(prompt);
        }
        self.ask_line_live(prompt, "")
    }

    fn read_number_from(&mut self, prompt: &str, primero: usize) -> Option<usize> {
        if plain() {
            // La lectura plana ya devolvía la línea entera: el número viene
            // completo y no hay fila que continuar.
            return Some(primero);
        }
        match self.ask_line_live(prompt, &primero.to_string()) {
            None => None,
            Some(l) => {
                let l = l.trim();
                if l.eq_ignore_ascii_case("esc") {
                    return None; // Esc abandona el número (vuelve sin Enter)
                }
                // cualquier otra cosa es un número que la lista no tiene:
                // 0 hace que la máquina avise en lugar de marcar a ciegas
                Some(l.parse::<usize>().unwrap_or(0))
            }
        }
    }

    fn after_click(&self) -> bool {
        self.last_click
    }
}

struct ScreenPainter {
    layout: Rc<RefCell<FrameLayout>>,
    /// pending note (T41): the stumble is said INSIDE the next frame — this very
    /// function repaints with `Clear(All)` and would erase any loose print (the
    /// silence field C turned into a defect)
    notice: RefCell<Option<String>>,
}

impl View for ScreenPainter {
    fn is_live(&self) -> bool {
        true
    }

    fn rows_for(&self, otras: &[&str]) -> Option<usize> {
        if plain() {
            return None; // sin frame: el contenido sale en pantalla normal
        }
        let (w, h) = watch::size().ok()?;
        if !super::live_possible(w, h) {
            return None;
        }
        let ancho = (w as usize)
            .min(super::layout::MAX_WIDTH)
            .saturating_sub(3);
        let mut filas = super::layout::body_rows(h);
        for l in otras {
            filas = filas.saturating_sub(super::layout::wrapped_rows(l, ancho));
        }
        Some(filas)
    }
    /// T41: on the live interface the note is held back and travels inside the
    /// body of the next frame; the text renderer prints it as is (default).
    fn nota(&mut self, text: &str) {
        *self.notice.borrow_mut() = Some(text.to_string());
    }
    fn show_screen(&mut self, title: &str, lines: &[String]) {
        // Smoke PTY de terminal viva (T27): SOLO en builds de debug, con el
        // env explícito, el primer trazo fuerza un panic. Sirve para probar
        // contra un pseudo-terminal real que el hook de `guard` restaura la
        // terminal ANTES de imprimir el fallo (RF-7). En release no existe.
        #[cfg(debug_assertions)]
        if std::env::var_os("REGROW_PTY_PANIC").is_some()
            && TRAZOS.fetch_add(1, Ordering::SeqCst) == 0
        {
            panic!("REGROW-PANIC-SMOKE");
        }
        let (w, h) = watch::size().unwrap_or((80, 24));
        // T41: la nota pendiente se cuece dentro del cuerpo (del frame vivo o
        // de las líneas planas degradadas), jamás suelta: bajo esta misma
        // función Clear(All) borraría una impresión directa.
        let mut lines_v: Vec<String> = lines.to_vec();
        if let Some(a) = self.notice.borrow_mut().take() {
            lines_v.push(a);
        }
        // T35 (RF-12): la puerta viva medida EN CALIENTE en cada trazo. Bajo
        // el mínimo: bajada limpia y líneas planas sin frame (semántica 0.7.0,
        // avisada por RF-2); si el tamaño vuelve, se recupera el panel vivo.
        if !super::live_possible(w, h) {
            if !plain() {
                bajar_a_plano_hot();
            }
            *self.layout.borrow_mut() = FrameLayout { body: lines_v.clone(), body_top: 0 };
            for l in &lines_v {
                let _ = writeln!(io::stdout(), "{l}");
            }
            return;
        }
        if degraded() {
            // el tamaño volvió: la próxima fila pinta ya el frame vivo
            self.subir();
        }
        let f = layout::frame(title, &lines_v, w, h);
        // publicar el cuerpo real SIN bordes para la paridad del ratón
        let body: Vec<String> = if f.len() >= 2 {
            f[1..f.len() - 1]
                .iter()
                .map(|r| {
                    r.trim_start_matches('║')
                        .trim_end_matches('║')
                        .to_string()
                })
                .collect()
        } else {
            Vec::new()
        };
        *self.layout.borrow_mut() = FrameLayout { body, body_top: 1 };
        let mut out = io::stdout();
        let _ = queue!(out, MoveTo(0, 0), Clear(ClearType::All));
        for row in &f {
            let _ = queue!(out, crossterm::style::Print(row), crossterm::style::Print("\r\n"));
        }
        // la fila del prompt queda limpia bajo el frame
        let _ = queue!(out, MoveTo(0, h.saturating_sub(1)), Clear(ClearType::UntilNewLine));
        let _ = out.flush();
    }

    /// Plain section: drops out of the alternate screen WITH raw mode off, so the
    /// `\r` bar, the grammar and the Ctrl+C (checkpoint) behave exactly like in
    /// 0.7.0; then it climbs back. Mouse tracking is released on the way down
    /// (field A1): if not, the terminal injects SGR reports into the prompt's
    /// canonical line — visible contamination and input contamination.
    fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
        // orden del guard (RF-7): soltar ratón → salir de alt-screen → salir de raw
        let _ = mouse_press_off(&mut io::stdout());
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = watch::raw_off();
        PLAIN.store(true, Ordering::SeqCst);
        f(self);
        let _ = io::stdout().flush();
        if degraded() {
            // hay una degradación caliente en curso (RF-12): la sección plana
            // NO sube la sesión — eso solo lo hace el tamaño al volver.
            PLAIN.store(true, Ordering::SeqCst);
        } else {
            PLAIN.store(false, Ordering::SeqCst);
            self.subir();
        }
    }

    fn run_pass(
        &mut self,
        job: Box<dyn FnOnce() -> ExitCode + Send>,
        objetivo: &str,
        rango: (u32, u32),
    ) -> RunReport {
        // El panel vive EN la pantalla alternativa; al terminar se baja y el
        // texto de la pasada (cabecera, avisos y resumen) se imprime tal cual,
        // con el terminal ya restaurado.
        if !degraded() {
            // T35 (RF-12): con degradación caliente la pasada corre en plano
            // (el panel lo decide en su lazo); subir aquí sería pisarla.
            self.subir();
        }
        let vista = runpanel::run_pass(job, objetivo, rango);
        // bajar para las notas: mismo ritual que with_plain (ratón primero)
        let _ = mouse_press_off(&mut io::stdout());
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = watch::raw_off();
        // T31 (RF-13): escritura TOLERANTE a la escritura fallida — con la
        // terminal caída el fd 1 murió con ella y un `println!` normal
        // entraría en pánico (exit 101); aquí la nota simplemente no llega,
        // que es lo honesto: el registro completo ya vive en el log.
        for l in &vista.notes {
            let _ = writeln!(io::stdout(), "{l}");
        }
        let _ = io::stdout().flush();
        // Si quien llama está dentro de una sección plana, ESA sección es la que
        // sube la sesión al cerrar: subir aquí dejaría a ciegas las notas que el
        // llamador imprime después de la pasada.
        if !PLAIN.load(Ordering::SeqCst) {
            self.subir();
        }
        vista
    }

    /// Run closure on the alternate screen: the panel with the summary and one
    /// key. The machine interprets the key (Enter/Esc close, q exits). The title
    /// comes from the renderer's catalog (field A4: the live view does not cook
    /// language).
    fn show_closure(&mut self, title: &str, lines: &[String]) -> Option<Key> {
        if PLAIN.load(Ordering::SeqCst) && !degraded() {
            // sección plana: el flujo de siempre, sin panel
            return None;
        }
        self.show_screen(title, lines);
        loop {
            match watch::next_step(READ_CADENCE) {
                Pump::Event(ev) => {
                    if matches!(ev, crossterm::event::Event::Resize { .. }) {
                        // T35 (RF-12): el cierre queda bloqueado esperando la
                        // tecla; un resize lo repinta (bajada o recuperación
                        // incluidas — las decide show_screen).
                        self.show_screen(title, lines);
                        continue;
                    }
                    if let Some(k) = key_from_event(&ev) {
                        return Some(k);
                    }
                }
                Pump::Live => continue,
                // T31 (RF-13): terminal caída — como EOF en texto
                Pump::Dead => return None,
            }
        }
    }
}

impl ScreenPainter {
    /// Climb to the alternate screen with raw mode on (the live session).
    fn subir(&mut self) {
        super::live::go_live();
    }
}
