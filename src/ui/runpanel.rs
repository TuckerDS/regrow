//! Panel de ejecución viva (spec 006): el motor de siempre corre en un hilo
//! propio y el hilo de la interfaz pinta desde sus ticks. El puente
//! (`crate::PanelBridge`) es la única unión: entrega el progreso y las líneas
//! de texto que la pasada ya producía, y la cancelación usa la misma puerta
//! que el ESC del panel de CLI (el hook `ui` devuelve `false` ⇒ el motor
//! aborta y su llamada final de `progress` escribe el checkpoint).
//!
//! Nada de esto toca el motor: el render nunca bloquea a la pasada (el hook
//! envía y sigue), y el texto de la pasada se imprime tal cual al bajar de la
//! pantalla alternativa, con el terminal ya restaurado.

use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

use super::vigia::{self, Bomba};

use crate::engine::{Cell, EngineStats, GRID_CELLS};
use crate::textos;
use crate::menucore::app::{PasadaVista, PostPasada};
use crate::{
    panel_install, panel_remove, PanelBridge, PanelFin, PanelMsg, PanelTick, PANEL_REFRESCO_MS,
};

use super::layout;

/// Estado visible del panel: lo último que dijo la pasada.
#[derive(Clone, Debug, Default)]
pub struct EstadoPanel {
    pub tick: Option<PanelTick>,
    pub notes: Vec<String>,
    pub cancelado: bool,
}

/// Barra de avance a `ancho` columnas, medida sobre el mapa del motor
/// (las celdas pintadas sobre el total). Sin tick todavía: barra vacía.
pub fn barra(cells: Option<&[Cell; GRID_CELLS]>, ancho: usize) -> String {
    let (pintadas, total) = match cells {
        Some(c) => (
            c.iter().filter(|x| **x != Cell::Empty).count(),
            GRID_CELLS.max(1),
        ),
        None => (0, GRID_CELLS.max(1)),
    };
    let llenas = ancho * pintadas / total;
    let mut s = String::new();
    for i in 0..ancho {
        s.push(if i < llenas { '█' } else { '░' });
    }
    s
}

/// Barra de avance de la pasada, con la MISMA medida que la línea de estado de
/// la CLI: sectores recorridos sobre el rango real de la pasada. El mapa del
/// motor solo pinta hallazgos (en reparar/regenerar un medio sano no pinta
/// nada), así que la barra de avance no puede salir de él.
pub fn barra_progreso(done: u64, total: u64, ancho: usize) -> String {
    // u128 en la multiplicación: el avance nunca se pasa del ancho por mucho
    // que el rango sea enorme (y sin desbordar).
    let llenas = if total == 0 {
        0
    } else {
        ((done.min(total) as u128 * ancho as u128) / total as u128) as usize
    };
    let mut s = String::new();
    for i in 0..ancho {
        s.push(if i < llenas { '█' } else { '░' });
    }
    s
}

/// Pie del panel: lo que las teclas hacen aquí, dicho con la garantía real
/// (el checkpoint lo escribe el motor al abortar, no el panel).
pub fn pie_panel() -> String {
    textos::t("rp_pie_panel")
}

/// Pie del overlay de pausa (mockup PAUSA DURANTE PASADA).
pub fn pie_pausa() -> String {
    textos::t("rp_pie_pausa")
}

/// Pie de las estadísticas vistas desde la pausa: decir lo que NO hacen
/// (abortar la pasada) es tan importante como decir lo que hacen.
pub fn pie_estadisticas() -> String {
    textos::t("rp_pie_estadisticas")
}

/// Las cinco opciones de la pausa, en el orden del mockup normativo. El motor
/// siempre escribe su checkpoint al abortar; lo que la opción elige es adónde
/// vuelve el menú.
pub fn opciones_pausa() -> Vec<String> {
    ["rp_opt1", "rp_opt2", "rp_opt3", "rp_opt4", "rp_opt5"].iter().map(|k| textos::t(k)).collect()
}

/// Cabecera + avance + contadores: la medida del motor hasta ahora. La usan el
/// panel, la pausa y las estadísticas, así que pausar no puede decir un número
/// distinto del que decía mientras la pasada corría.
fn progreso_lines(
    est: &EstadoPanel,
    cabecera: &str,
    started: Duration,
    rango: (u32, u32),
    usable: usize,
) -> Vec<String> {
    let (start, end) = rango;
    let total = (end - start) as u64;
    // anchos que caben en UNA fila del frame, contando su propio margen y cierre
    let ancho_avance = usable.saturating_sub(4).clamp(10, 72);
    let ancho_mapa = usable.saturating_sub(19).clamp(10, 72);
    let mut v = Vec::new();
    v.push(cabecera.to_string());
    match &est.tick {
        Some(t) => {
            let s: &EngineStats = &t.stats;
            let done = (t.sector as u64).saturating_sub(start as u64);
            let pct = done
                .checked_mul(100)
                .and_then(|m| m.checked_div(total))
                .unwrap_or(0);
            v.push(textos::tf("rp_sector", &[&(t.sector), &(done), &(total), &(pct)]));
            v.push(format!("  [{}]", barra_progreso(done, total, ancho_avance)));
            // el mapa del motor solo aparece si tiene algo que decir
            if t.cells.iter().any(|c| *c != Cell::Empty) {
                v.push(textos::tf("rp_map_live", &[&(barra(Some(&t.cells), ancho_mapa))]));
            }
            v.push(textos::tf("rp_counts", &[&(s.scanned.saturating_sub(s.bad)), &(s.slow1), &(s.slow2), &(s.slow3), &(s.delays), &(s.bad)]));
            if s.recovered > 0 || s.regenerated_ok > 0 {
                v.push(textos::tf("rp_recogen", &[&(s.recovered), &(s.regenerated_ok)]));
            }
            if s.sync_writes > 0 {
                v.push(textos::tf("rp_flushes", &[&(s.sync_writes), &(s.sync_ms)]));
            }
        }
        None => {
            v.push(textos::t("rp_wait_tick"));
            v.push(format!("  [{}]", barra_progreso(0, total, ancho_avance)));
        }
    }
    let secs = started.as_secs();
    let eta = match &est.tick {
        Some(t) => {
            let done = (t.sector as u64).saturating_sub(start as u64);
            if done == 0 {
                "?".to_string()
            } else {
                let rest = total
                    .saturating_sub(done)
                    .checked_mul(secs.max(1))
                    .and_then(|v| v.checked_div(done))
                    .unwrap_or(0);
                format!("{:02}:{:02}:{:02}", rest / 3600, (rest / 60) % 60, rest % 60)
            }
        }
        None => "?".to_string(),
    };
    v.push(textos::tf("rp_elapsed", &[&format!("{:02}", secs / 3600), &format!("{:02}", (secs / 60) % 60), &format!("{:02}", secs % 60), &(eta)]));
    v
}

/// Si lo ya compuesto no cabe junto con lo reservado, se sueltan filas DESDE EL
/// FINAL (los contadores, nunca el progreso ni el menú) y se dice cuántas se
/// perdieron: el recorte nunca es silencioso.
fn recortar(v: &mut Vec<String>, cuerpo: usize, usable: usize, reservado: usize) {
    let filas = |v: &[String]| v.iter().map(|l| layout::filas_de(l, usable)).sum::<usize>();
    let mut perdidas = 0usize;
    loop {
        let nota = usize::from(perdidas > 0);
        if v.len() <= 3 || filas(v) + nota + reservado <= cuerpo {
            break;
        }
        v.pop();
        perdidas += 1;
    }
    if perdidas > 0 {
        v.push(textos::tf("rp_rows_dropped", &[&(perdidas)]));
    }
}

/// Filas del panel: avance real de la pasada (sector, barra y ETA medidos sobre
/// el rango de la pasada, como la línea de estado de la CLI), el mapa del motor
/// cuando tiene hallazgos, los contadores y el final del texto de la pasada.
/// `cuerpo`/`usable` son las filas y columnas REALES del cuerpo del frame: las
/// filas se componen para CABER (el pie y el aviso de lo que queda fuera están
/// reservados contando sus filas envueltas, no "una por línea"), así que el
/// frame nunca se ve obligado a sacrificarlas. Las líneas del motor NO se
/// resumen ni se reescriben: se muestran tal cual.
pub fn panel_lines(
    est: &EstadoPanel,
    objetivo: &str,
    started: Duration,
    cuerpo: usize,
    usable: usize,
    rango: (u32, u32),
) -> Vec<String> {
    let cabecera = textos::tf("rp_head_exec", &[&(objetivo), &(if est.cancelado {
            textos::t("rp_cancelling")
        } else {
            textos::t("rp_in_progress")
        })]);
    let mut v = progreso_lines(est, &cabecera, started, rango, usable);
    let hay_notas = !est.notes.is_empty();
    recortar(
        &mut v,
        cuerpo,
        usable,
        layout::filas_de(&pie_panel(), usable) + usize::from(hay_notas) * 2,
    );
    v.push(String::new());
    // cola del texto de la pasada: lo último que cabe, en orden, sin reescribir
    let usadas = v.iter().map(|l| layout::filas_de(l, usable)).sum::<usize>();
    let mut disponibles = cuerpo
        .saturating_sub(usadas)
        .saturating_sub(layout::filas_de(&pie_panel(), usable))
        .saturating_sub(usize::from(hay_notas) * 2);
    let mut desde = est.notes.len();
    while desde > 0 {
        let filas = layout::filas_de(&est.notes[desde - 1], usable);
        if filas > disponibles {
            break;
        }
        disponibles -= filas;
        desde -= 1;
    }
    if hay_notas {
        v.push(textos::t("rp_notes_bar"));
    }
    if desde > 0 {
        v.push(textos::tf("rp_lines_above", &[&(desde)]));
    }
    v.extend(est.notes[desde..].iter().cloned());
    v.push(pie_panel());
    v
}

/// Overlay de pausa (mockup PAUSA DURANTE PASADA): el mismo progreso que el
/// panel, congelado, y las cinco opciones. El progreso NO desaparece al pausar:
/// decirlo es lo que permite decidir con datos.
pub fn pause_lines(
    est: &EstadoPanel,
    objetivo: &str,
    started: Duration,
    cuerpo: usize,
    usable: usize,
    rango: (u32, u32),
) -> Vec<String> {
    let cabecera = textos::tf("rp_paused_header", &[&(objetivo)]);
    let mut v = progreso_lines(est, &cabecera, started, rango, usable);
    // el menú y su pie tienen prioridad: si la terminal es corta se sueltan
    // contadores, nunca opciones
    let reservado = layout::filas_de(&pie_pausa(), usable) + opciones_pausa().len() + 1;
    recortar(&mut v, cuerpo, usable, reservado);
    v.push(String::new());
    v.extend(opciones_pausa());
    v.push(pie_pausa());
    v
}

/// Estadísticas de la pasada (opción 2 de la pausa): solo lo que el motor midió.
/// Se ven con la pasada en pausa, sin abortarla ni reescribir nada.
pub fn stats_lines(est: &EstadoPanel, cuerpo: usize, usable: usize, rango: (u32, u32)) -> Vec<String> {
    let mut v = vec![textos::t("rp_stats_title")];
    match &est.tick {
        Some(t) => {
            let s: &EngineStats = &t.stats;
            let (start, end) = rango;
            let total = (end - start) as u64;
            let done = (t.sector as u64).saturating_sub(start as u64);
            v.push(textos::tf("rp_progress", &[&(t.sector), &(done), &(total)]));
            v.push(textos::tf("rp_s_inspected", &[&(s.scanned), &(s.scanned.saturating_sub(s.bad)), &(s.bad)]));
            v.push(textos::tf("rp_s_slow", &[&(s.slow1), &(s.slow2), &(s.slow3), &(s.delays)]));
            v.push(textos::tf("rp_s_damage", &[&(s.bad + s.recovered), &(s.recovered), &(s.regenerated_ok)]));
            if s.backed_up > 0 {
                v.push(textos::tf("rp_s_backed", &[&(s.backed_up)]));
            }
            if s.data_lost > 0 {
                v.push(textos::tf("rp_s_zeros", &[&(s.data_lost)]));
            }
            if s.healthy_skipped > 0 {
                v.push(textos::tf("rp_s_skipped", &[&(s.healthy_skipped)]));
            }
            v.push(textos::tf("rp_s_dur", &[&(s.sync_writes), &(s.sync_ms)]));
            if t.cells.iter().any(|c| *c != Cell::Empty) {
                let ancho = usable.saturating_sub(20).clamp(10, 72);
                v.push(textos::tf("rp_map_stats", &[&(barra(Some(&t.cells), ancho))]));
            }
        }
        None => v.push(textos::t("rp_no_measure")),
    }
    recortar(&mut v, cuerpo, usable, layout::filas_de(&pie_estadisticas(), usable));
    v.push(pie_estadisticas());
    v
}

/// Filas de resumen para el cierre: los contadores con los que el motor cerró
/// la pasada (los MISMOS que usó su resumen impreso), sin reinterpretarlos.
pub fn resumen_lines(fin: &PanelFin) -> Vec<String> {
    let s = &fin.totals;
    let mut v = vec![textos::tf("rp_fin_inspected", &[&(s.scanned), &(s.bad + s.recovered), &(s.recovered)])];
    if s.regenerated_ok > 0 {
        v.push(textos::tf("rp_fin_rewritten", &[&(s.regenerated_ok)]));
    }
    if s.backed_up > 0 {
        v.push(textos::tf("rp_fin_backed", &[&(s.backed_up)]));
    }
    if s.data_lost > 0 {
        v.push(textos::tf("rp_fin_zeros", &[&(s.data_lost)]));
    }
    if s.delays > 0 || s.slow1 + s.slow2 + s.slow3 > 0 {
        v.push(textos::tf("rp_fin_slow", &[&(s.slow1), &(s.slow2), &(s.slow3), &(s.delays)]));
    }
    if s.marginal > 0 || s.write_fail > 0 {
        v.push(textos::tf("rp_fin_battery", &[&(s.marginal), &(s.write_fail)]));
    }
    v.push(textos::tf("rp_fin_dur", &[&(s.sync_writes), &(s.sync_ms)]));
    v
}

/// Qué se está mostrando mientras la pasada vive.
enum Vista {
    Ejecucion,
    Pausa,
    Estadisticas,
}

/// Detener la pasada desde cualquier vista: la MISMA puerta que el ESC del panel
/// de CLI. Si el hook está dormido en la pausa hay que soltarlo primero, o no
/// vería la cancelación (y el checkpoint lo escribe el motor al abortar, no el
/// panel).
fn detener(
    est: &mut EstadoPanel,
    vista: &mut Vista,
    post: &mut PostPasada,
    pause: &Arc<AtomicBool>,
    cancel: &Arc<AtomicBool>,
    what: PostPasada,
) {
    *post = what;
    est.cancelado = true;
    pause.store(false, Ordering::SeqCst);
    *vista = Vista::Ejecucion;
    cancel.store(true, Ordering::SeqCst);
}

/// Conduce la pasada con panel. `rango` es el tramo real que el motor va a
/// recorrer (lo que el CLI usa para su % y su ETA).
/// T32: reloj de trabajo del panel = tiempo de pared menos todo lo pasado en
/// PAUSA (lo cerrado en `pausado`, lo en curso en `pausa_activa`). Mientras el
/// motor está idle, `elapsed` y la ETA se congelan con el progreso.
pub fn reloj_motor(el: Duration, pausado: Duration, pausa_activa: Option<Instant>) -> Duration {
    let viva = pausa_activa.map(|p| p.elapsed()).unwrap_or_default();
    el.saturating_sub(pausado.saturating_add(viva))
}

pub fn run_pass(
    job: Box<dyn FnOnce() -> ExitCode + Send>,
    objetivo: &str,
    rango: (u32, u32),
) -> PasadaVista {
    let cancel = Arc::new(AtomicBool::new(false));
    let pause = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel::<PanelMsg>();
    let (cancel_hilo, pause_hilo) = (cancel.clone(), pause.clone());
    let t0 = Instant::now();
    let handle = thread::spawn(move || {
        // el puente vive en el hilo de la pasada: solo esa pasada lo ve
        panel_install(PanelBridge {
            tx,
            cancel: cancel_hilo,
            pause: pause_hilo,
        });
        let code = job();
        panel_remove();
        code
    });

    let mut est = EstadoPanel::default();
    let mut fin: Option<PanelFin> = None;
    let mut post = PostPasada::Ninguna;
    let mut vista = Vista::Ejecucion;
    // T32: bajo PAUSA el reloj de trabajo se congela. `pausado` acumula las
    // pausas cerradas y `pausa_activa` marca la en curso: el tiempo en pausa
    // no es tiempo trabajando sobre el disco, y ni `elapsed` ni la ETA deben
    // seguir contando mientras el motor está idle.
    let mut pausado: Duration = Duration::ZERO;
    let mut pausa_activa: Option<Instant> = None;
    let cadencia = Duration::from_millis(PANEL_REFRESCO_MS);
    // T35 (RF-12): en modo plano (bajo el mínimo vivo) el bloque completo se
    // imprime al cambiar de vista o de tamaño; después solo la fila de avance.
    let mut prev_plano: Option<(u8, u16, u16)> = None;
    // T31 (RF-13): la vigía avisó de la caída: la pasada ya está abortada por
    // la puerta de ESC; solo aguardamos al motor sin pintar sobre el vacío.
    let mut terminal_muerta = false;
    loop {
        // 1) drenar todo lo que la pasada haya dicho (nunca al revés: el
        //     render no puede hacer esperar al motor)
        let mut nuevos = 0usize;
        while let Ok(msg) = rx.try_recv() {
            nuevos += 1;
            match msg {
                PanelMsg::Tick(t) => est.tick = Some(t),
                PanelMsg::Line(l) => est.notes.push(l),
                PanelMsg::Fin(f) => fin = Some(f),
            }
        }
        // 2) pintar la pantalla que corresponda, con las medidas REALES del
        //    cuerpo del frame (el frame se limita a ANCHO_MAX columnas)
        let (w, h) = vigia::size().unwrap_or((80, 24));
        let cuerpo = layout::filas_cuerpo(h);
        let usable = (w as usize).clamp(24, layout::ANCHO_MAX).saturating_sub(3);
        let el = reloj_motor(t0.elapsed(), pausado, pausa_activa);
        let (titulo, lines) = match vista {
            Vista::Ejecucion => (
                textos::t("rp_title_live"),
                panel_lines(&est, objetivo, el, cuerpo, usable, rango),
            ),
            Vista::Pausa => (
                textos::t("rp_title_pause"),
                pause_lines(&est, objetivo, el, cuerpo, usable, rango),
            ),
            Vista::Estadisticas => (
                textos::t("rp_title_stats"),
                stats_lines(&est, cuerpo, usable, rango),
            ),
        };
        if !terminal_muerta {
            pinta_o_degrada((&titulo, &lines), w, h, &vista, &est, rango, &mut prev_plano);
        }
        // 3) teclas y cadencia: la vigía (T31, RF-13) espera con cadencia
        //    acotada y mide el fd real por su cuenta: terminal caído ⇒ la
        //    pasada se aborta por la misma puerta que ESC (checkpoint), y
        //    jamás un read ciego gira sobre un fd muerto.
        if terminal_muerta {
            // caída ya abortada por la puerta de ESC: solo aguardamos al
            // motor con la cadencia de costumbre, sin pintar al vacío
            std::thread::sleep(cadencia);
        } else {
            let k = match vigia::siguiente(cadencia) {
                Bomba::Evento(Event::Key(k)) => Some(k),
                // mouse/resize: el panel los ignora — el tamaño se remide
                // en cada vuelta y el avance se repinta solo
                Bomba::Evento(_) => None,
                Bomba::Vivo => None, // tick de cadencia: refresco a su tiempo
                Bomba::Muerta => {
                    terminal_muerta = true;
                    detener(
                        &mut est,
                        &mut vista,
                        &mut post,
                        &pause,
                        &cancel,
                        PostPasada::Abortada,
                    );
                    None
                }
            };
            if let Some(k) = k {
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                let ctrl_c =
                    k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                let salir = matches!(k.code, KeyCode::Esc | KeyCode::Char('q')) || ctrl_c;
                match vista {
                    Vista::Ejecucion => match k.code {
                        // ESC, q o Ctrl+C: checkpoint garantizado y cierre
                        _ if salir => detener(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostPasada::Abortada,
                        ),
                        KeyCode::Char('p') => {
                            pause.store(true, Ordering::SeqCst);
                            pausa_activa = Some(Instant::now()); // T32: congelar el reloj
                            vista = Vista::Pausa;
                        }
                        _ => {}
                    },
                    // En pausa: Esc o 1 continuar (mockup); ver estadísticas NO
                    // aborta nada; 3, 4 y 5 salen por la puerta del motor.
                    Vista::Pausa => match k.code {
                        KeyCode::Esc | KeyCode::Char('1') => {
                            pause.store(false, Ordering::SeqCst);
                            if let Some(p) = pausa_activa.take() {
                                pausado += p.elapsed(); // T32: la pausa cerrada no cuenta
                            }
                            vista = Vista::Ejecucion;
                        }
                        KeyCode::Char('2') => vista = Vista::Estadisticas,
                        KeyCode::Char('3') => detener(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostPasada::CambiarRango,
                        ),
                        KeyCode::Char('4') => detener(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostPasada::CambiarModo,
                        ),
                        _ if salir => detener(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostPasada::Abortada,
                        ),
                        _ => {}
                    },
                    Vista::Estadisticas => match k.code {
                        KeyCode::Esc | KeyCode::Char('1') => vista = Vista::Pausa,
                        KeyCode::Char('3') => detener(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostPasada::CambiarRango,
                        ),
                        KeyCode::Char('4') => detener(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostPasada::CambiarModo,
                        ),
                        _ if salir => detener(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostPasada::Abortada,
                        ),
                        _ => {}
                    },
                }
            }
        }
        // 4) cerrar cuando la pasada terminó y ya no queda nada que leer
        if handle.is_finished() {
            // drenar la cola final antes de salir
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    PanelMsg::Tick(t) => est.tick = Some(t),
                    PanelMsg::Line(l) => est.notes.push(l),
                    PanelMsg::Fin(f) => fin = Some(f),
                }
            }
            if nuevos == 0 {
                break;
            }
        }
    }
    let code = handle.join().unwrap_or_else(|_| ExitCode::from(1));
    let resumen = fin.as_ref().map(resumen_lines).unwrap_or_default();
    PasadaVista {
        code,
        notas: est.notes,
        resumen,
        post,
    }
}

/// Pinta el frame completo. La barra y el pie son FILAS del frame (como en el
/// mockup normativo), así que nunca pisan el borde ni la fila del prompt.
fn pinta(frame: &[String], h: u16) {
    use crossterm::cursor::MoveTo;
    use crossterm::terminal::{Clear, ClearType};
    use crossterm::{queue, style::Print};
    let mut out = std::io::stdout();
    let _ = queue!(out, MoveTo(0, 0), Clear(ClearType::All));
    for row in frame {
        let _ = queue!(out, Print(row), Print("\r\n"));
    }
    // la fila del prompt queda limpia bajo el frame
    let _ = queue!(out, MoveTo(0, h.saturating_sub(1)), Clear(ClearType::UntilNewLine));
    let _ = out.flush();
}

/// T35 (RF-12): el panel mide la puerta viva en cada refresco. Con tamaño vivo
/// pinta el frame (y recupera el panel si había degradación caliente); bajo el
/// mínimo baja limpio a plano SIN restos y el avance queda visible con la
/// semántica de la barra de 0.7.0.
fn pinta_o_degrada(
    pantalla: (&str, &[String]),
    w: u16,
    h: u16,
    vista: &Vista,
    est: &EstadoPanel,
    rango: (u32, u32),
    prev_plano: &mut Option<(u8, u16, u16)>,
) {
    let (titulo, lines) = pantalla;
    if crate::ui::vivo_posible(w, h) {
        if super::live::degradado() {
            super::live::subir_a_vivo();
        }
        pinta(&layout::frame(titulo, lines, w, h), h);
        return;
    }
    if !super::live::plano() {
        super::live::bajar_a_plano_hot();
    }
    let llave = (vista_tag(vista), w, h);
    if *prev_plano != Some(llave) {
        // T31 (RF-13): escritura tolerante — con la terminal caída el fd 1
        // murió con ella; jamás un pánico de `println!` sobre un fd muerto.
        let _ = writeln!(std::io::stdout(), "{titulo}");
        for l in lines {
            let _ = writeln!(std::io::stdout(), "{l}");
        }
        *prev_plano = Some(llave);
    } else if matches!(vista, Vista::Ejecucion) {
        // una sola fila de avance: el MISMO token del catálogo que usa el
        // frame (RF-11); en plano el `\r` es la barra de 0.7.0
        if let Some(t) = &est.tick {
            let total = (rango.1 - rango.0) as u64;
            let done = (t.sector as u64).saturating_sub(rango.0 as u64);
            let pct = done
                .checked_mul(100)
                .and_then(|m| m.checked_div(total))
                .unwrap_or(0);
            let _ = write!(
                std::io::stdout(),
                "\r{}",
                textos::tf("rp_sector", &[&(t.sector), &(done), &(total), &(pct)])
            );
        }
    }
    let _ = std::io::stdout().flush();
}

fn vista_tag(v: &Vista) -> u8 {
    match v {
        Vista::Ejecucion => 0,
        Vista::Pausa => 1,
        Vista::Estadisticas => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_reloj_del_panel_se_congela_durante_la_pausa() {
        // T32: tiempo en pausa no es tiempo trabajando: elapsed y ETA se
        // congelan con el progreso.
        let el = Duration::from_secs(10);
        assert_eq!(reloj_motor(el, Duration::ZERO, None), el, "sin pausa, el de siempre");
        assert_eq!(reloj_motor(el, Duration::from_secs(4), None), Duration::from_secs(6));
        // Pausa en curso: la cuenta está congelada en el instante de entrada.
        let activa = Instant::now();
        let r = reloj_motor(el, Duration::from_secs(4), Some(activa));
        assert!(r <= Duration::from_secs(6) && r >= Duration::from_secs(5), "{r:?}");
    }

    fn tick(sector: u32) -> PanelTick {
        PanelTick {
            sector,
            stats: EngineStats {
                scanned: sector as u64,
                bad: 2,
                slow1: 3,
                recovered: 1,
                sync_writes: 4,
                sync_ms: 12,
                ..Default::default()
            },
            cells: [Cell::Empty; GRID_CELLS],
        }
    }

    #[test]
    fn la_barra_de_avance_mide_el_rango_de_la_pasada() {
        assert!(barra_progreso(0, 100, 20).chars().all(|c| c == '░'), "sin avance: vacía");
        assert_eq!(
            barra_progreso(50, 100, 20).chars().filter(|c| *c == '█').count(),
            10,
            "la mitad del rango, la mitad de la barra"
        );
        assert_eq!(
            barra_progreso(100, 100, 20).chars().filter(|c| *c == '█').count(),
            20,
            "rango completo: barra llena"
        );
        assert_eq!(
            barra_progreso(500, 100, 20).chars().filter(|c| *c == '█').count(),
            20,
            "nunca se pasa del ancho, pase lo que pase"
        );
        assert_eq!(barra_progreso(0, 0, 20).chars().count(), 20, "rango vacío: barra vacía");
    }

    #[test]
    fn la_barra_del_mapa_mide_las_celdas_del_motor() {
        let vacia = barra(None, 20);
        assert_eq!(vacia.chars().count(), 20);
        assert!(vacia.chars().all(|c| c == '░'), "sin tick: barra vacía");
        let mut cells = [Cell::Empty; GRID_CELLS];
        for i in 0..GRID_CELLS / 5 {
            cells[i] = Cell::Scan;
        }
        let llena = barra(Some(&cells), 20);
        assert_eq!(
            llena.chars().filter(|c| *c == '█').count(),
            20 * (GRID_CELLS / 5) / GRID_CELLS,
            "un quinto del mapa, en las columnas que dé el ancho"
        );
    }

    #[test]
    fn el_panel_muestra_progreso_contadores_y_texto_de_la_pasada() {
        let est = EstadoPanel {
            tick: Some(tick(4_120)),
            notes: vec![
                "lento.img: 6000 sectores (medio: medio desconocido), rango [0..6000) — modo ESCANEO".into(),
                "garantía aplicada: sync off".into(),
            ],
            cancelado: false,
        };
        let v = panel_lines(&est, "lento.img", Duration::from_secs(190), 21, 75, (0, 6000));
        let txt = v.join("\n");
        assert!(txt.contains("RUNNING"), "{txt}");
        assert!(txt.contains("sector 4120"), "{txt}");
        assert!(txt.contains(" unreadable 2"), "{txt}");
        assert!(txt.contains("flushes 4 (12 ms"), "el coste de durabilidad se dice: {txt}");
        assert!(txt.contains("00:03:10"), "transcurrido: {txt}");
        // la barra es una FILA del panel (mockup): el mapa del motor, no un adorno
        assert!(txt.contains("(68 %)"), "el avance se dice en números: {txt}");
        assert!(txt.contains("[█"), "barra de avance dentro del frame: {txt}");
        assert!(!txt.contains("engine map"), "sin hallazgos no se inventa el mapa: {txt}");
        // el pie dice lo que las teclas hacen, con su garantía real
        assert!(txt.contains(&pie_panel()), "{txt}");
        // el texto de la pasada aparece tal cual, sin reescribir
        assert!(txt.contains("— modo ESCANEO"), "{txt}");
        // y cuando no cabe, se anuncia cuántas líneas quedaron arriba
        let muchas: Vec<String> = (0..40).map(|i| format!("línea {i}")).collect();
        let est2 = EstadoPanel {
            tick: Some(tick(1)),
            notes: muchas,
            cancelado: false,
        };
        let v2 = panel_lines(&est2, "x", Duration::from_secs(1), 21, 75, (0, 100));
        let txt2 = v2.join("\n");
        assert!(txt2.contains("30 more lines above"), "{txt2}");
        assert!(!txt2.contains("línea 29"), "lo que no cabe no se pinta: {txt2}");
        assert!(txt2.contains("línea 39"), "lo último sí: {txt2}");
        assert!(txt2.contains(&pie_panel()), "el pie sigue ahí aunque desborden: {txt2}");
    }

    #[test]
    fn cancelar_se_anuncia_sin_inventar_un_final() {
        let est = EstadoPanel {
            tick: Some(tick(10)),
            notes: vec![],
            cancelado: true,
        };
        let txt = panel_lines(&est, "x", Duration::from_secs(2), 5, 75, (0, 100)).join("\n");
        assert!(txt.contains("stopping…"), "{txt}");
        assert!(!txt.contains("completed"), "no se declara un final que no ocurrió");
    }

    #[test]
    fn el_panel_cabe_en_la_terminal_y_no_pisa_el_prompt() {
        // reglas de frame: altura fija h−1 y ≤78 columnas; barra y pie dentro
        let mut cells = [Cell::Empty; GRID_CELLS];
        for i in 0..GRID_CELLS / 3 {
            cells[i] = Cell::Scan;
        }
        let est = EstadoPanel {
            tick: Some(PanelTick {
                sector: 210_755,
                stats: EngineStats {
                    scanned: 210_755,
                    ..Default::default()
                },
                cells,
            }),
            notes: (0..30).map(|i| format!("nota {i}")).collect(),
            cancelado: false,
        };
        let (w, h) = (78u16, 24u16);
        let cuerpo = layout::filas_cuerpo(h);
        let lines = panel_lines(&est, "rdisk2", Duration::from_secs(3), cuerpo, 75, (0, 630_000));
        let f = layout::frame("PANEL VIVO DE EJECUCIÓN", &lines, w, h);
        assert_eq!(f.len(), h as usize - 1, "altura fija h−1 (la última fila es del prompt)");
        for row in &f {
            assert_eq!(row.chars().count(), 78, "ancho exacto: {row}");
        }
        let txt = f.join("\n");
        assert!(txt.contains("[█"), "la barra de avance se ve: {}", txt.lines().nth(4).unwrap_or(""));
        assert!(
            txt.contains("engine map"),
            "con hallazgos el mapa del motor se muestra: {txt}"
        );
        assert!(txt.contains(&pie_panel()), "el pie va dentro del frame: {txt}");
        assert!(txt.contains("more lines above"), "y dice cuántas notas quedaron fuera: {txt}");
        assert!(
            !txt.contains("the terminal is short"),
            "el panel se compone para caber: el frame no sacrifica nada: {txt}"
        );
    }

    #[test]
    fn la_pausa_muestra_el_menu_normativo_sin_declarar_el_final() {
        let est = EstadoPanel {
            tick: Some(tick(4_120)),
            notes: vec!["— modo ESCANEO".into()],
            cancelado: false,
        };
        let v = pause_lines(&est, "lento.img", Duration::from_secs(190), 21, 75, (0, 6_000));
        let txt = v.join("\n");
        // el progreso NO se pierde al pausar: sigue dicho, en el mismo sitio
        assert!(txt.contains("PAUSED"), "{txt}");
        assert!(txt.contains("sector 4120 · 4120/6000 sectors (68 %)"), "{txt}");
        // las cinco opciones del mockup normativo (PAUSA DURANTE PASADA)
        for opcion in [
            "1. Continue process",
            "2. View statistics",
            "3. Change range (keeps checkpoint)",
            "4. Change pass mode",
            "5. Exit (checkpoint guaranteed)",
        ] {
            assert!(txt.contains(opcion), "falta {opcion}: {txt}");
        }
        assert!(txt.contains(&pie_pausa()), "el pie de la pausa: {txt}");
        // pausar no es terminar: nada del panel puede insinuar un cierre
        assert!(!txt.contains("completed"), "{txt}");
        assert!(!txt.contains("PASE ABORTADO"), "el aviso lo escribe el motor: {txt}");
    }

    #[test]
    fn la_pausa_cabe_en_la_terminal_con_sus_cinco_opciones() {
        let est = EstadoPanel {
            tick: Some(tick(210_755)),
            notes: (0..30).map(|i| format!("nota {i}")).collect(),
            cancelado: false,
        };
        let (w, h) = (78u16, 24u16);
        let cuerpo = layout::filas_cuerpo(h);
        let lines = pause_lines(&est, "rdisk2", Duration::from_secs(3), cuerpo, 75, (0, 630_000));
        let f = layout::frame("PAUSA DURANTE PASADA", &lines, w, h);
        assert_eq!(f.len(), h as usize - 1, "altura fija h−1");
        for row in &f {
            assert_eq!(row.chars().count(), 78, "ancho exacto: {row}");
        }
        let txt = f.join("\n");
        assert!(
            txt.contains("5. Exit (checkpoint guaranteed)"),
            "la opción de salir nunca la sacrifica el recorte: {txt}"
        );
        assert!(txt.contains(&pie_pausa()), "{txt}");
    }

    #[test]
    fn las_estadisticas_de_la_pausa_salen_de_lo_que_el_motor_mide() {
        let est = EstadoPanel {
            tick: Some(tick(4_120)),
            notes: vec![],
            cancelado: false,
        };
        let txt = stats_lines(&est, 21, 75, (0, 6_000)).join("\n");
        assert!(txt.contains("inspected 4120"), "{txt}");
        assert!(txt.contains("healthy 4118"), "{txt}");
        assert!(txt.contains("unreadable 2"), "{txt}");
        assert!(txt.contains("T1 3"), "{txt}");
        assert!(txt.contains("recovered 1"), "{txt}");
        assert!(txt.contains("durability: 4 flushes (12 ms"), "{txt}");
        // sin tick todavía no hay estadísticas que inventar
        let vacio = EstadoPanel::default();
        let txt2 = stats_lines(&vacio, 21, 75, (0, 100)).join("\n");
        assert!(txt2.contains("has not measured anything"), "{txt2}");
    }
}
