// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 TuckerDS
//! Shared session menu (successor of the 0.7.0 `menu::run`): the screen loop
//! and the launch pipeline live HERE exactly once; two renderers consume them:
//! - `TextRenderer` (plain text; field build or a terminal that cannot do
//!   more), and
//! - the live view in `ui::live` (crossterm alternate screen), which only adds
//!   how keys are read and how each screen is painted.
//!
//! What does NOT change (spec 003): engine calls (`process_run` with the same
//! `RunMode` and `CommonOpts`), gates and confirmations (typed words), the
//! log/mapfile/state grammar, resumption by detection and the checkpoint on exit.

#![warn(missing_docs)]
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::engine::RunMode;
use crate::catalog;
use crate::log::{DiskLog, Flag, PanelStats, Record};
use crate::source::{list_native_disks, MediaKind, NativeDisk, SectorSource};
use crate::state::{
    load_pending, list_pending, resume_note, resume_plan, state_path, Checkpoint, ResumePlan,
};
use crate::{process_run, CommonOpts};

use super::app::{
    Action, AppState, Group, Key, RunReport, PostRun, RecoverMode, Screen, SelftestKind,
    Transition, IslandWindow,
};
use super::model::{self, Objective};

/// 1 Mb = 1048576 B / 512 B per sector. Ranges accept the M/m suffix for
/// megabytes (which means ×2048 sectors).
pub const SECTORS_PER_MB: u64 = 1048576 / 512; // 2048

/// Cells of the visual map of a unit.
const MAP_CELLS: usize = 0x208;

// ---------- interfaz del renderer ----------

/// How the loop reads: a menu key or a free-text line. The text renderer
/// answers with lines; the live view with events.
pub trait KeyIO {
    /// Menu key. `prompt` is shown before reading. None = EOF/closed.
    fn read_key(&mut self, prompt: &str) -> Option<Key>;
    /// Free-text line (ranges, paths, † words). None = EOF.
    fn ask_line(&mut self, prompt: &str) -> Option<String>;
    /// A number STARTED (T43): `primero` is the digit already pressed. The live
    /// view keeps accepting digits on the prompt row —Enter closes the number,
    /// Esc abandons it and signals a refusal, without Enter—. The flat renderer
    /// returns it as is: its reading is already the whole line.
    fn read_number_from(&mut self, _prompt: &str, primero: usize) -> Option<usize> {
        Some(primero)
    }
    /// The last key came from a click (click≡key parity, RF-3): a click is
    /// already a complete number and does not open the number row (T43).
    fn after_click(&self) -> bool {
        false
    }
}

/// How the loop paints a whole screen (title + rows).
pub trait View {
    /// Paint a whole screen: its title and its rows.
    fn show_screen(&mut self, title: &str, lines: &[String]);
    /// The live renderer (alternate screen) picks the target on its own TARGET
    /// screen (RF-1, T28); the text one keeps the baked-in flat selector.
    fn is_live(&self) -> bool {
        false
    }
    /// Rows left for a list's data after the lines that accompany it (T43).
    /// The live view measures it hot and counts each companion's real wrapping
    /// (a target bar with a long path is three rows, not one); None = no known
    /// limit, which is the flat renderer: there lists come out whole and no
    /// pagination is promised.
    fn rows_for(&self, _otras: &[&str]) -> Option<usize> {
        None
    }
    /// Short note the operator must see AFTER the section in progress (T41):
    /// the text renderer prints it as is; the live view holds it and paints it
    /// INSIDE the next frame — its repaint with `Clear(All)` would erase any
    /// loose print, which is the silence field C 2026-12-04 turned into a defect.
    fn nota(&mut self, text: &str) {
        println_safe!("{}", text);
    }
    /// Sections whose output is the engine's or a long listing: the text
    /// renderer prints them as is; the live view drops out of the alternate
    /// screen so they come out on the normal screen (`\r` bar and Ctrl+C intact).
    /// The closure gets the SAME renderer so a run with a panel can be launched
    /// inside it (`run_pass`).
    fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View));
    /// Long run. The text renderer runs it as is (the usual path); the live
    /// interface runs it on its own thread while it paints the execution panel.
    /// `rango` is the range the engine actually walks.
    fn run_pass(
        &mut self,
        job: Box<dyn FnOnce() -> ExitCode + Send>,
        objetivo: &str,
        rango: (u32, u32),
    ) -> RunReport {
        let _ = (objetivo, rango);
        // Camino de siempre: la pasada corre aquí y su texto ya se imprimió.
        RunReport {
            code: job(),
            notes: Vec::new(),
            summary: Vec::new(),
            post: PostRun::Nothing,
        }
    }
    /// Run closure. The live view paints its panel with the summary and returns
    /// the key the user closed it with (the machine decides what it means). The
    /// text renderer adds no screen: its summary was already printed and its key
    /// flow is the usual one. The title comes from the catalog (like any other
    /// screen): the live view never invents language.
    fn show_closure(&mut self, title: &str, lines: &[String]) -> Option<Key> {
        let _ = (title, lines);
        None
    }
}

/// Turns a read line into the machine's key: number → Num, one letter → Char,
/// empty line → Enter, "esc" → Esc.
pub fn key_from_line(line: &str) -> Key {
    let s = line.trim();
    if s.is_empty() {
        return Key::Enter;
    }
    if s.eq_ignore_ascii_case("esc") || s == "\u{1b}" {
        return Key::Esc;
    }
    if let Ok(n) = s.parse::<usize>() {
        return Key::Num(n);
    }
    if let Some(c) = s.chars().next() {
        return Key::Char(c.to_ascii_lowercase());
    }
    Key::Char('?')
}

/// Plain-text renderer: the usual stdin/stdout, `\r` status bar or lines
/// (whatever the engine emits, untouched).
pub struct TextIO {
    reader: Box<dyn BufRead>,
}

impl TextIO {
    /// Reads the real stdin (the flat menu path).
    pub fn from_stdin() -> Self {
        TextIO { reader: Box::new(io::stdin().lock()) }
    }
    /// Test-only: reads from an in-memory cursor (scripted key sequence).
    #[cfg(test)]
    pub fn from_cursor(data: std::io::Cursor<&'static [u8]>) -> Self {
        TextIO { reader: Box::new(data) }
    }
}

/// Guaranteed gap between a prompt's fixed text and the operator's answer
/// (field A4 2026-12-04: "empty or Esc: back without changing0 2621440" came out
/// glued together and was unreadable). Never a double gap.
pub fn prompt_gap(prompt: &str) -> String {
    if prompt.ends_with(' ') {
        prompt.to_string()
    } else {
        format!("{prompt} ")
    }
}

impl KeyIO for TextIO {
    fn read_key(&mut self, prompt: &str) -> Option<Key> {
        self.ask_line(prompt).map(|l| key_from_line(&l))
    }
    fn ask_line(&mut self, prompt: &str) -> Option<String> {
        print_safe!("{}", prompt_gap(prompt));
        let _ = io::stdout().flush();
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                while line.ends_with('\n') || line.ends_with('\r') {
                    line.pop();
                }
                Some(line)
            }
        }
    }
}

/// The flat renderer: every screen goes to stdout as text.
pub struct TextRenderer;

impl View for TextRenderer {
    fn show_screen(&mut self, title: &str, lines: &[String]) {
        println_safe!();
        for l in lines {
            println_safe!("{l}");
        }
        let _ = title; // el texto plano ya trae su título en la primera fila
    }
    // El texto plano ya está plano: la sección se imprime tal cual y el cierre
    // recibe el mismo renderer para lanzar su pasada sin panel.
    fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
        let this = self as &mut dyn View;
        f(this);
    }
}

/// Does the typed text mean "go back"? The word `esc` or the physical ESC key,
/// which arrives in a line prompt as a loose `\x1b` byte (T39: the flat prompts
/// promise ESC; if that byte is taken as a value it manufactures ghost paths and
/// numbers).
pub fn is_back_request(s: &str) -> bool {
    let s = s.trim();
    s.eq_ignore_ascii_case("esc") || s == "\u{1b}"
}

fn ask(io: &mut dyn KeyIO, prompt: &str) -> Option<String> {
    io.ask_line(prompt)
}

/// (field A2 2026-12-03) Short viewer outputs: they stay visible on the normal
/// screen until the operator presses Enter. If the live interface comes back up
/// too early it covers the output and it looks like nothing happened. ALWAYS
/// call it inside a `with_plain` section.
fn pause_view(io: &mut dyn KeyIO) {
    println_safe!();
    println_safe!("{}", catalog::t("rt_viewer_pause"));
    let _ = io.ask_line("");
}

fn ask_sector(io: &mut dyn KeyIO, prompt: &str, default: u64, total: u64) -> Option<u64> {
    match ask(io, prompt) {
        None => None,
        Some(l) if l.trim().is_empty() => Some(default),
        Some(l) if is_back_request(&l) => None,
        Some(l) => match parse_sector(&l, total) {
            Some(v) => Some(v),
            None => {
                println_safe!("{}", catalog::tf("rt_bad_value", &[&(l)]));
                None
            }
        },
    }
}

/// A sector given as a number or as Mb with the M/m suffix (×2048); saturated
/// to the total.
pub fn parse_sector(s: &str, total: u64) -> Option<u64> {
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

// ---------- objetivo activo ----------

/// Context of the opened objective: what the 0.7.0 menu kept in its loop
/// variables, now explicit.
pub struct Ctx {
    /// What the session reads and writes
    pub target: Objective,
    /// sectors of the objective
    pub total: u32,
    /// detected kind of medium (it drives the gates)
    pub media: MediaKind,
    /// device path when the target is a native node
    pub dev_path: Option<PathBuf>,
    /// checkpoint with pending sectors, if the unit has one
    pub pending: Option<Checkpoint>,
}

/// Opens the objective (reading), derives the record unit the way the menu
/// always did and loads the pending checkpoint. Prints the sheet and the notices.
pub fn open_ctx(o: &mut CommonOpts, target: &Objective) -> Result<Ctx, ExitCode> {
    if !o.id_explicit {
        if let Objective::Raw(p) = &target {
            if let Some(n) = model::raw_unit_number(p) {
                o.id = n;
            }
        }
    }
    // `o` espeja SIEMPRE el objetivo activo: los visores ligero (smart,
    // selftest, speedtest, maps, fs) viajan por el mismo camino que la CLI,
    // y la CLI lee el objetivo de las opciones. Sin este espejo, un objetivo
    // elegido en el menú resultaba invisible para ellos (campo A2 2026-12-03:
    // «the image or --raw/--dev is missing»).
    match target {
        Objective::Raw(p) => {
            o.image = None;
            o.raw = model::raw_unit_number(p);
            o.dev = Some(p.clone());
        }
        Objective::Image(p) => {
            o.image = Some(p.clone());
            o.raw = None;
            o.dev = None;
        }
    }
    let (display, src) = match target.open(false) {
        Ok(v) => v,
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("rt_open_err", &[&(e)]));
            return Err(ExitCode::from(1));
        }
    };
    let media = src.media();
    println_safe!("{}", catalog::tf("rt_unit_opened", &[&(display), &(src.sector_count()), &(media.label())]));
    if matches!(target, Objective::Raw(_)) {
        println_safe!("{}", catalog::t("rt_warn_raw"));
    } else {
        println_safe!("{}", catalog::t("rt_warn_image"));
    }
    let total = src.sector_count().min(u32::MAX as u64) as u32;
    if total == 0 {
        eprintln_safe!("{}", catalog::t("rt_zero_sectors"));
        return Err(ExitCode::from(1));
    }
    let dev_path = target.raw_path();
    let pending = match load_pending(&o.log_dir, o.id) {
        Ok(cp) => cp,
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("rt_state_read_warn", &[&(state_path(&o.log_dir, o.id).display()), &(e)]));
            None
        }
    };
    if let Some(cp) = &pending {
        if resume_plan(cp, cp.mode, total as u64).is_some() {
            println_safe!("{}", catalog::tf("rt_has_pass", &[&(resume_note(cp))]));
        } else {
            println_safe!("{}", catalog::tf("rt_cp_no_pending", &[&(resume_note(cp))]));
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

/// The menu delegates to `process_run` exactly like the CLI: it works through
/// continuous ranges and never supplies a surgical plan. (It mirrors the engine's
/// signature, hence the many-arguments allowance.)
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
    plan: Option<crate::SurgicalPlan>,
) -> ExitCode {
    process_run(src, display, dev_path, o, start, end, mode, prev, plan)
}

/// Lists the native units in human form: the TARGET screen and the option
/// help share this list.
pub fn print_native_disks() -> Vec<NativeDisk> {
    let disks = list_native_disks();
    if disks.is_empty() {
        println_safe!("{}", catalog::t("rt_no_native"));
        println_safe!("{}", catalog::t("rt_unit_hint"));
        return disks;
    }
    println_safe!("{}", catalog::t("rt_native_list"));
    for (i, d) in disks.iter().enumerate() {
        println_safe!(
            "  [{}] {:>14}  {:>12}  {}",
            i + 1,
            d.label,
            format_size(d.sectors),
            d.media.label()
        );
    }
    // Salir del selector desnudo es una tecla, no un error (campo A1).
    println_safe!("{}", catalog::t("rt_unit_hint"));
    disks
}

/// Human-readable size from a sector count (for the unit listing).
pub fn format_size(sectors: u64) -> String {
    let mb = sectors >> 11;
    if mb < 0x2800 {
        format!("{mb} Mb")
    } else {
        format!("{} Gb", mb >> 10)
    }
}

// ---------- acciones y panel de lanzamiento ----------

/// Catalog label of an action (screen titles and panel headers).
pub fn action_label(a: Action) -> String {
    match a {
        Action::Repair => catalog::t("rt_act_repair"),
        Action::Scan => catalog::t("rt_act_scan"),
        Action::Refresh => catalog::t("rt_act_refresh"),
        Action::Regenerate => catalog::t("rt_act_regen"),
        Action::Prescan => catalog::t("rt_act_prescan"),
        Action::Speedtest => catalog::t("rt_act_speedtest"),
        Action::Rescue => catalog::t("rt_act_rescue"),
        Action::Clone => catalog::t("rt_act_clone"),
        Action::Recover => catalog::t("rt_act_recover"),
        Action::Testwrite => catalog::t("rt_act_battery"),
        Action::Sanitize => catalog::t("rt_act_sanitize"),
        Action::Surfmap => catalog::t("rt_act_surfmap"),
        Action::Resume => catalog::t("rt_act_resume"),
        Action::Selftest(_) => catalog::t("rt_act_selftest"),
        Action::FixGpt => catalog::t("rt_act_fixgpt"),
        Action::FixBootsector => catalog::t("rt_act_fixboot"),
    }
}

/// Action → engine mode (Resume takes the checkpoint's mode). Identical to the
/// CLI's verb dispatch.
pub fn mode_of_action(a: Action, cp: Option<&Checkpoint>) -> Option<RunMode> {
    match a {
        Action::Repair => Some(RunMode::Repair),
        Action::Scan => Some(RunMode::Scan),
        Action::Refresh => Some(RunMode::Refresh),
        Action::Regenerate => Some(RunMode::Regenerate),
        Action::Testwrite => Some(RunMode::TestWrite),
        Action::Resume => Some(cp?.mode),
        _ => None,
    }
}

/// Launch panel: target, the setting that is REALLY applied (with the reason of
/// every gate) and how to execute. Each mode's strong warnings are shown here, as
/// in the 0.7.0 menu.
/// Sheet of the active objective, for the model's pure decisions.
fn media_sheet(ctx: &Ctx) -> model::MediaInfo {
    model::MediaInfo {
        objective: ctx.target.clone(),
        path: ctx.target.path().clone(),
        label: ctx
            .target
            .path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| ctx.target.path().display().to_string()),
        sectors: Some(ctx.total as u64),
        media: ctx.media,
        resumable: ctx.pending.is_some(),
    }
}

/// The panel is seeded with what the CLI fixed (`Tuning::from_opts`) and the
/// operator edits it: these values are exactly what gets materialized in the
/// pipeline's options (so `effective_options` and the engine see what the panel
/// shows — "what you see is what gets applied").
/// With a derived window (`ventana`) the run becomes surgical: it takes the
/// ARTIFACT as a foreign mapfile (`--import-map`) and its result is annotated in
/// `<artefacto>.regrow.map`, never in the master (`map_path = None`).
fn effective_options(
    o: &CommonOpts,
    a: &super::app::Tuning,
    ventana: Option<&IslandWindow>,
) -> CommonOpts {
    let mut v = o.clone();
    v.bulk = Some(a.bulk);
    v.no_prefetch = !a.prefetch;
    v.jobs = a.jobs;
    v.compare = a.compare;
    v.sync = a.sync;
    v.block = a.block_cap;
    v.retries = a.retries as u8;
    if let Some((s, e)) = a.window {
        v.start = s as u32;
        v.end = Some(e as u32);
    }
    if let Some(w) = ventana {
        v.start = w.start;
        v.end = Some(w.end);
        v.import_map = Some(w.artifact.clone());
        v.map_path = None;
    }
    v
}

/// Panel row: gate-off mark + aligned key + value + reason. The reason is NEVER
/// trimmed here: the frame wraps it (a gate reason is never truncated).
fn tuning_row(r: &model::OptRow) -> String {
    let mut key: String = catalog::t(r.key).chars().collect();
    while key.chars().count() < 18 {
        key.push(' ');
    }
    if r.available {
        format!("  {} {} · {}", key, r.value, r.reason)
    } else {
        format!("✗ {} {} · {}", key, r.value, r.reason)
    }
}

/// Rows of the launch panel for one action: target, effective setting,
/// gates and how to go.
pub fn launch_lines(
    state: &AppState,
    ctx: &Ctx,
    o: &CommonOpts,
    a: Action,
    ventana: Option<&IslandWindow>,
) -> Vec<String> {
    let mut v = Vec::new();
    v.push(catalog::tf("rt_objective_line", &[&(ctx.target.path().display()), &(ctx.total), &(ctx.media.label())]));
    // Pasada quirúrgica: la del bisturí sobre los islotes marcados, o la que
    // la CLI pidió con --import-map. Se anuncia ANTES del ajuste, porque es lo
    // que cambia el tamaño y el recorrido de la pasada.
    let surgical = ventana.is_some() || o.import_map.is_some();
    if let Some(w) = ventana {
        v.push(String::new());
        v.push(catalog::tf("rt_bisturi_derived", &[&(file_name(&w.artifact))]));
        v.push(catalog::tf("rt_window_line", &[&(w.start), &(w.end), &(w.sectors), &(pending_spans_menu(w.spans))]));
    } else if let Some(imp) = &o.import_map {
        v.push(String::new());
        v.push(catalog::tf("rt_bisturi_ajeno", &[&(imp.display())]));
    }
    v.push(String::new());
    v.push(catalog::t("rt_ajuste_header"));
    // Una sola fuente: las filas son las decisiones del motor (RF-4/RF-5).
    if let Some(mode) = mode_of_action(a, ctx.pending.as_ref()) {
        let opts = effective_options(o, &state.tuning, ventana);
        for r in model::effective_options(a, &media_sheet(ctx), &opts, mode, surgical) {
            v.push(tuning_row(&r));
        }
    }
    match a {
        Action::Refresh => {
            v.push(String::new());
            v.push(catalog::t("rt_refresh_1"));
            v.push(catalog::t("rt_refresh_2"));
            v.push(catalog::t("rt_refresh_3"));
        }
        Action::Regenerate => {
            v.push(String::new());
            v.push(catalog::t("rt_regen_1"));
            v.push(catalog::t("rt_regen_2"));
            v.push(catalog::t("rt_regen_3"));
        }
        Action::Testwrite => {
            v.push(String::new());
            v.push(catalog::t("rt_battery_1"));
            v.push(catalog::t("rt_battery_2"));
            v.push(catalog::t("rt_battery_3"));
            v.push(catalog::t("rt_battery_4"));
            v.push(catalog::t("rt_battery_5"));
        }
        Action::FixGpt | Action::FixBootsector => {
            // T13 (spec 008): el panel dice la verdad del trámite — desde dónde
            // se copia, qué respaldo y qué manifiesto deja, qué hay dentro del
            // alcance y si es ensayo o corrida aplicada.
            v.push(String::new());
            v.push(catalog::t(if a == Action::FixGpt { "rt_fix_gpt_1" } else { "rt_fix_boot_1" }));
            v.push(catalog::t("rt_fix_backups"));
            if a == Action::FixBootsector {
                v.push(catalog::tf("rt_fix_part", &[&state.fix_partition]));
            } else {
                v.push(catalog::t(if state.fix_mbr { "rt_fix_mbr_on" } else { "rt_fix_mbr_off" }));
            }
            v.push(catalog::t(if state.fix_dry { "rt_fix_dry_on" } else { "rt_fix_dry_off" }));
            v.push(catalog::t(if a == Action::FixGpt { "rt_fix_keys_gpt" } else { "rt_fix_keys_boot" }));
        }
        Action::Speedtest => {
            v.push(String::new());
            v.push(catalog::t("rt_speed_1"));
            v.push(catalog::tf(
                "rt_speed_keys",
                &[&{ if state.speed_seek { catalog::t("rt_speed_seek") } else { catalog::t("rt_speed_lineal") } }],
            ));
            v.push(catalog::t("rt_speed_nov"));
        }
        Action::Recover => {
            v.push(String::new());
            v.push(catalog::tf(
                "rt_rec_keys",
                &[&{ match state.recover_mode {
                    RecoverMode::Metadata => catalog::t("rt_rec_metadatos"),
                    RecoverMode::Carving => catalog::t("rt_rec_carving"),
                    RecoverMode::Both => catalog::t("rt_rec_both"),
                } }],
            ));
            v.push(catalog::t("rt_rec_manifest"));
            v.push(catalog::t("rt_rec_never"));
        }
        Action::Resume => {
            if let Some(cp) = &ctx.pending {
                v.push(String::new());
                v.push(catalog::tf("rt_resuming", &[&(resume_note(cp))]));
            }
        }
        _ => {}
    }
    // La puerta se anuncia con su propia decisión: palabra † o pregunta de
    // sobrescritura (regen-rango y rescue nuevo solo tienen advertencias).
    match model::confirmation_required(
        a,
        &model::ConfirmCtx {
            dest_exists: state.rescue_dest_exists,
            fix_dry: state.fix_dry,
        },
    ) {
        model::Confirmation::Word { es, en } => {
            v.push(catalog::tf("rt_dagger_confirm", &[&(es), &(en)]));
        }
        model::Confirmation::Overwrite => {
            v.push(catalog::t("rt_img_exists"));
        }
        _ => {}
    }
    v.push(catalog::t("rt_launch_keys"));
    v
}

// ---------- ejecución de la pasada ----------

/// Pipeline identical to the 0.7.0 loop: resumption offer → range → opening in
/// write mode → run (`run_pass`) → checkpoint re-read.
/// The panel's setting (`ajuste`, seeded from the CLI) is materialized here: what
/// it declares IS what the engine receives, not only what the launch panel shows.
/// `None` = it was declined or blocked BEFORE the engine ran (the menu goes back,
/// like the 0.7.0 `continue`).
/// Launch range: the derived window overrides the range (absolute coordinates, what
/// the machine announced in ISLANDS); the resumable checkpoint is where the scalpel
/// comes back to, never before; the range fixed by AJUSTE is reused as is... except
/// after the pause's "change range" (T33): then it is asked DIRECTLY, with the cursor
/// as the default of an empty answer — accepting preserves, changing means typing.
fn launch_range(
    io: &mut dyn KeyIO,
    ventana: Option<&IslandWindow>,
    resume_from: Option<&super::super::state::ResumePlan>,
    opciones: &CommonOpts,
    total64: u64,
    replan: bool,
) -> Option<(u64, u64)> {
    match (ventana, resume_from) {
        (Some(w), Some(p)) => Some((
            (w.start as u64).max(p.start as u64),
            (w.end as u64).min(p.end as u64),
        )),
        (Some(w), None) => Some((w.start as u64, w.end as u64)),
        (None, Some(p)) => {
            if replan {
                let start = ask_sector(
                    io,
                    &catalog::tf("rt_replan_first_q", &[&(p.start)]),
                    p.start as u64,
                    total64,
                )?;
                let end = ask_sector(
                    io,
                    &catalog::tf("rt_replan_last_q", &[&(p.end)]),
                    p.end as u64,
                    total64,
                )?;
                Some((start, end))
            } else {
                Some((p.start as u64, p.end as u64))
            }
        }
        (None, None) => {
            let fijo = opciones.start != 0 || opciones.end.is_some();
            if fijo && !replan {
                let e = opciones
                    .end
                    .map(|e| (e as u64).min(total64))
                    .unwrap_or(total64);
                Some((opciones.start as u64, e))
            } else {
                let d_first = opciones.start as u64;
                let d_last = opciones.end.map(|e| (e as u64).min(total64)).unwrap_or(total64);
                let start = if replan {
                    ask_sector(io, &catalog::tf("rt_replan_first_q", &[&d_first]), d_first, total64)?
                } else {
                    ask_sector(io, &catalog::t("rt_first_q"), 0, total64)?
                };
                let end = if replan {
                    ask_sector(io, &catalog::tf("rt_replan_last_q", &[&d_last]), d_last, total64)?
                } else {
                    ask_sector(io, &catalog::t("rt_last_q"), total64, total64)?
                };
                Some((start, end))
            }
        }
    }
}

/// What the operator brings from the menu to a launch: the chosen action, the
/// panel setting, the derived window in transit and the promise to replan the
/// range (T33). They travel together because they belong together: all four are
/// born on the screen.
struct LaunchIntent<'a> {
    action: Action,
    tuning: &'a super::app::Tuning,
    window: Option<&'a IslandWindow>,
    replan: bool,
}

fn run_pipeline(
    io: &mut dyn KeyIO,
    view: &mut dyn View,
    o: &mut CommonOpts,
    ctx: &mut Ctx,
    intencion: &LaunchIntent,
) -> Option<RunReport> {
    let action = intencion.action;
    let ajuste = intencion.tuning;
    let ventana = intencion.window;
    let replan = intencion.replan;
    // Reanudar: el checkpoint manda (unidad y modo).
    let cp = if action == Action::Resume {
        let unit = o.id;
        match load_pending(&o.log_dir, unit) {
            Ok(Some(cp)) => Some(cp),
            _ => {
                println_safe!("{}", catalog::t("rt_no_checkpoint"));
                return None;
            }
        }
    } else {
        None
    };
    let mode = match mode_of_action(action, cp.as_ref()) {
        Some(m) => m,
        None => {
            println_safe!("{}", catalog::t("rt_cli_only"));
            return None;
        }
    };
    // Puertas y advertencias del modo (paridad 0.7.0).
    if mode == RunMode::Regenerate {
        if ctx.media == MediaKind::Ssd && !o.ssd_wear_ok {
            println_safe!("{}", catalog::t("rt_ssd_blocked"));
            println_safe!("{}", catalog::t("rt_ssd_relaunch"));
            return None;
        }
        if ctx.media == MediaKind::Ssd {
            println_safe!("{}", catalog::t("rt_ssd_warnok"));
        } else if ctx.media == MediaKind::Unknown {
            println_safe!("{}", catalog::t("rt_ssd_unknown"));
        }
        match ask(io, &catalog::t("rt_continue_q")) {
            Some(l) if l.trim().eq_ignore_ascii_case("y") => {}
            // «esc» del prompt vivo (o la palabra escrita a propósito) es
            // declinación INTENCIONADA: no merece aviso.
            Some(l) if is_back_request(&l) => return None,
            // Tropiezos (vacío, «yy» por autorepeat, «n», cualquier texto):
            // la paridad CLI dice NO, y el operador tiene derecho a saber por
            // qué volvió al menú (campo C 2026-12-04: el silencio era el bug).
            Some(_) => {
                view.nota(&catalog::t("rt_gate_declined"));
                return None;
            }
            None => return None, // EOF/terminal caída: sin teatro
        }
    }
    // Oferta de reanudación solo si el checkpoint corresponde a este modo.
    let mut resume_from: Option<ResumePlan> = None;
    let mut prev: Option<Checkpoint> = None;
    // Ventana derivada: la pasada es quirúrgica, así que SOLO puede reanudar el
    // plan de tramos que quedó guardado (barrer su rango de forma continua está
    // prohibido por la red de seguridad del motor). Si el checkpoint pendiente
    // es de otra cosa, esta ventana es una pasada nueva y lo dice.
    let mut reanudar_tramos = false;
    let mut ventana_agotada = false;
    let cp_oferta: Option<Checkpoint> = match action {
        Action::Resume => cp.clone(),
        _ => ctx.pending.clone(),
    };
    if let Some(cp) = cp_oferta {
        if let Some(w) = ventana {
            let rp = crate::state::ranges_path(&o.log_dir, o.id);
            let plan_guardado = crate::state::RangePlan::load(&rp).ok();
            let coincide = plan_guardado
                .as_ref()
                .map(|s| {
                    s.unit == o.id
                        && s.mode == mode
                        && cp.mode == mode
                        && s.window_start == w.start
                        && s.window_end == w.end
                })
                .unwrap_or(false);
            if coincide {
                println_safe!("{}", catalog::tf("rt_resuming_window", &[&(resume_note(&cp))]));
                println_safe!("{}", catalog::tf("rt_ranges_in", &[&(rp.display())]));
                prev = Some(cp.clone());
                reanudar_tramos = true;
                match resume_plan(&cp, mode, w.end as u64) {
                    // El checkpoint fija DÓNDE vuelve el bisturí: los tramos se
                    // recortan desde su último sector completado.
                    Some(p) => resume_from = Some(p),
                    None => {
                        println_safe!("{}", catalog::tf("rt_window_done", &[&(crate::state::state_path(&o.log_dir, o.id).display())]));
                        ventana_agotada = true;
                    }
                }
            } else {
                println_safe!("{}", catalog::tf("rt_new_overwrites", &[&(resume_note(&cp)), &(crate::state::state_path(&o.log_dir, o.id).display())]));
            }
        } else if let Some(plan) = resume_plan(&cp, mode, ctx.total as u64) {
            println_safe!("{}", catalog::tf("rt_pass_label", &[&(resume_note(&cp))]));
            let reanudar = if action == Action::Resume {
                true // el usuario ya eligió reanudar
            } else {
                match ask(io, &catalog::t("rt_resume_q")) {
                    Some(l) => l.trim().is_empty() || l.trim().eq_ignore_ascii_case("y"),
                    None => false,
                }
            };
            if reanudar {
                resume_from = Some(plan);
                prev = Some(cp.clone());
            } else {
                println_safe!("{}", catalog::t("rt_fresh_start"));
            }
        }
    }
    // Rango: el del checkpoint si se reanuda; si no, el fijado por el panel de
    // ajuste o por `--start/--end`, o preguntado (número o Mb con 'M').
    // Aquí es donde el ajuste declarado en el panel se convierte en las
    // opciones que ve el motor (effective_options): lo que el panel muestra ES lo
    // que la pasada aplica, con los mismos topes con que fue editado.
    if ventana_agotada {
        // El checkpoint dice que la ventana ya está recorrida: no hay nada que
        // relanzar (y barrirla otra vez sería tocar lo ya reparado).
        return None;
    }
    let opciones = effective_options(o, ajuste, ventana);
    let total64 = ctx.total as u64;
    let (start, end) = launch_range(
        io,
        ventana,
        resume_from.as_ref(),
        &opciones,
        total64,
        replan,
    )?;
    if start >= end {
        println_safe!("{}", catalog::tf("rt_range_empty", &[&(start), &(end), &(ctx.total)]));
        return None;
    }
    let write_mode = mode != RunMode::Scan;
    let (display, src) = match ctx.target.open(write_mode) {
        Ok(v) => v,
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("rt_open_err", &[&(e)]));
            return None;
        }
    };
    // Reanudar implica preservar el histórico de la cadena de logs (misma
    // regla que el CLI con --resume). El clone por pasada evita que el
    // merge se propague a las pasadas siguientes del menú.
    let mut oo = if prev.is_some() {
        CommonOpts {
            merge: true,
            resume: reanudar_tramos,
            ..opciones.clone()
        }
    } else {
        opciones
    };
    // Ventana derivada: el artefacto se escribe AQUÍ (el anuncio no escribe
    // nada) y la pasada se arma como quirúrgica, con el mismo verbo y las
    // mismas puertas que `--import-map` por CLI. El maestro solo se leyó.
    let plan = match ventana {
        Some(w) => {
            let maestro = match crate::mapfile::MapFile::load(&w.master) {
                Ok(m) => m,
                Err(e) => {
                    eprintln_safe!("{}", catalog::tf("rt_master_read_err", &[&(w.master.display()), &(e)]));
                    return None;
                }
            };
            if let Err(e) = write_window_artifact(&maestro, w) {
                eprintln_safe!("{}", catalog::tf("rt_derived_write_err", &[&(w.artifact.display()), &(e)]));
                return None;
            }
            println_safe!("{}", catalog::tf("rt_derived_written", &[&(w.artifact.display())]));
            match crate::build_surgical_plan(&oo, mode, src.sector_count(), (start as u32, end as u32)) {
                Ok(p) => p,
                Err(_) => return None,
            }
        }
        None => None,
    };
    let plan = match plan {
        Some(p) if p.ranges.is_empty() => {
            println_safe!("{}", catalog::t("rt_nothing_pending"));
            crate::state::Checkpoint::remove(&crate::state::state_path(&o.log_dir, o.id));
            crate::state::RangePlan::remove(&crate::state::ranges_path(&o.log_dir, o.id));
            return None;
        }
        other => other,
    };
    // La ventana efectiva de la pasada es la del plan: del primer al último
    // tramo (la barra y los contadores zooman sobre la zona dañada).
    let (run_start, run_end) = match &plan {
        Some(p) => (p.window.0, p.window.1),
        None => (start as u32, end.min(u32::MAX as u64) as u32),
    };
    oo.start = run_start;
    oo.end = Some(run_end);
    // La pasada corre en el renderer: texto plano = aquí mismo; interfaz viva =
    // hilo del motor + panel de ejecución (con su checkpoint garantizado por el
    // hook `progress` del motor, igual que en CLI).
    let dev_path = ctx.dev_path.clone();
    let etiqueta = display.clone();
    let vista = view.run_pass(
        Box::new(move || {
            let mut src = src;
            process_run_menu(
                &mut *src,
                &display,
                dev_path.as_deref(),
                &oo,
                run_start,
                run_end,
                mode,
                prev.as_ref(),
                plan,
            )
        }),
        &etiqueta,
        (run_start, run_end),
    );
    if vista.code != ExitCode::SUCCESS {
        println_safe!("{}", catalog::t("rt_pass_ended_err"));
    }
    // El checkpoint cambia con cada pasada (se borra al completar y se
    // actualiza al abortar): se relee para la próxima oferta.
    ctx.pending = load_pending(&o.log_dir, o.id).ok().flatten();
    Some(vista)
}

/// What the last run said before leaving, so its closure can show it.
#[derive(Debug)]
pub struct ClosureSummary {
    /// Summary rows, taken from the counters the engine closed with.
    pub lines: Vec<String>,
    /// The run did not reach the end (the operator aborted it or it failed alone).
    pub aborted: bool,
}

/// Rows of the closure panel (CLOSURE mockup): the verdict, the summary from the
/// run's report and what is left pending. Without a previous run it invents no
/// numbers: it says only what it knows.
pub fn closure_lines(ultima: Option<&ClosureSummary>, pendientes: bool) -> Vec<String> {
    let mut v = Vec::new();
    match ultima {
        Some(r) => {
            v.push(if r.aborted {
                catalog::t("rt_title_interrupted")
            } else {
                catalog::t("rt_title_complete")
            });
            v.push(String::new());
            v.extend(r.lines.iter().cloned());
            v.push(String::new());
        }
        None => v.push(
            catalog::t("rt_pass_closed"),
        ),
    }
    v.push(if pendientes {
        catalog::t("rt_work_pending")
    } else {
        catalog::t("rt_all_done")
    });
    v
}

// ---------- forense de solo lectura (visor fs vivo) -------------------------

/// Forensics · fs: interactive viewer of the logical layer. Every turn paints the
/// current directory with the numbered rows of `regrow fs ls`; a number selects,
/// d enters, u goes up, v dumps hex (up to 4 sectors per entry) and Esc leaves.
/// All navigation is local: the machine only sees the final Esc (ViewerFs → Back).
/// The medium is never written: the handle is the CLI's own read-only opening.
pub fn run_fs_viewer(io: &mut dyn KeyIO, o: &CommonOpts) {
    let mut args: Vec<String> = Vec::new();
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
    let mut vis = match crate::fsops::FsViewer::open(&args) {
        Ok(v) => v,
        Err((msg, _)) => {
            println_safe!("{msg}");
            println_safe!("{}", catalog::t("rt_fs_part_hint"));
            return;
        }
    };
    println_safe!("{}", catalog::tf("rt_fs_readonly", &[&(vis.label)]));
    let mut cur = vis.root;
    let mut pila: Vec<usize> = Vec::new();
    let mut sel: Option<usize> = None;
    loop {
        for l in vis.listing(cur) {
            println_safe!("{l}");
        }
        if let Some(s) = sel {
            println_safe!("{}", catalog::tf("rt_fs_selected", &[&(vis.walk.entries[s].name)]));
        }
        println_safe!("{}", catalog::t("rt_fs_keys"));
        let key = match io.read_key(&catalog::t("rt_key_q")) {
            Some(k) => k,
            None => return,
        };
        match key {
            Key::Esc => return,
            Key::Num(0) => sel = None,
            Key::Num(n) => {
                let kids = vis.kids(cur);
                match kids.get(n - 1) {
                    Some(&k) => sel = Some(k),
                    None => println_safe!("{}", catalog::tf("rt_fs_no_entry", &[&(n)])),
                }
            }
            Key::Char('d') => match sel {
                Some(s) if vis.walk.entries[s].is_directory => {
                    pila.push(cur);
                    cur = s;
                    sel = None;
                }
                Some(s) => println_safe!("{}", catalog::tf("rt_fs_not_dir", &[&(vis.walk.entries[s].name)])),
                None => println_safe!("{}", catalog::t("rt_fs_pick_first")),
            },
            Key::Char('u') => match pila.pop() {
                Some(p) => {
                    cur = p;
                    sel = None;
                }
                None => println_safe!("{}", catalog::t("rt_fs_at_root")),
            },
            Key::Char('v') => {
                let target = sel.unwrap_or(cur);
                let nombre = vis.walk.entries[target].name.clone();
                let sectores = vis.walk.entries[target].sectors;
                let bytes = vis.read_entry(target, 4);
                println_safe!("{}", catalog::tf("rt_fs_hex_title", &[&(nombre), &(bytes.len() / 512), &(sectores)]));
                for l in crate::fsops::hex_dump_lines(&bytes) {
                    println_safe!("{l}");
                }
            }
            _ => {}
        }
    }
}

// ---------- MEDIO: smart / selftest / speedtest (los tres de solo lectura) --

/// Runner's target: opened the way the CLI would open it (raw, dev or image).
fn target_args(o: &CommonOpts, head: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = head.iter().map(|s| s.to_string()).collect();
    if let Some(n) = o.raw {
        args.extend_from_slice(&["--raw".into(), n.to_string()]);
    } else if let Some(p) = &o.dev {
        args.extend_from_slice(&["--dev".into(), p.display().to_string()]);
    } else if let Some(p) = &o.image {
        args.push(p.display().to_string());
    }
    if o.id_explicit {
        args.extend_from_slice(&["--id".into(), o.id.to_string()]);
    }
    args
}

/// MEDIUM · smart: the screen IS the result, with the SAME output (and the same
/// code) as `regrow smart`: SMART when there is a device, forensic ATA when the
/// direct path exists, and the honest word when it does not.
pub fn run_smart_view(o: &CommonOpts) -> ExitCode {
    crate::cli_smart(&target_args(o, &[]))
}

/// MEDIUM · selftest: `None` prints the record; a variant starts or aborts the
/// matching smartctl mandate. On an image the CLI tells the truth (rc 2) and
/// nothing is started.
pub fn run_selftest_view(o: &CommonOpts, kind: Option<SelftestKind>) -> ExitCode {
    let head: &[&str] = match kind {
        None => &["status"],
        Some(SelftestKind::Short) => &["short"],
        Some(SelftestKind::Long) => &["long"],
        Some(SelftestKind::Conveyance) => &["conveyance"],
        Some(SelftestKind::Abort) => &["abort"],
    };
    crate::cli_selftest(&target_args(o, head))
}

/// PASSES · speedtest: linear or seek, through the SAME path as the CLI
/// (`cli_speedtest` with its `build_opts` inside). It writes no data: no log and
/// no checkpoint.
pub fn run_speedtest_view(o: &mut CommonOpts, seek: bool) -> ExitCode {
    o.seek = seek;
    crate::cli_speedtest(o)
}

fn run_recover_view(io: &mut dyn KeyIO, o: &CommonOpts, modo: RecoverMode) {
    let Some(p) = &o.image else {
        println_safe!("{}", catalog::t("rt_rec_need_image"));
        return;
    };
    let Some(m) = &o.map_path else {
        println_safe!("{}", catalog::t("rt_rec_need_map"));
        return;
    };
    let Some(out) = ask(io, &catalog::t("rt_rec_out_q")) else {
        return;
    };
    let out = out.trim();
    if out.is_empty() {
        return;
    }
    // El modo del panel se traduce al MISMO --carve de la CLI; el manifiesto
    // DFXML (MANIFIESTO.jsonl + MANIFIESTO.xml) lo escribe cli_recover por
    // defecto, como siempre.
    let carve = match modo {
        RecoverMode::Metadata => "off",
        RecoverMode::Carving => "full",
        RecoverMode::Both => "auto",
    };
    let _ = crate::recover::cli_recover(&[
        p.display().to_string(),
        "--map".into(),
        m.display().to_string(),
        "--out".into(),
        out.to_string(),
        "--carve".into(),
        carve.into(),
    ]);
}

// ---------- MAPAS: viewers de resultado corto sobre el mapfile -------------

/// Validation of the surfmap resolution in the menu: empty = the usual one, and
/// only 16..=8192 is accepted; anything else is None (the caller announces the
/// honest note and goes on with the default). The ceiling matches the CLI's.
pub fn surfmap_cells(line: &str) -> Option<usize> {
    let s = line.trim();
    if s.is_empty() {
        return Some(crate::surfmap::SURFMAP_DEFAULT_CELLS);
    }
    let n: u32 = s.parse().ok()?;
    if (16..=8192).contains(&n) {
        Some(n as usize)
    } else {
        None
    }
}

/// The five live MAPS viewers (plus annotate's honest refusal) reuse the verbs
/// and grammar of `regrow maps`: stats, diff, export, import and surfmap. The menu
/// only asks for paths; it never re-implements formats.
pub fn run_maps_view(io: &mut dyn KeyIO, o: &CommonOpts, item: super::app::MapsItem) -> ExitCode {
    let Some(map) = &o.map_path else {
        println_safe!("{}", catalog::t("rt_maps_need_map"));
        return ExitCode::from(2);
    };
    let map_s = map.to_string_lossy().into_owned();
    match item {
        super::app::MapsItem::Stats => crate::mapops::cli_maps(&["status".into(), map_s]),
        super::app::MapsItem::Diff => match ask(io, &catalog::t("rt_diff_map_q")) {
            Some(p) if !p.trim().is_empty() && !is_back_request(&p) => {
                crate::mapops::cli_maps(&["diff".into(), map_s, p.trim().to_string()])
            }
            _ => {
                println_safe!("{}", catalog::t("rt_diff_need_map"));
                ExitCode::from(2)
            }
        },
        super::app::MapsItem::Export => match ask(
            io,
            &catalog::t("rt_export_out_q"),
        ) {
            Some(p) if !p.trim().is_empty() && !is_back_request(&p) => {
                crate::mapops::cli_maps(&["export".into(), map_s, p.trim().to_string()])
            }
            _ => {
                println_safe!("{}", catalog::t("rt_export_need_file"));
                ExitCode::from(2)
            }
        },
        super::app::MapsItem::Import => match ask(io, &catalog::t("rt_import_text_q")) {
            Some(t) if !t.trim().is_empty() && !is_back_request(&t) => {
                let texto = t.trim().to_string();
                let destino = match ask(io, &catalog::t("rt_import_bin_q")) {
                    Some(d) if !d.trim().is_empty() && !is_back_request(&d) => d.trim().to_string(),
                    _ => {
                        let mut s = texto.clone();
                        s.push_str(".map");
                        s
                    }
                };
                crate::mapops::cli_maps(&["import".into(), texto, "--out".into(), destino])
            }
            _ => {
                println_safe!("{}", catalog::t("rt_import_need_text"));
                ExitCode::from(2)
            }
        },
        super::app::MapsItem::Annotate => {
            println_safe!("{}", catalog::t("rt_annotate_cli"));
            ExitCode::from(2)
        }
        super::app::MapsItem::Surfmap => {
            // Lanzamiento ligero: el dominio lo fija el propio mapa binario;
            // la resolución se valida aquí. Se dibuja con el MISMO productor
            // del CLI (`surfmap::render_mapfile`) y el mismo default de salida
            // (<mapa>.surfmap.html); la ruta escrita se muestra al operador.
            let m = match crate::mapfile::MapFile::load(map) {
                Ok(m) => m,
                Err(e) => {
                    println_safe!("{}", catalog::tf("rt_map_read_err", &[&(e)]));
                    return ExitCode::from(1);
                }
            };
            let cells = match ask(io, &catalog::t("rt_surf_res_q")) {
                Some(l) => match surfmap_cells(&l) {
                    Some(c) => c,
                    None => {
                        println_safe!("{}", catalog::t("rt_surf_res_bad"));
                        crate::surfmap::SURFMAP_DEFAULT_CELLS
                    }
                },
                None => crate::surfmap::SURFMAP_DEFAULT_CELLS,
            };
            let out = match ask(io, &catalog::t("rt_surf_out_q")) {
                Some(p) if !p.trim().is_empty() && !is_back_request(&p) => PathBuf::from(p.trim()),
                _ => {
                    let mut s = map_s;
                    s.push_str(".surfmap.html");
                    PathBuf::from(s)
                }
            };
            let html = match crate::surfmap::render_mapfile(&m, cells, 0, m.sector_count) {
                Ok(h) => h,
                Err(e) => {
                    println_safe!("{e}");
                    return ExitCode::from(1);
                }
            };
            match std::fs::write(&out, html.as_bytes()) {
                Ok(()) => {
                    println_safe!("{}", catalog::tf("rt_surf_written", &[&(out.display())]));
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    println_safe!("{}", catalog::tf("write_err", &[&(out.display()), &(e)]));
                    ExitCode::from(1)
                }
            }
        }
    }
}

// ---------- panel de estadísticas por unidad ----------

/// An entry of the unit map: a DISK*.LOG file (or the legacy HDD*.LOG) in the
/// records directory.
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

/// Visual map of a unit's state: 520 '░' cells; the B/R glyphs and the slowness
/// bands T/U/V/D (legacy A/N→B, C/D→R, P→X) are painted per run; R and B rule over
/// the bands, and among bands the worst one rules. The S…L span paints '█' only
/// where the cell is still '░'.
/// span = (end − start) / 520.
pub fn render_map(span_start: u64, span_end: u64, records: &[Record]) -> Vec<char> {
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

/// STATUS screen: the records directory listed with each unit's map.
pub fn statistics(io: &mut dyn KeyIO, o: &CommonOpts) {
    let entries = match drive_map(&o.log_dir) {
        Ok(v) => v,
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("maps_cant_read", &[&(o.log_dir.display()), &(e)]));
            return;
        }
    };
    if entries.is_empty() {
        println_safe!("{}", catalog::tf("st_empty", &[&(o.log_dir.display())]));
        return;
    }
    for e in &entries {
        println_safe!();
        println_safe!("{}", catalog::tf("st_unit_title", &[&(e.unit)]));
        // El log registro solo anomalías + bordes S/L. Con L la pasada está
        // cerrada y el span es exacto; sin L (pasada interrumpida) solo se
        // conoce el arranque y las anomalías registradas hasta la pausa.
        if let Some((s, en, closed)) = crate::log::scan_extent(&e.log) {
            if closed {
                println_safe!("{}", catalog::tf("st_scanned", &[&(en - s), &(s), &(en)]));
            } else {
                println_safe!("{}", catalog::tf("st_interrupted", &[&(s), &(en - 1)]));
            }
            println_safe!("{}", catalog::t("st_legend"));
            for chunk in render_map(s, en, &e.log.records).chunks(104) {
                println_safe!("|{}|", chunk.iter().collect::<String>());
            }
        }
        let ps = PanelStats::from_records(&e.log.records);
        println_safe!("{}", catalog::tf("st_bad_persistent", &[&(ps.remain_bad)]));
        println_safe!("{}", catalog::tf("st_recovered", &[&(ps.ever_recovered)]));
        let lento = ps.delays + ps.slow1 + ps.slow2 + ps.slow3;
        if lento > 0 {
            println_safe!("{}", catalog::tf("st_slow", &[&(lento), &(ps.slow1), &(ps.slow2), &(ps.slow3), &(ps.delays)]));
        }
        if let Some(when) = crate::log::log_created(&e.log.raw_footer) {
            println_safe!("{}", catalog::tf("st_last_pass", &[&(when)]));
        }
    }
    // los checkpoints pendientes también se ven aquí, para que
    // el usuario sepa en qué unidad hay una pasada interrumpida que reanudar.
    let pend = list_pending(&o.log_dir);
    if !pend.is_empty() {
        println_safe!();
        println_safe!("{}", catalog::t("st_interrupted_head"));
        for (unit, cp) in &pend {
            println_safe!("{}", catalog::tf("st_unit_cp", &[&(unit), &(resume_note(cp))]));
        }
    }
    loop {
        println_safe!();
        println_safe!("{}", catalog::t("st_opt1"));
        println_safe!("{}", catalog::t("st_opt2"));
        println_safe!("{}", catalog::t("st_opt3"));
        println_safe!("{}", catalog::t("st_opt4"));
        println_safe!("{}", catalog::t("st_opt5"));
        println_safe!("{}", catalog::t("st_opt6"));
        let choice = match ask(io, &catalog::t("st_prompt")) {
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
                    io,
                    &catalog::t("st_delete_q"),
                ) {
                    Some(l) => l.trim().eq_ignore_ascii_case("y"),
                    None => return,
                };
                if ok {
                    for e in &entries {
                        if let Err(err) = fs::remove_file(&e.path) {
                            eprintln_safe!("{}", catalog::tf("st_del_err", &[&(e.path.display()), &(err)]));
                        }
                    }
                    // Un checkpoint sin su log parcial no tiene sentido: la
                    // reanudación perdería los flags ya registrados.
                    for (unit, _) in list_pending(&o.log_dir) {
                        Checkpoint::remove(&state_path(&o.log_dir, unit));
                    }
                    println_safe!("{}", catalog::t("st_deleted"));
                    return;
                }
            }
            "6" => return,
            _ => println_safe!("{}", catalog::t("st_bad_choice")),
        }
    }
}

fn list_flag(entries: &[MapEntry], flags: &[Flag]) {
    for e in entries {
        let mut n = 0usize;
        for r in &e.log.records {
            if flags.contains(&r.flag) {
                println_safe!("{}", catalog::tf("st_unit_row", &[&(e.unit), &(r.render_line())]));
                n += 1;
            }
        }
        if n == 0 {
            let letters: String = flags.iter().map(|f| f.char()).collect();
            println_safe!("{}", catalog::tf("st_unit_none", &[&(e.unit), &(letters)]));
        }
    }
}

// ---------- filas de pantalla ----------

/// One-line bar with the open objective's path and medium kind.
pub fn objective_bar(ctx: &Ctx) -> String {
    catalog::tf("rt_bar", &[&(ctx.target.path().display()), &(ctx.media.label())])
}

/// Rows of the SIMPLE menu.
pub fn home_simple_lines() -> Vec<String> {
    vec![
        catalog::t("menu_simple"),
        catalog::t("menu_s1"),
        catalog::t("menu_s2"),
        catalog::t("menu_s3"),
        catalog::t("menu_s4"),
        catalog::t("menu_s5"),
        catalog::t("menu_s9"),
        catalog::t("menu_0quit"),
    ]
}

/// Rows of the EXPERT menu (the groups).
pub fn home_expert_lines() -> Vec<String> {
    vec![
        catalog::t("menu_expert"),
        catalog::t("menu_e1"),
        catalog::t("menu_e2"),
        catalog::t("menu_e3"),
        catalog::t("menu_e4"),
        catalog::t("menu_e5"),
        catalog::t("menu_e6"),
        catalog::t("menu_e7"),
        catalog::t("menu_e8"),
        catalog::t("menu_e9"),
        catalog::t("menu_0quit"),
    ]
}

/// Rows of one group's item list.
pub fn group_lines(g: Group) -> Vec<String> {
    match g {
        Group::Runs => vec![
            catalog::t("grp_pasadas"),
            catalog::t("grp_p1"),
            catalog::t("grp_p2"),
            catalog::t("grp_p3"),
            catalog::t("grp_p4"),
            catalog::t("grp_p5"),
            catalog::t("grp_p6"),
            catalog::t("esc_back"),
        ],
        Group::Rescue => vec![
            catalog::t("grp_rescate"),
            catalog::t("grp_r1"),
            catalog::t("grp_r2"),
            catalog::t("esc_back"),
        ],
        Group::Forensics => vec![
            catalog::t("grp_forense"),
            catalog::t("grp_f1"),
            catalog::t("grp_f2"),
            catalog::t("esc_back"),
        ],
        Group::Maps => vec![
            catalog::t("grp_mapas"),
            catalog::t("grp_m1"),
            catalog::t("grp_m2"),
            catalog::t("grp_m3"),
            catalog::t("grp_m4"),
            catalog::t("grp_m5"),
            catalog::t("grp_m6"),
            catalog::t("esc_back"),
        ],
        Group::Structures => vec![
            catalog::t("grp_estructuras"),
            catalog::t("grp_x1"),
            catalog::t("grp_x2"),
            catalog::t("esc_back"),
        ],
        Group::Media => vec![
            catalog::t("grp_medio"),
            catalog::t("grp_d1"),
            catalog::t("grp_d2"),
            catalog::t("grp_d3"),
            catalog::t("grp_d4"),
            catalog::t("esc_back"),
        ],
    }
}

/// Rows of the TARGET screen: the detected units, the chosen one marked.
pub fn target_lines(state: &AppState) -> Vec<String> {
    let mut v = vec![catalog::t("obj_title")];
    for (i, m) in state.targets.iter().enumerate() {
        let sel = if i == state.target { "▶ " } else { "  " };
        let gate = if m.gate_image() { catalog::t("obj_gate") } else { String::new() };
        let resume = if m.resumable { catalog::t("obj_resumable") } else { String::new() };
        v.push(format!(
            "{sel}{}. {} — {} · {}{}{}",
            i + 1,
            m.path.display(),
            m.sectors.map(|s| s.to_string()).unwrap_or_else(|| "?".into()),
            m.media.label(),
            gate,
            resume
        ));
    }
    v.push(catalog::t("obj_r_hint"));
    v
}

/// Rows of the RESUME screen: checkpoints found on disk that left sectors
/// pending.
pub fn resume_lines(state: &AppState) -> Vec<String> {
    let mut v = vec![catalog::t("resume_title")];
    if state.pending.is_empty() {
        v.push(catalog::t("resume_none"));
    }
    for (i, p) in state.pending.iter().enumerate() {
        v.push(catalog::tf("resume_row", &[&(i + 1), &(p.unit), &(action_label(p.action))]));
    }
    v.push(catalog::t("resume_keys"));
    v
}

/// Rows of the AJUSTE panel: every setting with the value the engine will
/// use and the reason of its gate (`solido` is what opens the jobs gate).
pub fn tuning_lines(state: &AppState, solido: bool) -> Vec<String> {
    let a = &state.tuning;
    let durabilidad = match a.sync {
        None => catalog::t("adj_sync_auto"),
        Some(crate::engine::SyncLevel::Off) => catalog::t("adj_sync_off"),
        Some(crate::engine::SyncLevel::Checkpoint) => catalog::t("adj_sync_cp"),
        Some(crate::engine::SyncLevel::Every) => catalog::t("adj_sync_every"),
        Some(crate::engine::SyncLevel::Sector) => catalog::t("adj_sync_sector"),
    };
    let jobs = a.jobs.map(|j| j.to_string()).unwrap_or_else(|| "OFF".into());
    let jobs_puerta = if solido {
        catalog::tf("adj_jobs_on", &[&(crate::engine::MAX_JOBS)])
    } else {
        catalog::t("adj_jobs_off")
    };
    vec![
        catalog::t("adj_title"),
        catalog::tf("adj_row1", &[&(a.bulk)]),
        catalog::tf("adj_row2", &[&(if a.prefetch { "ON" } else { "OFF" })]),
        catalog::tf("adj_row3", &[&(jobs), &(jobs_puerta)]),
        catalog::tf("adj_row4", &[&(durabilidad)]),
        catalog::tf(
            "adj_row5",
            &[&match a.compare {
                Some(true) => "ON",
                Some(false) => "OFF",
                None => "AUTO",
            }],
        ),
        catalog::tf("adj_row6", &[&(a.block_cap), &(a.retries)]),
        catalog::tf(
            "adj_row7",
            &[&match a.window {
                Some((s, e)) => format!("{s}..{e}"),
                None => "—".to_string(),
            }],
        ),
        catalog::t("adj_keys"),
        catalog::t("adj_parity"),
        catalog::t("adj_esc"),
    ]
}

/// An AJUSTE panel field from its number or from the name exactly as it is shown
/// (T29): `1`/`bulk`, `7`/`window`/`ventana`… None = it is not a field.
pub fn tuning_field_number(campo: &str) -> Option<u8> {
    match campo.trim().to_ascii_lowercase().as_str() {
        "1" | "bulk" => Some(1),
        "2" | "prefetch" => Some(2),
        "3" | "jobs" => Some(3),
        "4" | "durability" | "durabilidad" => Some(4),
        "5" | "verify" | "verification" => Some(5),
        "6" | "block" | "retries" => Some(6),
        "7" | "window" | "ventana" => Some(7),
        _ => None,
    }
}

/// Closed values the subpanel may offer (T29): exactly the ones the CLI would
/// accept (RF-4). Empty = a free-value field (inline entry) or a closed gate
/// (jobs without solid media: the gate is the answer).
pub fn tuning_options(campo: u8, solido: bool) -> Vec<String> {
    match campo {
        1 => ["128", "256", "512", "1024"].iter().map(|s| s.to_string()).collect(),
        2 => vec!["on".to_string(), "off".to_string()],
        3 if solido => (1..=crate::engine::MAX_JOBS).map(|n| n.to_string()).collect(),
        4 => ["auto", "off", "checkpoint", "every", "sector"].iter().map(|s| s.to_string()).collect(),
        5 => vec!["auto".to_string(), "on".to_string(), "off".to_string()],
        _ => Vec::new(), // 3 sin sólido (puerta), 6 y 7 (valor libre)
    }
}

fn tuning_current(state: &AppState, campo: u8) -> String {
    let a = &state.tuning;
    match campo {
        1 => a.bulk.to_string(),
        2 => (if a.prefetch { "ON" } else { "OFF" }).to_string(),
        3 => a.jobs.map(|j| j.to_string()).unwrap_or_else(|| "OFF".into()),
        4 => match a.sync {
            None => "AUTO".to_string(),
            Some(crate::engine::SyncLevel::Off) => "OFF".into(),
            Some(crate::engine::SyncLevel::Checkpoint) => "CHECKPOINT".into(),
            Some(crate::engine::SyncLevel::Every) => "EVERY".into(),
            Some(crate::engine::SyncLevel::Sector) => "SECTOR".into(),
        },
        5 => match a.compare {
            Some(true) => "ON".to_string(),
            Some(false) => "OFF".into(),
            None => "AUTO".into(),
        },
        6 => format!("{} {}", a.block_cap, a.retries),
        7 => match a.window {
            Some((s, e)) => format!("{s}..{e}"),
            None => catalog::t("adj_full"),
        },
        _ => String::new(),
    }
}

/// Rows of the AJUSTE·FIELD subpanel (T29): numbered options with the current one
/// highlighted (click≡key on the row), a gate with its reason when it is closed, or
/// the CLI's inline grammar for the free-value fields.
pub fn tuning_field_lines(state: &AppState, campo: u8, solido: bool, _dominio: u64) -> Vec<String> {
    let nombre = catalog::t(match campo {
        1 => "adj_n1",
        2 => "adj_n2",
        3 => "adj_n3",
        4 => "adj_n4",
        5 => "adj_n5",
        6 => "adj_n6",
        _ => "adj_n7",
    });
    let mut v = vec![
        catalog::tf("scr_ajuste_campo", &[&(nombre)]),
        catalog::tf("adj_campo_cur", &[&(tuning_current(state, campo))]),
    ];
    let opts = tuning_options(campo, solido);
    if opts.is_empty() {
        if campo == 3 {
            // puerta: mismo motivo que la fila del panel; nada que ofrecer
            v.push(catalog::t("adj_jobs_off"));
        } else if campo == 6 {
            v.push(catalog::t("adj_free6"));
        } else {
            v.push(catalog::t("adj_free7"));
        }
        // T38: sin opciones la lectura es un ask libre que YA estrena la
        // pregunta; ponerla también en el frame la pintaba dos veces.
        return v;
    }
    let actual = tuning_current(state, campo);
    for (i, op) in opts.iter().enumerate() {
        if op.eq_ignore_ascii_case(&actual) {
            v.push(format!("  {}. ▶{}◀", i + 1, op));
        } else {
            v.push(format!("  {}. {}", i + 1, op));
        }
    }
    v.push(catalog::t("adj_campo_q"));
    v
}

/// Editing the setting panel: one "field value…" row from the operator, with the
/// SAME validations and caps the CLI would apply (same rejection, same clamp).
/// Err = the honest reason the operator sees; the state does not change.
pub fn tuning_edit(
    state: &mut AppState,
    campo: &str,
    args: &[&str],
    solido: bool,
    dominio: u64,
) -> Result<(), String> {
    // Acepta el número del panel o su nombre tal cual se muestra (campo A3:
    // la intuición del operador es escribir `bulk 256`, no `1 256`). Misma
    // validación y mismos rechazos con motivo. Un campo sin valor ya no es un
    // error: el renderer lo deriva al subpanel de opciones (T29).
    let campo = match tuning_field_number(campo) {
        Some(1) => "1",
        Some(2) => "2",
        Some(3) => "3",
        Some(4) => "4",
        Some(5) => "5",
        Some(6) => "6",
        Some(_) => "7",
        None => return Err(catalog::tf("adj_err_field", &[&(campo.trim())])),
    };
    match campo {
        "1" => {
            let Some(v) = args.first() else {
                return Err(catalog::t("adj_err_bulk_value"));
            };
            match v.parse::<usize>() {
                Ok(n) if state.set_bulk(n) => Ok(()),
                Ok(n) => Err(catalog::tf("adj_err_bulk_bad", &[&(n)])),
                Err(_) => Err(catalog::t("adj_err_number")),
            }
        }
        "2" => match args.first().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("on") => {
                state.set_prefetch(true);
                Ok(())
            }
            Some("off") => {
                state.set_prefetch(false);
                Ok(())
            }
            _ => Err(catalog::t("adj_err_prefetch")),
        },
        "3" => {
            let Some(v) = args.first() else {
                return Err(catalog::t("adj_err_jobs_value"));
            };
            match v.parse::<usize>() {
                Ok(n) if state.set_jobs(n, solido) => Ok(()),
                Ok(n) => Err(catalog::tf("adj_err_jobs_off", &[&(n)])),
                Err(_) => Err(catalog::t("adj_err_number")),
            }
        }
        "4" => {
            let raw = args.first().map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
            match raw.as_str() {
                "auto" => {
                    state.set_sync(None);
                    Ok(())
                }
                "off" => {
                    state.set_sync(Some(crate::engine::SyncLevel::Off));
                    Ok(())
                }
                "checkpoint" => {
                    state.set_sync(Some(crate::engine::SyncLevel::Checkpoint));
                    Ok(())
                }
                "every" => {
                    state.set_sync(Some(crate::engine::SyncLevel::Every));
                    Ok(())
                }
                "sector" => {
                    state.set_sync(Some(crate::engine::SyncLevel::Sector));
                    Ok(())
                }
                _ => Err(catalog::t("adj_err_dur")),
            }
        }
        "5" => match args.first().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("on") => {
                state.set_compare(Some(true));
                Ok(())
            }
            Some("off") => {
                state.set_compare(Some(false));
                Ok(())
            }
            Some("auto") => {
                state.set_compare(None);
                Ok(())
            }
            _ => Err(catalog::t("adj_err_verify")),
        },
        "6" => {
            let (Some(b), Some(r)) = (args.first(), args.get(1)) else {
                return Err(catalog::t("adj_err_block"));
            };
            match (b.parse::<usize>(), r.parse::<u32>()) {
                (Ok(b), Ok(r)) => {
                    state.set_block_cap(b);
                    state.set_retries(r);
                    Ok(())
                }
                _ => Err(catalog::t("adj_err_block_nums")),
            }
        }
        "7" => match (args.first(), args.get(1)) {
            (None, None) => {
                state.set_window(None, None, dominio);
                Ok(())
            }
            (Some(s), Some(e)) => match (s.parse::<u64>(), e.parse::<u64>()) {
                (Ok(s), Ok(e)) if state.set_window(Some(s), Some(e), dominio) => Ok(()),
                (Ok(s), Ok(e)) => Err(catalog::tf("adj_err_window", &[&(s), &(e), &(dominio)])),
                _ => Err(catalog::t("adj_err_range")),
            },
            _ => Err(catalog::t("adj_err_window_pair")),
        },
        _ => Err(catalog::tf("adj_err_field", &[&(campo)])),
    }
}

/// Numbered list of islands (rows of the mockup): ■/□ mark, number, range
/// [start, end), sectors, MiB and the honest situation derived from the island's own
/// data. Row n corresponds to `state.islands[n-1]`; a click on the row equals its
/// number (the usual parity), so every island must be ONE physical row: the frame
/// wraps what overflows and a split row would shift the ones after it, breaking that
/// parity. That is why the situation is shortened when needed — the number, the range
/// and the size are never shortened: they are what makes an island attackable.
/// With a known height (`state.islands_rows`, T43) the list comes out in pages and a
/// line says which ones it shows and of how many; with no height to respect it comes
/// out whole and no page key is promised.
pub fn islands_lines(state: &AppState, islas: &[crate::mapfile::Island]) -> Vec<String> {
    // Ancho útil máximo del frame: ANCHO_MAX (78) − 2 bordes − 1 margen tras ║.
    const ANCHO_FILA: usize = 75;
    let plural = if islas.len() == 1 { catalog::t("isl_singular") } else { catalog::t("isl_plural") };
    let mut v = vec![catalog::tf("isl_title", &[&(islas.len()), &(plural)])];
    // T47: con el mismo mapa, ISLOTES y las «áreas» de `maps status` dan
    // cuentas distintas y en pantalla se leía como contradicción. No lo es:
    // islotes fusiona tramos no-buenos contiguos aunque difiera el estado y
    // traga huecos sin mapear. Se dice aquí, junto al número que sorprende.
    if islas.len() > 1 {
        v.push(catalog::t("isl_note_fusion"));
    }
    // T43: con la altura conocida (el renderer la ajusta) la lista sale por
    // páginas y el paginador dice cuántas filas muestra y cuántas hay. Sin
    // altura que respetar (plano) sale la lista entera y no se promete ningún
    // número de página.
    let filas = state.islands_rows;
    let paginas = if filas > 0 {
        islas.len().div_ceil(filas).max(1)
    } else {
        1
    };
    let pagina = state.islands_page.min(paginas - 1);
    let ini = pagina * filas;
    let fin = if filas > 0 {
        (ini + filas).min(islas.len())
    } else {
        islas.len()
    };
    for (j, isl) in islas[ini..fin].iter().enumerate() {
        let i = ini + j;
        let marcado = state.marked.contains(&i);
        // Situación en tres longitudes: la llena (la que se prefiere), la media
        // y la esencia. Se pinta la más larga que quepa en la fila.
        let (llena, media, esencia) = if isl.scraped == isl.len {
            (
                if isl.retries_max > 0 {
                    catalog::tf("isl_full_scratch", &[&(isl.retries_max)])
                } else {
                    catalog::t("isl_full_scratch2")
                },
                if isl.retries_max > 0 {
                    catalog::tf("isl_mid_scratch", &[&(isl.retries_max)])
                } else {
                    catalog::t("isl_ess_scratch")
                },
                catalog::t("isl_ess_scratch"),
            )
        } else if isl.failed == isl.len {
            (
                if isl.retries_max > 0 {
                    catalog::tf("isl_full_failed", &[&(isl.retries_max)])
                } else {
                    catalog::t("isl_ess_failed")
                },
                if isl.retries_max > 0 {
                    catalog::tf("isl_mid_failed", &[&(isl.retries_max)])
                } else {
                    catalog::t("isl_ess_failed")
                },
                catalog::t("isl_ess_failed"),
            )
        } else {
            let p = isl.failed as f64 * 100.0 / isl.len as f64;
            let q = isl.scraped as f64 * 100.0 / isl.len as f64;
            (
                catalog::tf("isl_full_mix", &[&format!("{:.0}", p), &format!("{:.0}", q), &(isl.retries_max)]),
                catalog::tf("isl_mid_mix", &[&format!("{:.0}", p), &format!("{:.0}", q)]),
                // la esencia nombra la clase mayoritaria con su proporción
                if isl.failed >= isl.scraped {
                    catalog::tf("isl_ess_pend", &[&format!("{:.0}", p)])
                } else {
                    catalog::tf("isl_ess_agot", &[&format!("{:.0}", q)])
                },
            )
        };
        let base = catalog::tf("isl_row", &[&(if marcado { "■" } else { "□" }), &(i + 1), &(isl.start), &(isl.start + isl.len), &(isl.len), &format!("{:.2}", (isl.len * 512) as f64 / 1_048_576.0)]);
        let situacion = [llena, media, esencia]
            .into_iter()
            .find(|s| base.chars().count() + 3 + s.chars().count() <= ANCHO_FILA)
            .unwrap_or_default();
        v.push(if situacion.is_empty() {
            base
        } else {
            format!("{base} · {situacion}")
        });
    }
    if filas > 0 && paginas > 1 {
        v.push(catalog::tf(
            "isl_pager",
            &[&(ini + 1), &fin, &(islas.len()), &(pagina + 1), &paginas],
        ));
    }
    v.push(catalog::t("isl_master_note"));
    v
}

// ---------- pasada-ventana derivada de los islotes (RF-9 · M17) ----------

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// Suffix of the derived-window artifact: it follows the interface language
/// (T44: with the English UI the artifact used to come out with a Spanish name).
fn window_suffix(l: catalog::Lang) -> &'static str {
    match l {
        catalog::Lang::Es => ".ventana.map",
        catalog::Lang::En => ".window.map",
    }
}

/// Derives the window from the marked islands. It refuses with its own word what
/// cannot be launched: nothing marked, no pending entry inside the window, or
/// coordinates above the domain this version handles.
///
/// ```
/// use regrow::mapfile::{MapFile, MapStatus};
/// use regrow::menucore::app::{AppState, Island};
/// use regrow::menucore::render_text::derived_window;
/// use std::path::Path;
///
/// let maestro = Path::new("maestro.map");
/// let mut mapa = MapFile::new(1000);
/// mapa.set(100, 40, MapStatus::Failed, 0);
/// mapa.set(200, 60, MapStatus::Failed, 0);
///
/// // two marked islands become one envelope: the healthy ground in between
/// // is a map hole, and a hole counts as pending, so the run walks three spans
/// let mut st = AppState::new(vec![], vec![]);
/// st.islands = vec![Island { start: 100, end: 140 }, Island { start: 200, end: 260 }];
/// st.marked = vec![0, 1];
/// let w = derived_window(&st, maestro, &mapa).unwrap();
/// assert_eq!((w.start, w.end, w.sectors, w.marked, w.spans), (100, 260, 160, 2, 3));
///
/// // nothing marked: refused, not a silently empty window
/// st.marked.clear();
/// assert!(derived_window(&st, maestro, &mapa).is_err());
///
/// // an envelope whose map left nothing pending inside is refused too
/// st.marked = vec![0];
/// let mut sano = MapFile::new(1000);
/// sano.set(100, 40, MapStatus::Good, 0);
/// assert!(derived_window(&st, maestro, &sano).is_err());
/// ```
pub fn derived_window(
    state: &AppState,
    maestro: &Path,
    mapa: &crate::mapfile::MapFile,
) -> Result<IslandWindow, String> {
    let marcados: Vec<&super::app::Island> = state
        .marked
        .iter()
        .filter_map(|i| state.islands.get(*i))
        .collect();
    if marcados.is_empty() {
        return Err(catalog::t("wnd_err_none"));
    }
    let start = marcados.iter().map(|i| i.start).min().unwrap_or(0);
    let end = marcados.iter().map(|i| i.end).max().unwrap_or(0);
    if end > u32::MAX as u64 {
        return Err(catalog::tf("wnd_err_domain", &[&(end), &(u32::MAX)]));
    }
    let pendientes = [crate::mapfile::MapStatus::Failed, crate::mapfile::MapStatus::Scraped];
    let tramos = mapa.pending_ranges(start, end, &pendientes).len();
    if tramos == 0 {
        return Err(catalog::t("wnd_err_no_ranges"));
    }
    let mut artefacto = maestro.to_string_lossy().into_owned();
    artefacto.push_str(window_suffix(catalog::lang()));
    Ok(IslandWindow {
        start: start as u32,
        end: end as u32,
        sectors: end - start,
        marked: marcados.len(),
        spans: tramos,
        master: maestro.to_path_buf(),
        artifact: PathBuf::from(artefacto),
    })
}

/// Announcement of the derived window (ISLANDS → LAUNCH-WINDOW). Like every screen
/// row, each line fits the frame's useful width: there are no numbered rows for the
/// click to translate here, but wrapping would misalign the frame.
pub fn window_lines(v: &IslandWindow, maestro: &Path) -> Vec<String> {
    let marcados = if v.marked == 1 {
        catalog::t("wnd_marked1")
    } else {
        catalog::tf("wnd_markedn", &[&(v.marked)])
    };
    vec![
        catalog::tf("wnd_summary", &[&(marcados), &(v.start), &(v.end), &(v.sectors), &format!("{:.2}", v.sectors as f64 * 512.0 / 1_048_576.0)]),
        catalog::tf("wnd_ranges", &[&(pending_spans_menu(v.spans))]),
        catalog::t("wnd_master_note"),
        catalog::tf("wnd_files", &[&(file_name(maestro)), &(file_name(&v.artifact))]),
        catalog::t("wnd_gates"),
        catalog::t("wnd_launch"),
    ]
}

fn pending_spans_menu(n: usize) -> String {
    if n == 1 {
        catalog::t("wnd_tramo1")
    } else {
        catalog::tf("wnd_tramos", &[&(n)])
    }
}

/// Writes the derived artifact: the master CUT TO the window, with the golden
/// grammar of `export_text` (the same states, no invention). What the master declared
/// healthy stays declared healthy inside the window — that is how the scalpel does not
/// sweep the healthy ground left between two marked islands.
/// The master's holes inside the window are declared PENDING: the same rule ISLANDS
/// used to count them (a hole counts as pending); leaving them undeclared would leave
/// an artifact the engine would rightly refuse ("no usable ranges").
pub fn write_window_artifact(
    mapa: &crate::mapfile::MapFile,
    v: &IslandWindow,
) -> std::io::Result<()> {
    let (a, b) = (v.start as u64, v.end as u64);
    let mut recortado = crate::mapfile::MapFile::new(mapa.sector_count);
    let mut pos = a;
    for e in mapa.entries() {
        if e.start + e.len <= pos {
            continue;
        }
        if e.start >= b {
            break;
        }
        if e.start > pos {
            recortado.set(pos, e.start - pos, crate::mapfile::MapStatus::Failed, 0);
            pos = e.start;
        }
        let desde = e.start.max(a).max(pos);
        let hasta = (e.start + e.len).min(b);
        if hasta > desde {
            recortado.set(desde, hasta - desde, e.status, e.retries);
        }
        pos = (e.start + e.len).max(pos);
    }
    if pos < b {
        recortado.set(pos, b - pos, crate::mapfile::MapStatus::Failed, 0);
    }
    recortado.export_text(&v.artifact)
}

// ---------- bucle principal de sesión (compartido por los dos renderers) ----------

/// Entry point of the flat menu: the shared loop over stdin/stdout.
pub fn run(o: &CommonOpts) -> ExitCode {
    let mut io = TextIO::from_stdin();
    let mut view = TextRenderer;
    run_with(&mut io, &mut view, o)
}

/// The session loop, shared by both renderers: keys come from `io`,
/// painting goes to `view`, and every decision is the pure machine of
/// [`super::app`].
pub fn run_with(io: &mut dyn KeyIO, view: &mut dyn View, o0: &CommonOpts) -> ExitCode {
    let mut o = o0.clone();
    let mut state = AppState::new(vec![], pending_from(&o));
    // El panel de ajuste arranca mostrando exactamente lo que la CLI fijó
    // para esta sesión («lo que ves es lo que se aplica»).
    state.tuning = super::app::Tuning::from_opts(&o);

    // Objetivo inicial (T28, campo A1 2026-12-03): los argumentos lo fijan y la
    // ficha/avisos se imprimen en plano; en terminal viva el selector es la
    // pantalla OBJETIVO (bootstrap vivo, sin pregunta plana ni alt-screen
    // abandonada); en degradado/-std el selector sigue siendo plano cocido con
    // re-pregunta (RF-2: semántica 0.7.0).
    let mut ctx_res: Option<Result<Ctx, ExitCode>> = None;
    let mut desde_selector = false;
    if let Some(t) = model::from_opts(&o) {
        view.with_plain(&mut |_v| ctx_res = Some(open_ctx(&mut o, &t)));
    } else if view.is_live() {
        // Bootstrap vivo: el frame OBJETIVO es EL selector. El ctx solo se abre
        // tras la elección — antes no hay unidad que abrir.
        state.targets = model::detect_list(&list_native_disks(), &o);
        loop {
            let mut lines = target_lines(&state);
            if state.targets.is_empty() {
                lines.insert(1, catalog::t("rt_no_native"));
            }
            view.show_screen(&catalog::t("scr_objetivo"), &lines);
            let key = match io.read_key(&catalog::t("rt_choose_r")) {
                Some(k) => k,
                None => return ExitCode::SUCCESS, // terminal cerrado
            };
            match key {
                Key::Char('q') | Key::Char('Q') | Key::Num(0) | Key::Esc => {
                    // Nada elegido, nada que hacer: salida limpia.
                    return ExitCode::SUCCESS;
                }
                Key::Char('r') => {
                    match ask(io, &catalog::t("rt_path_q")) {
                        Some(line) => {
                            if is_back_request(&line) {
                                continue; // Esc en el prompt vivo = cancelar
                            }
                            match model::parse_objective(&line) {
                                Some(t) => {
                                    state.targets.push(model::describe(&t, Some(o.id), &o.log_dir));
                                    state.target = state.targets.len() - 1;
                                    break;
                                }
                                None => println_safe!("{}", catalog::tf("rt_bad_unit", &[&(line)])),
                            }
                        }
                        None => return ExitCode::SUCCESS,
                    }
                }
                Key::Num(n) if n >= 1 && n <= state.targets.len() => {
                    state.target = n - 1;
                    break;
                }
                _ => {}
            }
        }
        desde_selector = true;
        let sel = state.targets[state.target].objective.clone();
        view.with_plain(&mut |_v| ctx_res = Some(open_ctx(&mut o, &sel)));
    } else {
        let mut salir = false;
        view.with_plain(&mut |_v| {
            let disks = print_native_disks();
            // Selector plano con re-pregunta (campo A1): entrada inválida avisa
            // y reintenta; línea vacía (p. ej. tras un Ctrl+C que ya solo marca
            // la bandera) vuelve al prompt; EOF sale limpio.
            let mut elegido = None;
            loop {
                match ask(io, &catalog::t("rt_unit_q")) {
                    None => break,
                    Some(line) => {
                        // El vivo entrega ESC y Ctrl+C como «esc» y bajo
                        // with_plain (canonical) la tecla física llega como byte
                        // de control; «q»/«0» son la salida global del menú.
                        let t = line.trim().to_ascii_lowercase();
                        if t == "esc" || t == "\u{1b}" || t == "q" || t == "0" {
                            salir = true;
                            break;
                        }
                        if t.is_empty() {
                            continue;
                        }
                        match model::resolve_objective(&line, &disks) {
                            Some(ob) => {
                                elegido = Some(ob);
                                break;
                            }
                            None => {
                                eprintln_safe!("{}", catalog::tf("rt_bad_unit", &[&(line)]));
                            }
                        }
                    }
                }
            }
            if let Some(ob) = &elegido {
                ctx_res = Some(open_ctx(&mut o, ob));
            }
        });
        if salir {
            return ExitCode::SUCCESS;
        }
    }
    let mut ctx = match ctx_res {
        Some(Ok(c)) => c,
        Some(Err(code)) => return code,
        None => return ExitCode::SUCCESS, // EOF sin objetivo
    };

    state.targets = targets_for(&o, &ctx);
    // Sincronización única (T28): lo elegido —bootstrap o selector plano— o lo
    // traído por argumentos es el objetivo activo y es el que va marcado con ▶.
    if let Some(i) = state.targets.iter().position(|m| m.objective == ctx.target) {
        state.target = i;
    }
    if model::from_opts(o0).is_some() || desde_selector {
        // Objetivo ya fijado: entrada directa al menú; OBJETIVO queda 'o'.
        state.go_home();
    }
    // Lo que dejó la última pasada, para que el cierre pueda decirlo.
    let mut ultimo: Option<ClosureSummary> = None;
    // Motivo visible del último rechazo en el panel de ajuste: se pinta
    // dentro del frame (un redraw jamás debe borrar un rechazo sin decirlo).
    let mut nota_ajuste: Option<String> = None;
    // Lo mismo para el tropiezo en ISLOTES (campo D): la lista se repinta en
    // cada tecleo, así que el aviso viaja con ella en lugar de imprimirse suelto
    // — y descuenta su fila, para que la página no se corte por encima de lo que
    // cabe cuando hay un aviso en pantalla.
    let mut nota_islotes: Option<String> = None;

    loop {
        // La ventana derivada de los islotes marcados vive solo el trayecto
        // ISLOTES → VENTANA → LANZAMIENTO → EJECUCIÓN. Fuera de ese trayecto se
        // descarta: una ventana no puede sobrevolar hasta otra pasada.
        if !matches!(state.screen, Screen::IslandsWindow | Screen::Launch(_)) {
            state.window = None;
        }
        if state.screen != Screen::Islands {
            nota_islotes = None;
        }
        match state.screen {
            Screen::Target => {
                state.targets = targets_for(&o, &ctx);
                let lines = target_lines(&state);
                view.show_screen(&catalog::t("scr_objetivo"), &lines);
                let key = match io.read_key(&catalog::t("rt_choose_r")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                if key == Key::Char('r') {
                    match ask(io, &catalog::t("rt_path_q")) {
                        Some(line) => {
                            if is_back_request(&line) {
                                // Esc en el prompt vivo = cancelar (jamás una ruta)
                            } else {
                                match model::parse_objective(&line) {
                                    Some(t) => {
                                        view.with_plain(&mut |_v| try_change_target(&mut o, &mut ctx, t.clone()))
                                    }
                                    None => println_safe!("{}", catalog::tf("rt_bad_unit", &[&(line)])),
                                }
                            }
                        }
                        None => return ExitCode::SUCCESS,
                    }
                    continue;
                }
                let before = state.target;
                let tr = state.next(key);
                if matches!(tr, Transition::Quit) {
                    return ExitCode::SUCCESS;
                }
                if matches!(tr, Transition::Back) && state.target != before {
                    let sel = state.targets[state.target].objective.clone();
                    view.with_plain(&mut |_v| try_change_target(&mut o, &mut ctx, sel.clone()));
                }
            }
            Screen::HomeSimple | Screen::HomeExpert => {
                let expert = state.screen == Screen::HomeExpert;
                let mut lines = vec![objective_bar(&ctx)];
                lines.extend(if expert { home_expert_lines() } else { home_simple_lines() });
                let titulo = if expert { catalog::t("scr_expert") } else { catalog::t("scr_simple") };
                view.show_screen(&titulo, &lines);
                let key = match io.read_key(&catalog::t("rt_choose")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key);
                if matches!(tr, Transition::Quit) {
                    return ExitCode::SUCCESS;
                }
                if state.take_bad_notice() {
                    view.nota(&catalog::t("rt_bad_option"));
                }
            }
            Screen::Group(g) => {
                let mut lines = vec![objective_bar(&ctx)];
                lines.extend(group_lines(g));
                view.show_screen(&catalog::t("scr_group"), &lines);
                let key = match io.read_key(&catalog::t("rt_choose")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key);
                if matches!(tr, Transition::Quit) {
                    return ExitCode::SUCCESS;
                }
                if state.take_bad_notice() {
                    view.nota(&catalog::t("rt_bad_option"));
                }
            }
            Screen::Launch(a) => {
                let mut lines = vec![objective_bar(&ctx)];
                lines.extend(launch_lines(&state, &ctx, &o, a, state.window.as_ref()));
                view.show_screen(&catalog::tf("scr_launch", &[&(action_label(a))]), &lines);
                let key = match io.read_key(&catalog::t("rt_exec_q")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key);
                if state.take_bad_notice() {
                    view.nota(&catalog::t("rt_bad_option"));
                }
                match tr {
                    Transition::Execute(a2) => {
                        view.with_plain(&mut |v| {
                            launch_action(io, v, &mut o, &mut ctx, &mut state, a2, &mut ultimo)
                        });
                    }
                    Transition::AskWord { action: _, es, en } => {
                        let prompt = catalog::tf("rt_word_q", &[&(es), &(en)]);
                        let Some(word) = ask(io, &prompt) else {
                            return ExitCode::SUCCESS;
                        };
                        match state.confirm(&word) {
                            Transition::Execute(a2) => view.with_plain(&mut |v| {
                                launch_action(io, v, &mut o, &mut ctx, &mut state, a2, &mut ultimo)
                            }),
                            _ => println_safe!("{}", catalog::t("rt_no_confirm")),
                        }
                    }
                    Transition::AskOverwrite(_) => {
                        let Some(ans) = ask(io, &catalog::t("rt_overwrite_q")) else {
                            return ExitCode::SUCCESS;
                        };
                        let yes = ans.trim().eq_ignore_ascii_case("y");
                        if let Transition::Execute(a2) = state.confirm_overwrite(yes) {
                            view.with_plain(&mut |v| {
                                launch_action(io, v, &mut o, &mut ctx, &mut state, a2, &mut ultimo)
                            });
                        }
                    }
                    Transition::Quit => return ExitCode::SUCCESS,
                    _ => {}
                }
            }
            Screen::Resume => {
                state.pending = pending_from(&o);
                let mut lines = vec![objective_bar(&ctx)];
                lines.extend(resume_lines(&state));
                view.show_screen(&catalog::t("scr_reanudar"), &lines);
                let key = match io.read_key(&catalog::t("rt_choose")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key);
                if matches!(tr, Transition::Quit) {
                    return ExitCode::SUCCESS;
                }
                if matches!(tr, Transition::Go(Screen::Launch(Action::Resume))) {
                    // cambiar de unidad si el checkpoint es de otra
                    if let Some(u) = state.resume_unit {
                        if u != o.id {
                            let t = Objective::Raw(PathBuf::from(crate::source::RawDisk::native_name(u)));
                            view.with_plain(&mut |_v| try_change_target(&mut o, &mut ctx, t.clone()));
                            // la oferta debe traer el checkpoint de la unidad elegida
                            ctx.pending = load_pending(&o.log_dir, u).ok().flatten();
                        }
                    }
                }
                if state.take_bad_notice() {
                    view.nota(&catalog::t("rt_bad_option"));
                }
            }
            Screen::Tuning => {
                // Panel global del motor: cada edición pasa por las mismas
                // validaciones y topes que aplicaría la CLI (ajuste_edit).
                let solido = crate::engine::media_is_solid(ctx.media);
                let dominio = ctx.total as u64;
                let mut lines = vec![objective_bar(&ctx)];
                if let Some(n) = &nota_ajuste {
                    lines.push(format!("⚠ {n}"));
                }
                lines.extend(tuning_lines(&state, solido));
                view.show_screen(&catalog::t("scr_ajuste"), &lines);
                let line = match ask(io, &catalog::t("rt_ajuste_q")) {
                    Some(l) => l,
                    None => return ExitCode::SUCCESS,
                };
                if line.trim().is_empty() || is_back_request(&line) {
                    state.next(Key::Esc);
                    nota_ajuste = None;
                    continue;
                }
                let mut parts = line.split_whitespace();
                let campo = parts.next().unwrap_or("");
                let args: Vec<&str> = parts.collect();
                // T29 (RF-5): pulsar un campo solo (número o nombre) abre su
                // pantalla intermedia de opciones; ya no es un error.
                if args.is_empty() {
                    if let Some(nn) = tuning_field_number(campo) {
                        state.go(Screen::TuningField(nn));
                        nota_ajuste = None;
                        continue;
                    }
                }
                match tuning_edit(&mut state, campo, &args, solido, dominio) {
                    Ok(()) => nota_ajuste = None,
                    Err(e) => nota_ajuste = Some(e),
                }
            }
            Screen::TuningField(n) => {
                // Pantalla intermedia por campo (T29, RF-5): los valores
                // cerrados se eligen en un menú (tecla o clic sobre la fila,
                // click≡tecla; el actual resaltado ▶). Los valores libres
                // (6 bloque/reintentos, 7 ventana) viajan inline con la
                // gramática de la CLI. Vacío o Esc vuelve al panel sin cambiar
                // nada; cada aplicación reentra el subpanel con el actual.
                let solido = crate::engine::media_is_solid(ctx.media);
                let dominio = ctx.total as u64;
                let mut lines = vec![objective_bar(&ctx)];
                if let Some(nn) = &nota_ajuste {
                    lines.push(format!("⚠ {nn}"));
                }
                lines.extend(tuning_field_lines(&state, n, solido, dominio));
                view.show_screen(&catalog::t("scr_ajuste"), &lines);
                let opts = tuning_options(n, solido);
                if opts.is_empty() {
                    let line = match ask(io, &catalog::t("adj_campo_q")) {
                        Some(l) => l,
                        None => return ExitCode::SUCCESS,
                    };
                    let t = line.trim();
                    if t.is_empty() || is_back_request(t) {
                        state.next(Key::Esc);
                        nota_ajuste = None;
                        continue;
                    }
                    let args: Vec<&str> = t.split_whitespace().collect();
                    // ventana: un 0 solo = mapa completo (misma semántica que
                    // la fila 7 del panel)
                    let args: Vec<&str> =
                        if n == 7 && args.as_slice() == ["0"] { Vec::new() } else { args };
                    match tuning_edit(&mut state, &n.to_string(), &args, solido, dominio) {
                        Ok(()) => nota_ajuste = None,
                        Err(e) => nota_ajuste = Some(e),
                    }
                    continue;
                }
                let key = match io.read_key(&catalog::t("rt_choose")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                match key {
                    Key::Num(k) if k >= 1 && k <= opts.len() => {
                        match tuning_edit(
                            &mut state,
                            &n.to_string(),
                            &[&opts[k - 1]],
                            solido,
                            dominio,
                        ) {
                            Ok(()) => nota_ajuste = None,
                            Err(e) => nota_ajuste = Some(e),
                        }
                    }
                    Key::Esc => {
                        state.next(Key::Esc);
                        nota_ajuste = None;
                    }
                    _ => {}
                }
            }
            Screen::ViewerFs => {
                view.with_plain(&mut |_v| {
                    run_fs_viewer(io, &o);
                    pause_view(io);
                });
                state.next(Key::Esc);
            }
            Screen::ViewerMaps(item) => {
                if item == super::app::MapsItem::Surfmap {
                    // Lanzamiento ligero (como lo fija la máquina): la pantalla
                    // lo anuncia y Enter lo lanza; el HTML se muestra tal cual.
                    let lines = vec![
                        objective_bar(&ctx),
                        catalog::t("rt_surf_ann"),
                        catalog::t("rt_surf_dom"),
                        catalog::t("rt_launch_keys2"),
                    ];
                    view.show_screen(&catalog::t("scr_maps_surf"), &lines);
                    let key = match io.read_key(&catalog::t("rt_launch_q2")) {
                        Some(k) => k,
                        None => return ExitCode::SUCCESS,
                    };
                    match state.next(key) {
                        Transition::ExecuteLight(super::app::Action::Surfmap) => {
                            view.with_plain(&mut |_v| {
                                let _ = run_maps_view(io, &o, super::app::MapsItem::Surfmap);
                                pause_view(io);
                            });
                            state.next(Key::Esc);
                        }
                        Transition::Quit => return ExitCode::SUCCESS,
                        _ => {}
                    }
                } else {
                    // stats/diff/export/import: pantalla = resultado, por los
                    // mismos verbos y la misma gramática de `regrow maps`.
                    view.with_plain(&mut |_v| {
                        let _ = run_maps_view(io, &o, item);
                        pause_view(io);
                    });
                    state.next(Key::Esc);
                }
            }
            Screen::ViewerSmart(item) => match item {
                super::app::SmartItem::Smart => {
                    // La pantalla ES el resultado: la misma gramática (y el
                    // mismo código) que `regrow smart`, bajando a pantalla
                    // normal como toda salida del motor.
                    view.with_plain(&mut |_v| {
                        let _ = run_smart_view(&o);
                        pause_view(io);
                    });
                    state.next(Key::Esc);
                }
                super::app::SmartItem::Selftest => {
                    // Primero el registro de smartctl, tal cual; la letra
                    // inicia o aborta y la pantalla se reentra con el
                    // registro ya actualizado.
                    view.with_plain(&mut |_v| {
                        let _ = run_selftest_view(&o, None);
                        pause_view(io);
                    });
                    let lines = vec![
                        catalog::t("st_selftest_keys"),
                        catalog::t("st_selftest_note"),
                        catalog::t("esc_back"),
                    ];
                    view.show_screen(&catalog::t("scr_selftest"), &lines);
                    let key = match io.read_key(&catalog::t("rt_letter_q")) {
                        Some(k) => k,
                        None => return ExitCode::SUCCESS,
                    };
                    match state.next(key) {
                        Transition::ExecuteLight(Action::Selftest(k)) => {
                            view.with_plain(&mut |_v| {
                                let _ = run_selftest_view(&o, Some(k));
                                pause_view(io);
                            });
                        }
                        Transition::Quit => return ExitCode::SUCCESS,
                        _ => {}
                    }
                }
            },
            Screen::IslandsWindow => {
                // Anuncio de la ventana derivada de los islotes marcados: aquí
                // NO se escribe nada todavía (el artefacto se materializa al
                // lanzar). El maestro solo se lee, como en la lista.
                let derivada: Option<Result<IslandWindow, String>> = o.map_path.as_ref().map(|mp| {
                    match crate::mapfile::MapFile::load(mp) {
                        Ok(mapa) => derived_window(&state, mp, &mapa),
                        Err(e) => Err(catalog::tf("rt_map_read_err", &[&(e)])),
                    }
                });
                match derivada {
                    Some(Ok(v)) => {
                        let mut lines = vec![objective_bar(&ctx)];
                        lines.extend(window_lines(&v, o.map_path.as_ref().unwrap()));
                        view.show_screen(&catalog::t("scr_islotes_ventana"), &lines);
                        let key = match io.read_key(&catalog::t("rt_wnd_launch_q")) {
                            Some(k) => k,
                            None => return ExitCode::SUCCESS,
                        };
                        // Enter enmarca la ventana del lanzamiento que sigue;
                        // Esc la descarta antes de que se escriba un solo byte.
                        state.window = (key == Key::Enter).then_some(v);
                        if matches!(state.next(key), Transition::Quit) {
                            return ExitCode::SUCCESS;
                        }
                    }
                    Some(Err(e)) => {
                        view.show_screen(
                            &catalog::t("scr_islotes_ventana"),
                            &[objective_bar(&ctx), e, catalog::t("esc_back_list")],
                        );
                        match io.read_key(&catalog::t("esc_back_q")) {
                            Some(k) => {
                                state.window = None;
                                if matches!(state.next(k), Transition::Quit) {
                                    return ExitCode::SUCCESS;
                                }
                            }
                            None => return ExitCode::SUCCESS,
                        }
                    }
                    None => {
                        view.show_screen(
                            &catalog::t("scr_islotes_ventana"),
                            &[
                                objective_bar(&ctx),
                                catalog::t("wnd_need_map"),
                                catalog::t("esc_back"),
                            ],
                        );
                        match io.read_key(&catalog::t("esc_back_q")) {
                            Some(k) => {
                                state.window = None;
                                if matches!(state.next(k), Transition::Quit) {
                                    return ExitCode::SUCCESS;
                                }
                            }
                            None => return ExitCode::SUCCESS,
                        }
                    }
                }
            }
            Screen::Islands => {
                // Lista viva sobre el mapfile de la pasada (solo lectura del
                // maestro): nº marca/desmarca (click equivale), l abre el
                // anuncio de la ventana derivada, Esc vuelve.
                // T34: si el operador no señaló ningún mapa, la lista intenta
                // el que la pasada dejó junto al objetivo y lo dice en pantalla.
                let mut heredado: Option<PathBuf> = None;
                if o.map_path.is_none() {
                    if let Some(m) = inherited_map(&ctx.target) {
                        o.map_path = Some(m.clone());
                        heredado = Some(m);
                    }
                }
                let islas_res: Option<Result<Vec<crate::mapfile::Island>, String>> = o
                    .map_path
                    .as_ref()
                    .map(|p| crate::mapfile::MapFile::load(p).map(|m| m.islands()).map_err(|e| e.to_string()));
                match islas_res {
                    Some(Ok(islas)) => {
                        state.islands = islas
                            .iter()
                            .map(|i| super::app::Island {
                                start: i.start,
                                end: i.start + i.len,
                            })
                            .collect();
                        // T43: el renderer, que es el único que conoce la
                        // pantalla, dice cuántas filas de datos caben: al cuerpo
                        // del frame se le descuentan la barra del objetivo, el
                        // título, la nota del maestro y el paginador (reservado
                        // con una fila testigo: cuesta una fila cuando la lista
                        // cabe entera y no hace falta paginar — jamás miente).
                        // Lo que se hereda del mapfile (T34) también cuenta.
                        let bar = objective_bar(&ctx);
                        let plural = if islas.len() == 1 {
                            catalog::t("isl_singular")
                        } else {
                            catalog::t("isl_plural")
                        };
                        let titulo = catalog::tf("isl_title", &[&(islas.len()), &plural]);
                        let nota = catalog::t("isl_master_note");
                        let mut acompañantes: Vec<String> =
                            vec![bar, titulo, nota, "x".to_string()];
                        if islas.len() > 1 {
                            // T47: la nota de fusión ocupa su propia fila
                            acompañantes.push("x".to_string());
                        }
                        if let Some(m) = &heredado {
                            acompañantes.push(catalog::tf("rt_map_adopted", &[&(m.display())]));
                        }
                        if let Some(nn) = &nota_islotes {
                            acompañantes.push(nn.clone());
                        }
                        let acompañan: Vec<&str> =
                            acompañantes.iter().map(|s| s.as_str()).collect();
                        state.fit_islands(view.rows_for(&acompañan).unwrap_or(0));
                        let mut lines = vec![acompañantes[0].clone()];
                        if let Some(m) = &heredado {
                            lines.push(catalog::tf("rt_map_adopted", &[&(m.display())]));
                        }
                        lines.extend(islands_lines(&state, &islas));
                        if let Some(nn) = &nota_islotes {
                            lines.push(nn.clone());
                        }
                        view.show_screen(&catalog::t("scr_islotes"), &lines);
                        let key = match io.read_key(&catalog::t("rt_isl_q")) {
                            Some(k) => k,
                            None => return ExitCode::SUCCESS,
                        };
                        // híbrido T43: un dígito suelto por teclado abre la
                        // fila numérica y permite escribir 147; el Enter lo
                        // cierra y la Esc lo abandona volviendo, sin Enter.
                        // El click ya trae el número completo (paridad RF-3).
                        let tecleo = match key {
                            Key::Num(n) if n >= 1 && !io.after_click() && n <= 9 => {
                                match io.read_number_from(&catalog::t("rt_isl_num_q"), n) {
                                    Some(m) => Key::Num(m),
                                    None => Key::Esc,
                                }
                            }
                            k => k,
                        };
                        // «q» es salida desde TODAS las pantallas (flujo §4): una
                        // sección que la descarta repinta y vuelve a esperar, que es
                        // lo que hacía «q» en ISLOTES (campo D).
                        if matches!(state.next(tecleo), Transition::Quit) {
                            return ExitCode::SUCCESS;
                        }
                        // Campo D: el tropiezo se cuece en el frame siguiente (T41)
                        // y, si fue un número, dice qué filas existen en lugar del
                        // «invalid option» genérico.
                        nota_islotes = match (state.take_bad_notice(), tecleo) {
                            (true, Key::Num(n)) => {
                                Some(catalog::tf("isl_bad_num", &[&(n), &(state.islands.len())]))
                            }
                            (true, _) => Some(catalog::t("rt_bad_option")),
                            (false, _) => None,
                        };
                    }
                    Some(Err(e)) => {
                        view.show_screen(
                            &catalog::t("scr_islotes"),
                            &[
                                objective_bar(&ctx),
                                catalog::tf("isl_map_read_err", &[&(e)]),
                                catalog::t("esc_back"),
                            ],
                        );
                        match io.read_key(&catalog::t("esc_back_q")) {
                            Some(k) => {
                                if matches!(state.next(k), Transition::Quit) {
                                    return ExitCode::SUCCESS;
                                }
                            }
                            None => return ExitCode::SUCCESS,
                        }
                    }
                    None => {
                        let mut lines = vec![objective_bar(&ctx)];
                        lines.extend(islands_without_map(&state));
                        lines.push(catalog::t("esc_back"));
                        view.show_screen(&catalog::t("scr_islotes"), &lines);
                        match io.read_key(&catalog::t("esc_back_q")) {
                            Some(k) => {
                                if matches!(state.next(k), Transition::Quit) {
                                    return ExitCode::SUCCESS;
                                }
                            }
                            None => return ExitCode::SUCCESS,
                        }
                    }
                }
            }
            Screen::Status => {
                view.with_plain(&mut |_v| {
                    println_safe!("{}", objective_bar(&ctx));
                    statistics(io, &o);
                    pause_view(io);
                });
                state.next(Key::Esc);
            }
            Screen::DriveMap => {
                view.with_plain(&mut |_v| {
                    println_safe!("{}", objective_bar(&ctx));
                    statistics(io, &o);
                    pause_view(io);
                });
                state.next(Key::Esc);
            }
            Screen::Closure { pending: pendientes } => {
                // El vivo pinta el cierre con el resumen de la pasada y espera la
                // tecla; el renderer de texto no pinta nada (su resumen ya se
                // imprimió) y conserva el flujo de teclas de siempre.
                match view.show_closure(&catalog::t("scr_cierre"), &closure_lines(ultimo.as_ref(), pendientes)) {
                    Some(k) => {
                        if matches!(state.next(k), Transition::Quit) {
                            return ExitCode::SUCCESS;
                        }
                        // la máquina ya encamina: con pendientes → ISLOTES
                        // (lectura del mapa, jamás edición del maestro); sin
                        // ellas, la casa de cada modo.
                    }
                    None => {
                        // renderer de texto: la tecla es la decisión de la
                        // máquina sobre su propio cierre
                        state.next(if pendientes { Key::Enter } else { Key::Esc });
                    }
                }
            }
            Screen::Run | Screen::Pause => {
                // la pasada es síncrona todavía (el panel vivo de progreso con
                // hilo llega en T12/T13); aquí se degrada a volver al menú
                state.next(Key::Esc);
            }
        }
    }
}

/// Executes the Execute(action) decision: forensics apart and runs through the
/// pipeline identical to the 0.7.0 one.
/// Reparación de estructuras desde el menú (T13, spec 008): el mismo `fix` de la
/// CLI con el dominio que el menú ya eligió. El menú NO inventa puertas: la
/// palabra se pidió en el panel (AskWord) y aquí viaja como `--yes`; el ensayo
/// viaja como `--dry-run`. `--backup` respeta el directorio que el operario dio
/// al lanzar el menú.
fn run_fix_view(o: &CommonOpts, ctx: &Ctx, state: &AppState, a: Action) {
    let mut args: Vec<String> = vec![match a {
        Action::FixGpt => "gpt".to_string(),
        _ => "bootsector".to_string(),
    }];
    match &ctx.target {
        Objective::Image(p) => args.push(p.to_string_lossy().into_owned()),
        // el nodo crudo del menú viaja como ruta explícita: la capa fix decide
        // ahí su puerta de montaje y su clase de medio, nunca se lo supone
        Objective::Raw(p) => {
            args.push("--dev".to_string());
            args.push(p.to_string_lossy().into_owned());
        }
    }
    if a == Action::FixBootsector {
        args.push("--partition".to_string());
        args.push(state.fix_partition.to_string());
    }
    if a == Action::FixGpt && state.fix_mbr {
        args.push("--fix-mbr".to_string());
    }
    args.push(if state.fix_dry { "--dry-run".to_string() } else { "--yes".to_string() });
    if let Some(bd) = &o.backup_dir {
        args.push("--backup".to_string());
        args.push(bd.to_string_lossy().into_owned());
    }
    // Falla cerrado: la puerta de la palabra YA se dio en el panel (AskWord) y
    // el pedido llega con --yes o --dry-run, así que la capa fix no tiene por qué
    // preguntar. Si alguna vez preguntara, la respuesta es «ninguna palabra»,
    // que en `fix` significa refus con cero escrituras.
    let sin_palabra = || None;
    let code = crate::fix::cli_fix_with(&args, &sin_palabra);
    if code != ExitCode::SUCCESS {
        // el dictamen y el refus ya los dijo la capa fix; aquí solo queda que el
        // cierre del menú no los presente como un éxito
        println_safe!("{}", catalog::t("rt_fix_refused"));
    }
}

fn launch_action(
    io: &mut dyn KeyIO,
    view: &mut dyn View,
    o: &mut CommonOpts,
    ctx: &mut Ctx,
    state: &mut AppState,
    a: Action,
    ultimo: &mut Option<ClosureSummary>,
) {
    match a {
        Action::Recover => {
            run_recover_view(io, o, state.recover_mode);
            state.next(Key::Esc);
        }
        Action::FixGpt | Action::FixBootsector => {
            // T13 (spec 008): la reparación corre por el mismo `fix` de la CLI —
            // mismos gates, misma disciplina. La palabra ya se dio en el panel
            // (AskWord REPARAR/REPAIR), así que la capa fix recibe --yes y no
            // pregunta dos veces; el ensayo llega con --dry-run.
            view.with_plain(&mut |_v| {
                run_fix_view(o, ctx, state, a);
                pause_view(io);
            });
            state.next(Key::Esc);
        }
        Action::Speedtest => {
            // No es un modo del motor: cronómetro puro de solo lectura, por el
            // mismo camino que la CLI (build_opts dentro). El ajuste del panel
            // se aplica como en cualquier pasada; el dominio es rango o ventana
            // (si la CLI no lo fijó con --start/--end, se pregunta). Todo el
            // trámite viaja EN plano (campo A2): preguntas con la gramática de
            // la CLI, resumen visible hasta el Enter del operador.
            let total64 = ctx.total as u64;
            view.with_plain(&mut |_v| {
                let mut oo = effective_options(o, &state.tuning, None);
                if oo.start == 0 && oo.end.is_none() {
                    let start = match ask_sector(io, &catalog::t("rt_first_q"), 0, total64) {
                        Some(v) => v,
                        None => return,
                    };
                    let end = match ask_sector(io, &catalog::t("rt_last_q"), total64, total64) {
                        Some(v) => v,
                        None => return,
                    };
                    oo.start = start.min(u32::MAX as u64) as u32;
                    oo.end = Some(end.min(u32::MAX as u64) as u32);
                }
                let _ = run_speedtest_view(&mut oo, state.speed_seek);
                pause_view(io);
            });
            state.next(Key::Esc);
        }
        _ => {
            // T33: si la pausa pidió cambiar rango, este lanzamiento pregunta el
            // rango (con el cursor como default); la promesa es de una vuelta.
            let replan = std::mem::take(&mut state.replan_range);
            let intencion = LaunchIntent {
                action: a,
                tuning: &state.tuning,
                window: state.window.as_ref(),
                replan,
            };
            let vista = match run_pipeline(io, view, o, ctx, &intencion) {
                Some(v) => v,
                None => {
                    // declinado o interrumpido antes de ejecutar: volver al menú,
                    // como el `continue` del bucle 0.7.0
                    state.next(Key::Esc);
                    return;
                }
            };
            *ultimo = Some(ClosureSummary {
                lines: vista.summary,
                aborted: vista.code != ExitCode::SUCCESS,
            });
            // Si la pausa pidió cambiar rango o modo, el checkpoint YA lo escribió
            // el motor al abortar: lo único que cambia es adónde vuelve el menú.
            if state.pause_quit(vista.post).is_some() {
                return;
            }
            // El cierre dice la verdad del maestro: la pasada-ventana reparó su
            // tramo en el artefacto derivado y el maestro no cambió — si allí
            // siguen habiendo islotes, el cierre los ofrece (ISLOTES) en lugar de
            // afirmar que no queda nada pendiente.
            let maestro_con_islas = master_pending(state.window.as_ref());
            if maestro_con_islas {
                println_safe!("{}", catalog::t("rt_master_still"));
            }
            // T34: si la pasada dejó su mapfile al lado del objetivo, el menú
            // lo hereda — los visores de MAPAS e ISLOTES trabajan sobre él sin
            // que nadie tenga que recordarlo — y el heredado se nombra.
            if o.map_path.is_none() {
                if let Some(m) = inherited_map(&ctx.target) {
                    o.map_path = Some(m.clone());
                    view.nota(&catalog::tf("rt_map_adopted", &[&(m.display())]));
                }
            }
            state.finish_run(ctx.pending.is_some() || maestro_con_islas);
        }
    }
}

/// Does the master map still declare pending islands? The window-run annotates its
/// artifact, never the master, so whatever the master declared is still there: the
/// closure needs to know it in order not to say "no damage recorded" while the
/// master's work goes on. With no readable master nothing can be claimed: ISLANDS is
/// offered, and it says the honest word.
/// The mapfile the run left for this objective (T34): the same naming conventions as
/// the CLI (`<destination-image>.map` for rescue and fill, `<image>.clone.map` for the
/// copy). Only the one that EXISTS next to the objective is inherited: a map is never
/// invented. A raw disk has no naming convention, so there is nothing to inherit there.
pub fn inherited_map(target: &super::model::Objective) -> Option<PathBuf> {
    let p = match target {
        Objective::Image(p) => p,
        Objective::Raw(_) => return None,
    };
    for suf in [".map", ".clone.map"] {
        let cand = PathBuf::from(format!("{}{}", p.to_string_lossy(), suf));
        if cand.exists() {
            return Some(cand);
        }
    }
    None
}

/// What ISLANDS says when it has no mapfile to read (T34): it depends on what the
/// run recorded. It closed clean → the honest word ("no damage recorded"); damage
/// remained → it says how to point at the map; with no recent run nothing is claimed
/// and the usual trail is left.
pub fn islands_without_map(state: &AppState) -> Vec<String> {
    match state.damage_logged {
        Some(false) => vec![catalog::t("isl_no_damage")],
        _ => vec![catalog::t("isl_need_map")],
    }
}

/// Does the master map still declare pending islands? An unreadable master
/// answers true: without evidence nothing may be claimed as finished.
pub fn master_pending(ventana: Option<&IslandWindow>) -> bool {
    ventana
        .map(|w| match crate::mapfile::MapFile::load(&w.master) {
            Ok(m) => !m.islands().is_empty(),
            Err(_) => true,
        })
        .unwrap_or(false)
}

fn try_change_target(o: &mut CommonOpts, ctx: &mut Ctx, t: Objective) {
    match open_ctx(o, &t) {
        Ok(new) => *ctx = new,
        Err(_) => println_safe!("{}", catalog::t("rt_target_kept")),
    }
}

/// Sheets for the TARGET screen: the detected units, guaranteeing the open
/// objective is among them even when it did not come from the options.
pub fn targets_for(o: &CommonOpts, ctx: &Ctx) -> Vec<super::model::MediaInfo> {
    let natives = list_native_disks();
    let mut list = model::detect_list(&natives, o);
    // garantizar que el objetivo activo esté en la lista aunque no venga de opts
    if !list.iter().any(|m| m.objective == ctx.target) {
        list.push(model::describe(&ctx.target, Some(o.id), &o.log_dir));
    }
    list
}

/// Resumable runs found in the records directory, as the machine's data.
pub fn pending_from(o: &CommonOpts) -> Vec<super::app::PendingRun> {
    list_pending(&o.log_dir)
        .into_iter()
        .map(|(unit, cp)| super::app::PendingRun {
            unit,
            action: Action::from_run_mode(cp.mode),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menucore::app::MapsItem;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("regrow_render_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn run_cursor(data: std::io::Cursor<&'static [u8]>, o: &CommonOpts) -> ExitCode {
        let mut io = TextIO::from_cursor(data);
        let mut view = TextRenderer;
        run_with(&mut io, &mut view, o)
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
    fn el_cierre_del_panel_dice_veredicto_resumen_y_checkpoint() {
        let r = ClosureSummary {
            lines: vec![
                "inspeccionados 1024 · dañados detectados 2 · recuperados 2".to_string(),
                "durabilidad: 39 descargas (813 ms de coste medido)".to_string(),
            ],
            aborted: true,
        };
        let txt = closure_lines(Some(&r), true).join("\n");
        assert!(txt.contains("INTERRUPTED PASS"), "{txt}");
        assert!(
            !txt.contains("COMPLETE PASS"),
            "no se declara un final que no ocurrió: {txt}"
        );
        // el resumen es el del motor: los números viajaron sin reinventarse
        assert!(txt.contains("inspeccionados 1024"), "{txt}");
        assert!(txt.contains("durabilidad: 39 descargas"), "{txt}");
        assert!(txt.contains("resume checkpoint"), "{txt}");

        // sin reporte (camino degradado): no se inventan contadores
        let txt2 = closure_lines(None, true).join("\n");
        assert!(txt2.contains("resume checkpoint"), "{txt2}");
        assert!(!txt2.contains("inspeccionados"), "sin reporte no hay números: {txt2}");

        // pasada completa: no se promete una reanudación que no existe
        let completo = ClosureSummary {
            lines: vec!["inspeccionados 64".to_string()],
            aborted: false,
        };
        let txt3 = closure_lines(Some(&completo), false).join("\n");
        assert!(txt3.contains("COMPLETE PASS"), "{txt3}");
        assert!(txt3.contains("nothing remains pending"), "{txt3}");
        assert!(!txt3.contains("resume checkpoint"), "{txt3}");
    }

    #[test]
    fn la_vista_de_texto_no_aade_pantalla_al_cierre() {
        // El renderer de texto responde None: su resumen ya se imprimió y su
        // flujo de teclas (los tests scripted heredados de 0.7.0) no cambia.
        struct SoloTexto;
        impl View for SoloTexto {
            fn show_screen(&mut self, _t: &str, _l: &[String]) {}
            fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
                f(self)
            }
        }
        let mut v = SoloTexto;
        assert_eq!(v.show_closure("PASS CLOSE", &closure_lines(None, false)), None);
    }

    #[test]
    fn los_prompts_dejan_hueco_antes_de_la_respuesta() {
        // Campo A4 (2026-12-04): la respuesta pegada al texto fijo del prompt
        // salía ilegible («…changing0 2621440»).
        assert_eq!(prompt_gap("Esc: back"), "Esc: back ");
        assert_eq!(
            prompt_gap("setting (empty = apply and go back): "),
            "setting (empty = apply and go back): ",
            "un prompt que ya cierra con hueco no lo duplica"
        );
    }

    /// T41 (campo C 2026-12-04): el gate de durabilidad rechaza «yy»/vacío
    /// (paridad CLI estricta: solo «y» exacto sigue) y LAUNCH ignora teclas
    /// sin papel. Ambas cancelaciones eran SILENCIOSAS: el operador volvía
    /// al menú sin saber qué pasó. Rojo demostrado aquí; verde cuando viajen
    /// por `View::nota` (el vivo la pinta en el siguiente frame).
    #[test]
    fn el_gate_declinado_y_la_tecla_suelta_dejan_aviso() {
        struct VistaNotas {
            notas: Vec<String>,
        }
        impl View for VistaNotas {
            fn show_screen(&mut self, _t: &str, _l: &[String]) {}
            fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
                f(self)
            }
            fn nota(&mut self, text: &str) {
                self.notas.push(text.to_string());
            }
        }
        let dir = temp_dir("t41");
        let image = dir.join("img.raw");
        fs::write(&image, vec![0xA5u8; 16 * 1024]).unwrap();
        let o = opts(image.clone(), &dir, 1);

        // «yy» (doble pulsación/autorepeat) en el gate: NO y hay que decirlo
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"3\n\nyy\nq\n"[..]));
        let mut v = VistaNotas { notas: vec![] };
        assert_eq!(run_with(&mut io, &mut v, &o), ExitCode::SUCCESS);
        assert!(
            v.notas.iter().any(|n| n.contains("not confirmed")),
            "el gate declinado no puede callarse: {:?}",
            v.notas
        );

        // ESC en el gate: declinación INTENCIONADA — no es un error, no grita
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"3\n\nesc\nq\n"[..]));
        let mut v2 = VistaNotas { notas: vec![] };
        let _ = run_with(&mut io, &mut v2, &o);
        assert!(
            v2.notas.iter().all(|n| !n.contains("not confirmed")),
            "ESC es intención, no tropiezo: {:?}",
            v2.notas
        );

        // tecla sin papel en HOME y en LAUNCH (el «y y» del autor): aviso
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"y\n3\ny\nq\n"[..]));
        let mut v3 = VistaNotas { notas: vec![] };
        let _ = run_with(&mut io, &mut v3, &o);
        assert_eq!(
            v3.notas.iter().filter(|n| n.contains("invalid option")).count(),
            2,
            "{:?}",
            v3.notas
        );

        // Enter solo jamás es tropiezo: ningún aviso
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"\nq\n"[..]));
        let mut v4 = VistaNotas { notas: vec![] };
        let _ = run_with(&mut io, &mut v4, &o);
        assert!(v4.notas.is_empty(), "Enter en casa no es error: {:?}", v4.notas);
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
        assert_eq!(mode_of_action(Action::Resume, Some(&cp)), Some(RunMode::Refresh));
    }

    #[test]
    fn menu_escanea_y_panel_estadisticas() {
        let dir = temp_dir("scan");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 16 * 512]).unwrap();
        let o = opts(img, &dir, 77);
        // 2 = solo escanear; Enter ejecutar; rango vacío ×2; 4 = estadísticas;
        // 1 = listar escaneados; 6 = volver; 0 = salir.
        let code = run_cursor(std::io::Cursor::new(b"2\n\n\n\n4\n1\n6\n0\n"), &o);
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
        let code = run_cursor(std::io::Cursor::new(b"2\n\n\n\n0\n"), &o);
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
        let code = run_cursor(std::io::Cursor::new(b"3\nn\n0\n"), &o);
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
        let code = run_cursor(std::io::Cursor::new(b"9\n1\n3\n\n\n\n0\n"), &o);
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
        let code = run_cursor(std::io::Cursor::new(b"2\n\n\n4\n1\n6\n0\n"), &o);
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
        let code = run_cursor(std::io::Cursor::new(b"2\n\nn\n\n\n0\n"), &o);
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
        let code = run_cursor(std::io::Cursor::new(b"9\n3\n1\n0\n"), &o);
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
        let code = run_cursor(std::io::Cursor::new(b"9\n5\n3\n\nno\nq\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 8 * 512]);
        assert!(!o.log_dir.join("DISK76.LOG").exists());
        fs::remove_dir_all(&dir).ok();
    }

    // ---------- T11: el panel muestra los ajustes EFECTIVOS y su puerta ----------

    fn ctx_imagen(dir: &PathBuf, name: &str, sectors: usize) -> (PathBuf, Ctx) {
        let img = dir.join(name);
        fs::write(&img, vec![0xA5u8; sectors * 512]).unwrap();
        let ctx = Ctx {
            target: Objective::Image(img.clone()),
            total: sectors as u32,
            media: MediaKind::Unknown,
            dev_path: None,
            pending: None,
        };
        (img, ctx)
    }

    fn linea_de<'a>(lines: &'a [String], key: &str) -> &'a str {
        lines
            .iter()
            .find(|l| l.contains(key))
            .unwrap_or_else(|| panic!("el panel no tiene la fila {key}: {lines:#?}"))
            .as_str()
    }

    #[test]
    fn panel_de_lanzamiento_con_los_ajustes_efectivos_del_motor() {
        let dir = temp_dir("panel_scan");
        let (_, ctx) = ctx_imagen(&dir, "img.raw", 8);
        let o = opts(dir.join("img.raw"), &dir, 77);
        let state = AppState::new(vec![], vec![]);
        let v = launch_lines(&state, &ctx, &o, Action::Scan, None);
        assert!(v.iter().any(|l| l.contains("IS actually applied")));
        // cada ajuste del motor aparece con su valor y su motivo
        for clave in [
            catalog::t("opt_bulk"),
            catalog::t("opt_prefetch"),
            catalog::t("opt_jobs"),
            catalog::t("opt_durability"),
            catalog::t("opt_verify"),
            catalog::t("opt_compare"),
            catalog::t("opt_prescan"),
        ] {
            let l = linea_de(&v, &clave);
            assert!(!l.trim().is_empty());
        }
        // jobs apagado en imagen (medio sin confirmar) ⇒ marcado y con motivo
        let j = linea_de(&v, &catalog::t("opt_jobs"));
        assert!(j.starts_with('✗'), "puerta apagada marcada: {j}");
        assert!(j.contains("NOT DETECTED"), "el panel dice por qué: {j}");
        // scan: la verificación y la comparación tampoco aplican
        assert!(linea_de(&v, &catalog::t("opt_verify")).starts_with('✗'));
        assert!(linea_de(&v, &catalog::t("opt_compare")).starts_with('✗'));
        // prescan ON en scan
        let p = linea_de(&v, &catalog::t("opt_prescan"));
        assert!(p.starts_with(' '), "ajuste activo sin marca: {p}");
        assert!(p.contains("ON"), "{p}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn panel_de_lanzamiento_decla_su_puerta_o_sus_advertencias() {
        let dir = temp_dir("panel_gate");
        let (_, ctx) = ctx_imagen(&dir, "img.raw", 8);
        let o = opts(dir.join("img.raw"), &dir, 78);
        let state = AppState::new(vec![], vec![]);

        // battery: el panel dice qué palabra hay que teclear
        let v = launch_lines(&state, &ctx, &o, Action::Testwrite, None);
        let txt = v.join("\n");
        assert!(txt.contains("ESCRIBIR"), "la puerta † se anuncia: {txt}");
        // regenerar: advertencias del original, y NO una palabra que teclear
        let v = launch_lines(&state, &ctx, &o, Action::Regenerate, None);
        let txt = v.join("\n");
        assert!(txt.contains("Regenerating every sector"), "{txt}");
        assert!(!txt.contains('†'), "regen-rango no tiene palabra: {txt}");
        assert!(!txt.contains("ESCRIBIR"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn menu_battery_palabra_erronea_no_ejecuta() {
        // paridad con la CLI: escribir MAL la palabra ⇒ la acción no se ejecuta
        let dir = temp_dir("battery_err");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 79);
        // experto · medio · battery · Enter (ejecutar) · palabra mal · salir
        let code = run_cursor(std::io::Cursor::new(b"9\n5\n3\n\nESCRIBIRR\nq\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 8 * 512], "la battery no tocó el medio");
        assert!(!o.log_dir.join("DISK79.LOG").exists(), "sin pasada no hay log");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn key_from_line_tabla() {
        assert_eq!(key_from_line(""), Key::Enter);
        assert_eq!(key_from_line(" 4 "), Key::Num(4));
        assert_eq!(key_from_line("0"), Key::Num(0));
        assert_eq!(key_from_line("F"), Key::Char('f'));
        assert_eq!(key_from_line("xyz"), Key::Char('x'));
        assert_eq!(key_from_line("esc"), Key::Esc);
    }

    #[test]
    fn filas_de_pantalla_contienen_sus_claves() {        // el renderer vivo pinta estas mismas filas: si una cambia de sitio,
        // este test lo detecta (títulos canónicos del flujo)
        assert_eq!(home_simple_lines()[0], "SIMPLE MENU");
        assert_eq!(home_expert_lines()[0], "EXPERT MENU");
        assert_eq!(group_lines(Group::Runs)[0], "GROUP · PASSES");
        assert_eq!(group_lines(Group::Media)[3], " 3. Multipattern battery († WRITE: writes 00/AA/55/FF and restores)");
        let state = AppState::new(vec![], vec![]);
        assert!(target_lines(&state)[0].starts_with("OBJECTIVE SELECTION"));
        assert!(resume_lines(&state)[0].starts_with("RESUME"));
        assert!(tuning_lines(&state, false)[0].starts_with("PASS SETTING"));
    }

    #[test]
    fn el_panel_de_ajuste_muestra_cada_campo_con_su_puerta_real() {
        let mut state = AppState::new(vec![], vec![]);
        let sin_solido = tuning_lines(&state, false);
        // jobs: inhabilitado CON MOTIVO cuando no hay sólido detectado (RF-5)
        let jobs = sin_solido.iter().find(|l| l.contains("jobs")).expect("fila jobs");
        assert!(jobs.contains("solid state not detected"), "{jobs}");
        assert!(sin_solido
            .iter()
            .any(|l| l.contains("bulk") && l.contains("128/256/512/1024")));
        assert!(sin_solido
            .iter()
            .any(|l| l.contains("fsync→mapfile ALWAYS") && l.contains("durability")));
        assert!(sin_solido
            .iter()
            .any(|l| l.contains("verification") && l.contains("compares after rewriting")));
        assert!(sin_solido.iter().any(|l| l.contains("rescue/clone only")));
        assert!(sin_solido.iter().any(|l| l.contains("empty = full map")));
        assert!(sin_solido
            .iter()
            .any(|l| l.contains("CANNOT offer what the CLI would reject")));
        // con sólido detectado, la fila jobs deja de hablar de rechazo
        let con_solido = tuning_lines(&state, true);
        let jobs = con_solido.iter().find(|l| l.contains("jobs")).expect("fila jobs");
        assert!(!jobs.contains("not detected"), "{jobs}");
        // lo declarado se ve en su fila
        state.tuning.bulk = 256;
        state.tuning.block_cap = 512;
        state.tuning.retries = 2;
        state.tuning.window = Some((10, 100));
        let v = tuning_lines(&state, true);
        assert!(v.iter().any(|l| l.contains("[256]")), "{v:#?}");
        assert!(v.iter().any(|l| l.contains("block [512]") && l.contains("retries [2]")), "{v:#?}");
        assert!(v.iter().any(|l| l.contains("10..100")), "{v:#?}");
    }

    #[test]
    fn la_edicion_del_panel_aplica_lo_que_la_cli_acepta_y_rechaza_lo_demás() {
        let mut st = AppState::new(vec![], vec![]);
        // 1 bulk: solo la lista del motor
        assert!(tuning_edit(&mut st, "1", &["384"], false, 100).is_err());
        assert_eq!(st.tuning.bulk, 1024, "un rechazo no cambia nada");
        assert!(tuning_edit(&mut st, "1", &["256"], false, 100).is_ok());
        assert_eq!(st.tuning.bulk, 256);
        assert!(tuning_edit(&mut st, "1", &["veintiséis"], false, 100).is_err());
        // 2 prefetch on/off
        assert!(tuning_edit(&mut st, "2", &["off"], false, 100).is_ok());
        assert!(!st.tuning.prefetch);
        // 3 jobs: sin sólido, err CON motivo visible (como el error CLI)
        let e = tuning_edit(&mut st, "3", &["4"], false, 100).unwrap_err();
        assert!(e.contains("solid"), "{e}");
        assert_eq!(st.tuning.jobs, None);
        assert!(tuning_edit(&mut st, "3", &["9"], true, 100).is_ok());
        assert_eq!(st.tuning.jobs, Some(crate::engine::MAX_JOBS));
        // 4 sync: los niveles de --sync; auto = None
        assert!(tuning_edit(&mut st, "4", &["checkpoint"], false, 100).is_ok());
        assert_eq!(st.tuning.sync, Some(crate::engine::SyncLevel::Checkpoint));
        assert!(tuning_edit(&mut st, "4", &["auto"], false, 100).is_ok());
        assert_eq!(st.tuning.sync, None);
        assert!(tuning_edit(&mut st, "4", &["cuando-quieran-los-ángeles"], false, 100).is_err());
        // 5 compare auto/on/off
        assert!(tuning_edit(&mut st, "5", &["on"], false, 100).is_ok());
        assert_eq!(st.tuning.compare, Some(true));
        assert!(tuning_edit(&mut st, "5", &["auto"], false, 100).is_ok());
        assert_eq!(st.tuning.compare, None);
        // 6 bloque + reintentos (topes CLI aplicados, no inventados)
        assert!(tuning_edit(&mut st, "6", &["256", "2"], false, 100).is_ok());
        assert_eq!((st.tuning.block_cap, st.tuning.retries), (256, 2));
        assert!(tuning_edit(&mut st, "6", &["256"], false, 100).is_err(), "faltan valores");
        // 7 ventana validada contra el mapa
        assert!(tuning_edit(&mut st, "7", &["10", "150"], false, 100).is_err(), "no puede ser mayor que el mapa");
        assert_eq!(st.tuning.window, None);
        assert!(tuning_edit(&mut st, "7", &["10", "100"], false, 100).is_ok());
        assert_eq!(st.tuning.window, Some((10, 100)));
        assert!(tuning_edit(&mut st, "7", &[], false, 100).is_ok(), "vacío = mapa completo");
        assert_eq!(st.tuning.window, None);
        // campo que no existe en el panel
        assert!(tuning_edit(&mut st, "9", &["1"], false, 100).is_err());
    }

    #[test]
    fn el_subpanel_de_ajuste_lista_las_opciones_cerradas_con_su_puerta() {
        // T29 (RF-5, aclaración 2026-12-03): los valores cerrados se eligen en
        // un menú de opciones; la puerta (jobs sin sólido) no ofrece valores.
        assert_eq!(tuning_options(1, false), vec!["128", "256", "512", "1024"]);
        assert_eq!(tuning_options(2, true), vec!["on", "off"]);
        assert_eq!(tuning_options(3, false), Vec::<String>::new(), "puerta: nada que ofrecer");
        assert_eq!(tuning_options(3, true), vec!["1", "2", "3", "4"]);
        assert_eq!(tuning_options(4, false), vec!["auto", "off", "checkpoint", "every", "sector"]);
        assert_eq!(tuning_options(5, false), vec!["auto", "on", "off"]);
        assert!(tuning_options(6, false).is_empty(), "valor libre: entrada inline");
        assert!(tuning_options(7, false).is_empty(), "valor libre: entrada inline");
        // número o nombre del panel → mismo campo; lo demás no es campo
        assert_eq!(tuning_field_number("3"), Some(3));
        assert_eq!(tuning_field_number("Bulk"), Some(1));
        assert_eq!(tuning_field_number("ventana"), Some(7));
        assert_eq!(tuning_field_number("256"), None);
        assert_eq!(tuning_field_number("9"), None);
    }

    #[test]
    fn las_filas_del_subpanel_resaltan_el_actual_y_la_puerta() {
        let mut st = AppState::new(vec![], vec![]);
        tuning_edit(&mut st, "1", &["256"], false, 100).unwrap();
        let v = tuning_field_lines(&st, 1, false, 100);
        assert!(v.iter().any(|l| l.contains("128")), "{v:#?}");
        assert!(v.iter().any(|l| l.contains("▶256")), "{v:#?}");
        let door = tuning_field_lines(&st, 3, false, 100);
        assert!(door.iter().any(|l| l.contains("solid")), "la puerta con su motivo: {door:#?}");
        assert!(!door.iter().any(|l| l.contains(" 1. 1")), "no ofrecer lo que la CLI rechazaría");
        let libre = tuning_field_lines(&st, 7, false, 100);
        assert!(libre.iter().any(|l| l.contains("0")), "ventana: 0 = mapa completo: {libre:#?}");
    }

    #[test]
    fn los_nombres_del_panel_editan_igual_que_sus_numeros() {
        // campo A3 (2026-12-03): la intuición del operador es escribir el
        // nombre, no el número (la pista del panel ya muestra ambos). Los
        // nombres aceptan los MISMOS valores y validaciones que los números.
        let mut st = AppState::new(vec![], vec![]);
        assert!(tuning_edit(&mut st, "bulk", &["256"], false, 100).is_ok());
        assert_eq!(st.tuning.bulk, 256);
        assert!(tuning_edit(&mut st, "PREFETCH", &["off"], false, 100).is_ok());
        assert!(!st.tuning.prefetch);
        // el nombre conserva el rechazo con motivo visible
        let e = tuning_edit(&mut st, "jobs", &["4"], false, 100).unwrap_err();
        assert!(e.contains("solid"), "{e}");
        assert!(tuning_edit(&mut st, "durability", &["checkpoint"], false, 100).is_ok());
        assert_eq!(st.tuning.sync, Some(crate::engine::SyncLevel::Checkpoint));
        assert!(tuning_edit(&mut st, "verify", &["on"], false, 100).is_ok());
        assert_eq!(st.tuning.compare, Some(true));
        assert!(tuning_edit(&mut st, "block", &["512", "2"], false, 100).is_ok());
        assert_eq!((st.tuning.block_cap, st.tuning.retries), (512, 2));
        assert!(tuning_edit(&mut st, "window", &["10", "100"], false, 100).is_ok());
        assert_eq!(st.tuning.window, Some((10, 100)));
        // un nombre que no existe en el panel avisa igual que un número falso
        assert!(tuning_edit(&mut st, "cache", &["1"], false, 100).is_err());
    }

    #[test]
    fn el_ajuste_editado_se_materializa_en_las_opciones_que_ve_el_motor() {
        // launch construye CommonOpts vía effective_options: todo lo declarado
        // en el panel debe aparecer tal cual en las opciones del pipeline.
        let dir = temp_dir("ajuste_mat");
        let o = opts(dir.join("img.raw"), &dir, 77);
        let aj = super::super::app::Tuning {
            bulk: 256,
            prefetch: false,
            jobs: Some(2),
            sync: Some(crate::engine::SyncLevel::Off),
            compare: Some(true),
            block_cap: 512,
            retries: 2,
            window: Some((8, 16)),
        };
        let v = effective_options(&o, &aj, None);
        assert_eq!(v.bulk, Some(256));
        assert!(v.no_prefetch);
        assert_eq!(v.jobs, Some(2));
        assert_eq!(v.sync, Some(crate::engine::SyncLevel::Off));
        assert_eq!(v.compare, Some(true));
        assert_eq!(v.block, 512);
        assert_eq!(v.retries, 2);
        assert_eq!(v.start, 8);
        assert_eq!(v.end, Some(16));
        // sin edición (ajuste sembrado con defaults): idéntico a la CLI muda
        let d = effective_options(&o, &super::super::app::Tuning::default(), None);
        assert_eq!(d.bulk, Some(1024));
        assert!(!d.no_prefetch);
        assert_eq!(d.jobs, None);
        assert_eq!(d.sync, None);
        assert_eq!(d.compare, None);
        assert_eq!(d.block, 128);
        assert_eq!(d.retries, 3);
        assert_eq!(d.start, 0);
        assert_eq!(d.end, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lo_que_el_panel_de_ajuste_declara_es_lo_que_el_motor_recibe() {
        // «Lo que ves es lo que se aplica» no puede quedarse en el cartel:
        // una ventana editada EN EL PANEL (no por CLI) tiene que recortar la
        // pasada. El log del motor es la prueba: su `L` cae en el último
        // sector del tramo declarado, no al final del disco.
        let dir = temp_dir("ajuste_motor");
        let img = dir.join("a.img");
        fs::write(&img, vec![0xA5u8; 16 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 79);
        // 9 experto · 6 ajuste · «7 4 8» ventana 4..8 · Esc aplicar y volver ·
        // 1 grupo pasadas · 1 solo escanear · Enter ejecutar (el rango ya está
        // fijado por el panel: no se pregunta) · cierre · 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"9\n6\n7 4 8\nesc\n1\n1\n\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let log = fs::read_to_string(o.log_dir.join("DISK79.LOG")).expect("el motor escribió su log");
        assert!(log.contains("\n7=L1\n") || log.contains("\r\n7=L1\r\n"), "{log}");
        assert!(!log.contains("15=L1"), "el barrido llegó al final del disco: {log}");
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 16 * 512], "scan jamás escribe");
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- islotes (pantalla M17) ------------------------------------------------

    /// Mapa deislotes de prueba: tres islotes separados por terreno sano
    /// (100 pendientes machacados, 50 agotados, 10 agotados).
    fn mapa_de_islotes(dir: &PathBuf, nombre: &str) -> PathBuf {
        let mut m = crate::mapfile::MapFile::new(1000);
        m.set(0, 100, crate::mapfile::MapStatus::Scraped, 4);
        m.set(400, 50, crate::mapfile::MapStatus::Failed, 0);
        m.set(900, 10, crate::mapfile::MapStatus::Scraped, 2);
        m.set(100, 300, crate::mapfile::MapStatus::Good, 0);
        m.set(450, 450, crate::mapfile::MapStatus::Good, 0);
        m.set(910, 90, crate::mapfile::MapStatus::Good, 0);
        let p = dir.join(nombre);
        m.save(&p).unwrap();
        p
    }

    #[test]
    fn la_lista_de_islotes_pinta_rango_tamaño_y_situación_por_tamaño() {
        let dir = temp_dir("islotes");
        let mp = mapa_de_islotes(&dir, "i.map");
        let m = crate::mapfile::MapFile::load(&mp).unwrap();
        let islas = m.islands();
        let mut st = AppState::new(vec![], vec![]);
        st.islands = islas
            .iter()
            .map(|i| super::super::app::Island {
                start: i.start,
                end: i.start + i.len,
            })
            .collect();
        st.marked = vec![1];
        let v = islands_lines(&st, &islas);
        assert!(v[0].contains("3 islets"), "{v:#?}");
        // T47: con más de un islote, la nota de fusión va bajo el título.
        assert!(v[1].contains("fuse adjacent"), "nota de fusión: {}", v[1]);
        // orden por tamaño decreciente: 100, 50, 10
        assert!(
            v[2].starts_with(" □ 1.") && v[2].contains("0..100") && v[2].contains("100 sectors"),
            "fila 1: {}",
            v[2]
        );
        assert!(v[3].contains('■') && v[3].contains("400..450"), "marcado en ■: {}", v[3]);
        assert!(v[3].contains("MiB") && v[4].contains("MiB"), "{v:#?}");
        // situación desde los datos del propio islote, jamás inventada
        assert!(v[2].contains("unreadables exhausted") && v[2].contains("retries 4"), "fila 1: {}", v[2]);
        assert!(v[3].contains("pending"), "fila 2: {}", v[3]);
        assert!(v[4].contains("exhausted"), "fila 3: {}", v[4]);
        assert!(v.iter().any(|l| l.contains("master map is NOT edited")), "{v:#?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn una_fila_de_islote_cabe_en_el_frame_y_no_se_parte_en_dos() {
        // Números enormes (dominio de cientos de GB) y la situación más larga:
        // la fila sigue dentro del ancho útil del frame (75) porque una fila
        // partida en dos desplazaría las siguientes y rompería click≡tecla. Lo
        // que se acorta es la situación, jamás el nº, el rango ni el tamaño.
        let mut st = AppState::new(vec![], vec![]);
        let islas = vec![
            crate::mapfile::Island {
                start: 939_860_792,
                len: 12_664,
                failed: 7_850,
                scraped: 4_814,
                retries_max: 255,
            },
            crate::mapfile::Island {
                start: 111_588,
                len: 5,
                failed: 5,
                scraped: 0,
                retries_max: 255,
            },
        ];
        let v = islands_lines(&st, &islas);
        for l in &v[1..=3] {
            // la nota de fusión también tiene que caber entera
            assert!(l.chars().count() <= 75, "fila de {} columnas: {}", l.chars().count(), l);
        }
        assert!(v[2].contains("939860792..939873456") && v[2].contains("12664 sectors"), "{}", v[2]);
        assert!(v[2].contains("MiB") && v[2].contains("pend"), "{}", v[2]);
        assert!(v[3].contains("hammered") && v[3].contains("retries 255"), "{}", v[3]);
    }

    #[test]
    fn el_mapfile_de_la_pasada_se_hereda_si_existe() {
        // T34 (campo A5): tras el cierre con pendientes ISLOTES pedía «point it
        // with --map» aunque la pasada acababa de escribir su mapfile al lado
        // de la imagen. Se hereda el que EXISTE; jamás se inventa uno.
        let dir = temp_dir("hereda-mapa");
        let img = dir.join("fase3.img");
        fs::write(&img, vec![0u8; 512]).unwrap();
        assert_eq!(
            inherited_map(&Objective::Image(img.clone())),
            None,
            "sin sidecar no hay nada que heredar"
        );
        let mapa = dir.join("fase3.img.map");
        fs::write(&mapa, b"x").unwrap();
        assert_eq!(
            inherited_map(&Objective::Image(img.clone())),
            Some(mapa.clone()),
            "la convención del rescate es <imagen-destino>.map"
        );
        fs::remove_file(&mapa).unwrap();
        let copia = dir.join("fase3.img.clone.map");
        fs::write(&copia, b"x").unwrap();
        assert_eq!(
            inherited_map(&Objective::Image(img.clone())),
            Some(copia),
            "la copia deja <imagen>.clone.map"
        );
        assert_eq!(
            inherited_map(&Objective::Raw(PathBuf::from("/dev/rdisk9"))),
            None,
            "un disco crudo no tiene convención de nombre: nada que heredar"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Campo D (2026-12-04, con el mapa real de 972 islotes): teclear «4000»
    /// en ISLOTES no marcaba nada y la pantalla NO decía por qué — la máquina
    /// avisaba (bad_notice) pero esta pantalla no consumía el aviso. Rojo aquí.
    #[test]
    fn un_numero_fuera_de_lista_en_islotes_lo_dice_y_no_mueve_la_pagina() {
        struct VistaFrame {
            frames: Vec<Vec<String>>,
        }
        impl View for VistaFrame {
            fn show_screen(&mut self, _t: &str, l: &[String]) {
                self.frames.push(l.to_vec());
            }
            fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
                f(self)
            }
            fn nota(&mut self, text: &str) {
                if let Some(ult) = self.frames.last_mut() {
                    ult.push(text.to_string());
                }
            }
        }
        let dir = temp_dir("islotes-fuera");
        let image = dir.join("img.raw");
        fs::write(&image, vec![0u8; 512]).unwrap();
        let mut o = opts(image.clone(), &dir, 1);
        o.map_path = Some(mapa_de_islotes(&dir, "i.map")); // 3 islotes
        // simple → experto → ISLOTES; marcar el 2; teclear 4000; salir
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"9\n7\n2\n4000\nq\n"[..]));
        let mut v = VistaFrame { frames: vec![] };
        assert_eq!(run_with(&mut io, &mut v, &o), ExitCode::SUCCESS);
        let isl = v
            .frames
            .iter()
            .filter(|f| f.iter().any(|l| l.contains("islets sorted by size")))
            .collect::<Vec<_>>();
        assert!(isl.len() >= 2, "ISLOTES tenía que pintarse antes y después: {:?}", isl);
        let antes = &isl[isl.len() - 2];
        let despues = isl[isl.len() - 1];
        assert!(
            antes.iter().any(|l| l.contains("\u{25a0} 2.")),
            "el 2 estaba marcado antes del tropiezo: {:?}",
            antes
        );
        assert!(
            despues.iter().any(|l| l.contains("no islet 4000")),
            "el tropiezo no puede ser silencioso: {:?}",
            despues
        );
        assert!(
            despues.iter().any(|l| l.contains("\u{25a0} 2.")),
            "un número inexistente no cambia la lista: {:?}",
            despues
        );
        assert!(
            !despues.iter().any(|l| l.contains("\u{25a0} 4000")),
            "jamás se marca fuera de la lista: {:?}",
            despues
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Campo D: «q» sale desde TODAS las pantallas (flujo §4) y la barra del
    /// objetivo lo promete en ISLOTES («[q]uit»). ISLOTES descartaba la
    /// transición: repintaba la lista y volvía a esperar otra tecla.
    #[test]
    fn q_desde_islotes_sale_a_la_primera_sin_repintar() {
        struct VistaCuenta {
            isletes: usize,
        }
        impl View for VistaCuenta {
            fn show_screen(&mut self, t: &str, _l: &[String]) {
                if t == catalog::t("scr_islotes") {
                    self.isletes += 1;
                }
            }
            fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
                f(self)
            }
        }
        let dir = temp_dir("islotes-qt");
        let image = dir.join("img.raw");
        fs::write(&image, vec![0u8; 512]).unwrap();
        let mut o = opts(image.clone(), &dir, 1);
        o.map_path = Some(mapa_de_islotes(&dir, "i.map"));
        // simple → experto → ISLOTES → «q». Sin más teclas: si «q» se descarta,
        // la lista se repinta y el menú se queda pidiendo otra.
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"9\n7\nq\n"[..]));
        let mut v = VistaCuenta { isletes: 0 };
        assert_eq!(run_with(&mut io, &mut v, &o), ExitCode::SUCCESS);
        assert_eq!(v.isletes, 1, "ISLOTES se pinta una sola vez: {:?}", v.isletes);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sin_mapfile_islotes_dice_lo_que_hay_en_lugar_de_pedir_a_ciegas() {
        // T34: el aviso tiene que reflejar lo que la pasada dejó, no una frase
        // fija. Sin daño registrado la palabra honesta; con daño, dónde vive.
        let mut st = AppState::new(vec![], vec![]);
        st.damage_logged = Some(false);
        let v = islands_without_map(&st);
        assert!(
            v.iter().any(|l| l.contains("no damage recorded")),
            "cierre limpio: {:?} {:?}",
            v[1],
            v.get(2)
        );
        st.damage_logged = Some(true);
        let v = islands_without_map(&st);
        assert!(v.iter().any(|l| l.contains("--map")), "{:#?}", v);
        assert!(
            !v.iter().any(|l| l.contains("no damage recorded")),
            "con daño registrado no se puede afirmar que no lo hay: {}",
            v[1]
        );
        st.damage_logged = None;
        let v = islands_without_map(&st);
        assert!(v.iter().any(|l| l.contains("--map")), "{:#?}", v);
    }

    #[test]
    fn un_numero_largo_en_la_linea_es_numero_no_una_letra() {
        // T43: con 941 islotes «300» no puede degradarse a Char('3') — el
        // techo u8 del número dejaba fuera de alcance media lista incluso en
        // el renderer plano, que sí lee la línea entera.
        assert_eq!(key_from_line("300"), Key::Num(300));
        assert_eq!(key_from_line("941"), Key::Num(941));
        assert_eq!(key_from_line(" 4 "), Key::Num(4));
    }

    #[test]
    fn la_lista_de_islotes_se_pagina_sin_perder_la_paridad_de_la_fila() {
        // T43 (campo C: «no hay scroll y el número es de un dígito»): la
        // lista ofrece páginas y la fila n sigue siendo la fila n, con su
        // número completo impreso (click≡tecla sobre 141..160 sigue valiendo).
        let mut st = AppState::new(vec![], vec![]);
        let islas: Vec<crate::mapfile::Island> = (0..941u64)
            .map(|i| crate::mapfile::Island {
                start: i * 10,
                len: 3,
                failed: 1,
                scraped: 2,
                retries_max: 3,
            })
            .collect();
        st.islands = islas
            .iter()
            .map(|i| super::super::app::Island {
                start: i.start,
                end: i.start + i.len,
            })
            .collect();
        st.fit_islands(20);
        st.islands_page = 7;
        let v = islands_lines(&st, &islas);
        // título + nota de fusión (T47) + 20 filas + paginador + nota del maestro
        assert_eq!(v.len(), 24, "{:#?}", v);
        assert!(
            v[2].starts_with(" □ 141.") && v[2].contains("1400..1403"),
            "primera fila de la página: {}",
            v[2]
        );
        assert!(v[21].starts_with(" □ 160."), "última fila de la página: {}", v[21]);
        for l in &v[2..=21] {
            assert!(l.chars().count() <= 75, "fila partida rompería el click: {}", l);
        }
        assert!(
            v[22].contains("rows 141-160 of 941") && v[22].contains("[n]") && v[22].contains("[p]"),
            "paginador honesto: {}",
            v[22]
        );
        assert!(v[23].contains("master map is NOT edited"), "{}", v[23]);
    }

    #[test]
    fn sin_paginacion_la_lista_de_islotes_sale_entera_sin_teclas_de_pagina() {
        // El plano no tiene altura que respetar: imprime la lista completa y
        // no promete teclas de página que no puede cumplir.
        let mut st = AppState::new(vec![], vec![]);
        let islas: Vec<crate::mapfile::Island> = (0..941u64)
            .map(|i| crate::mapfile::Island {
                start: i * 10,
                len: 3,
                failed: 1,
                scraped: 2,
                retries_max: 3,
            })
            .collect();
        st.islands = islas
            .iter()
            .map(|i| super::super::app::Island {
                start: i.start,
                end: i.start + i.len,
            })
            .collect();
        let v = islands_lines(&st, &islas);
        assert_eq!(v.len(), 944, "título + nota de fusión + 941 filas + nota del maestro");
        assert!(!v.iter().any(|l| l.contains("[n]")), "{:#?}", v[1]);
        assert!(v[942].starts_with(" □ 941."), "la última fila sigue ahí: {}", v[942]);
    }

    #[test]
    fn las_etiquetas_del_menu_no_prometen_lo_que_no_es() {
        // T37: «llega con la interfaz viva» mentía en el `-std`: MAPAS y
        // MEDIO también se recorren en el menú plano.
        for key in ["menu_e4", "menu_e5"] {
            assert!(
                !catalog::text_for(catalog::Lang::En, key).contains("live interface"),
                "{key}"
            );
            assert!(
                !catalog::text_for(catalog::Lang::Es, key).contains("interfaz viva"),
                "{key}"
            );
        }
    }

    #[test]
    fn los_subpaneles_de_valor_libre_no_repiten_su_pregunta() {
        // T38: el frame de los subpaneles SIN opciones cerradas incluía la
        // pregunta y el ask libre la imprimía otra vez: fila duplicada.
        let st = AppState::new(vec![], vec![]);
        for campo in [6u8, 7u8] {
            let v = tuning_field_lines(&st, campo, false, 1000);
            assert!(
                !v.iter().any(|l| *l == catalog::t("adj_campo_q")),
                "campo {campo}: la pregunta la estrena el ask: {v:?}"
            );
        }
        // Con opciones numeradas no hay ask libre: ahí la guía del frame se queda.
        let v = tuning_field_lines(&st, 1, false, 1000);
        assert!(
            v.iter().any(|l| *l == catalog::t("adj_campo_q")),
            "con opciones la guía sigue en el frame: {v:?}"
        );
    }

    // ---- pasada-ventana derivada de los islotes ------------------------------

    /// AppState sobre el mapa de prueba (3 islotes: 0..100 agotado, 400..450
    /// pendiente, 900..910 agotado) con sus islotes ya listados como en la
    /// pantalla.
    fn state_con_islotes(mapa: &crate::mapfile::MapFile) -> AppState {
        let mut st = AppState::new(vec![], vec![]);
        st.islands = mapa
            .islands()
            .iter()
            .map(|i| super::super::app::Island {
                start: i.start,
                end: i.start + i.len,
            })
            .collect();
        st
    }

    #[test]
    fn el_artefacto_de_ventana_sigue_el_idioma_de_la_interfaz() {
        // T44: con la UI inglesa el artefacto salía con nombre español.
        assert_eq!(window_suffix(catalog::Lang::En), ".window.map");
        assert_eq!(window_suffix(catalog::Lang::Es), ".ventana.map");
    }

    #[test]
    fn cambiar_rango_desde_la_pausa_pregunta_con_el_cursor_como_default() {
        // T33: tras «cambiar rango (keeps checkpoint)» el rango se pregunta
        // DIRECTO: vacío = retomar donde quedó la pasada; teclear = cambiarlo.
        let dir = temp_dir("replanrango");
        let img = dir.join("i.img");
        fs::write(&img, vec![0u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 24);
        let plan = crate::state::ResumePlan { start: 500, end: 1000, done: 400 };
        // Vacío preserva el cursor exacto donde la pasada lo dejó.
        let mut io = ScriptIO::new(vec!["", ""]);
        assert_eq!(
            launch_range(&mut io, None, Some(&plan), &o, 1000, true),
            Some((500, 1000))
        );
        // Teclear cambia el rango con la misma pregunta.
        let mut io = ScriptIO::new(vec!["600", "900"]);
        assert_eq!(
            launch_range(&mut io, None, Some(&plan), &o, 1000, true),
            Some((600, 900))
        );
        // Sin la promesa, reanudar sigue siendo silencioso: no consume teclas.
        let io_vacio: Vec<String> = Vec::new();
        let mut io = ScriptIO::new(io_vacio);
        assert_eq!(
            launch_range(&mut io, None, Some(&plan), &o, 1000, false),
            Some((500, 1000))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_tecla_esc_fisica_es_retroceso_no_valor() {
        // T39: la tecla física llega a un prompt plano como byte \x1b suelto.
        // Los prompts prometen «esc»: si el byte se toma por valor se fabrican
        // rutas fantasma (el export de MAPAS crearía un fichero llamado $'\x1b').
        assert!(is_back_request("esc") && is_back_request("ESC") && is_back_request("\u{1b}"));
        assert!(!is_back_request("0") && !is_back_request("escucha") && !is_back_request("/tmp/x"));

        // ask_sector: ESC física cancela; vacío acepta el default (no es «mal valor»).
        let dir = temp_dir("escsector");
        let img = dir.join("i.img");
        fs::write(&img, vec![0u8; 8 * 512]).unwrap();
        let mut o = opts(img.clone(), &dir, 23);
        let _ = &mut o;
        let mut io = ScriptIO::new(vec!["\u{1b}"]);
        assert_eq!(ask_sector(&mut io, "q", 5, 8), None, "ESC cancela la pregunta");
        let mut io = ScriptIO::new(vec![""]);
        assert_eq!(ask_sector(&mut io, "q", 5, 8), Some(5), "vacío es el default");

        // Flujo completo: experto → MAPAS → Export; ESC física en la pregunta
        // de salida declina honesto y el menú sale limpio sin crear el fantasma.
        let mp = dir.join("i.map");
        crate::mapfile::MapFile::new(8).save(&mp).unwrap();
        o.map_path = Some(mp);
        let mut io = ScriptIO::new(vec!["9", "4", "3", "\u{1b}", "\u{1b}", "0"]);
        assert_eq!(run_with(&mut io, &mut TextRenderer, &o), ExitCode::SUCCESS);
        assert!(!Path::new("\u{1b}").exists(), "nadie debió crear un fichero $'\\x1b'");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_ventana_derivada_cubre_los_islotes_marcados_y_nombra_su_artefacto() {
        let dir = temp_dir("ventanaderivada");
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        // Nada marcado: no hay ventana que lanzar, y eso se dice con su palabra.
        let e = derived_window(&st, &mp, &mapa).unwrap_err();
        assert!(e.contains("mark"), "{e}");

        // Un islote marcado (el 2º de la lista: 400..450) ⇒ ventana exacta.
        st.marked = vec![1];
        let v = derived_window(&st, &mp, &mapa).unwrap();
        assert_eq!((v.start, v.end, v.sectors, v.marked), (400, 450, 50, 1), "{v:?}");
        assert_eq!(v.spans, 1, "{v:?}");
        assert_eq!(
            v.artifact,
            dir.join("fase3.map.window.map"),
            "el artefacto se deriva del nombre del maestro"
        );

        // Dos islotes marcados ⇒ la ventana es su envolvente, con el terreno
        // sano de en medio dentro: lo sano se declara, no se barre.
        st.marked = vec![1, 2];
        let v = derived_window(&st, &mp, &mapa).unwrap();
        assert_eq!((v.start, v.end, v.sectors, v.marked), (400, 910, 510, 2), "{v:?}");
        assert_eq!(v.spans, 2, "la pasada visita solo los tramos pendientes: {v:?}");

        // Coordenadas por encima de lo que esta versión maneja: rechazo honesto.
        let mut st_grande = AppState::new(vec![], vec![]);
        st_grande.islands = vec![super::super::app::Island {
            start: 4_294_967_200,
            end: 4_294_967_300,
        }];
        st_grande.marked = vec![0];
        let mapa_grande = crate::mapfile::MapFile::new(4_294_967_300);
        let e = derived_window(&st_grande, &mp, &mapa_grande).unwrap_err();
        assert!(e.contains("2 TiB"), "{e}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_artefacto_derivado_es_texto_golden_recortado_y_deja_el_maestro_intacto() {
        let dir = temp_dir("artefacto");
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let antes = fs::read(&mp).unwrap();
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        st.marked = vec![1];
        let v = derived_window(&st, &mp, &mapa).unwrap();
        write_window_artifact(&mapa, &v).unwrap();

        let texto = fs::read_to_string(&v.artifact).unwrap();
        // La gramática golden de export, sin una coma nueva.
        assert!(
            texto.starts_with("# Mapfile. Created by regrow\n#      pos        size  status\n"),
            "{texto}"
        );
        let filas: Vec<&str> = texto.lines().filter(|l| !l.starts_with('#')).collect();
        // La leyenda es la de ddrescue 1.23+ (export_text): pendiente → `?`.
        assert_eq!(filas, vec!["0x00032000  0x00006400  ?"], "{filas:?}");
        // El maestro, byte a byte el mismo archivo que era.
        assert_eq!(fs::read(&mp).unwrap(), antes);
        // El artefacto es un mapfile de texto legible por el verbo de siempre.
        let re = crate::mapfile::MapFile::import_text(&v.artifact, 1000).unwrap();
        assert_eq!(re.sector_count, 1000);
        let (g, f, s, _u) = re.stats();
        assert_eq!((g, f, s), (0, 50, 0), "{filas:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_artefacto_declara_pendientes_los_huecos_del_maestro_en_la_ventana() {
        // Un islote puede ser un hueco del maestro (nunca mapeado). El artefacto
        // tiene que declararlo pendiente con la misma regla con la que ISLOTES lo
        // contó; sin eso el motor rechazaría el artefacto «sin rangos
        // utilizables» y la ventana no se podría lanzar (destapado en el smoke
        // PTY sobre el fixture).
        let dir = temp_dir("artefactohueco");
        let mut m = crate::mapfile::MapFile::new(1000);
        m.set(100, 300, crate::mapfile::MapStatus::Good, 0);
        m.set(900, 100, crate::mapfile::MapStatus::Good, 0);
        let mp = dir.join("hueco.map");
        m.save(&mp).unwrap();
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        // islands(): 400..900 y 0..100 son huecos ⇒ pendientes, por tamaño primero
        st.marked = vec![0, 1];
        let v = derived_window(&st, &mp, &mapa).unwrap();
        assert_eq!((v.start, v.end, v.spans), (0, 900, 2), "{v:?}");
        write_window_artifact(&mapa, &v).unwrap();

        let texto = fs::read_to_string(&v.artifact).unwrap();
        let filas: Vec<&str> = texto.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            filas,
            vec![
                "0x00000000  0x0000c800  ?", // 0..100   hueco declarado pendiente
                "0x0000c800  0x00025800  +", // 100..400 sano: declarado, no barrido
                "0x00032000  0x0003e800  ?", // 400..900 hueco declarado pendiente
            ],
            "{filas:?}"
        );
        // El artefacto se relée con el verbo de siempre y deja los dos tramos.
        let re = crate::mapfile::MapFile::import_text(&v.artifact, 1000).unwrap();
        let pendientes = [crate::mapfile::MapStatus::Failed, crate::mapfile::MapStatus::Scraped];
        let tramos = re.pending_ranges(v.start as u64, v.end as u64, &pendientes);
        assert_eq!(tramos, vec![(0, 100), (400, 500)], "{tramos:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_cierre_de_una_ventana_sabe_si_el_maestro_sigue_con_islotes() {
        // La pasada-ventana anota en el artefacto: el maestro NO cambia. El
        // cierre no puede decir «no queda nada pendiente» mientras el maestro
        // sigue declarando islotes — y tampoco puede ofrecerlos si ya no hay.
        let dir = temp_dir("cierremaestro");
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        st.marked = vec![1];
        let v = derived_window(&st, &mp, &mapa).unwrap();
        // Sin ventana en trámite el cierre decide solo con el checkpoint.
        assert!(!master_pending(None));
        // Con ventana y un maestro que aún declara islotes: el cierre los ofrece.
        assert!(master_pending(Some(&v)));
        // Un maestro sin islotes no los ofrece.
        let mut limpio = crate::mapfile::MapFile::new(1000);
        limpio.set(0, 1000, crate::mapfile::MapStatus::Good, 0);
        let mp_limpio = dir.join("limpio.map");
        limpio.save(&mp_limpio).unwrap();
        let v2 = IslandWindow {
            master: mp_limpio.clone(),
            artifact: dir.join("limpio.map.window.map"),
            ..v.clone()
        };
        assert!(!master_pending(Some(&v2)));
        // Un maestro ilegible no se niega: ISLOTES dirá la palabra honesta.
        let v3 = IslandWindow {
            master: dir.join("no-existe.map"),
            artifact: dir.join("no-existe.map.window.map"),
            ..v.clone()
        };
        assert!(master_pending(Some(&v3)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_anuncio_de_la_ventana_dice_ventana_artefacto_y_puertas_intactas() {
        let dir = temp_dir("anuncio");
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        st.marked = vec![1];
        let v = derived_window(&st, &mp, &mapa).unwrap();
        let l = window_lines(&v, &mp);
        assert!(
            l[0].contains("1 marked islet")
                && l[0].contains("400..450")
                && l[0].contains("50 sectors"),
            "{l:#?}"
        );
        assert!(l.iter().any(|x| x.contains("fase3.map") && x.contains("fase3.map.window.map")), "{l:#?}");
        assert!(l.iter().any(|x| x.contains("master map is NOT edited")), "{l:#?}");
        assert!(
            l.iter().any(|x| x.contains("without prescan") && x.contains("jobs")),
            "las puertas del motor se heredan, no se reescriben: {l:#?}"
        );
        assert!(l.iter().any(|x| x.contains("Enter launch") && x.contains("Esc discard")), "{l:#?}");
        assert!(
            !l.iter().any(|x| x.chars().count() > 75),
            "ninguna fila del anuncio desborda el frame: {l:#?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_lanzamiento_de_la_ventana_muestra_el_bisturi_y_hereda_las_puertas() {
        let dir = temp_dir("lanzaventana");
        let (img, ctx) = ctx_imagen(&dir, "v.img", 1000);
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        st.marked = vec![1];
        let v = derived_window(&st, &mp, &mapa).unwrap();
        let o = opts(img.clone(), &dir, 80);
        // El panel de lanzamiento VE la pasada quirúrgica que va a correr.
        let l = launch_lines(&st, &ctx, &o, Action::Regenerate, Some(&v));
        assert!(
            l.iter().any(|x| x.contains("surgery") && x.contains("fase3.map.window.map")),
            "{l:#?}"
        );
        let prescan = linea_de(&l, "prescan");
        assert!(prescan.contains("OFF"), "{prescan}");
        let jobs = linea_de(&l, "jobs");
        assert!(jobs.contains("OFF"), "{jobs}");
        assert!(
            l.iter().any(|x| x.contains("400..450")),
            "el panel dice el tramo: {l:#?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_pasada_ventana_derivada_toca_su_tramo_y_jamas_el_maestro() {
        let dir = temp_dir("pasadaventana");
        let img = dir.join("v.img");
        fs::write(&img, vec![0xA5u8; 1000 * 512]).unwrap();
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let antes_maestro = fs::read(&mp).unwrap();
        let antes_imagen = fs::read(&img).unwrap();
        let mut o = opts(img.clone(), &dir, 81);
        o.map_path = Some(mp.clone());
        // 9 experto · 7 islotes · «2» marca el islote 400..450 · l ventana ·
        // Enter lanzar · Enter ejecutar · y (la puerta de regenerate con medio
        // sin confirmar) · la pasada cierra sin pendientes · 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"9\n7\n2\nl\n\n\ny\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);

        // El maestro sigue siendo exactamente el archivo que era.
        assert_eq!(fs::read(&mp).unwrap(), antes_maestro, "el mapa maestro NO se edita");
        let artefacto = dir.join("fase3.map.window.map");
        let resultados = dir.join("fase3.map.window.map.regrow.map");
        assert!(artefacto.exists(), "el artefacto derivado debía escribirse");
        // El plan de tramos viajó en su sidecar y la pasada lo limpió al cerrar.
        assert!(
            crate::state::RangePlan::load(&crate::state::ranges_path(&o.log_dir, 81)).is_err(),
            "el plan de tramos quedó rezagado"
        );
        // El log del motor dice hasta dónde llegó la pasada: el borde del tramo.
        let log = fs::read_to_string(o.log_dir.join("DISK81.LOG")).expect("el motor escribió su log");
        assert!(log.contains("449=L1"), "{log}");
        assert!(!log.contains("999=L1"), "la pasada barriera el disco entero: {log}");
        // El mapa de resultados es el del artefacto (nunca el maestro) y conoce
        // su dominio: los 50 sectores del tramo anotados, el resto sin mapear.
        let res = crate::mapfile::MapFile::load(&resultados).expect("el mapa de resultados");
        assert_eq!(res.sector_count, 1000);
        let (g, f, s, u) = res.stats();
        assert_eq!(g + f + s, 50, "{g} {f} {s} {u}");
        assert_eq!(u, 950);
        // El medio: la pasada reescribe lo que lee; una imagen sana sale igual.
        assert_eq!(fs::read(&img).unwrap(), antes_imagen);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_ventana_reanuda_sus_tramos_desde_el_sidecar_sin_pedir_el_maestro() {
        // Estado de campo: una pasada-ventana quedó interrumpida en el sector
        // 424 y dejó su checkpoint, su plan de tramos y su mapa de resultados.
        // Relanzar la misma ventana debe retomar EN 425 (el sidecar manda) sin
        // volver a dar el mapfile y sin rehacer lo ya reparado.
        let dir = temp_dir("ventanaresume");
        let img = dir.join("v.img");
        fs::write(&img, vec![0xA5u8; 1000 * 512]).unwrap();
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let artefacto = dir.join("fase3.map.window.map");
        let resultados = dir.join("fase3.map.window.map.regrow.map");
        let mut o = opts(img.clone(), &dir, 82);
        o.map_path = Some(mp.clone());
        let cp = crate::state::Checkpoint {
            mode: RunMode::Regenerate,
            start: 400,
            end: 450,
            last_sector: 424,
            stats: crate::engine::EngineStats::default(),
            unit: 82,
        };
        cp.save(&crate::state::state_path(&o.log_dir, 82)).unwrap();
        let mut previo = crate::mapfile::MapFile::new(1000);
        previo.set(400, 25, crate::mapfile::MapStatus::Good, 0);
        previo.save(&resultados).unwrap();
        let rp = crate::state::RangePlan {
            mode: RunMode::Regenerate,
            unit: 82,
            window_start: 400,
            window_end: 450,
            source: artefacto.to_string_lossy().into_owned(),
            result_map: resultados.to_string_lossy().into_owned(),
            ranges: vec![(400, 450)],
        };
        rp.save(&crate::state::ranges_path(&o.log_dir, 82)).unwrap();

        // 9 experto · 7 islotes · «2» marca 400..450 · l ventana · Enter lanzar ·
        // Enter ejecutar · y (regenerar con medio sin confirmar) · 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"9\n7\n2\nl\n\n\ny\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);

        // El log del motor dice dónde empezó de verdad la pasada: en el sector
        // que dejó el checkpoint, no en el arranque del tramo.
        let log = fs::read_to_string(o.log_dir.join("DISK82.LOG")).expect("el motor escribió su log");
        assert!(log.contains("425=S1"), "la pasada no reanudó: {log}");
        assert!(!log.contains("400=S1"), "la pasada rehízo el tramo ya recorrido: {log}");
        assert!(log.contains("449=L1"), "{log}");
        // El mapa de resultados es el MISMO del sidecar: conserva lo ya reparado
        // y anota lo que la reanudación completó.
        let res = crate::mapfile::MapFile::load(&resultados).expect("el mapa de resultados");
        let (g, f, s, u) = res.stats();
        assert_eq!((g, f, s), (50, 0, 0), "{g} {f} {s} {u}");
        assert_eq!(u, 950);
        // La reanudación no dependió del maestro: este sigue byte a byte intacto
        // y el plan de tramos se cerró con la pasada.
        assert_eq!(artefacto.exists(), true);
        assert!(
            crate::state::RangePlan::load(&crate::state::ranges_path(&o.log_dir, 82)).is_err(),
            "el plan de tramos quedó rezagado"
        );
        assert!(
            crate::state::load_pending(&o.log_dir, 82).unwrap().is_none(),
            "el checkpoint debió cerrarse con la pasada completa"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_menu_lista_islotes_los_marca_y_baja_a_la_ventana_derivada() {
        // experto → 7 · nº marcar · l ventana (aviso hasta la pasada-ventana) ·
        // Esc a casa · 0 salir.
        let dir = temp_dir("islotesmenu");
        let img = dir.join("i.img");
        fs::write(&img, vec![0u8; 1000 * 512]).unwrap();
        let mp = mapa_de_islotes(&dir, "i.map");
        let mut o = opts(img, &dir, 21);
        o.map_path = Some(mp);
        let mut io = ScriptIO::new(vec!["9", "7", "1", "l", "esc", "esc", "0"]);
        assert_eq!(run_with(&mut io, &mut TextRenderer, &o), ExitCode::SUCCESS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn islotes_sin_mapfile_declinan_con_la_palabra_honesta() {
        let dir = temp_dir("islotesnomap");
        let img = dir.join("i.img");
        fs::write(&img, vec![0u8; 8 * 512]).unwrap();
        let o = opts(img, &dir, 22);
        let mut io = ScriptIO::new(vec!["9", "7", "esc", "0"]);
        assert_eq!(run_with(&mut io, &mut TextRenderer, &o), ExitCode::SUCCESS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_cierre_con_pendientes_aterriza_en_islotes_sin_rebotar_al_menú() {
        // Estado de campo: una pasada anterior quedó interrumpida dejando su
        // checkpoint (DISK78.state) y su plan de tramos (DISK78.ranges). El
        // menú NO puede reanudar un plan quirúrgico (red de seguridad del
        // motor: barrer el rango volvería a tocar lo que el mapa declara sano),
        // así que la pasada se rehúsa y el checkpoint sobrevive — exactamente el
        // caso en que el cierre debe llevar a ISLOTES, no al menú.
        let dir = temp_dir("cierreislotes");
        let img = dir.join("c.img");
        fs::write(&img, vec![0xA5u8; 16 * 512]).unwrap();
        let mut m = crate::mapfile::MapFile::new(16);
        m.set(0, 4, crate::mapfile::MapStatus::Good, 0);
        m.set(4, 12, crate::mapfile::MapStatus::Scraped, 3);
        let mp = dir.join("c.map");
        m.save(&mp).unwrap();
        let mut o = opts(img.clone(), &dir, 78);
        o.map_path = Some(mp.clone());
        let cp = crate::state::Checkpoint {
            mode: RunMode::Scan,
            start: 0,
            end: 16,
            last_sector: 4,
            stats: crate::engine::EngineStats::default(),
            unit: 78,
        };
        cp.save(&crate::state::state_path(&o.log_dir, 78)).unwrap();
        let rp = crate::state::RangePlan {
            mode: RunMode::Scan,
            unit: 78,
            window_start: 0,
            window_end: 16,
            source: "c.map".into(),
            result_map: "c.map".into(),
            ranges: vec![(4, 16)],
        };
        rp.save(&crate::state::ranges_path(&o.log_dir, 78)).unwrap();
        // 2 = solo escanear · Enter ejecutar · «y» reanudar (el rango lo toma el
        // checkpoint: no se pregunta) · la pasada se rehúsa → cierre CON
        // pendientes → la máquina decide Enter → ISLOTES: «1» marcar · «l» la
        // ventana derivada (aviso hasta el artefacto) · esc volver · 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"2\n\ny\n1\nl\nesc\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        // El checkpoint pendiente sobrevivió INTACTO. Si el cierre hubiera
        // rebotado al menú, el «1» de la lista habría lanzado una reparación:
        // esa pasada habría reescrito (o borrado al completar) este checkpoint.
        let cp2 = load_pending(&o.log_dir, 78)
            .unwrap()
            .expect("el checkpoint pendiente sigue ahí");
        assert_eq!(
            (cp2.mode, cp2.unit, cp2.last_sector),
            (RunMode::Scan, 78, 4),
            "{cp2:?}"
        );
        assert!(
            !o.log_dir.join("DISK78.LOG").exists(),
            "ninguna pasada adicional corrió: {cp2:?}"
        );
        // El maestro no se tocó: sigue con su islote agotado de 12 sectores.
        let map = crate::mapfile::MapFile::load(&mp).expect("el maestro sigue legible");
        let islas = map.islands();
        assert_eq!(islas.len(), 1, "{islas:?}");
        assert_eq!((islas[0].start, islas[0].len), (4, 12), "{islas:?}");
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 16 * 512], "el menú no escribió el medio");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mapas_y_smart_degradan_a_nota_honest() {        // el bucle los imprime y vuelve; basta con que las filas existan
        assert!(group_lines(Group::Media)[1].contains("SMART"));
        // T17 reemplaza el cartel transitorio «por ahora desde la CLI» por
        // el submenú funcional que fija el mockup (stats/diff/export/import/
        // annotate/surfmap); la gramática export/import sigue siendo golden.
        let v = group_lines(Group::Maps);
        for (i, clave) in [(1, "Stats"), (2, "Diff"), (3, "Export"), (4, "Import")] {
            assert!(v[i].contains(clave), "{v:#?}");
        }
        assert!(v[5].contains("annotate"), "annotate aún honestamente CLI: {v:#?}");
        assert!(v[6].contains("8192"), "surfmap anunciado con validación: {v:#?}");
        // MapsItem existe para el viewer vivo
        let _ = MapsItem::Stats;
    }

    #[test]
    fn el_speedtest_del_menu_cronometra_sin_escribir_nada() {
        // El lanzamiento speedtest del menú usa el mismo camino que la CLI
        // (build_opts dentro) y es de SOLO LECTURA: sin log, sin checkpoint.
        let dir = temp_dir("speedmenu");
        let img = dir.join("s.img");
        fs::write(&img, vec![0xA5u8; 512 * 64]).unwrap();
        let mut o = opts(img, &dir, 7);
        assert_eq!(run_speedtest_view(&mut o, false), ExitCode::SUCCESS, "lineal");
        assert_eq!(run_speedtest_view(&mut o, true), ExitCode::SUCCESS, "seek");
        // ninguna escritura: ni registros ni checkpoint en el log-dir
        let diskstats = dir.join("diskstats");
        let vacio = !diskstats.exists()
            || diskstats.read_dir().map(|mut d| d.next().is_none()).unwrap_or(false);
        assert!(vacio, "speedtest no debe dejar registros ni checkpoint");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn las_vistas_smart_y_selftest_de_una_imagen_dice_la_verdad() {
        // Sin dispositivo no hay SMART ni selftest: el menú reutiliza la
        // palabra y el código de la CLI, sin inventar una lectura falsa.
        let dir = temp_dir("smartmenu");
        let img = dir.join("x.img");
        fs::write(&img, vec![0u8; 512]).unwrap();
        let o = opts(img, &dir, 8);
        assert_eq!(run_smart_view(&o), ExitCode::from(2));
        assert_eq!(run_selftest_view(&o, None), ExitCode::from(2));
        assert_eq!(
            run_selftest_view(&o, Some(SelftestKind::Short)),
            ExitCode::from(2)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Teclas y líneas preguionadas (para flujos cuya ruta de salida se conoce
    /// en tiempo de test, donde `from_cursor` con `&'static [u8]` no alcanza).
    struct ScriptIO {
        guion: std::collections::VecDeque<String>,
    }
    impl ScriptIO {
        fn new<I, S>(lines: I) -> Self
        where
            I: IntoIterator<Item = S>,
            S: Into<String>,
        {
            ScriptIO {
                guion: lines.into_iter().map(Into::into).collect(),
            }
        }
    }
    impl KeyIO for ScriptIO {
        fn read_key(&mut self, _prompt: &str) -> Option<Key> {
            self.guion.pop_front().map(|l| key_from_line(&l))
        }
        fn ask_line(&mut self, _prompt: &str) -> Option<String> {
            self.guion.pop_front()
        }
    }

    #[test]
    fn el_visor_fs_navega_y_muestra_hex_sin_escribir_nada() {
        // Forense · fs: el visor recorre la mini NTFS (seleccionar · bajar ·
        // hex · subir) y es de solo lectura: la imagen no cambia ni un byte
        // y no deja registros.
        let dir = temp_dir("fsview");
        let (mut mem, _) = crate::fsops::tests::mini_imagen();
        let img = dir.join("v.img");
        fs::write(&img, &mem.data).unwrap();
        let mapa = crate::fsops::tests::mini_mapa();
        let mp = dir.join("v.map");
        mapa.save(&mp).unwrap();
        let antes = fs::read(&img).unwrap();
        let mut o = opts(img.clone(), &dir, 9);
        o.map_path = Some(mp);
        let guion = vec!["1", "d", "v", "u", "esc"];
        let mut io = ScriptIO::new(guion);
        run_fs_viewer(&mut io, &o);
        let despues = fs::read(&img).unwrap();
        assert_eq!(antes, despues, "el visor es de solo lectura");
        assert!(!dir.join("diskstats").exists(), "el visor no escribe registros");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_del_menu_elige_modo_y_deja_manifiesto_sin_tocar_la_imagen() {
        // El modo elegido en el panel (aquí CARVING) se traduce al --carve de
        // la CLI; la salida lleva el manifiesto DFXML propio y lo recuperado,
        // y la imagen fuente queda byte a byte intacta.
        let dir = temp_dir("recmenu");
        let (mut mem, _) = crate::fsops::tests::mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("r.img");
        fs::write(&img, &mem.data).unwrap();
        let mut mapa = crate::fsops::tests::mini_mapa();
        mapa.set(80, 32, crate::mapfile::MapStatus::Good, 0); // hola.txt completo
        let mp = dir.join("r.map");
        mapa.save(&mp).unwrap();
        let antes = fs::read(&img).unwrap();
        let out = dir.join("out");
        let mut o = opts(img.clone(), &dir, 10);
        o.map_path = Some(mp.clone());

        let mut a = AppState::new(vec![], vec![]);
        a.screen = Screen::Launch(Action::Recover);
        assert_eq!(a.recover_mode, RecoverMode::Metadata);
        a.next(Key::Char('c'));
        assert_eq!(a.recover_mode, RecoverMode::Carving);

        let mut io = ScriptIO::new(vec![out.to_str().unwrap()]);
        run_recover_view(&mut io, &o, a.recover_mode);
        assert!(out.join("MANIFIESTO.jsonl").exists(), "manifiesto jsonl");
        assert!(out.join("MANIFIESTO.xml").exists(), "manifiesto DFXML");
        let hola = out.join("hola.txt");
        let bytes = fs::read(&hola).expect("hola.txt recuperado bajo out");
        assert_eq!(bytes.len(), 2048);
        assert!(bytes.iter().all(|b| *b == 0xA5));
        let despues = fs::read(&img).unwrap();
        assert_eq!(antes, despues, "recover jamás toca la imagen");
        assert_eq!(antes, mem.data, "el mapfile tampoco se reescribe");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_menu_lanza_recover_forensico_de_punta_a_punta() {
        // Menú simple → experto → FORENSE · recover → Enter (sin puerta: no
        // hay palabra que teclear) → directorio de salida → recuperación con
        // manifiesto → Esc a grupo → 0 salir. La imagen y el mapa intactos.
        let dir = temp_dir("menurec");
        let (mut mem, _) = crate::fsops::tests::mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("m.img");
        fs::write(&img, &mem.data).unwrap();
        let mut mapa = crate::fsops::tests::mini_mapa();
        mapa.set(80, 32, crate::mapfile::MapStatus::Good, 0);
        let mp = dir.join("m.map");
        mapa.save(&mp).unwrap();
        let antes = fs::read(&img).unwrap();
        let out = dir.join("out");
        let mut o = opts(img.clone(), &dir, 42);
        o.map_path = Some(mp);
        let guion = vec![
            "9".to_string(),
            "3".to_string(),
            "2".to_string(),
            String::new(),
            out.to_string_lossy().into_owned(),
            "esc".to_string(),
            "0".to_string(),
        ];
        let mut io = ScriptIO::new(guion);
        let code = run_with(&mut io, &mut TextRenderer, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.join("MANIFIESTO.jsonl").exists());
        assert!(out.join("MANIFIESTO.xml").exists());
        assert_eq!(fs::read(out.join("hola.txt")).unwrap().len(), 2048);
        assert_eq!(fs::read(&img).unwrap(), antes, "la imagen queda intacta");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_grupo_de_estructuras_llega_al_menu_expert_en_ambos_idiomas() {
        // T13 (spec 008): el grupo propio, sus dos objetivos y la † palabra
        // anunciada; el menú EXPERT lo enseña sin mover los demás grupos.
        let g = group_lines(Group::Structures);
        assert_eq!(g.len(), 4, "título + los dos objetivos + volver: {g:#?}");
        assert!(g[0].contains("STRUCTURES") || g[0].contains("ESTRUCTURAS"), "{g:#?}");
        assert!(g[1].contains("REPARAR") && g[2].contains("REPARAR"), "la † palabra anunciada: {g:#?}");
        // las mismas filas, traducidas de verdad en los dos idiomas
        assert!(catalog::text_for(catalog::Lang::En, "grp_x1").contains("backup copy"));
        assert!(catalog::text_for(catalog::Lang::Es, "grp_x1").contains("copia backup"));
        assert!(catalog::text_for(catalog::Lang::En, "grp_x2").contains("last sector of the volume"));
        assert!(catalog::text_for(catalog::Lang::Es, "grp_x2").contains("último sector del volumen"));
        let e = home_expert_lines();
        assert!(e.iter().any(|l| l.trim_start().starts_with("8.")), "el grupo llega al menú: {e:#?}");
        assert!(e.iter().any(|l| l.trim_start().starts_with("1.")), "los grupos de antes siguen: {e:#?}");
    }

    #[test]
    fn el_panel_de_fix_declara_respaldo_manifiesto_alcance_y_teclas() {
        let dir = temp_dir("panel_fix");
        let (_, ctx) = ctx_imagen(&dir, "img.raw", 8);
        let o = opts(dir.join("img.raw"), &dir, 77);
        let mut state = AppState::new(vec![], vec![]);
        state.screen = Screen::Launch(Action::FixGpt);
        let v = launch_lines(&state, &ctx, &o, Action::FixGpt, None);
        assert!(v.iter().any(|l| l.contains("healthy counterpart")), "de dónde se copia: {v:#?}");
        assert!(v.iter().any(|l| l.contains("sidecar") && l.contains("JSONL")), "respaldo y manifiesto anunciados: {v:#?}");
        assert!(v.iter().any(|l| l.contains("out of scope") && l.contains("MBR")), "D4 anunciado: {v:#?}");
        assert!(v.iter().any(|l| l.contains("APPLIED RUN")), "la corrida pide su palabra: {v:#?}");
        assert!(v.iter().any(|l| l.contains("d dry run")), "las teclas del panel: {v:#?}");
        // `m` y `d` cambian lo que el panel dice (no ejecutan nada)
        state.next(Key::Char('m'));
        state.next(Key::Char('d'));
        let v = launch_lines(&state, &ctx, &o, Action::FixGpt, None);
        assert!(v.iter().any(|l| l.contains("IN SCOPE")), "el MBR dentro del alcance: {v:#?}");
        assert!(v.iter().any(|l| l.contains("DRY RUN")), "ensayo anunciado: {v:#?}");
        // arranque: la partición se DECLARA y se cambia con un número
        state.screen = Screen::Launch(Action::FixBootsector);
        let v = launch_lines(&state, &ctx, &o, Action::FixBootsector, None);
        assert!(v.iter().any(|l| l.contains("Partition 1")), "la partición declarada: {v:#?}");
        assert!(v.iter().any(|l| l.contains("1..9 partition")), "cómo cambiarla: {v:#?}");
        state.next(Key::Num(3));
        let v = launch_lines(&state, &ctx, &o, Action::FixBootsector, None);
        assert!(v.iter().any(|l| l.contains("Partition 3")), "{v:#?}");
        assert!(v.iter().any(|l| l.contains("NTFS") && l.contains("FAT32")), "el par que se repara: {v:#?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_panel_de_recover_anuncia_modo_teclas_y_la_promesa() {
        let dir = temp_dir("panel_recover");
        let (_, ctx) = ctx_imagen(&dir, "img.raw", 8);
        let o = opts(dir.join("img.raw"), &dir, 77);
        let mut state = AppState::new(vec![], vec![]);
        state.screen = Screen::Launch(Action::Recover);
        let v = launch_lines(&state, &ctx, &o, Action::Recover, None);
        assert!(
            v.iter().any(|l| l.contains("METADATA")),
            "default anunciado: {v:#?}"
        );
        state.next(Key::Char('c'));
        let v = launch_lines(&state, &ctx, &o, Action::Recover, None);
        assert!(v.iter().any(|l| l.contains("CARVING")), "modo elegido: {v:#?}");
        assert!(
            v.iter().any(|l| l.contains("never renames/moves/deletes")),
            "la promesa de la spec está en el panel: {v:#?}"
        );
        assert!(
            v.iter().any(|l| l.contains("MANIFIESTO")),
            "el manifiesto DFXML se anuncia: {v:#?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn forense_anuncia_el_visor_con_teclas_y_recover_con_modos() {
        let v = group_lines(Group::Forensics);
        assert!(v[1].contains("[D]") && v[1].contains("hex"), "{v:#?}");
        // el anuncio usa el estilo de teclas del mockup ([M]etadatos): se
        // comparan los modos sin los corchetes.
        let rec: String = v[2]
            .chars()
            .filter(|c| *c != '[' && *c != ']')
            .collect::<String>()
            .to_lowercase();
        assert!(rec.contains("metadata") && rec.contains("carving"), "{v:#?}");
    }

    /// Mapfile de prueba con mezcla de estados (bueno/duro/rascado) y el
    /// dominio cubierto por entradas: el export solo escribe filas existentes,
    /// y el import sin --domain deriva el dominio de esas filas (gramática CLI).
    fn mapa_de_prueba(dir: &PathBuf, nombre: &str) -> PathBuf {
        let mut m = crate::mapfile::MapFile::new(4096);
        m.set(0, 100, crate::mapfile::MapStatus::Good, 0);
        m.set(100, 50, crate::mapfile::MapStatus::Failed, 0);
        m.set(150, 10, crate::mapfile::MapStatus::Scraped, 2);
        m.set(160, 3936, crate::mapfile::MapStatus::Failed, 0);
        let p = dir.join(nombre);
        m.save(&p).unwrap();
        p
    }

    #[test]
    fn los_viewers_de_mapas_reutilizan_el_verbo_cli_y_no_tocan_el_mapa() {
        let dir = temp_dir("mapasview");
        let mp = mapa_de_prueba(&dir, "m.map");
        let antes = fs::read(&mp).unwrap();
        let mut o = opts(dir.join("x.img"), &dir, 55);
        o.map_path = Some(mp.clone());
        let mut io = ScriptIO::new(Vec::<String>::new());
        assert_eq!(
            run_maps_view(&mut io, &o, MapsItem::Stats),
            ExitCode::SUCCESS,
            "stats es el informe de la CLI"
        );
        assert_eq!(fs::read(&mp).unwrap(), antes, "stats no escribe");
        // sin mapfile señalado el viewer declina con la palabra honesta
        let mut o2 = opts(dir.join("x.img"), &dir, 55);
        o2.map_path = None;
        let mut io2 = ScriptIO::new(Vec::<String>::new());
        assert_eq!(
            run_maps_view(&mut io2, &o2, MapsItem::Stats),
            ExitCode::from(2),
            "sin --map no hay viewer que inventar"
        );
        // annotate aún no es viewer vivo: declinación honesta (M17)
        let mut io3 = ScriptIO::new(Vec::<String>::new());
        assert_ne!(
            run_maps_view(&mut io3, &o, MapsItem::Annotate),
            ExitCode::SUCCESS
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_diff_del_menu_pide_segundo_mapa_o_declina() {
        let dir = temp_dir("mapadiff");
        let mp = mapa_de_prueba(&dir, "a.map");
        let mp2 = mapa_de_prueba(&dir, "b.map");
        let mut o = opts(dir.join("x.img"), &dir, 55);
        o.map_path = Some(mp);
        let mut io = ScriptIO::new(vec![mp2.to_string_lossy().into_owned()]);
        assert_eq!(run_maps_view(&mut io, &o, MapsItem::Diff), ExitCode::SUCCESS);
        let mut io2 = ScriptIO::new(Vec::<String>::new());
        assert_ne!(
            run_maps_view(&mut io2, &o, MapsItem::Diff),
            ExitCode::SUCCESS,
            "sin segundo mapa no hay comparación honesta"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_export_del_menu_saca_texto_ddrescue_y_el_import_vuelve_al_mismo_estado() {
        // La gramática export/import es la golden de mapfile: el menú solo
        // pregunta las rutas, jamás reescribe el formato.
        let dir = temp_dir("mapaexpo");
        let mp = mapa_de_prueba(&dir, "m.map");
        let mut o = opts(dir.join("x.img"), &dir, 55);
        o.map_path = Some(mp.clone());
        let txt = dir.join("exp.txt");
        let mut io = ScriptIO::new(vec![txt.to_string_lossy().into_owned()]);
        assert_eq!(
            run_maps_view(&mut io, &o, MapsItem::Export),
            ExitCode::SUCCESS
        );
        let texto = fs::read_to_string(&txt).unwrap();
        assert!(texto.contains("# Mapfile. Created by regrow"));
        assert!(texto.contains("0x00000000  0x0000c800"), "{texto}");

        // import: destino vacío = <texto>.map al lado; el estado debe volver idéntico
        let mut io2 = ScriptIO::new(vec![txt.to_string_lossy().into_owned(), String::new()]);
        assert_eq!(
            run_maps_view(&mut io2, &o, MapsItem::Import),
            ExitCode::SUCCESS
        );
        let original = crate::mapfile::MapFile::load(&mp).unwrap();
        let round = crate::mapfile::MapFile::load(&dir.join("exp.txt.map")).unwrap();
        assert_eq!(round.sector_count, original.sector_count);
        assert_eq!(round.stats(), original.stats(), "ida y vuelta sin pérdida");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_resolucion_del_surfmap_se_valida_de_16_a_8192() {
        assert_eq!(surfmap_cells(""), Some(1024));
        assert_eq!(surfmap_cells("2048"), Some(2048));
        assert_eq!(surfmap_cells("16"), Some(16));
        assert_eq!(surfmap_cells("8192"), Some(8192));
        assert_eq!(surfmap_cells("15"), None);
        assert_eq!(surfmap_cells("8193"), None);
        assert_eq!(surfmap_cells("abc"), None);
    }

    #[test]
    fn el_surfmap_del_menu_dibuja_el_estado_del_mapa_en_html() {
        // Lanzamiento ligero: el mapa señala el dominio; la resolución se
        // valida en el menú y la salida se muestra al operador.
        let dir = temp_dir("surfmenu");
        let mp = mapa_de_prueba(&dir, "s.map");
        let mut o = opts(dir.join("x.img"), &dir, 55);
        o.map_path = Some(mp);
        let html = dir.join("surf.html");
        let mut io = ScriptIO::new(vec![
            "2048".to_string(),
            html.to_string_lossy().into_owned(),
        ]);
        assert_eq!(
            run_maps_view(&mut io, &o, MapsItem::Surfmap),
            ExitCode::SUCCESS
        );
        let doc = fs::read_to_string(&html).unwrap();
        assert!(doc.contains("<html") || doc.contains("<!DOCTYPE"), "{doc}");
        // resolución fuera de rango: nota honesta y default 1024, sin re-preguntar
        let html2 = dir.join("surf2.html");
        let mut io2 = ScriptIO::new(vec![
            "15".to_string(),
            html2.to_string_lossy().into_owned(),
        ]);
        assert_eq!(
            run_maps_view(&mut io2, &o, MapsItem::Surfmap),
            ExitCode::SUCCESS
        );
        assert!(html2.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
