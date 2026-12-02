// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 TuckerDS
//! Menú de texto degradado (sucesor del `menu::run` 0.7.0): pinta en texto
//! plano la MISMA máquina de estados de la interfaz viva (`menucore::app`) y
//! lanza el motor exactamente por las mismas rutas que el CLI y que el menú
//! anterior: `process_run` con el mismo `RunMode` y los mismos `CommonOpts`.
//!
//! Lo que NO cambia (spec 003): llamadas al motor, puertas y confirmaciones
//! (palabras tecleadas por stdin), gramática log/mapfile/state, reanudación
//! por detección y checkpoint al salir. Lo que SÍ moderniza: jerarquía
//! simple/experto, selector de objetivo alcanzable con `o`, panel de
//! lanzamiento con el ajuste que realmente se aplica, y salida con `0`/`q`.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::engine::RunMode;
use crate::log::{DiskLog, Flag, PanelStats, Record};
use crate::source::{list_native_disks, MediaKind, NativeDisk, SectorSource};
use crate::state::{
    load_pending, list_pending, resume_note, resume_plan, state_path, Checkpoint, ResumePlan,
};
use crate::{process_run, CommonOpts};

use super::app::{Action, AppState, Group, Key, MapasItem, Screen, SmartItem, Transition};
use super::model::{self, Objective};

/// 1 Mb = 1048576 B / 512 B por sector. Los rangos aceptan sufijo M/m para
/// megabytes (equivale a ×2048 sectores).
pub const SECTORS_PER_MB: u64 = 1048576 / 512; // 2048

/// Celdas del mapa visual de una unidad.
const MAP_CELLS: usize = 0x208;

// ---------- entrada ----------

/// Lee una línea (sin CRLF). None en EOF (p. ej. stdin cerrado) ⇒ salida limpia.
fn ask(reader: &mut dyn BufRead, prompt: &str) -> Option<String> {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            while line.ends_with('\n') || line.ends_with('\r') {
                line.pop();
            }
            Some(line)
        }
    }
}

/// Sector dado como número o Mb con sufijo M/m (×2048); saturado al total.
fn parse_sector(s: &str, total: u64) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(mb) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        let mb: u64 = mb.trim().parse().ok()?;
        return Some(mb.saturating_mul(SECTORS_PER_MB).min(total));
    }
    let v: u64 = s.parse().ok()?;
    Some(v.min(total))
}

fn ask_sector(reader: &mut dyn BufRead, prompt: &str, default: u64, total: u64) -> Option<u64> {
    match ask(reader, prompt) {
        None => None,
        Some(l) if l.trim().is_empty() => Some(default),
        Some(l) => match parse_sector(&l, total) {
            Some(v) => Some(v),
            None => {
                println!("valor inválido: {l}");
                None
            }
        },
    }
}

/// Convierte la línea leída en la tecla de la máquina: número → Num,
/// una letra → Char, línea vacía → Enter, «esc» → Esc.
fn key_from_line(line: &str) -> Key {
    let s = line.trim();
    if s.is_empty() {
        return Key::Enter;
    }
    if s.eq_ignore_ascii_case("esc") {
        return Key::Esc;
    }
    if let Ok(n) = s.parse::<u8>() {
        return Key::Num(n);
    }
    if let Some(c) = s.chars().next() {
        return Key::Char(c.to_ascii_lowercase());
    }
    Key::Char('?')
}

// ---------- objetivo activo ----------

/// Contexto del objetivo abierto: lo que el menú 0.7.0 guardaba en sus
/// variables de bucle, ahora explícito.
struct Ctx {
    target: Objective,
    total: u32,
    media: MediaKind,
    dev_path: Option<PathBuf>,
    pending: Option<Checkpoint>,
}

/// Abre el objetivo (lectura), deriva la unidad de registros como el menú de
/// siempre y carga el checkpoint pendiente. Imprime la ficha y los avisos.
fn open_ctx(o: &mut CommonOpts, target: &Objective) -> Result<Ctx, ExitCode> {
    if !o.id_explicit {
        if let Objective::Raw(p) = &target {
            if let Some(n) = model::raw_unit_number(p) {
                o.id = n;
            }
        }
    }
    let (display, src) = match target.open(false) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error abriendo la unidad: {e}");
            return Err(ExitCode::from(1));
        }
    };
    let media = src.media();
    println!("{display}: {} sectores (medio: {})", src.sector_count(), media.label());
    if matches!(target, Objective::Raw(_)) {
        println!("(aviso) para reparar/regenerar hace falta acceso exclusivo: desmonta los volúmenes del disco; algunos puentes USB o NVMe internos pueden limitar el acceso directo.");
    } else {
        println!("(aviso gate G) imagen de archivo: se trabaja sobre la copia; ninguna reparación toca el disco físico del que salió.");
    }
    let total = src.sector_count().min(u32::MAX as u64) as u32;
    if total == 0 {
        eprintln!("error: la unidad reporta 0 sectores (tamaño no fiable)");
        return Err(ExitCode::from(1));
    }
    let dev_path = target.raw_path();
    let pending = match load_pending(&o.log_dir, o.id) {
        Ok(cp) => cp,
        Err(e) => {
            eprintln!(
                "aviso: no se pudo leer {}: {e}",
                state_path(&o.log_dir, o.id).display()
            );
            None
        }
    };
    if let Some(cp) = &pending {
        if resume_plan(cp, cp.mode, total as u64).is_some() {
            println!("Hay una pasada {}", resume_note(cp));
        } else {
            println!(
                "(checkpoint {}, pero ya no deja sectores pendientes en este disco)",
                resume_note(cp)
            );
        }
    }
    Ok(Ctx {
        target: target.clone(),
        total,
        media,
        dev_path,
        pending,
    })
}

/// El menú delega en `process_run` exactamente como el CLI: trabaja por
/// rangos continuos y nunca aporta plan quirúrgico. (Espeja la firma del
/// motor, de ahí el permiso de argumentos.)
#[allow(clippy::too_many_arguments)]
fn process_run_menu(
    src: &mut dyn SectorSource,
    display: &str,
    dev_path: Option<&Path>,
    o: &CommonOpts,
    start: u32,
    end: u32,
    mode: RunMode,
    prev: Option<&Checkpoint>,
) -> ExitCode {
    process_run(src, display, dev_path, o, start, end, mode, prev, None)
}

fn print_native_disks() -> Vec<NativeDisk> {
    let disks = list_native_disks();
    if disks.is_empty() {
        println!("(no se detectaron discos nativos accesibles — ¿falta root/admin?)");
        return disks;
    }
    println!("Unidades nativas detectadas (se requiere root/admin para reparar):");
    for (i, d) in disks.iter().enumerate() {
        println!(
            "  [{}] {:>14}  {:>12}  {}",
            i + 1,
            d.label,
            format_size(d.sectors),
            d.media.label()
        );
    }
    disks
}

/// Tamaño humano a partir de sectores (para el listado de unidades).
fn format_size(sectors: u64) -> String {
    let mb = sectors >> 11;
    if mb < 0x2800 {
        format!("{mb} Mb")
    } else {
        format!("{} Gb", mb >> 10)
    }
}

// ---------- acciones y panel de lanzamiento ----------

fn action_label(a: Action) -> &'static str {
    match a {
        Action::Repair => "escanear y reparar",
        Action::Scan => "solo escanear",
        Action::Refresh => "refrescar sectores lentos",
        Action::Regenerate => "regenerar rango",
        Action::Prescan => "prescan",
        Action::Speedtest => "speedtest",
        Action::Rescue => "rescate a imagen",
        Action::Clone => "clonación",
        Action::Recover => "recuperar desde la imagen",
        Action::Testwrite => "battery multipatrón",
        Action::Sanitize => "sanitize",
        Action::Surfmap => "mapa de superficie",
        Action::Reanudar => "reanudar pasada interrumpida",
    }
}

/// Acción → modo del motor (Reanudar toma el modo del checkpoint). Idéntico
/// al despacho de verbos del CLI.
fn mode_of_action(a: Action, cp: Option<&Checkpoint>) -> Option<RunMode> {
    match a {
        Action::Repair => Some(RunMode::Repair),
        Action::Scan => Some(RunMode::Scan),
        Action::Refresh => Some(RunMode::Refresh),
        Action::Regenerate => Some(RunMode::Regenerate),
        Action::Testwrite => Some(RunMode::TestWrite),
        Action::Reanudar => Some(cp?.mode),
        _ => None,
    }
}

/// Panel de lanzamiento: objetivo, ajuste que REALMENTE se aplica (con los
/// motivos de cada puerta) y cómo ejecutar. Las advertencias fuertes de cada
/// modo se muestran aquí, igual que en el menú 0.7.0.
fn draw_launch(state: &AppState, ctx: &Ctx, o: &CommonOpts, a: Action) {
    println!();
    println!("── PANEL DE LANZAMIENTO · {} ──", action_label(a));
    println!(
        "Objetivo: {} — {} sectores · {}",
        ctx.target.path().display(),
        ctx.total,
        ctx.media.label()
    );
    println!("Ajuste que SE APLICA realmente a esta pasada:");
    println!(
        "  barrido bulk       {} sectores/lectura (128/256/512/1024)",
        o.bulk.unwrap_or(state.ajuste.bulk)
    );
    println!(
        "  prefetch           {} (en barrido secuencial sano no aporta)",
        if o.no_prefetch { "OFF" } else { "ON" }
    );
    match ctx.media {
        MediaKind::Ssd => println!(
            "  paralelismo jobs   {} · sólido DETECTADO (techo 4; sin flag el motor usa 2)",
            o.jobs.map(|j| j.to_string()).unwrap_or_else(|| "2".into())
        ),
        MediaKind::Hdd => println!("  paralelismo jobs   OFF · medio mecánico (varias hebras solo disputan el cabezal)"),
        MediaKind::Unknown => println!("  paralelismo jobs   OFF · sólido no DETECTADO (la puerta es del motor, no de la interfaz)"),
    }
    println!("  durabilidad        fsync al cerrar mapa y estado (garantía del motor, siempre)");
    println!(
        "  verificación       {} (degrada honestamente si el medio no la expone)",
        if o.verify { "ON" } else { "OFF" }
    );
    println!(
        "  prescan            {} por defecto en escaneo",
        if o.no_prescan { "OFF (--no-prescan)" } else { "ON" }
    );
    match a {
        Action::Refresh => {
            println!();
            println!("Refrescar relee cada sector lento y reescribe sus MISMOS bytes para forzar su reasignación.");
            println!("Solo toca sectores lentos o dañados (cualquier banda de latencia); los sanos no se escriben.");
            println!("(Con --backup DIR guardas una copia previa de cada sector tocado.)");
        }
        Action::Regenerate => {
            println!();
            println!("Atención: este modo necesita acceso exclusivo al disco.");
            println!("Regenerar todos los sectores puede tardar mucho tiempo.");
            println!("No lo uses si el disco contiene datos importantes sin copia de seguridad.");
        }
        Action::Testwrite => {
            println!();
            println!("Battery multipatrón: escribe 0x00, 0xAA, 0x55 y 0xFF en cada sector del rango,");
            println!("relee y compara cada patrón, y al final restaura el contenido original (verificándolo).");
            println!("Discrimina ilegibles (B), ruta de escritura mala (W) y sectores marginales (M):");
            println!("escriben y restauran bien, pero fallan con algún patrón — sanos hoy, sospechosos mañana.");
            println!("Nunca corre sobre un disco montado; los ilegibles no se escriben sin --allow-data-loss.");
            println!("(†: para ejecutar hay que teclear la palabra ESCRIBIR)");
        }
        Action::Reanudar => {
            if let Some(cp) = &ctx.pending {
                println!();
                println!("Reanudando: {}", resume_note(cp));
            }
        }
        _ => {}
    }
    println!("Enter: ejecutar · Esc: volver · o: cambiar objetivo");
}

// ---------- ejecución de la pasada ----------

/// Pipeline idéntico al bucle 0.7.0: oferta de reanudación → rango → apertura
/// en modo escritura → `process_run` → relectura del checkpoint.
fn run_pipeline(
    reader: &mut dyn BufRead,
    o: &mut CommonOpts,
    ctx: &mut Ctx,
    action: Action,
    ssd_wear_ok: bool,
) -> bool {
    // Reanudar: el checkpoint manda (unidad y modo).
    let cp = if action == Action::Reanudar {
        let unit = o.id;
        match load_pending(&o.log_dir, unit) {
            Ok(Some(cp)) => Some(cp),
            _ => {
                println!("no hay checkpoint pendiente para reanudar en esta unidad");
                return false;
            }
        }
    } else {
        None
    };
    let mode = match mode_of_action(action, cp.as_ref()) {
        Some(m) => m,
        None => {
            println!("esa acción se lanza desde la CLI (todavía no desde el menú de texto)");
            return false;
        }
    };
    // Puertas y advertencias del modo (paridad 0.7.0).
    if mode == RunMode::Regenerate {
        if ctx.media == MediaKind::Ssd && !ssd_wear_ok {
            println!("Bloqueado: el medio es sólido (SSD/NVMe). Regenerar páginas sanas consume ciclos P/E de toda la NAND sin beneficio.");
            println!("(Si aun así quieres continuar, relanza el menú con --ssd-wear-ok.)");
            return false;
        }
        if ctx.media == MediaKind::Ssd {
            println!("Advertencia: el medio es sólido; --ssd-wear-ok acepta explícitamente ese desgaste.");
        } else if ctx.media == MediaKind::Unknown {
            println!("No se pudo confirmar el tipo de medio: si fuera un SSD, regenerar desgastaría la NAND sin ningún beneficio.");
        }
        match ask(reader, "¿Continuar? (y/N): ") {
            Some(l) if l.trim().eq_ignore_ascii_case("y") => {}
            _ => return false,
        }
    }
    // Oferta de reanudación solo si el checkpoint corresponde a este modo.
    let mut resume_from: Option<ResumePlan> = None;
    let mut prev: Option<Checkpoint> = None;
    let cp_oferta: Option<Checkpoint> = match action {
        Action::Reanudar => cp.clone(),
        _ => ctx.pending.clone(),
    };
    if let Some(cp) = cp_oferta {
        if let Some(plan) = resume_plan(&cp, mode, ctx.total as u64) {
            println!("Pasada {}", resume_note(&cp));
            let reanudar = if action == Action::Reanudar {
                true // el usuario ya eligió reanudar
            } else {
                match ask(reader, "¿Reanudar esa pasada? (Y/n): ") {
                    Some(l) => l.trim().is_empty() || l.trim().eq_ignore_ascii_case("y"),
                    None => false,
                }
            };
            if reanudar {
                resume_from = Some(plan);
                prev = Some(cp.clone());
            } else {
                println!("Empezando de cero: el checkpoint anterior se reemplaza conforme avance la pasada nueva.");
            }
        }
    }
    // Rango: el del checkpoint si se reanuda; si no, el fijado por
    // --start/--end o preguntado (número o Mb con 'M').
    let total64 = ctx.total as u64;
    let (start, end) = match resume_from {
        Some(p) => (p.start as u64, p.end as u64),
        None => {
            if o.start != 0 || o.end.is_some() {
                let e = o.end.map(|e| (e as u64).min(total64)).unwrap_or(total64);
                (o.start as u64, e)
            } else {
                let start = match ask_sector(reader, "primer sector (vacío = 0, Mb con 'M'): ", 0, total64) {
                    Some(v) => v,
                    None => return false,
                };
                let end = match ask_sector(
                    reader,
                    "último sector exclusivo (vacío = total, Mb con 'M'): ",
                    total64,
                    total64,
                ) {
                    Some(v) => v,
                    None => return false,
                };
                (start, end)
            }
        }
    };
    if start >= end {
        println!("rango vacío (start={start} end={end}, total={})", ctx.total);
        return false;
    }
    let write_mode = mode != RunMode::Scan;
    let (display, mut src) = match ctx.target.open(write_mode) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error abriendo la unidad: {e}");
            return false;
        }
    };
    // Reanudar implica preservar el histórico de la cadena de logs (misma
    // regla que el CLI con --resume). El clone por pasada evita que el
    // merge se propague a las pasadas siguientes del menú.
    let oo = if prev.is_some() {
        CommonOpts {
            merge: true,
            ..o.clone()
        }
    } else {
        o.clone()
    };
    let code = process_run_menu(
        &mut *src,
        &display,
        ctx.dev_path.as_deref(),
        &oo,
        start as u32,
        end as u32,
        mode,
        prev.as_ref(),
    );
    if code != ExitCode::SUCCESS {
        println!("(la pasada terminó con error o fue interrumpida; el menú continúa)");
    }
    // El checkpoint cambia con cada pasada (se borra al completar y se
    // actualiza al abortar): se relee para la próxima oferta.
    ctx.pending = load_pending(&o.log_dir, o.id).ok().flatten();
    true
}

// ---------- forense de solo lectura (paridad de las opciones f/r) ----------

fn run_fs_view(o: &CommonOpts) {
    let mut args: Vec<String> = vec!["status".into()];
    if let Some(p) = &o.image {
        args.push(p.display().to_string());
    }
    if let Some(n) = o.raw {
        args.extend_from_slice(&["--raw".into(), n.to_string()]);
    }
    if let Some(p) = &o.dev {
        args.extend_from_slice(&["--dev".into(), p.display().to_string()]);
    }
    if let Some(m) = &o.map_path {
        args.extend_from_slice(&["--map".into(), m.display().to_string()]);
    }
    let _ = crate::fsops::cli_fs(&args);
}

fn run_recover_view(reader: &mut dyn BufRead, o: &CommonOpts) {
    let Some(p) = &o.image else {
        println!("recover trabaja sobre una imagen .raw; el menú apunta a un medio crudo");
        return;
    };
    let Some(m) = &o.map_path else {
        println!("recover necesita el mapfile de la pasada (--map): sin mapa no hay reconstrucción honesta");
        return;
    };
    let Some(out) = ask(reader, "directorio de salida para lo recuperado: ") else {
        return;
    };
    let out = out.trim();
    if out.is_empty() {
        return;
    }
    let _ = crate::recover::cli_recover(&[
        p.display().to_string(),
        "--map".into(),
        m.display().to_string(),
        "--out".into(),
        out.to_string(),
    ]);
}

// ---------- panel de estadísticas por unidad ----------

/// Una entrada del mapa de unidades: archivo DISK*.LOG (o legacy HDD*.LOG)
/// del directorio de registros.
struct MapEntry {
    unit: u32,
    path: PathBuf,
    log: DiskLog,
}

fn drive_map(dir: &Path) -> io::Result<Vec<MapEntry>> {
    let mut out = Vec::new();
    if dir.is_dir() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };
            // Solo los .LOG activos (los rotados .001-.005 quedan fuera);
            // se aceptan también los nombres legacy para importar históricos.
            let num = name
                .strip_prefix("DISK")
                .or_else(|| name.strip_prefix("HDD"))
                .and_then(|r| r.strip_suffix(".LOG"));
            if let Some(num) = num {
                if let Ok(n) = num.parse::<u32>() {
                    let bytes = fs::read(&path)?;
                    if let Ok(log) = DiskLog::parse(&bytes) {
                        out.push(MapEntry {
                            unit: n,
                            path,
                            log,
                        });
                    }
                }
            }
        }
    }
    out.sort_by_key(|e| e.unit);
    Ok(out)
}

/// Mapa visual del estado de una unidad: 520 celdas '░'; los glifos B/R y las
/// bandas de lentitud T/U/V/D (legacy A/N→B, C/D→R, P→X) se pintan por
/// corrida; R y B mandan sobre las bandas, y entre bandas manda la peor
/// . El span S…L pinta '█' solo donde la celda aún está '░'.
/// span = (fin−inicio)/520.
fn render_map(span_start: u64, span_end: u64, records: &[Record]) -> Vec<char> {
    let mut cells = vec!['\u{2591}'; MAP_CELLS];
    let span = span_end.saturating_sub(span_start);
    if span == 0 {
        return cells;
    }
    let cell_span = span.div_ceil(MAP_CELLS as u64);
    let idx = |sec: u64| (((sec - span_start) / cell_span).min(MAP_CELLS as u64 - 1)) as usize;
    // Severidad de las marcas de lentitud  : ░ < T < U < V < D;
    // B/R/Escanado mandan sobre todas ellas.
    let rank = |c: char| -> u8 {
        match c {
            '\u{2591}' => 0,
            'T' => 1,
            'U' => 2,
            'V' => 3,
            'D' => 4,
            _ => 9,
        }
    };
    for r in records {
        let (lo, hi) = (idx(r.sector as u64), idx(r.end() as u64));
        match r.flag.canonical() {
            Flag::R => {
                for cell in &mut cells[lo..=hi] {
                    *cell = 'R';
                }
            }
            Flag::B => {
                for cell in &mut cells[lo..=hi] {
                    if *cell != 'R' {
                        *cell = 'B';
                    }
                }
            }
            f @ (Flag::X | Flag::T | Flag::U | Flag::V) => {
                let (glyph, rk) = match f {
                    Flag::T => ('T', 1u8),
                    Flag::U => ('U', 2),
                    Flag::V => ('V', 3),
                    _ => ('D', 4), // X: la peor banda T4 (glifo clásico 'D')
                };
                for cell in &mut cells[lo..=hi] {
                    if rank(*cell) < rk {
                        *cell = glyph;
                    }
                }
            }
            _ => {}
        }
    }
    for cell in &mut cells[idx(span_start)..=idx(span_end - 1)] {
        if *cell == '\u{2591}' {
            *cell = '\u{2588}'; // '█' escaneado, solo si aún '░'
        }
    }
    cells
}

fn statistics(reader: &mut dyn BufRead, o: &CommonOpts) {
    let entries = match drive_map(&o.log_dir) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error leyendo {}: {e}", o.log_dir.display());
            return;
        }
    };
    if entries.is_empty() {
        println!(
            "El mapa de unidades está vacío: no hay DISK*.LOG en {}",
            o.log_dir.display()
        );
        return;
    }
    for e in &entries {
        println!();
        println!("Estadísticas — unidad {}", e.unit);
        // El log registro solo anomalías + bordes S/L. Con L la pasada está
        // cerrada y el span es exacto; sin L (pasada interrumpida) solo se
        // conoce el arranque y las anomalías registradas hasta la pausa.
        if let Some((s, en, closed)) = crate::log::scan_extent(&e.log) {
            if closed {
                println!("Escaneados {} sectores [{s}..{en})", en - s);
            } else {
                println!(
                    "Pasada interrumpida: sin marcador de cierre (L); rango iniciado en {s}, anomalías registradas hasta {}",
                    en - 1
                );
            }
            println!(
                "Mapa: ░ sin escanear · █ escaneado · T/U/V lentos por banda · D muy lento · R recuperado · B dañado"
            );
            for chunk in render_map(s, en, &e.log.records).chunks(104) {
                println!("|{}|", chunk.iter().collect::<String>());
            }
        }
        let ps = PanelStats::from_records(&e.log.records);
        println!("{} sectores dañados persistentes", ps.remain_bad);
        println!("{} sectores recuperados", ps.ever_recovered);
        let lento = ps.delays + ps.slow1 + ps.slow2 + ps.slow3;
        if lento > 0 {
            println!(
                "{} sectores lentos registrados (T1 {} · T2 {} · T3 {} · T4 {})",
                lento, ps.slow1, ps.slow2, ps.slow3, ps.delays
            );
        }
        if let Some(when) = crate::log::log_created(&e.log.raw_footer) {
            println!("Última pasada registrada: {when}");
        }
    }
    // los checkpoints pendientes también se ven aquí, para que
    // el usuario sepa en qué unidad hay una pasada interrumpida que reanudar.
    let pend = list_pending(&o.log_dir);
    if !pend.is_empty() {
        println!();
        println!("Pasadas interrumpidas (checkpoint):");
        for (unit, cp) in &pend {
            println!("  unidad {}: {}", unit, resume_note(cp));
        }
    }
    loop {
        println!();
        println!("1. Listar sectores escaneados");
        println!("2. Listar sectores dañados");
        println!("3. Listar sectores recuperados");
        println!("4. Listar sectores lentos por banda");
        println!("5. Borrar estadísticas y checkpoints del mapa de unidades");
        println!("6. Volver");
        let choice = match ask(reader, "Estadísticas [1-6]: ") {
            Some(c) => c,
            None => return,
        };
        match choice.trim() {
            "1" => list_flag(&entries, &[Flag::S, Flag::L]),
            "2" => list_flag(&entries, &[Flag::B]),
            "3" => list_flag(&entries, &[Flag::R]),
            "4" => list_flag(&entries, &[Flag::T, Flag::U, Flag::V, Flag::X]),
            "5" => {
                let ok = match ask(
                    reader,
                    "¿Borrar DISK*.LOG y sus checkpoints DISKn.state (se conservan las copias rotadas .001-.005)? (y/N): ",
                ) {
                    Some(l) => l.trim().eq_ignore_ascii_case("y"),
                    None => return,
                };
                if ok {
                    for e in &entries {
                        if let Err(err) = fs::remove_file(&e.path) {
                            eprintln!("error borrando {}: {err}", e.path.display());
                        }
                    }
                    // Un checkpoint sin su log parcial no tiene sentido: la
                    // reanudación perdería los flags ya registrados.
                    for (unit, _) in list_pending(&o.log_dir) {
                        Checkpoint::remove(&state_path(&o.log_dir, unit));
                    }
                    println!("Estadísticas y checkpoints borrados.");
                    return;
                }
            }
            "6" => return,
            _ => println!("entrada inválida (usa 1-6)"),
        }
    }
}

fn list_flag(entries: &[MapEntry], flags: &[Flag]) {
    for e in entries {
        let mut n = 0usize;
        for r in &e.log.records {
            if flags.contains(&r.flag) {
                println!("unidad {}: {}", e.unit, r.render_line());
                n += 1;
            }
        }
        if n == 0 {
            let letters: String = flags.iter().map(|f| f.char()).collect();
            println!("unidad {}: sin registros [{}]", e.unit, letters);
        }
    }
}

// ---------- renderers de pantalla ----------

fn draw_header(ctx: &Ctx) {
    println!(
        "regrow · objetivo {} · {} · [o]bjetivo [q]salir",
        ctx.target.path().display(),
        ctx.media.label()
    );
}

fn draw_home_simple() {
    println!();
    println!("MENÚ SIMPLE");
    println!(" 1. Escanear y reparar");
    println!(" 2. Solo escanear");
    println!(" 3. Regenerar rango (con las advertencias del original)");
    println!(" 4. Estado y estadísticas");
    println!(" 5. Reanudar donde quedó");
    println!(" 9. Modo experto");
    println!(" 0. Salir (checkpoint garantizado)");
}

fn draw_home_expert() {
    println!();
    println!("MENÚ EXPERTO");
    println!(" 1. Pasadas (scan · repair · refresh · regenerate · prescan · speedtest)");
    println!(" 2. Rescate / copia (llega con el panel de lanzamiento †)");
    println!(" 3. Forense (solo lectura): capa lógica fs · recuperar desde imagen");
    println!(" 4. Mapas y visualización (llega con la interfaz viva)");
    println!(" 5. Medio (llega con la interfaz viva)");
    println!(" 6. Ajuste de la pasada");
    println!(" 7. Islotes (llega con el mapa derivado M17)");
    println!(" 9. Modo simple");
    println!(" 0. Salir (checkpoint garantizado)");
}

fn draw_group(g: Group) {
    println!();
    match g {
        Group::Pasadas => {
            println!("GRUPO · PASADAS");
            println!(" 1. Solo escanear");
            println!(" 2. Escanear y reparar");
            println!(" 3. Refrescar sectores lentos");
            println!(" 4. Regenerar rango");
            println!(" 5. Prescan (por ahora desde la CLI)");
            println!(" 6. Speedtest (por ahora desde la CLI)");
        }
        Group::Rescate => {
            println!("GRUPO · RESCATE / COPIA");
            println!(" (el lanzamiento rescue/clone llega con el panel † de la spec;");
            println!("  por ahora: `regrow rescue …` / `regrow clone …` desde la CLI)");
        }
        Group::Forense => {
            println!("GRUPO · FORENSE (solo lectura)");
            println!(" 1. Ver capa lógica sin montar (fs status: firmas, layout y estado según el mapa)");
            println!(" 2. Recuperar desde la imagen (recover guiado por metadatos y tallado de último recurso: escribe solo en un directorio de salida; la imagen queda intacta)");
        }
        Group::Mapas => {
            println!("GRUPO · MAPAS Y VISUALIZACIÓN");
            println!(" (stats/diff/export/import/surfmap: por ahora desde la CLI `regrow maps …`)");
        }
        Group::Medio => {
            println!("GRUPO · MEDIO");
            println!(" 1. SMART (llega con la interfaz viva)");
            println!(" 2. Selftest (llega con la interfaz viva)");
            println!(" 3. Battery multipatrón († ESCRIBIR: escribe 00/AA/55/FF y restaura)");
            println!(" 4. Sanitize († BORRAR: llega con la interfaz viva; por ahora desde la CLI)");
        }
    }
    println!("Esc: volver");
}

fn draw_objetivo(state: &AppState) {
    println!();
    println!("SELECCIÓN DE OBJETIVO (Enter o Esc en cualquier pantalla vuelve aquí con 'o')");
    for (i, m) in state.objetivos.iter().enumerate() {
        let sel = if i == state.objetivo { "▶ " } else { "  " };
        let gate = if m.gate_image() { " · imagen: aviso (gate G)" } else { "" };
        let resume = if m.resumable { " · reanudable" } else { "" };
        println!(
            "{sel}{}. {} — {} · {}{}{}",
            i + 1,
            m.path.display(),
            m.sectors.map(|s| s.to_string()).unwrap_or_else(|| "?".into()),
            m.media.label(),
            gate,
            resume
        );
    }
    println!("(r + ruta para un objetivo explicito · Esc volver al menú)");
}

fn draw_reanudar(state: &AppState) {
    println!();
    println!("REANUDAR · checkpoints detectados");
    if state.pendientes.is_empty() {
        println!("(no hay pasadas interrumpidas pendientes)");
    }
    for (i, p) in state.pendientes.iter().enumerate() {
        println!(
            " {}. unidad {} · {}",
            i + 1,
            p.unit,
            action_label(p.accion)
        );
    }
    println!("número elegir · Esc volver");
}

fn draw_ajuste(state: &AppState) {
    println!();
    println!("AJUSTE DE LA PASADA (lo que ves es lo que se aplica)");
    println!(" 1. barrido bulk [{}] — números válidos 128/256/512/1024", state.ajuste.bulk);
    println!(" 2. prefetch [{}] (edición completa llega con el panel de ajuste)", if state.ajuste.prefetch { "ON" } else { "OFF" });
    println!(" 3. jobs [{}] · la puerta la decide el motor según el medio", state.ajuste.jobs.map(|j| j.to_string()).unwrap_or_else(|| "OFF".into()));
    println!(" 4. durabilidad [auto] · fsync→mapfile SIEMPRE antes de informar");
    println!(" 5. verificación [{}] (se activa con --verify; degrada si el medio no la expone)", if state.ajuste.verify { "ON" } else { "OFF" });
    println!(" 6. bloque [{}] · reintentos [{}] — solo rescue/clone", state.ajuste.bloque, state.ajuste.reintentos);
    println!(" 7. ventana [{}] (vacío = mapa completo)", match state.ajuste.ventana {
        Some((s, e)) => format!("{s}..{e}"),
        None => "—".into(),
    });
    println!("(por ahora editable en texto: «1 256» para el bulk; el resto desde la CLI)");
    println!("Esc aplica y vuelve");
}

// ---------- bucle principal ----------

pub fn run(o: &CommonOpts) -> ExitCode {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    run_with(&mut reader, o)
}

fn run_with(reader: &mut dyn BufRead, o0: &CommonOpts) -> ExitCode {
    let mut o = o0.clone();
    // Objetivo inicial: el fijado por argumentos, o el selector de siempre.
    let initial = match model::from_opts(&o) {
        Some(t) => t,
        None => {
            let disks = print_native_disks();
            match ask(reader, "unidad: [nº de la lista], número de disco, /dev/… o imagen de archivo: ") {
                Some(line) => match model::resolve_objective(&line, &disks) {
                    Some(t) => t,
                    None => {
                        eprintln!("unidad no reconocida: {line}");
                        return ExitCode::from(1);
                    }
                },
                None => return ExitCode::SUCCESS,
            }
        }
    };
    let mut ctx = match open_ctx(&mut o, &initial) {
        Ok(c) => c,
        Err(code) => return code,
    };

    let mut state = AppState::nuevo(vec![], pendientes_from(&o));
    if model::from_opts(o0).is_some() {
        // objetivo pre-fijado por argumentos: entrada directa al menú (igual que hoy)
        state.ir_a_casa();
    }
    state.objetivos = objetivos_for(&o, &ctx);

    loop {
        match state.screen {
            Screen::Objetivo => {
                state.objetivos = objetivos_for(&o, &ctx);
                draw_objetivo(&state);
                let line = match ask(reader, "Elige (o r + ruta): ") {
                    Some(l) => l,
                    None => return ExitCode::SUCCESS,
                };
                let key = key_from_line(&line);
                if key == Key::Char('r') {
                    match ask(reader, "ruta cruda o imagen: ") {
                        Some(line) => match model::parse_objective(&line) {
                            Some(t) => try_change_target(reader, &mut o, &mut ctx, t),
                            None => println!("unidad no reconocida: {line}"),
                        },
                        None => return ExitCode::SUCCESS,
                    }
                    continue;
                }
                let before = state.objetivo;
                let tr = state.next(key);
                if matches!(tr, Transition::Salir) {
                    return ExitCode::SUCCESS;
                }
                if matches!(tr, Transition::Volver) && state.objetivo != before {
                    let sel = state.objetivos[state.objetivo].objective.clone();
                    try_change_target(reader, &mut o, &mut ctx, sel);
                }
            }
            Screen::HomeSimple | Screen::HomeExpert => {
                draw_header(&ctx);
                if state.screen == Screen::HomeSimple {
                    draw_home_simple();
                } else {
                    draw_home_expert();
                }
                let line = match ask(reader, "Elige: ") {
                    Some(l) => l,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key_from_line(&line));
                if matches!(tr, Transition::Salir) {
                    return ExitCode::SUCCESS;
                }
                if tr == Transition::Nada && !line.trim().is_empty() {
                    println!("opción inválida");
                }
            }
            Screen::Group(g) => {
                draw_header(&ctx);
                draw_group(g);
                let line = match ask(reader, "Elige: ") {
                    Some(l) => l,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key_from_line(&line));
                if matches!(tr, Transition::Salir) {
                    return ExitCode::SUCCESS;
                }
                if tr == Transition::Nada && !line.trim().is_empty() {
                    println!("opción inválida");
                }
            }
            Screen::Launch(a) => {
                draw_header(&ctx);
                draw_launch(&state, &ctx, &o, a);
                let line = match ask(reader, "Enter ejecutar · Esc volver: ") {
                    Some(l) => l,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key_from_line(&line));
                match tr {
                    Transition::Ejecutar(a2) => {
                        launch_action(reader, &mut o, &mut ctx, &mut state, a2);
                    }
                    Transition::PedirPalabra { accion: _, es, en } => {
                        let prompt = format!("para ejecutar, teclee {es} (o {en}): ");
                        let Some(word) = ask(reader, &prompt) else {
                            return ExitCode::SUCCESS;
                        };
                        match state.confirmar(&word) {
                            Transition::Ejecutar(a2) => {
                                launch_action(reader, &mut o, &mut ctx, &mut state, a2)
                            }
                            _ => println!("confirmación no recibida; la acción NO se ejecutó"),
                        }
                    }
                    Transition::PedirSobreescritura(_) => {
                        let Some(ans) = ask(reader, "la imagen destino ya existe: ¿sobrescribir? (y/N): ") else {
                            return ExitCode::SUCCESS;
                        };
                        let yes = ans.trim().eq_ignore_ascii_case("y");
                        if let Transition::Ejecutar(a2) = state.confirmar_sobreescritura(yes) {
                            launch_action(reader, &mut o, &mut ctx, &mut state, a2);
                        }
                    }
                    Transition::Salir => return ExitCode::SUCCESS,
                    _ => {}
                }
            }
            Screen::Reanudar => {
                state.pendientes = pendientes_from(&o);
                draw_header(&ctx);
                draw_reanudar(&state);
                let line = match ask(reader, "Elige: ") {
                    Some(l) => l,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key_from_line(&line));
                if matches!(tr, Transition::Salir) {
                    return ExitCode::SUCCESS;
                }
                if matches!(tr, Transition::Ir(Screen::Launch(Action::Reanudar))) {
                    // cambiar de unidad si el checkpoint es de otra
                    if let Some(u) = state.reanudar_unit {
                        if u != o.id {
                            let t = Objective::Raw(PathBuf::from(crate::source::RawDisk::native_name(u)));
                            try_change_target(reader, &mut o, &mut ctx, t);
                            // la oferta debe traer el checkpoint de la unidad elegida
                            ctx.pending = load_pending(&o.log_dir, u).ok().flatten();
                        }
                    }
                }
                if tr == Transition::Nada && !line.trim().is_empty() {
                    println!("opción inválida");
                }
            }
            Screen::Ajuste => {
                draw_header(&ctx);
                draw_ajuste(&state);
                let line = match ask(reader, "ajuste (vacío = aplicar y volver): ") {
                    Some(l) => l,
                    None => return ExitCode::SUCCESS,
                };
                if line.trim().is_empty() || line.trim().eq_ignore_ascii_case("esc") {
                    state.next(Key::Esc);
                    continue;
                }
                let mut parts = line.trim().split_whitespace();
                let field = parts.next().unwrap_or("");
                let value = parts.next().unwrap_or("");
                if field == "1" {
                    match value.parse::<usize>() {
                        Ok(n) if state.set_bulk(n) => {}
                        Ok(n) => println!("bulk no válido: {n} (usa 128/256/512/1024)"),
                        Err(_) => println!("número esperado"),
                    }
                } else {
                    println!("ese campo se edita desde la CLI por ahora");
                }
            }
            Screen::ViewerFs => {
                run_fs_view(&o);
                state.next(Key::Esc);
            }
            Screen::ViewerMaps(item) => {
                println!(
                    "(mapa {} llega con la interfaz viva; por ahora `regrow maps …` desde la CLI)",
                    match item {
                        MapasItem::Stats => "stats",
                        MapasItem::Diff => "diff",
                        MapasItem::Export => "export",
                        MapasItem::Import => "import",
                        MapasItem::Annotate => "annotate",
                        MapasItem::Surfmap => "surfmap",
                    }
                );
                state.next(Key::Esc);
            }
            Screen::ViewerSmart(item) => {
                println!(
                    "({} llega con la interfaz viva; por ahora `regrow smart …` desde la CLI)",
                    match item {
                        SmartItem::Smart => "smart",
                        SmartItem::Selftest => "selftest",
                    }
                );
                state.next(Key::Esc);
            }
            Screen::Islotes | Screen::IslotesVentana => {
                println!("(el mapa de islotes y su ventana derivada llegan con M17)");
                state.next(Key::Esc);
            }
            Screen::Estado => {
                draw_header(&ctx);
                statistics(reader, &o);
                state.next(Key::Esc);
            }
            Screen::DriveMap => {
                draw_header(&ctx);
                statistics(reader, &o);
                state.next(Key::Esc);
            }
            Screen::Cierre { pendientes } => {
                if pendientes {
                    // en texto el mapa de islotes (M17) todavía no existe:
                    // aviso honesto y vuelta a casa
                    println!("(quedan sectores pendientes; el mapa de islotes para atacarlas llega con la interfaz viva)");
                    state.ir_a_casa();
                } else {
                    state.next(Key::Enter); // → menú
                }
            }
            Screen::Run | Screen::Pause => {
                // en texto la pasada es síncrona: estas pantallas las consume
                // la interfaz viva; aquí se degradan a volver al menú
                state.next(Key::Esc);
            }
        }
    }
}

/// Ejecuta la decisión Ejecutar(action): forenses aparte y pasadas por el
/// pipeline idéntico al 0.7.0.
fn launch_action(
    reader: &mut dyn BufRead,
    o: &mut CommonOpts,
    ctx: &mut Ctx,
    state: &mut AppState,
    a: Action,
) {
    match a {
        Action::Recover => {
            run_recover_view(reader, o);
            state.next(Key::Esc);
        }
        _ => {
            let ran = run_pipeline(reader, o, ctx, a, o.ssd_wear_ok);
            if ran {
                state.fin_pasada(ctx.pending.is_some());
            } else {
                // declinado o interrumpido antes de ejecutar: volver al menú,
                // como el `continue` del bucle 0.7.0
                state.next(Key::Esc);
            }
        }
    }
}

fn try_change_target(_reader: &mut dyn BufRead, o: &mut CommonOpts, ctx: &mut Ctx, t: Objective) {
    match open_ctx(o, &t) {
        Ok(new) => *ctx = new,
        Err(_) => println!("el objetivo nuevo no se pudo abrir; se mantiene el anterior"),
    }
}

fn objetivos_for(o: &CommonOpts, ctx: &Ctx) -> Vec<super::model::MediaInfo> {
    let natives = list_native_disks();
    let mut list = model::detect_list(&natives, o);
    // garantizar que el objetivo activo esté en la lista aunque no venga de opts
    if !list.iter().any(|m| m.objective == ctx.target) {
        list.push(model::describe(&ctx.target, Some(o.id), &o.log_dir));
    }
    list
}

fn pendientes_from(o: &CommonOpts) -> Vec<super::app::Pendiente> {
    list_pending(&o.log_dir)
        .into_iter()
        .map(|(unit, cp)| super::app::Pendiente {
            unit,
            accion: Action::from_run_mode(cp.mode),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("regrow_render_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn opts(image: PathBuf, dir: &PathBuf, id: u32) -> CommonOpts {
        CommonOpts {
            image: Some(image),
            raw: None,
            dev: None,
            start: 0,
            end: None,
            id,
            id_explicit: true,
            log_dir: dir.join("diskstats"),
            no_log: false,
            merge: false,
            delay_ms: 500,
            bands: Some([5, 20, 50, 500]),
            allow_data_loss: false,
            backup_dir: None,
            prescan: false,
            no_prescan: false,
            no_prefetch: false,
            jobs: None,
            bulk: None,
            resume: false,
            max_temp: None,
            sync: None,
            compare: None,
            ssd_wear_ok: false,
            block: crate::rescue::RESCUE_BLOCK_DEFAULT,
            retries: crate::rescue::RESCUE_RETRIES_DEFAULT,
            retry_wait: 2,
            reverse: true,
            map_path: None,
            backup_file: None,
            no_backup: false,
            export_map: None,
            import_map: None,
            fill_from: None,
            donor_map: None,
            allow_zeros: false,
            rate_limit: None,
            min_read_rate: crate::rescue::MinRate::Off,
            max_error_rate: None,
            requeue: false,
            preview: None,
            log_rates: None,
            from: None,
            verify: false,
            timeout_secs: 30,
            seek: false,
            generate_map: false,
            skip_adaptive: false,
            yes: false,
            sectors: None,
            cells: crate::surfmap::SURFMAP_DEFAULT_CELLS,
            out_path: None,
            lang: None,
        }
    }

    #[test]
    fn parse_sector_mb_y_numeros() {
        assert_eq!(parse_sector("100", 1000), Some(100));
        assert_eq!(parse_sector("3M", 100_000), Some(3 * SECTORS_PER_MB));
        assert_eq!(parse_sector("2m", 1000), Some(1000)); // saturado al total
        assert_eq!(parse_sector(" 5 ", 100), Some(5));
        assert_eq!(parse_sector("", 10), None);
        assert_eq!(parse_sector("x", 10), None);
    }

    #[test]
    fn render_map_prioridad_r_sobre_b_y_span_u() {
        let recs = vec![
            Record { sector: 0, flag: Flag::S, run: 1 },
            Record { sector: 10, flag: Flag::B, run: 2 },
            Record { sector: 11, flag: Flag::R, run: 1 },
            Record { sector: 99, flag: Flag::L, run: 1 },
            Record { sector: 20, flag: Flag::X, run: 1 },
            Record { sector: 10, flag: Flag::X, run: 1 },
            // Bandas: T/U/V se pintan y la peor gana; B/R mandan sobre ellas.
            Record { sector: 10, flag: Flag::T, run: 1 },
            Record { sector: 30, flag: Flag::T, run: 1 },
            Record { sector: 32, flag: Flag::T, run: 1 },
            Record { sector: 32, flag: Flag::V, run: 1 },
            Record { sector: 34, flag: Flag::V, run: 1 },
            Record { sector: 34, flag: Flag::X, run: 1 },
        ];
        let cells = render_map(0, 100, &recs);
        assert_eq!(cells.len(), MAP_CELLS);
        assert_eq!(cells[0], '\u{2588}'); // '█' avance
        assert_eq!(cells[10], 'B');
        assert_eq!(cells[11], 'R'); // R gana sobre B
        assert_eq!(cells[20], 'D'); // 'D' lento (flag X)
        assert_eq!(cells[10], 'B'); // B manda sobre un D intentado encima
        assert_eq!(cells[30], 'T'); // banda T1
        assert_eq!(cells[32], 'V'); // T3 gana sobre T1 en la misma celda
        assert_eq!(cells[34], 'D'); // X (T4) gana sobre V
        assert_eq!(cells[50], '\u{2588}');
        assert_eq!(cells[MAP_CELLS - 1], '\u{2591}'); // fuera del span: '░'
    }

    #[test]
    fn accion_mapa_a_runmode_identico_que_cli() {
        assert_eq!(mode_of_action(Action::Repair, None), Some(RunMode::Repair));
        assert_eq!(mode_of_action(Action::Scan, None), Some(RunMode::Scan));
        assert_eq!(mode_of_action(Action::Refresh, None), Some(RunMode::Refresh));
        assert_eq!(mode_of_action(Action::Regenerate, None), Some(RunMode::Regenerate));
        assert_eq!(mode_of_action(Action::Testwrite, None), Some(RunMode::TestWrite));
        // Reanudar hereda el modo del checkpoint
        let cp = Checkpoint {
            mode: RunMode::Refresh,
            start: 0,
            end: 10,
            last_sector: 1,
            stats: Default::default(),
            unit: 1,
        };
        assert_eq!(mode_of_action(Action::Reanudar, Some(&cp)), Some(RunMode::Refresh));
    }

    #[test]
    fn menu_escanea_y_panel_estadisticas() {
        let dir = temp_dir("scan");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 16 * 512]).unwrap();
        let o = opts(img, &dir, 77);
        // 2 = solo escanear; Enter ejecutar; rango vacío ×2; 4 = estadísticas;
        // 1 = listar escaneados; 6 = volver; 0 = salir.
        let mut input = std::io::Cursor::new(b"2\n\n\n\n4\n1\n6\n0\n");
        let code = run_with(&mut input, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let bytes = fs::read(o.log_dir.join("DISK77.LOG")).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("0=S1"));
        assert!(text.contains("15=L1"));
        assert!(o.log_dir.join("disklist.cfg").exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// La ruta del menú comparte el cierre de la pasada con el CLI: absorbe la
    /// cola de registros que dejó un corte duro y la retira.
    #[test]
    fn menu_absorbe_la_cola_de_un_corte_duro() {
        let dir = temp_dir("journal");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 16 * 512]).unwrap();
        let o = opts(img, &dir, 80);
        fs::create_dir_all(&o.log_dir).unwrap();
        fs::write(o.log_dir.join("DISK80.journal"), b"4=B2\r\n9=R1\r\n").unwrap();
        // 2 = escanear; Enter; rango por defecto; 0 = salir.
        let mut input = std::io::Cursor::new(b"2\n\n\n\n0\n");
        let code = run_with(&mut input, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let t = fs::read_to_string(o.log_dir.join("DISK80.LOG")).unwrap();
        assert!(t.contains("4=B2"), "el menú perdió lo recuperado: {t}");
        assert!(t.contains("9=R1"), "se perdió el sector recuperado: {t}");
        assert!(
            !o.log_dir.join("DISK80.journal").exists(),
            "la cola sigue suelta después de volcada al .LOG"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn menu_regenerate_declinado_no_escribe() {
        let dir = temp_dir("regen");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 78);
        // 3 = regenerar rango (simple); n = declinar las advertencias; 0 = salir.
        let mut input = std::io::Cursor::new(b"3\nn\n0\n");
        let code = run_with(&mut input, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 8 * 512]);
        assert!(!o.log_dir.join("DISK78.LOG").exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Refresco (grupo PASADAS 3) sobre medio sano: no escribe nada
    /// (ningún sector supera la banda T1) pero registra el par S/L.
    #[test]
    fn menu_refrescar_sanos_no_escribe() {
        let dir = temp_dir("refr");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 79);
        // 9 experto · 1 pasadas · 3 refrescar; Enter; rango vacío ×2; 0 salir.
        let mut input = std::io::Cursor::new(b"9\n1\n3\n\n\n\n0\n");
        let code = run_with(&mut input, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 8 * 512]);
        let t = fs::read_to_string(o.log_dir.join("DISK79.LOG")).unwrap();
        assert!(t.contains("0=S1") && t.contains("7=L1"), "log del refresco: {t}");
        assert!(!t.contains("=T1") && !t.contains("=X1"), "sin bandas: {t}");
        fs::remove_dir_all(&dir).ok();
    }

    /// Checkpoint de una pasada de ESCANEO cortada en 49): el menú lo detecta
    /// al abrir la unidad, ofrece reanudar al elegir ESCANEO, y la pasada
    /// continuada cierra el rango y fusiona los flags previos.
    #[test]
    fn menu_reanuda_desde_checkpoint() {
        use crate::engine::EngineStats;
        let dir = temp_dir("resume");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 100 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 42);
        fs::create_dir_all(&o.log_dir).unwrap();
        let cp = Checkpoint {
            mode: RunMode::Scan,
            start: 0,
            end: 100,
            last_sector: 49,
            stats: EngineStats {
                scanned: 50,
                ..Default::default()
            },
            unit: 42,
        };
        cp.save(&state_path(&o.log_dir, 42)).unwrap();
        fs::write(
            &o.log_dir.join("DISK42.LOG"),
            "0=S1\r\n10=B2\r\n\r\nDISK 42: 50 Kb in 100 sectors\r\nCreated=X",
        )
        .unwrap();
        // 2 = escanear; Enter ejecutar; línea vacía = aceptar la oferta
        // (default Y); luego estadísticas (4), listar (1), volver (6), salir (0).
        let mut input = std::io::Cursor::new(b"2\n\n\n4\n1\n6\n0\n");
        let code = run_with(&mut input, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let t = fs::read_to_string(o.log_dir.join("DISK42.LOG")).unwrap();
        assert!(t.contains("0=S1"), "span histórico preservado: {t}");
        assert!(t.contains("10=B2"), "flags de la pasada cortada: {t}");
        assert!(t.contains("99=L1"), "la pasada reanudada cierra con L: {t}");
        assert!(!t.contains("50=S1"), "un solo borde S: {t}");
        // Pasada completa: el checkpoint ya no hace falta.
        assert!(!state_path(&o.log_dir, 42).exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Rechazada la oferta, el menú escanea desde cero y la rotación conserva
    /// el log parcial anterior en .001 (el checkpoint se reemplaza/borra).
    #[test]
    fn menu_declina_reanudar_y_rota_el_log_parcial() {
        use crate::engine::EngineStats;
        let dir = temp_dir("nore");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 100 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 43);
        fs::create_dir_all(&o.log_dir).unwrap();
        Checkpoint {
            mode: RunMode::Scan,
            start: 0,
            end: 100,
            last_sector: 49,
            stats: EngineStats {
                scanned: 50,
                ..Default::default()
            },
            unit: 43,
        }
        .save(&state_path(&o.log_dir, 43))
        .unwrap();
        fs::write(
            &o.log_dir.join("DISK43.LOG"),
            "0=S1\r\n10=B2\r\n\r\nDISK 43: 50 Kb in 100 sectors\r\nCreated=X",
        )
        .unwrap();
        // 2 = escanear; Enter; "n" = no reanudar; rango vacío ×2; 0 = salir.
        let mut input = std::io::Cursor::new(b"2\n\nn\n\n\n0\n");
        let code = run_with(&mut input, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let t = fs::read_to_string(o.log_dir.join("DISK43.LOG")).unwrap();
        assert!(t.contains("0=S1") && t.contains("99=L1"), "pasada nueva: {t}");
        assert!(!t.contains("10=B2"), "sin merge: {t}");
        let t001 = fs::read_to_string(o.log_dir.join("DISK43.001")).unwrap();
        assert!(t001.contains("10=B2"), "el log cortado queda en .001: {t001}");
        assert!(!state_path(&o.log_dir, 43).exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Forense 1 (fs status, solo lectura): debe ejecutarse sobre el destino
    /// activo y devolver al menú sin romperlo.
    #[test]
    fn menu_capa_logica_devuelve_al_menu() {
        let dir = temp_dir("fscapa");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0u8; 16 * 512]).unwrap();
        let o = opts(img, &dir, 79);
        // 9 experto · 3 forense · 1 fs status sin mapa → el menú se repite → 0 salir.
        let mut input = std::io::Cursor::new(b"9\n3\n1\n0\n");
        let code = run_with(&mut input, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        // fs status jamás escribe: ni logs ni checkpoints nuevos.
        assert!(!o.log_dir.join("DISK79.LOG").exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Battery en expert (MEDIO 3): sin la palabra ESCRIBIR no escribe nada.
    #[test]
    fn menu_battery_sin_palabra_no_escribe() {
        let dir = temp_dir("battery");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 76);
        // 9 experto · 5 medio · 3 battery; Enter ⇒ pide la palabra; "no" ⇒ no ejecuta; q sale.
        let mut input = std::io::Cursor::new(b"9\n5\n3\n\nno\nq\n");
        let code = run_with(&mut input, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 8 * 512]);
        assert!(!o.log_dir.join("DISK76.LOG").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn key_from_line_tabla() {
        assert_eq!(key_from_line(""), Key::Enter);
        assert_eq!(key_from_line(" 4 "), Key::Num(4));
        assert_eq!(key_from_line("0"), Key::Num(0));
        assert_eq!(key_from_line("F"), Key::Char('f'));
        assert_eq!(key_from_line("xyz"), Key::Char('x'));
    }
}
