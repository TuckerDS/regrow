//! Vista viva (feature `ui`): pantalla alternativa + raw mode, consumiendo
//! el bucle de sesión compartido de `menucore::render_text` a través de los
//! rasgos `KeyIO` (eventos crossterm → Key) y `View` (frames de `layout`).
//!
//! Regla de honestidad (RNF-1/RNF-4): lo que es salida del motor o listado
//! largo (pasadas, estadísticas, fs) se imprime BAJANDO de la pantalla
//! alternativa con raw mode apagado: ahí la barra de estado `\r`, la
//! gramática y el Ctrl+C con checkpoint son exactamente los de 0.7.0. El
//! panel vivo de progreso con hilo llega en T12/T13.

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

use crate::ui::vigia::{self, Bomba};

/// Cadencia de la espera viva con la vigía (T31, RF-13): el paso de bombeo
/// del lazo de lectura. Una tecla despierta el poll del fd al instante; la
/// cadencia solo acota cuánto espera antes de decir «quieto, sigo esperando».
const LECTURA_CADENCIA: Duration = Duration::from_millis(100);

use crate::menucore::app::{from_mouse, PasadaVista, FrameLayout, Key, MouseTap};
use crate::menucore::render_text::{key_from_line, prompt_gap, KeyIO, View};
use crate::CommonOpts;

use super::keys::{key_from_event, split_alt_combo};
use super::layout;
use super::runpanel;

/// Hay una sección «plana» en curso (fuera de la pantalla alternativa):
/// los prompts se leen entonces por stdin cocido, como en 0.7.0.
static PLANO: AtomicBool = AtomicBool::new(false);

/// La vista está DEGRADADA por tamaño (bajo el mínimo vivo, RF-12). Distingue
/// un plano caliente de una sección `with_plain`: la sección plana sube al
/// terminar; la degradada solo sube cuando vuelve el tamaño mínimo.
static DEGRADADO: AtomicBool = AtomicBool::new(false);

/// El aviso de degradación (RF-2) se dice UNA vez por sesión, no por resize.
static AVISO_DEGRADADO: AtomicBool = AtomicBool::new(false);

pub fn degradado() -> bool {
    DEGRADADO.load(Ordering::SeqCst)
}

/// T35 (RF-12): bajada caliente por debajo del mínimo vivo. Mismo ritual que
/// el guard (ratón → alt-screen → raw mode, en ese orden) para que no queden
/// restos, con el aviso de RF-2; la sesión queda con la semántica de terminal
/// de 0.7.0 (línea canonical, Ctrl+C con checkpoint intacto).
pub(crate) fn bajar_a_plano_hot() {
    let _ = mouse_press_off(&mut io::stdout());
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
    let _ = vigia::raw_off();
    let _ = io::stdout().flush();
    PLANO.store(true, Ordering::SeqCst);
    DEGRADADO.store(true, Ordering::SeqCst);
    if !AVISO_DEGRADADO.swap(true, Ordering::SeqCst) {
        let _ = writeln!(io::stdout(), "{}", crate::textos::t("degrade_notice"));
    }
}

/// T35 (RF-12): recuperación al volver el tamaño mínimo — subir a la pantalla
/// viva (espejo del guard::enter). Quien llama repinta acto seguido.
pub(crate) fn subir_a_vivo() {
    let _ = vigia::raw_on();
    let _ = execute!(io::stdout(), EnterAlternateScreen);
    // espejo del guard::enter: la sesión viva captura el ratón de nuevo
    let _ = mouse_press_on(&mut io::stdout());
    PLANO.store(false, Ordering::SeqCst);
    DEGRADADO.store(false, Ordering::SeqCst);
}

/// Latch del smoke PTY (T27): cuenta trazos emitidos. Solo existe en builds
/// de debug; en release el disparador no se compila.
#[cfg(debug_assertions)]
static TRAZOS: AtomicUsize = AtomicUsize::new(0);

pub fn plano() -> bool {
    PLANO.load(Ordering::SeqCst)
}

pub fn run(o: &CommonOpts) -> ExitCode {
    // T31 (RF-13): el relevo antes que nada — crossterm jamás debe ver el fd
    // real; así una terminal caída no puede dejarlo girando sobre él.
    vigia::instalar();
    let mut s = Live::new();
    crate::menucore::render_text::run_with(&mut s.keys, &mut s.screen, o)
}

pub struct Live {
    keys: KeyReader,
    screen: ScreenPainter,
}

impl Live {
    pub fn new() -> Self {
        // el painter publica el layout del último frame; el lector de
        // teclas lo consulta para la paridad click≡tecla (RF-3)
        let layout = Rc::new(RefCell::new(FrameLayout { body: Vec::new(), body_top: 1 }));
        Live {
            keys: KeyReader::new(layout.clone()),
            screen: ScreenPainter {
                layout,
                aviso: RefCell::new(None),
            },
        }
    }
}

struct KeyReader {
    layout: Rc<RefCell<FrameLayout>>,
    /// Teclas separadas de un combo ALT cocido (Esc+tecla) aún no consumidas.
    pendientes: VecDeque<Key>,
    /// La última tecla devuelta vino de un click (T43): un click ya trae el
    /// número completo de su fila y no abre la fila numérica.
    ultimo_clic: bool,
}

impl KeyReader {
    fn new(layout: Rc<RefCell<FrameLayout>>) -> Self {
        KeyReader {
            layout,
            pendientes: VecDeque::new(),
            ultimo_clic: false,
        }
    }

    /// Lee una tecla de menú en pantalla alternativa. Bloquea hasta que
    /// llega una tecla con papel (un timeout de poll jamás cierra la
    /// sesión: eso solo lo hace el cierre real del terminal).
    fn read_key_live(&mut self, prompt: &str) -> Option<Key> {
        if let Some(k) = self.pendientes.pop_front() {
            self.ultimo_clic = false;
            return Some(k);
        }
        self.draw_prompt(prompt, "")?;
        loop {
            let ev = match vigia::siguiente(LECTURA_CADENCIA) {
                Bomba::Evento(ev) => ev,
                Bomba::Vivo => continue,
                // T31 (RF-13): terminal caída — igual que EOF en texto; la
                // detección es propia, jamás un read ciego sobre el fd muerto.
                Bomba::Muerta => return None,
            };
            if matches!(ev, crossterm::event::Event::Resize { .. }) {
                // T35 (RF-12): el resize no es una tecla del operador: viaja
                // al renderer como Key::Resize y él repinta al nuevo tamaño.
                self.ultimo_clic = false;
                return Some(Key::Resize);
            }
            if let crossterm::event::Event::Mouse(m) = ev {
                // paridad click≡tecla (RF-3): solo el botón izquierdo sobre
                // una fila de opción; lo demás se ignora sin romper la sesión
                if m.kind == crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) {
                    if let Some(k) = from_mouse(&MouseTap { col: m.column, row: m.row }, &self.layout.borrow()) {
                        self.ultimo_clic = true;
                        return Some(k);
                    }
                }
                continue;
            }
            if let Some(k) = key_from_event(&ev) {
                self.ultimo_clic = false;
                return Some(k);
            }
            if let crossterm::event::Event::Key(k) = &ev {
                if k.kind == crossterm::event::KeyEventKind::Press {
                    if let Some((esc, tecla)) = split_alt_combo(k) {
                        // «Esc + tecla» cocidos en un evento: la Esc manda
                        // primero (es lo que el operador pulsó), la tecla
                        // queda en cola para la siguiente lectura.
                        self.pendientes.push_back(tecla);
                        self.ultimo_clic = false;
                        return Some(esc);
                    }
                }
            }
        }
    }

    /// Línea editable en pantalla alternativa: Enter cierra, Esc cancela
    /// (devuelve la señal "esc", que todas las puertas interpretan como
    /// declinación), Ctrl+C cancela igual.
    fn ask_line_live(&mut self, prompt: &str, inicial: &str) -> Option<String> {
        // `inicial` llega a la fila ya escrita (T43: el dígito que el
        // operador tecleó antes de pasar a la fila numérica).
        let mut buf = inicial.to_string();
        loop {
            self.draw_prompt(prompt, &buf)?;
            let ev = match vigia::siguiente(LECTURA_CADENCIA) {
                Bomba::Evento(ev) => ev,
                Bomba::Vivo => continue,
                Bomba::Muerta => return None, // terminal caída: como EOF (RF-13)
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

    /// Dibuja el prompt en la fila reservada bajo el frame.
    fn draw_prompt(&mut self, prompt: &str, buf: &str) -> Option<()> {
        let (_, h) = vigia::size().ok()?;
        let mut out = io::stdout();
        queue!(out, MoveTo(0, h.saturating_sub(1)), Clear(ClearType::UntilNewLine)).ok()?;
        queue!(out, crossterm::style::Print(format!("{}{}", prompt_gap(prompt), buf))).ok()?;
        out.flush().ok()?;
        Some(())
    }

    /// Sección plana: lectura por línea cocida, igual que el renderer de
    /// texto (la usan las estadísticas y las preguntas dentro de `with_plain`).
    /// Viaja por los mismos eventos crossterm que la pantalla viva (campo A2
    /// 2026-12-03): con el terminal cocido la línea llega entera al Enter y el
    /// eco lo hace el tty; un lector distinto (BufReader sobre el fd) competía
    /// por los bytes con crossterm y cocía Enter de regalo — la pregunta del
    /// sector se colgaba esperando una tecla que ya había sido tragada.
    fn read_line_plain(&mut self, prompt: &str) -> Option<String> {
        let _ = write!(io::stdout(), "{}", prompt_gap(prompt));
        let _ = io::stdout().flush();
        let mut buf = String::new();
        loop {
            use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
            let ev = match vigia::siguiente(Duration::from_millis(250)) {
                Bomba::Evento(ev) => ev,
                Bomba::Vivo => continue,
                Bomba::Muerta => return None, // terminal caída: como EOF (RF-13)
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
        if plano() {
            return self.read_line_plain(prompt).map(|l| key_from_line(&l));
        }
        self.read_key_live(prompt)
    }

    fn ask_line(&mut self, prompt: &str) -> Option<String> {
        if plano() {
            return self.read_line_plain(prompt);
        }
        self.ask_line_live(prompt, "")
    }

    fn read_number_from(&mut self, prompt: &str, primero: usize) -> Option<usize> {
        if plano() {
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

    fn tras_clic(&self) -> bool {
        self.ultimo_clic
    }
}

struct ScreenPainter {
    layout: Rc<RefCell<FrameLayout>>,
    /// nota pendiente (T41): el tropiezo se dice DENTRO del siguiente frame —
    /// esta misma función repinta con `Clear(All)` y borraría cualquier
    /// impresión suelta (el silencio que el campo C volvió defecto)
    aviso: RefCell<Option<String>>,
}

impl View for ScreenPainter {
    fn viva(&self) -> bool {
        true
    }

    fn filas_para(&self, otras: &[&str]) -> Option<usize> {
        if plano() {
            return None; // sin frame: el contenido sale en pantalla normal
        }
        let (w, h) = vigia::size().ok()?;
        if !super::vivo_posible(w, h) {
            return None;
        }
        let ancho = (w as usize)
            .min(super::layout::ANCHO_MAX)
            .saturating_sub(3);
        let mut filas = super::layout::filas_cuerpo(h);
        for l in otras {
            filas = filas.saturating_sub(super::layout::filas_de(l, ancho));
        }
        Some(filas)
    }
    /// T41: en la interfaz viva la nota se retiene y viaja en el cuerpo del
    /// siguiente frame; el renderer de texto la imprime tal cual (default).
    fn nota(&mut self, text: &str) {
        *self.aviso.borrow_mut() = Some(text.to_string());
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
        let (w, h) = vigia::size().unwrap_or((80, 24));
        // T41: la nota pendiente se cuece dentro del cuerpo (del frame vivo o
        // de las líneas planas degradadas), jamás suelta: bajo esta misma
        // función Clear(All) borraría una impresión directa.
        let mut lines_v: Vec<String> = lines.to_vec();
        if let Some(a) = self.aviso.borrow_mut().take() {
            lines_v.push(a);
        }
        // T35 (RF-12): la puerta viva medida EN CALIENTE en cada trazo. Bajo
        // el mínimo: bajada limpia y líneas planas sin frame (semántica 0.7.0,
        // avisada por RF-2); si el tamaño vuelve, se recupera el panel vivo.
        if !super::vivo_posible(w, h) {
            if !plano() {
                bajar_a_plano_hot();
            }
            *self.layout.borrow_mut() = FrameLayout { body: lines_v.clone(), body_top: 0 };
            for l in &lines_v {
                let _ = writeln!(io::stdout(), "{l}");
            }
            return;
        }
        if degradado() {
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

    /// Sección plana: baja de la pantalla alternativa CON raw mode apagado, de
    /// modo que la barra `\r`, la gramática y el Ctrl+C (checkpoint) se
    /// comportan exactamente como en 0.7.0; luego sube. El tracking de ratón
    /// se suelta al bajar (campo A1): si no, la terminal inyecta reportes SGR
    /// en la línea canonical del prompt — contaminación visible y del input.
    fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
        // orden del guard (RF-7): soltar ratón → salir de alt-screen → salir de raw
        let _ = mouse_press_off(&mut io::stdout());
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = vigia::raw_off();
        PLANO.store(true, Ordering::SeqCst);
        f(self);
        let _ = io::stdout().flush();
        if degradado() {
            // hay una degradación caliente en curso (RF-12): la sección plana
            // NO sube la sesión — eso solo lo hace el tamaño al volver.
            PLANO.store(true, Ordering::SeqCst);
        } else {
            PLANO.store(false, Ordering::SeqCst);
            self.subir();
        }
    }

    fn run_pass(
        &mut self,
        job: Box<dyn FnOnce() -> ExitCode + Send>,
        objetivo: &str,
        rango: (u32, u32),
    ) -> PasadaVista {
        // El panel vive EN la pantalla alternativa; al terminar se baja y el
        // texto de la pasada (cabecera, avisos y resumen) se imprime tal cual,
        // con el terminal ya restaurado.
        if !degradado() {
            // T35 (RF-12): con degradación caliente la pasada corre en plano
            // (el panel lo decide en su lazo); subir aquí sería pisarla.
            self.subir();
        }
        let vista = runpanel::run_pass(job, objetivo, rango);
        // bajar para las notas: mismo ritual que with_plain (ratón primero)
        let _ = mouse_press_off(&mut io::stdout());
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = vigia::raw_off();
        // T31 (RF-13): escritura TOLERANTE a la escritura fallida — con la
        // terminal caída el fd 1 murió con ella y un `println!` normal
        // entraría en pánico (exit 101); aquí la nota simplemente no llega,
        // que es lo honesto: el registro completo ya vive en el log.
        for l in &vista.notas {
            let _ = writeln!(io::stdout(), "{l}");
        }
        let _ = io::stdout().flush();
        // Si quien llama está dentro de una sección plana, ESA sección es la que
        // sube la sesión al cerrar: subir aquí dejaría a ciegas las notas que el
        // llamador imprime después de la pasada.
        if !PLANO.load(Ordering::SeqCst) {
            self.subir();
        }
        vista
    }

    /// Cierre de pasada en pantalla alternativa: el panel con el resumen y una
    /// tecla. La tecla la interpreta la máquina (Enter/Esc cerrar, q salir).
    /// El título lo trae el renderer desde el catálogo (campo A4: el vivo no
    /// cocina idioma).
    fn show_cierre(&mut self, title: &str, lines: &[String]) -> Option<Key> {
        if PLANO.load(Ordering::SeqCst) && !degradado() {
            // sección plana: el flujo de siempre, sin panel
            return None;
        }
        self.show_screen(title, lines);
        loop {
            match vigia::siguiente(LECTURA_CADENCIA) {
                Bomba::Evento(ev) => {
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
                Bomba::Vivo => continue,
                // T31 (RF-13): terminal caída — como EOF en texto
                Bomba::Muerta => return None,
            }
        }
    }
}

impl ScreenPainter {
    /// Subir a la pantalla alternativa con raw mode activo (la sesión viva).
    fn subir(&mut self) {
        super::live::subir_a_vivo();
    }
}
