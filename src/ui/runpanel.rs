//! Live execution panel (spec 006): the usual engine runs on its own thread and
//! the interface thread paints from its ticks. The bridge (`crate::PanelBridge`)
//! is the only joint: it delivers the progress and the text lines the run was
//! already producing, and cancellation uses the same door as the CLI panel's ESC
//! (the `ui` hook returns `false` ⇒ the engine aborts and its final `progress`
//! call writes the checkpoint).
//!
//! None of this touches the engine: the render never blocks the run (the hook
//! posts and goes on), and the run's text is printed as is when dropping out of
//! the alternate screen, with the terminal already restored.

use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

use super::watch::{self, Pump};

use crate::engine::{Cell, EngineStats, GRID_CELLS};
use crate::catalog;
use crate::menucore::app::{RunReport, PostRun};
use crate::{
    panel_install, panel_remove, PanelBridge, PanelEnd, PanelMsg, PanelTick, PANEL_REFRESCO_MS,
};

use super::layout;

/// Visible state of the panel: the last thing the run said.
#[derive(Clone, Debug, Default)]
pub struct PanelState {
    /// The last tick the run sent (None until the engine speaks)
    pub tick: Option<PanelTick>,
    /// Text lines the run already produced, waiting to be painted
    pub notes: Vec<String>,
    /// The stop door was used: the run will abort with its checkpoint
    pub cancelled: bool,
}

/// Advance bar `ancho` columns wide, measured on the engine map (the painted
/// cells over the total). With no tick yet: an empty bar.
pub fn cell_bar(cells: Option<&[Cell; GRID_CELLS]>, ancho: usize) -> String {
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

/// The run's advance bar, measured with the SAME measure as the CLI's status
/// line: sectors walked over the run's real range. The engine map only paints
/// findings (repairing/regenerating a healthy medium paints nothing), so the
/// advance bar cannot come from it.
pub fn progress_bar(done: u64, total: u64, ancho: usize) -> String {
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

/// Panel footer: what the keys do here, said with the real guarantee (the
/// checkpoint is written by the engine on abort, not by the panel).
pub fn panel_footer() -> String {
    catalog::t("rp_pie_panel")
}

/// Footer of the pause overlay (PAUSE DURING RUN mockup).
pub fn pause_footer() -> String {
    catalog::t("rp_pie_pausa")
}

/// Footer of the statistics seen from the pause: saying what they do NOT do
/// (abort the run) is as important as saying what they do.
pub fn stats_footer() -> String {
    catalog::t("rp_pie_estadisticas")
}

/// The pause's five options, in the order of the normative mockup. The engine
/// always writes its checkpoint on abort; what the option chooses is where the
/// menu goes back to.
pub fn pause_options() -> Vec<String> {
    ["rp_opt1", "rp_opt2", "rp_opt3", "rp_opt4", "rp_opt5"].iter().map(|k| catalog::t(k)).collect()
}

/// Header + advance + counters: the engine's measure so far. The panel, the
/// pause and the statistics use it, so pausing cannot state a number different
/// from the one it stated while the run was going.
fn progress_lines(
    est: &PanelState,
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
            v.push(catalog::tf("rp_sector", &[&(t.sector), &(done), &(total), &(pct)]));
            v.push(format!("  [{}]", progress_bar(done, total, ancho_avance)));
            // el mapa del motor solo aparece si tiene algo que decir
            if t.cells.iter().any(|c| *c != Cell::Empty) {
                v.push(catalog::tf("rp_map_live", &[&(cell_bar(Some(&t.cells), ancho_mapa))]));
            }
            v.push(catalog::tf("rp_counts", &[&(s.scanned.saturating_sub(s.bad)), &(s.slow1), &(s.slow2), &(s.slow3), &(s.delays), &(s.bad)]));
            if s.recovered > 0 || s.regenerated_ok > 0 {
                v.push(catalog::tf("rp_recogen", &[&(s.recovered), &(s.regenerated_ok)]));
            }
            if s.sync_writes > 0 {
                v.push(catalog::tf("rp_flushes", &[&(s.sync_writes), &(s.sync_ms)]));
            }
        }
        None => {
            v.push(catalog::t("rp_wait_tick"));
            v.push(format!("  [{}]", progress_bar(0, total, ancho_avance)));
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
    v.push(catalog::tf("rp_elapsed", &[&format!("{:02}", secs / 3600), &format!("{:02}", (secs / 60) % 60), &format!("{:02}", secs % 60), &(eta)]));
    v
}

/// If what is already composed does not fit together with what is reserved,
/// rows are released FROM THE END (the counters, never the progress nor the
/// menu) and it says how many were lost: the trim is never silent.
fn clamp_rows(v: &mut Vec<String>, cuerpo: usize, usable: usize, reservado: usize) {
    let filas = |v: &[String]| v.iter().map(|l| layout::wrapped_rows(l, usable)).sum::<usize>();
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
        v.push(catalog::tf("rp_rows_dropped", &[&(perdidas)]));
    }
}

/// Panel rows: the run's real advance (sector, bar and ETA measured over the
/// run's range, like the CLI's status line), the engine map when it has findings,
/// the counters and the end of the run's text. `cuerpo`/`usable` are the REAL
/// rows and columns of the frame body: the rows are composed to FIT (the footer
/// and the notice of what stays out are reserved counting their wrapped rows, not
/// "one per line"), so the frame is never forced to sacrifice them. Engine lines
/// are NOT summarized nor rewritten: they are shown as is.
pub fn panel_lines(
    est: &PanelState,
    objetivo: &str,
    started: Duration,
    cuerpo: usize,
    usable: usize,
    rango: (u32, u32),
) -> Vec<String> {
    let cabecera = catalog::tf("rp_head_exec", &[&(objetivo), &(if est.cancelled {
            catalog::t("rp_cancelling")
        } else {
            catalog::t("rp_in_progress")
        })]);
    let mut v = progress_lines(est, &cabecera, started, rango, usable);
    let hay_notas = !est.notes.is_empty();
    clamp_rows(
        &mut v,
        cuerpo,
        usable,
        layout::wrapped_rows(&panel_footer(), usable) + usize::from(hay_notas) * 2,
    );
    v.push(String::new());
    // cola del texto de la pasada: lo último que cabe, en orden, sin reescribir
    let usadas = v.iter().map(|l| layout::wrapped_rows(l, usable)).sum::<usize>();
    let mut disponibles = cuerpo
        .saturating_sub(usadas)
        .saturating_sub(layout::wrapped_rows(&panel_footer(), usable))
        .saturating_sub(usize::from(hay_notas) * 2);
    let mut desde = est.notes.len();
    while desde > 0 {
        let filas = layout::wrapped_rows(&est.notes[desde - 1], usable);
        if filas > disponibles {
            break;
        }
        disponibles -= filas;
        desde -= 1;
    }
    if hay_notas {
        v.push(catalog::t("rp_notes_bar"));
    }
    if desde > 0 {
        v.push(catalog::tf("rp_lines_above", &[&(desde)]));
    }
    v.extend(est.notes[desde..].iter().cloned());
    v.push(panel_footer());
    v
}

/// Pause overlay (PAUSE DURING RUN mockup): the same progress as the panel,
/// frozen, and the five options. Progress does NOT disappear when pausing: saying
/// so is what makes it possible to decide with data.
pub fn pause_lines(
    est: &PanelState,
    objetivo: &str,
    started: Duration,
    cuerpo: usize,
    usable: usize,
    rango: (u32, u32),
) -> Vec<String> {
    let cabecera = catalog::tf("rp_paused_header", &[&(objetivo)]);
    let mut v = progress_lines(est, &cabecera, started, rango, usable);
    // el menú y su pie tienen prioridad: si la terminal es corta se sueltan
    // contadores, nunca opciones
    let reservado = layout::wrapped_rows(&pause_footer(), usable) + pause_options().len() + 1;
    clamp_rows(&mut v, cuerpo, usable, reservado);
    v.push(String::new());
    v.extend(pause_options());
    v.push(pause_footer());
    v
}

/// Run statistics (pause option 2): only what the engine measured. They are seen
/// with the run paused, without aborting it nor rewriting anything.
pub fn stats_lines(est: &PanelState, cuerpo: usize, usable: usize, rango: (u32, u32)) -> Vec<String> {
    let mut v = vec![catalog::t("rp_stats_title")];
    match &est.tick {
        Some(t) => {
            let s: &EngineStats = &t.stats;
            let (start, end) = rango;
            let total = (end - start) as u64;
            let done = (t.sector as u64).saturating_sub(start as u64);
            v.push(catalog::tf("rp_progress", &[&(t.sector), &(done), &(total)]));
            v.push(catalog::tf("rp_s_inspected", &[&(s.scanned), &(s.scanned.saturating_sub(s.bad)), &(s.bad)]));
            v.push(catalog::tf("rp_s_slow", &[&(s.slow1), &(s.slow2), &(s.slow3), &(s.delays)]));
            v.push(catalog::tf("rp_s_damage", &[&(s.bad + s.recovered), &(s.recovered), &(s.regenerated_ok)]));
            if s.backed_up > 0 {
                v.push(catalog::tf("rp_s_backed", &[&(s.backed_up)]));
            }
            if s.data_lost > 0 {
                v.push(catalog::tf("rp_s_zeros", &[&(s.data_lost)]));
            }
            if s.healthy_skipped > 0 {
                v.push(catalog::tf("rp_s_skipped", &[&(s.healthy_skipped)]));
            }
            v.push(catalog::tf("rp_s_dur", &[&(s.sync_writes), &(s.sync_ms)]));
            if t.cells.iter().any(|c| *c != Cell::Empty) {
                let ancho = usable.saturating_sub(20).clamp(10, 72);
                v.push(catalog::tf("rp_map_stats", &[&(cell_bar(Some(&t.cells), ancho))]));
            }
        }
        None => v.push(catalog::t("rp_no_measure")),
    }
    clamp_rows(&mut v, cuerpo, usable, layout::wrapped_rows(&stats_footer(), usable));
    v.push(stats_footer());
    v
}

/// Summary rows for the closure: the counters the engine closed the run with
/// (the SAME ones its printed summary used), without reinterpreting them.
pub fn summary_lines(fin: &PanelEnd) -> Vec<String> {
    let s = &fin.totals;
    let mut v = vec![catalog::tf("rp_fin_inspected", &[&(s.scanned), &(s.bad + s.recovered), &(s.recovered)])];
    if s.regenerated_ok > 0 {
        v.push(catalog::tf("rp_fin_rewritten", &[&(s.regenerated_ok)]));
    }
    if s.backed_up > 0 {
        v.push(catalog::tf("rp_fin_backed", &[&(s.backed_up)]));
    }
    if s.data_lost > 0 {
        v.push(catalog::tf("rp_fin_zeros", &[&(s.data_lost)]));
    }
    if s.delays > 0 || s.slow1 + s.slow2 + s.slow3 > 0 {
        v.push(catalog::tf("rp_fin_slow", &[&(s.slow1), &(s.slow2), &(s.slow3), &(s.delays)]));
    }
    if s.marginal > 0 || s.write_fail > 0 {
        v.push(catalog::tf("rp_fin_battery", &[&(s.marginal), &(s.write_fail)]));
    }
    v.push(catalog::tf("rp_fin_dur", &[&(s.sync_writes), &(s.sync_ms)]));
    v
}

/// What is being shown while the run lives.
enum PanelView {
    Running,
    Paused,
    Stats,
}

/// Stop the run from any view: the SAME door as the CLI panel's ESC. If the hook
/// is asleep in the pause it must be released first, or it would not see the
/// cancellation (and the checkpoint is written by the engine on abort, not by the
/// panel).
fn stop(
    est: &mut PanelState,
    vista: &mut PanelView,
    post: &mut PostRun,
    pause: &Arc<AtomicBool>,
    cancel: &Arc<AtomicBool>,
    what: PostRun,
) {
    *post = what;
    est.cancelled = true;
    pause.store(false, Ordering::SeqCst);
    *vista = PanelView::Running;
    cancel.store(true, Ordering::SeqCst);
}

/// T32: panel work clock = wall time minus everything spent in PAUSE (what was
/// closed in `pausado`, what is in progress in `pausa_activa`). While the engine
/// is idle, `elapsed` and the ETA freeze along with the progress.
pub fn engine_clock(el: Duration, pausado: Duration, pausa_activa: Option<Instant>) -> Duration {
    let viva = pausa_activa.map(|p| p.elapsed()).unwrap_or_default();
    el.saturating_sub(pausado.saturating_add(viva))
}

/// Conducts a run with the panel. `rango` is the real stretch the engine is
/// going to walk (what the CLI uses for its % and its ETA).
pub fn run_pass(
    job: Box<dyn FnOnce() -> ExitCode + Send>,
    objetivo: &str,
    rango: (u32, u32),
) -> RunReport {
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

    let mut est = PanelState::default();
    let mut fin: Option<PanelEnd> = None;
    let mut post = PostRun::Nothing;
    let mut vista = PanelView::Running;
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
                PanelMsg::End(f) => fin = Some(f),
            }
        }
        // 2) pintar la pantalla que corresponda, con las medidas REALES del
        //    cuerpo del frame (el frame se limita a ANCHO_MAX columnas)
        let (w, h) = watch::size().unwrap_or((80, 24));
        let cuerpo = layout::body_rows(h);
        let usable = (w as usize).clamp(24, layout::MAX_WIDTH).saturating_sub(3);
        let el = engine_clock(t0.elapsed(), pausado, pausa_activa);
        let (titulo, lines) = match vista {
            PanelView::Running => (
                catalog::t("rp_title_live"),
                panel_lines(&est, objetivo, el, cuerpo, usable, rango),
            ),
            PanelView::Paused => (
                catalog::t("rp_title_pause"),
                pause_lines(&est, objetivo, el, cuerpo, usable, rango),
            ),
            PanelView::Stats => (
                catalog::t("rp_title_stats"),
                stats_lines(&est, cuerpo, usable, rango),
            ),
        };
        if !terminal_muerta {
            paint_or_degrade((&titulo, &lines), w, h, &vista, &est, rango, &mut prev_plano);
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
            let k = match watch::next_step(cadencia) {
                Pump::Event(Event::Key(k)) => Some(k),
                // mouse/resize: el panel los ignora — el tamaño se remide
                // en cada vuelta y el avance se repinta solo
                Pump::Event(_) => None,
                Pump::Live => None, // tick de cadencia: refresco a su tiempo
                Pump::Dead => {
                    terminal_muerta = true;
                    stop(
                        &mut est,
                        &mut vista,
                        &mut post,
                        &pause,
                        &cancel,
                        PostRun::Aborted,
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
                    PanelView::Running => match k.code {
                        // ESC, q o Ctrl+C: checkpoint garantizado y cierre
                        _ if salir => stop(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostRun::Aborted,
                        ),
                        KeyCode::Char('p') => {
                            pause.store(true, Ordering::SeqCst);
                            pausa_activa = Some(Instant::now()); // T32: congelar el reloj
                            vista = PanelView::Paused;
                        }
                        _ => {}
                    },
                    // En pausa: Esc o 1 continuar (mockup); ver estadísticas NO
                    // aborta nada; 3, 4 y 5 salen por la puerta del motor.
                    PanelView::Paused => match k.code {
                        KeyCode::Esc | KeyCode::Char('1') => {
                            pause.store(false, Ordering::SeqCst);
                            if let Some(p) = pausa_activa.take() {
                                pausado += p.elapsed(); // T32: la pausa cerrada no cuenta
                            }
                            vista = PanelView::Running;
                        }
                        KeyCode::Char('2') => vista = PanelView::Stats,
                        KeyCode::Char('3') => stop(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostRun::ChangeRange,
                        ),
                        KeyCode::Char('4') => stop(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostRun::ChangeMode,
                        ),
                        _ if salir => stop(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostRun::Aborted,
                        ),
                        _ => {}
                    },
                    PanelView::Stats => match k.code {
                        KeyCode::Esc | KeyCode::Char('1') => vista = PanelView::Paused,
                        KeyCode::Char('3') => stop(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostRun::ChangeRange,
                        ),
                        KeyCode::Char('4') => stop(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostRun::ChangeMode,
                        ),
                        _ if salir => stop(
                            &mut est,
                            &mut vista,
                            &mut post,
                            &pause,
                            &cancel,
                            PostRun::Aborted,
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
                    PanelMsg::End(f) => fin = Some(f),
                }
            }
            if nuevos == 0 {
                break;
            }
        }
    }
    let code = handle.join().unwrap_or_else(|_| ExitCode::from(1));
    let resumen = fin.as_ref().map(summary_lines).unwrap_or_default();
    RunReport {
        code,
        notes: est.notes,
        summary: resumen,
        post,
    }
}

/// Paints the complete frame. The bar and the footer are ROWS of the frame (as
/// in the normative mockup), so they never step on the border nor the prompt row.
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

/// T35 (RF-12): the panel measures the live door on every refresh. With live size
/// it paints the frame (and recovers the panel if there was hot degradation);
/// below the minimum it drops clean to plain WITHOUT leftovers and the advance
/// stays visible with the semantics of the 0.7.0 bar.
fn paint_or_degrade(
    pantalla: (&str, &[String]),
    w: u16,
    h: u16,
    vista: &PanelView,
    est: &PanelState,
    rango: (u32, u32),
    prev_plano: &mut Option<(u8, u16, u16)>,
) {
    let (titulo, lines) = pantalla;
    if crate::ui::live_possible(w, h) {
        if super::live::degraded() {
            super::live::go_live();
        }
        pinta(&layout::frame(titulo, lines, w, h), h);
        return;
    }
    if !super::live::plain() {
        super::live::bajar_a_plano_hot();
    }
    let llave = (view_tag(vista), w, h);
    if *prev_plano != Some(llave) {
        // T31 (RF-13): escritura tolerante — con la terminal caída el fd 1
        // murió con ella; jamás un pánico de `println!` sobre un fd muerto.
        let _ = writeln!(std::io::stdout(), "{titulo}");
        for l in lines {
            let _ = writeln!(std::io::stdout(), "{l}");
        }
        *prev_plano = Some(llave);
    } else if matches!(vista, PanelView::Running) {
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
                catalog::tf("rp_sector", &[&(t.sector), &(done), &(total), &(pct)])
            );
        }
    }
    let _ = std::io::stdout().flush();
}

fn view_tag(v: &PanelView) -> u8 {
    match v {
        PanelView::Running => 0,
        PanelView::Paused => 1,
        PanelView::Stats => 2,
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
        assert_eq!(engine_clock(el, Duration::ZERO, None), el, "sin pausa, el de siempre");
        assert_eq!(engine_clock(el, Duration::from_secs(4), None), Duration::from_secs(6));
        // Pausa en curso: la cuenta está congelada en el instante de entrada.
        let activa = Instant::now();
        let r = engine_clock(el, Duration::from_secs(4), Some(activa));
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
        assert!(progress_bar(0, 100, 20).chars().all(|c| c == '░'), "sin avance: vacía");
        assert_eq!(
            progress_bar(50, 100, 20).chars().filter(|c| *c == '█').count(),
            10,
            "la mitad del rango, la mitad de la barra"
        );
        assert_eq!(
            progress_bar(100, 100, 20).chars().filter(|c| *c == '█').count(),
            20,
            "rango completo: barra llena"
        );
        assert_eq!(
            progress_bar(500, 100, 20).chars().filter(|c| *c == '█').count(),
            20,
            "nunca se pasa del ancho, pase lo que pase"
        );
        assert_eq!(progress_bar(0, 0, 20).chars().count(), 20, "rango vacío: barra vacía");
    }

    #[test]
    fn la_barra_del_mapa_mide_las_celdas_del_motor() {
        let vacia = cell_bar(None, 20);
        assert_eq!(vacia.chars().count(), 20);
        assert!(vacia.chars().all(|c| c == '░'), "sin tick: barra vacía");
        let mut cells = [Cell::Empty; GRID_CELLS];
        for i in 0..GRID_CELLS / 5 {
            cells[i] = Cell::Scan;
        }
        let llena = cell_bar(Some(&cells), 20);
        assert_eq!(
            llena.chars().filter(|c| *c == '█').count(),
            20 * (GRID_CELLS / 5) / GRID_CELLS,
            "un quinto del mapa, en las columnas que dé el ancho"
        );
    }

    #[test]
    fn el_panel_muestra_progreso_contadores_y_texto_de_la_pasada() {
        let est = PanelState {
            tick: Some(tick(4_120)),
            notes: vec![
                "lento.img: 6000 sectores (medio: medio desconocido), rango [0..6000) — modo ESCANEO".into(),
                "garantía aplicada: sync off".into(),
            ],
            cancelled: false,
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
        assert!(txt.contains(&panel_footer()), "{txt}");
        // el texto de la pasada aparece tal cual, sin reescribir
        assert!(txt.contains("— modo ESCANEO"), "{txt}");
        // y cuando no cabe, se anuncia cuántas líneas quedaron arriba
        let muchas: Vec<String> = (0..40).map(|i| format!("línea {i}")).collect();
        let est2 = PanelState {
            tick: Some(tick(1)),
            notes: muchas,
            cancelled: false,
        };
        let v2 = panel_lines(&est2, "x", Duration::from_secs(1), 21, 75, (0, 100));
        let txt2 = v2.join("\n");
        assert!(txt2.contains("30 more lines above"), "{txt2}");
        assert!(!txt2.contains("línea 29"), "lo que no cabe no se pinta: {txt2}");
        assert!(txt2.contains("línea 39"), "lo último sí: {txt2}");
        assert!(txt2.contains(&panel_footer()), "el pie sigue ahí aunque desborden: {txt2}");
    }

    #[test]
    fn cancelar_se_anuncia_sin_inventar_un_final() {
        let est = PanelState {
            tick: Some(tick(10)),
            notes: vec![],
            cancelled: true,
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
        let est = PanelState {
            tick: Some(PanelTick {
                sector: 210_755,
                stats: EngineStats {
                    scanned: 210_755,
                    ..Default::default()
                },
                cells,
            }),
            notes: (0..30).map(|i| format!("nota {i}")).collect(),
            cancelled: false,
        };
        let (w, h) = (78u16, 24u16);
        let cuerpo = layout::body_rows(h);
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
        assert!(txt.contains(&panel_footer()), "el pie va dentro del frame: {txt}");
        assert!(txt.contains("more lines above"), "y dice cuántas notas quedaron fuera: {txt}");
        assert!(
            !txt.contains("the terminal is short"),
            "el panel se compone para caber: el frame no sacrifica nada: {txt}"
        );
    }

    #[test]
    fn la_pausa_muestra_el_menu_normativo_sin_declarar_el_final() {
        let est = PanelState {
            tick: Some(tick(4_120)),
            notes: vec!["— modo ESCANEO".into()],
            cancelled: false,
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
        assert!(txt.contains(&pause_footer()), "el pie de la pausa: {txt}");
        // pausar no es terminar: nada del panel puede insinuar un cierre
        assert!(!txt.contains("completed"), "{txt}");
        assert!(!txt.contains("PASE ABORTADO"), "el aviso lo escribe el motor: {txt}");
    }

    #[test]
    fn la_pausa_cabe_en_la_terminal_con_sus_cinco_opciones() {
        let est = PanelState {
            tick: Some(tick(210_755)),
            notes: (0..30).map(|i| format!("nota {i}")).collect(),
            cancelled: false,
        };
        let (w, h) = (78u16, 24u16);
        let cuerpo = layout::body_rows(h);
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
        assert!(txt.contains(&pause_footer()), "{txt}");
    }

    #[test]
    fn las_estadisticas_de_la_pausa_salen_de_lo_que_el_motor_mide() {
        let est = PanelState {
            tick: Some(tick(4_120)),
            notes: vec![],
            cancelled: false,
        };
        let txt = stats_lines(&est, 21, 75, (0, 6_000)).join("\n");
        assert!(txt.contains("inspected 4120"), "{txt}");
        assert!(txt.contains("healthy 4118"), "{txt}");
        assert!(txt.contains("unreadable 2"), "{txt}");
        assert!(txt.contains("T1 3"), "{txt}");
        assert!(txt.contains("recovered 1"), "{txt}");
        assert!(txt.contains("durability: 4 flushes (12 ms"), "{txt}");
        // sin tick todavía no hay estadísticas que inventar
        let vacio = PanelState::default();
        let txt2 = stats_lines(&vacio, 21, 75, (0, 100)).join("\n");
        assert!(txt2.contains("has not measured anything"), "{txt2}");
    }
}
