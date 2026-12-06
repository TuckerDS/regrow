//! Menu state machine (spec 006, RF-1/RF-3): the flow target → (menu) →
//! launch → run → closure, expressed as the pure function `next(state, key)`.
//! No rendering, no IO, no crossterm: both renderers (live and degraded)
//! consume THIS same machine.
//!
//! Flow rules that are code here:
//! - `[O]` reaches the selector from EVERY screen; `q` quits from all of them
//!   (whoever executes guarantees the checkpoint, always before leaving).
//! - No screen launches what the CLI would reject: the † gates are asked here.
//! - The mode is NOT remembered: every session starts in SIMPLE.
//! - A transition that launches a run does nothing by itself: it hands the
//!   decision over and the executor (renderer) takes the checkpoint/thread.
#![warn(missing_docs)]

// Los dos renderers (bloques B/C) consumen esta máquina en el binario;
// hasta entonces solo la ejercitan los tests.
#![allow(dead_code)]

use std::path::PathBuf;

use super::model::{confirmation_required, Confirmation, ConfirmCtx, MediaInfo};

use crate::engine::RunMode;

/// Menu depth. SIMPLE is the short everyday list; EXPERT is the list of
/// groups where the whole catalog lives.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Scan and repair · scan only · regenerate · status · resume
    Simple,
    /// Passes · rescue · forensics · maps · medium · tuning · islands
    Expert,
}

/// The catalog's verbs: every action the interface may launch.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Scan and repair
    Repair,
    /// Scan only
    Scan,
    /// Re-read slow sectors and rewrite their same bytes (refresh)
    Refresh,
    /// Regenerate a whole range (carries the original's warnings, no word)
    Regenerate,
    /// Fast bulk sweep that reports the problem zones
    Prescan,
    /// Timed bulk read that reports the slowest zones
    Speedtest,
    /// Rescue into an image: only asks when the destination image exists
    Rescue,
    /// † sector-by-sector copy: asks the word COPIAR/COPY
    Clone,
    /// Read-only forensic recovery from an image
    Recover,
    /// † write battery on the medium: asks the word ESCRIBIR/WRITE
    Testwrite,
    /// † sanitize the medium: asks the word BORRAR/ERASE
    Sanitize,
    /// † repair the GPT structures from their healthy counterpart (spec 008):
    /// asks the word REPARAR/REPAIR
    FixGpt,
    /// † repair a volume's boot sector pair from its healthy counterpart
    /// (spec 008): asks the word REPARAR/REPAIR
    FixBootsector,
    /// Lightweight launch (never goes through LIVE EXECUTION)
    Surfmap,
    /// Resume an interrupted run found in `DISKn.state`
    Resume,
    /// MEDIUM screen: a smartctl selftest mandate (light, never writes data).
    Selftest(SelftestKind),
}

impl Action {
    /// The engine's run mode, expressed as a catalog action.
    pub fn from_run_mode(m: RunMode) -> Self {
        match m {
            RunMode::Repair => Action::Repair,
            RunMode::Scan => Action::Scan,
            RunMode::Refresh => Action::Refresh,
            RunMode::Regenerate => Action::Regenerate,
            RunMode::TestWrite => Action::Testwrite,
        }
    }

    /// The † word demanded BEFORE executing (flow §2) and its English
    /// equivalent; the interface accepts either one in any case. The decision
    /// lives in `confirmacion_requerida`: here the word is only read.
    pub fn gate_word(&self) -> Option<(&'static str, &'static str)> {
        match confirmation_required(*self, &ConfirmCtx::default()) {
            Confirmation::Word { es, en } => Some((es, en)),
            _ => None,
        }
    }
}

/// Groups of the EXPERT menu: the catalog arranged by what they touch.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    /// 1. passes (scan · repair · refresh · regenerate · prescan · speedtest)
    Runs,
    /// 2. rescue / copy (both reach the † launch panel)
    Rescue,
    /// 3. forensics, read-only (fs logical layer · recover from an image)
    Forensics,
    /// 4. maps and visualization
    Maps,
    /// 5. medium (SMART status and selftest mandates)
    Media,
    /// 6. boot structures (repaired from their healthy counterpart; † REPARAR)
    Structures,
}

/// Items of the MAPS group: operations between mapfiles that never touch a
/// disk or an image.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MapsItem {
    /// Summary of a mapfile (status)
    Stats,
    /// Contrast two mapfiles
    Diff,
    /// Export the map as a compatible text list
    Export,
    /// Continue from a foreign text mapfile
    Import,
    /// Annotate a map as commented text
    Annotate,
    /// Render the map as a surface map
    Surfmap,
}

/// Items of the MEDIUM group: what SMART is asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SmartItem {
    /// Read the SMART attributes (status)
    Smart,
    /// Mandate a selftest (see [`SelftestKind`])
    Selftest,
}

/// Which SMART self-test the MEDIUM screen asks for (smartctl mandates, not
/// engine modes: they never write data).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SelftestKind {
    /// Short self-test
    Short,
    /// Long self-test
    Long,
    /// Conveyance self-test (after handling the drive)
    Conveyance,
    /// Abort the selftest in progress
    Abort,
}

/// Recovery mode chosen in the FORENSICS · recover panel. Decides how far the
/// carving goes (the CLI's own `--carve`); no mode renames, moves or deletes
/// anything on the medium (RESCUE.md).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RecoverMode {
    /// Metadata-guided reconstruction (default)
    Metadata,
    /// Carving by signatures
    Carving,
    /// Metadata plus filling carving
    Both,
}

/// Screen the machine is on. Every screen is a pure data value: the renderers
/// decide how it looks, the machine decides what a key means on it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    /// Which medium this session runs on (every session starts here)
    Target,
    /// SIMPLE menu
    HomeSimple,
    /// EXPERT menu (the groups)
    HomeExpert,
    /// Item list of a group
    Group(Group),
    /// Launch panel of an action: range, † warnings, go
    Launch(Action),
    /// Live execution (the engine's own panel)
    Run,
    /// Pause offered while a long run is in progress
    Pause,
    /// AJUSTE panel: the pass setting
    Tuning,
    /// Intermediate screen of one AJUSTE field (T29): option menu for closed
    /// values, inline entry for free values.
    TuningField(u8),
    /// Status and statistics of the medium (DISKn.LOG / DISKn.state)
    Status,
    /// Visualization of the medium's map
    DriveMap,
    /// List of resumable runs (checkpoints found in DISKn.state)
    Resume,
    /// ISLOTES: pending spans listed by size (M17)
    Islands,
    /// Announcement of the window derived from the marked islands
    IslandsWindow,
    /// Fs logical layer viewer (read-only)
    ViewerFs,
    /// Viewer of a mapfile operation
    ViewerMaps(MapsItem),
    /// Viewer of a SMART reading or selftest mandate
    ViewerSmart(SmartItem),
    /// Summary after a run: without pendings it goes to the menu; with
    /// pendings it opens ISLANDS (M17).
    Closure {
        /// The closed run left pending spans behind
        pending: bool,
    },
}

/// A key normalized by the renderer (mouse and keyboard arrive here the same
/// way).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    /// Number of an option or of a list row. `usize` (T43): with the 941 real
    /// islands of the field map, `u8` trimmed "300" down to a letter and left
    /// half the list out of reach even in the flat renderer.
    Num(usize),
    /// A literal key of the screen's grammar (`o`, `q`, `r`, `h` …)
    Char(char),
    /// Enter: never a stumble, several screens accept it
    Enter,
    /// Esc: go back (and quit from the roots)
    Esc,
    /// T35 (RF-12): the terminal changed size. It is not a key of the operator:
    /// the machine does not move; the renderer repaints at the new size.
    Resize,
}

/// What the machine knows the operator wants when a run ends or is interrupted.
/// The engine ALWAYS writes its checkpoint when aborting: these variants only
/// decide where the menu goes back to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PostRun {
    /// The run ended on its own (or failed on its own)
    Nothing,
    /// The operator stopped it: ESC, q, Ctrl+C or "exit" from the pause
    Aborted,
    /// Pause → "change range": checkpoint intact, the launch panel reopens
    ChangeRange,
    /// Pause → "change run mode": checkpoint intact, back to the list
    ChangeMode,
}

/// What was done with a long run, as told by whoever executed it. The run's
/// text travels intact (`notes`): the interface never rewrites the engine's
/// summary.
#[derive(Debug)]
pub struct RunReport {
    /// Exit code the run produced
    pub code: std::process::ExitCode,
    /// ALL the text the run produced, in its order
    pub notes: Vec<String>,
    /// Summary rows the run closed with (from its final counters)
    pub summary: Vec<String>,
    /// What the operator wanted when it ended
    pub post: PostRun,
}

/// The pure decision the machine hands to the renderer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transition {
    /// Navigate inside the app (the state already moved)
    Go(Screen),
    /// Go back to the previous screen (stack)
    Back,
    /// Launch a long run (the renderer starts the usual engine)
    Execute(Action),
    /// Short reading whose screen IS the result (maps/fs/smart/surfmap)
    ExecuteLight(Action),
    /// †: ask for the written word (expected Spanish, English equivalent)
    AskWord {
        /// Action the word unlocks
        action: Action,
        /// Word the operator must type (Spanish)
        es: &'static str,
        /// Accepted English equivalent
        en: &'static str,
    },
    /// Rescue: overwrite question, ONLY when the destination image exists
    AskOverwrite(Action),
    /// Target: ask for a raw path or an explicit image (`r`)
    AskPath,
    /// End the run with the checkpoint guaranteed and go back to the menu
    FinishCheckpoint,
    /// Quit the app; the checkpoint is written BEFORE quitting, always
    Quit,
    /// Key with no role on this screen
    NoOp,
}

/// A `DISKn.state` checkpoint detected (injected by the renderer from
/// `state::list_pending`; here it is only data).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PendingRun {
    /// Record identifier (DISK n) of the interrupted run
    pub unit: u32,
    /// Run mode the checkpoint was left in
    pub action: Action,
}

/// An island of the map: a contiguous run of pending spans (M17; injected by
/// the renderer from the mapfile).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Island {
    /// First sector of the island
    pub start: u64,
    /// Last sector exclusive
    pub end: u64,
}

/// Window derived from the marked islands (RF-9 · M17): absolute coordinates of
/// their envelope on the master map (`--start/--end`) and the text ARTIFACT
/// (`<maestro>.ventana.map` in Spanish, `<maestro>.window.map` in English — a
/// suffix that follows the interface language) that lets the run enter as a
/// scalpel (`--import-map` semantics). The renderer derives it, being the one
/// that reads the mapfile; the machine only carries it from the announcement to
/// the launch. The master is involved as reading only.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IslandWindow {
    /// First sector of the envelope (inclusive).
    pub start: u32,
    /// Last sector exclusive.
    pub end: u32,
    /// Sectors of the envelope: it includes the healthy ground left in between.
    pub sectors: u64,
    /// Islands that take part in the window.
    pub marked: usize,
    /// Pending spans the run will visit INSIDE the window: what the scalpel
    /// actually walks (the window is the envelope, not the list).
    pub spans: usize,
    /// Master mapfile the window was derived from (read only)
    pub master: PathBuf,
    /// Derived text map the run imports
    pub artifact: PathBuf,
}

/// Global setting of the run (what the panel shows IS what gets applied). It is
/// seeded from the CLI (`from_opts`) and edited by the panel; no setter accepts
/// what the CLI would reject nor jumps over its caps. The REAL gates (what may
/// be turned on for this medium) are computed by `effective_options`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tuning {
    /// Sectors per bulk block: 128 | 256 | 512 | 1024
    pub bulk: usize,
    /// Anticipatory reader thread during the bulk sweep
    pub prefetch: bool,
    /// Parallel threads of the continuous scan (None = the engine decides)
    pub jobs: Option<usize>,
    /// Write durability; None = auto (the mode decides)
    pub sync: Option<crate::engine::SyncLevel>,
    /// Compare before writing; None = auto (the engine sets the gate)
    pub compare: Option<bool>,
    /// Rescue/clone: sectors per block of the direct phase (cap of `--block`)
    pub block_cap: usize,
    /// Rescue/clone: attempts per sector (cap of `--retry`)
    pub retries: u32,
    /// Run window (start, end exclusive); None = the whole map
    pub window: Option<(u64, u64)>,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            bulk: 1024,
            prefetch: true,
            jobs: None,
            sync: None,
            compare: None,
            block_cap: 128,
            retries: 3,
            window: None,
        }
    }
}

impl Tuning {
    /// Seed of the panel: exactly the values the CLI fixed for this session
    /// ("what you see is what gets applied", RF-5).
    pub fn from_opts(o: &crate::CommonOpts) -> Tuning {
        Tuning {
            bulk: o.bulk.unwrap_or(1024),
            prefetch: !o.no_prefetch,
            jobs: o.jobs,
            sync: o.sync,
            compare: o.compare,
            block_cap: o.block,
            retries: o.retries as u32,
            window: o.end.map(|e| (o.start as u64, e as u64)),
        }
    }
}

/// Bulk values the engine accepts (the same list `--bulk` validates).
pub fn is_bulk_valid(n: usize) -> bool {
    matches!(n, 128 | 256 | 512 | 1024)
}

/// Everything the menu knows: the state the pure machine `next` transforms.
/// Fields the renderers inject (targets, pending, islands, window) are data to
/// this module; the machine never reads a disk nor a mapfile.
#[derive(Clone, Debug)]
pub struct AppState {
    /// Screen in progress
    pub screen: Screen,
    /// SIMPLE/EXPERT (never remembered between sessions)
    pub mode: Mode,
    /// Media this session may run on (detected by the renderer)
    pub targets: Vec<MediaInfo>,
    /// Index in `targets` of the chosen medium
    pub target: usize,
    back: Vec<Screen>,
    /// AJUSTE panel setting (what the run will apply)
    pub tuning: Tuning,
    /// Resumable runs detected in `DISKn.state`
    pub pending: Vec<PendingRun>,
    /// Pending islands of the map (M17)
    pub islands: Vec<Island>,
    /// Indices in `islands` of the marked ones (■)
    pub marked: Vec<usize>,
    /// Islands list pagination (T43): current page (0-based).
    pub islands_page: usize,
    /// Data rows that fit on screen. `islands_rows = 0` means "no pagination":
    /// the flat renderer prints the whole list.
    pub islands_rows: usize,
    /// What the last closed run left behind (T43/T34): `Some(false)` = it
    /// closed without pendings (no damage to point at), `Some(true)` = damage
    /// remained, `None` = there was no run yet and nothing can be claimed.
    pub damage_logged: Option<bool>,
    /// Window derived from the marked islands, in transit from the announcement
    /// to the launch (the renderer derives it; `None` = no window pending).
    pub window: Option<IslandWindow>,
    /// Injected: the rescue destination image ALREADY exists ⇒ question gate
    pub rescue_dest_exists: bool,
    /// † pending after AskWord: (action, expected word ES, equivalent EN)
    confirmation: Option<(Action, &'static str, &'static str)>,
    /// Unit chosen in the RESUME screen, to be launched on resume
    pub resume_unit: Option<u32>,
    /// Long run in progress (the pause uses it to offer range/mode changes)
    pub running: Option<Action>,
    /// Mode chosen on the speedtest launch (false = linear, true = seek)
    pub speed_seek: bool,
    /// Mode chosen on the recover launch (default: metadata-guided)
    pub recover_mode: RecoverMode,
    /// Key with no role on the current screen (T41): the renderer consumes it
    /// with `take_bad_notice` and turns it into a visible notice (field C: the
    /// silence in front of a stumble was the defect)
    pub bad_notice: bool,
    /// "change range" promised by the pause (T33, option 3): the next launch
    /// asks for the range directly, with the resume cursor as the default of an
    /// empty answer
    pub replan_range: bool,
    /// FIX panel (spec 008): ensayo — proyectar y no escribir (`--dry-run`).
    /// El ensayo no pide la palabra porque no escribe nada (RF-5).
    pub fix_dry: bool,
    /// FIX · gpt: meter el MBR protector en el alcance (D4: apagado por defecto)
    pub fix_mbr: bool,
    /// FIX · arranque: número de partición DECLARADO en el panel (1-based)
    pub fix_partition: usize,
}

impl AppState {
    /// Every session: first the TARGET, and the menu always opens in SIMPLE.
    pub fn new(objetivos: Vec<MediaInfo>, pendientes: Vec<PendingRun>) -> Self {
        AppState {
            screen: Screen::Target,
            mode: Mode::Simple,
            targets: objetivos,
            target: 0,
            back: vec![Screen::HomeSimple],
            tuning: Tuning::default(),
            pending: pendientes,
            islands: Vec::new(),
            marked: Vec::new(),
            islands_page: 0,
            islands_rows: 0,
            damage_logged: None,
            window: None,
            rescue_dest_exists: false,
            confirmation: None,
            resume_unit: None,
            running: None,
            speed_seek: false,
            recover_mode: RecoverMode::Metadata,
            bad_notice: false,
            replan_range: false,
            fix_dry: false,
            fix_mbr: false,
            fix_partition: 1,
        }
    }

    /// The medium chosen in `targets` (`None` = nothing selected yet).
    pub fn current_target(&self) -> Option<&MediaInfo> {
        self.targets.get(self.target)
    }

    /// Key with no role on the current screen (T41): NoOp plus the notice mark.
    /// Enter is never a stumble (the grammar accepts it on several screens);
    /// Resize does not even get here (handled transversally above).
    fn invalida(&mut self, key: Key) -> Transition {
        if key != Key::Enter {
            self.bad_notice = true;
        }
        Transition::NoOp
    }

    /// The renderer consumes the mark after every menu key and turns it into
    /// `View::nota` — visible also under the live repaint (T41).
    pub fn take_bad_notice(&mut self) -> bool {
        std::mem::take(&mut self.bad_notice)
    }

    /// Stand on the current mode's home with an empty stack (the degraded
    /// renderer uses it when entering with a fixed target and when degrading a
    /// closure).
    pub fn go_home(&mut self) {
        self.back.clear();
        self.screen = home_of(self.mode);
    }

    /// Move to `s`, pushing the current screen on the back stack.
    pub fn go(&mut self, s: Screen) -> Transition {
        self.back.push(self.screen);
        self.screen = s;
        Transition::Go(s)
    }

    fn back(&mut self) -> Transition {
        match self.back.pop() {
            Some(s) => {
                self.screen = s;
                Transition::Back
            }
            // pila vacía (defensivo): volver al menú del modo actual
            None => {
                let home = home_of(self.mode);
                self.screen = home;
                Transition::Go(home)
            }
        }
    }

    /// Answer to a pending †: the expected word (ES or EN) executes; anything
    /// else leaves the door closed.
    pub fn confirm(&mut self, texto: &str) -> Transition {
        let t = texto.trim().to_uppercase();
        if let Some((a, es, en)) = self.confirmation {
            if t == es || t == en {
                self.confirmation = None;
                self.running = Some(a);
                return Transition::Execute(a);
            }
        }
        Transition::NoOp
    }

    /// Answer to AskOverwrite (rescue with an existing destination).
    pub fn confirm_overwrite(&mut self, yes: bool) -> Transition {
        if yes {
            self.running = Some(Action::Rescue);
            Transition::Execute(Action::Rescue)
        } else {
            Transition::NoOp
        }
    }

    /// Decision to launch a long run: records what is in progress (the pause
    /// needs it to offer changing range/mode).
    fn lanzar(&mut self, a: Action) -> Transition {
        self.running = Some(a);
        self.confirmation = None;
        // T33: la promesa de reprogramar rango es de UNA vuelta; un lanzamiento
        // limpio no la hereda.
        self.replan_range = false;
        Transition::Execute(a)
    }

    /// The engine finished: the screen moves to CLOSURE, which decides where
    /// to go.
    pub fn finish_run(&mut self, pendientes: bool) -> Transition {
        // T34: el cierre deja constancia de lo que la pasada registró, porque
        // ISLOTES tiene que poder decir «no hay daño registrado» en lugar de
        // pedir un --map que nadie pidió.
        self.damage_logged = Some(pendientes);
        let s = Screen::Closure { pending: pendientes };
        self.screen = s;
        Transition::Go(s)
    }

    /// Leaving the pause during a long run. The checkpoint was ALREADY written
    /// by the engine when it aborted; what the pause chooses is where the menu
    /// goes back to WITHOUT losing the action in progress (change range) nor
    /// forcing the queue to be rebuilt (change mode). `None` = let the run's
    /// closure decide.
    pub fn pause_quit(&mut self, post: PostRun) -> Option<Transition> {
        match post {
            PostRun::ChangeRange => match self.running {
                Some(a) => {
                    // T33: la opción 3 promete CAMBIAR el rango: se marca la
                    // promesa y el lanzamiento la pregunta con el cursor por default.
                    self.replan_range = true;
                    let s = Screen::Launch(a);
                    if self.screen == s {
                        // El menú ya estaba en este lanzamiento: NO se duplica en
                        // la pila (si no, Esc devolvería al mismo lanzamiento
                        // para siempre).
                        self.screen = s;
                        Some(Transition::Go(s))
                    } else {
                        Some(self.go(s))
                    }
                }
                None => None,
            },
            PostRun::ChangeMode => {
                let s = Screen::Group(Group::Runs);
                if self.screen == s {
                    Some(Transition::Go(s))
                } else {
                    Some(self.go(s))
                }
            }
            PostRun::Nothing | PostRun::Aborted => None,
        }
    }

    /// AJUSTE: a bulk value is only accepted if it is on the engine's list.
    pub fn set_bulk(&mut self, n: usize) -> bool {
        if is_bulk_valid(n) {
            self.tuning.bulk = n;
            true
        } else {
            false
        }
    }

    /// Prefetch: free (the notice that it gains nothing on healthy sequential
    /// media belongs to the engine; here only the intention is declared).
    pub fn set_prefetch(&mut self, on: bool) {
        self.tuning.prefetch = on;
    }

    /// Jobs: the gate is the DETECTION of solid media (the same rejection as
    /// the CLI's `--jobs`); with solid media the ceiling is MAX_JOBS
    /// (jobs_decision).
    pub fn set_jobs(&mut self, n: usize, solido: bool) -> bool {
        if !solido {
            return false;
        }
        self.tuning.jobs = Some(n.min(crate::engine::MAX_JOBS));
        true
    }

    /// Durability: the levels `--sync` accepts; None = the mode's auto.
    pub fn set_sync(&mut self, nivel: Option<crate::engine::SyncLevel>) {
        self.tuning.sync = nivel;
    }

    /// Verification (compare after rewriting): auto|on|off, like `--compare`.
    pub fn set_compare(&mut self, on: Option<bool>) {
        self.tuning.compare = on;
    }

    /// Block of the direct phase: the caps of `--block` (1..=65536).
    pub fn set_block_cap(&mut self, n: usize) {
        self.tuning.block_cap = n.clamp(1, 65536);
    }

    /// Attempts per sector: the caps of `--retry` (1..=255).
    pub fn set_retries(&mut self, n: u32) {
        self.tuning.retries = n.clamp(1, 255);
    }

    /// Run window, validated against the map: end inside it and after the
    /// start; (None, None) = the whole map.
    ///
    /// ```
    /// use regrow::menucore::app::AppState;
    ///
    /// let mut st = AppState::new(vec![], vec![]);
    /// // a window that fits the map is taken as given
    /// assert!(st.set_window(Some(100), Some(260), 1000));
    /// assert_eq!(st.tuning.window, Some((100, 260)));
    /// // an end outside the map is refused: the state does not move
    /// assert!(!st.set_window(Some(900), Some(1200), 1000));
    /// assert_eq!(st.tuning.window, Some((100, 260)));
    /// // an empty window (start >= end) is refused too
    /// assert!(!st.set_window(Some(300), Some(300), 1000));
    /// // (None, None) is the whole map
    /// assert!(st.set_window(None, None, 1000));
    /// assert_eq!(st.tuning.window, None);
    /// ```
    pub fn set_window(&mut self, start: Option<u64>, end: Option<u64>, dominio: u64) -> bool {
        match (start, end) {
            (None, None) => {
                self.tuning.window = None;
                true
            }
            (Some(s), Some(e)) if s < e && e <= dominio => {
                self.tuning.window = Some((s, e));
                true
            }
            _ => false,
        }
    }

    /// Islands: mark/unmark (the number in the list, 1-based).
    pub fn mark_island(&mut self, n: usize) -> bool {
        if n >= 1 && n <= self.islands.len() {
            let i = n - 1;
            match self.marked.iter().position(|m| *m == i) {
                Some(p) => {
                    self.marked.remove(p);
                }
                None => self.marked.push(i),
            }
            true
        } else {
            false
        }
    }

    /// How many data rows fit on screen (the renderer says it, being the only
    /// one that knows the terminal size; 0 = no pagination).
    pub fn fit_islands(&mut self, filas: usize) {
        self.islands_rows = filas;
        let tope = self.islands_pages().saturating_sub(1);
        self.islands_page = self.islands_page.min(tope);
    }

    /// Pages of the list (ceil). Without pagination there is a single page.
    pub fn islands_pages(&self) -> usize {
        if self.islands_rows == 0 {
            return 1;
        }
        self.islands.len().div_ceil(self.islands_rows)
    }

    /// Moves the page to row `i` (0-based) so that the ■ is visible (T43).
    fn islands_goto(&mut self, i: usize) {
        if self.islands_rows == 0 {
            return;
        }
        self.islands_page = i / self.islands_rows;
        let tope = self.islands_pages().saturating_sub(1);
        self.islands_page = self.islands_page.min(tope);
    }

    fn islands_page_step(&mut self, delta: isize) {
        if self.islands_rows == 0 {
            return;
        }
        let tope = self.islands_pages().saturating_sub(1) as isize;
        let nueva = (self.islands_page as isize + delta).clamp(0, tope);
        self.islands_page = nueva as usize;
    }

    /// One key tick: the whole flow of the menu as a pure function of
    /// `(state, key)`. Navigation transitions have already moved the state; the
    /// transitions that run something are only a decision the renderer executes.
    ///
    /// ```
    /// use regrow::menucore::app::{AppState, Key, Mode, Transition};
    ///
    /// // every session starts on the target screen, and `q` quits from any
    /// let mut st = AppState::new(vec![], vec![]);
    /// assert!(matches!(st.next(Key::Char('q')), Transition::Quit));
    ///
    /// // `e` swaps SIMPLE/EXPERT from every screen but the run and the pause
    /// let mut st = AppState::new(vec![], vec![]);
    /// assert!(matches!(st.next(Key::Char('e')), Transition::Go(_)));
    /// assert_eq!(st.mode, Mode::Expert);
    ///
    /// // a key with no role here is a NoOp, and it leaves a visible notice
    /// let mut st = AppState::new(vec![], vec![]);
    /// st.next(Key::Char('e'));
    /// assert!(matches!(st.next(Key::Char('z')), Transition::NoOp));
    /// assert!(st.take_bad_notice());
    /// ```
    pub fn next(&mut self, key: Key) -> Transition {        use Screen::{
            Tuning, TuningField, Closure, DriveMap, Status, HomeExpert, HomeSimple, Islands,
            IslandsWindow, Launch, Target, Pause, Resume, Run, ViewerFs, ViewerMaps,
            ViewerSmart,
        };
        // T41: la marca de tropiezo (bad_notice) vive un solo tecleo; toda
        // lectura nueva la limpia y el renderer la consume tras este next.
        self.bad_notice = false;
        // Transversales (flujo §4): q sale desde todas; O alcanza el selector
        // desde todas; E cambia de modo salvo mientras hay pasada en curso.
        if key == Key::Resize {
            // T35 (RF-12): un resize jamás mueve la máquina — Nada ordena repintar.
            return Transition::NoOp;
        }
        if matches!(key, Key::Char('q') | Key::Char('Q')) {
            return Transition::Quit;
        }
        if key == Key::Char('o') && self.screen != Target {
            return self.go(Target);
        }
        if key == Key::Char('e') {
            match self.screen {
                Run | Pause => return Transition::NoOp,
                _ => {
                    self.mode = match self.mode {
                        Mode::Simple => Mode::Expert,
                        Mode::Expert => Mode::Simple,
                    };
                    self.confirmation = None;
                    return self.go(home_of(self.mode));
                }
            }
        }
        match self.screen {
            Target => match key {
                Key::Num(n) if n >= 1 && n <= self.targets.len() => {
                    self.target = n - 1;
                    self.back()
                }
                Key::Char('r') => Transition::AskPath,
                Key::Esc => self.back(),
                _ => Transition::NoOp,
            },
            HomeSimple => match key {
                // T36: en la raíz no hay a dónde «volver»; ESC sale limpio,
                // como `q`/`0`. Antes caía en invalida y el plano se quejaba.
                Key::Esc => Transition::Quit,
                Key::Num(1) => self.go(Launch(Action::Repair)),
                Key::Num(2) => self.go(Launch(Action::Scan)),
                Key::Num(3) => self.go(Launch(Action::Regenerate)),
                Key::Num(4) => self.go(Status),
                Key::Num(5) => self.go(Resume),
                Key::Num(9) => {
                    self.mode = Mode::Expert;
                    self.go(HomeExpert)
                }
                Key::Num(0) => Transition::Quit,
                _ => self.invalida(key),
            },
            HomeExpert => match key {
                Key::Esc => Transition::Quit, // T36: raíz ⇒ salida limpia
                Key::Num(1) => self.go(Screen::Group(Group::Runs)),
                Key::Num(2) => self.go(Screen::Group(Group::Rescue)),
                Key::Num(3) => self.go(Screen::Group(Group::Forensics)),
                Key::Num(4) => self.go(Screen::Group(Group::Maps)),
                Key::Num(5) => self.go(Screen::Group(Group::Media)),
                Key::Num(8) => self.go(Screen::Group(Group::Structures)),
                Key::Num(6) => self.go(Tuning),
                Key::Num(7) => self.go(Islands),
                Key::Num(9) => {
                    self.mode = Mode::Simple;
                    self.go(HomeSimple)
                }
                Key::Num(0) => Transition::Quit,
                _ => self.invalida(key),
            },
            Screen::Group(g) => match key {
                Key::Esc => self.back(),
                Key::Num(n) => match (g, n) {
                    (Group::Runs, 1) => self.go(Launch(Action::Scan)),
                    (Group::Runs, 2) => self.go(Launch(Action::Repair)),
                    (Group::Runs, 3) => self.go(Launch(Action::Refresh)),
                    (Group::Runs, 4) => self.go(Launch(Action::Regenerate)),
                    (Group::Runs, 5) => self.go(Launch(Action::Prescan)),
                    (Group::Runs, 6) => self.go(Launch(Action::Speedtest)),
                    (Group::Rescue, 1) => self.go(Launch(Action::Rescue)),
                    (Group::Rescue, 2) => self.go(Launch(Action::Clone)),
                    (Group::Forensics, 1) => self.go(ViewerFs),
                    (Group::Forensics, 2) => self.go(Launch(Action::Recover)),
                    (Group::Maps, 1) => self.go(ViewerMaps(MapsItem::Stats)),
                    (Group::Maps, 2) => self.go(ViewerMaps(MapsItem::Diff)),
                    (Group::Maps, 3) => self.go(ViewerMaps(MapsItem::Export)),
                    (Group::Maps, 4) => self.go(ViewerMaps(MapsItem::Import)),
                    (Group::Maps, 5) => self.go(ViewerMaps(MapsItem::Annotate)),
                    (Group::Maps, 6) => self.go(ViewerMaps(MapsItem::Surfmap)),
                    (Group::Media, 1) => self.go(ViewerSmart(SmartItem::Smart)),
                    (Group::Media, 2) => self.go(ViewerSmart(SmartItem::Selftest)),
                    (Group::Media, 3) => self.go(Launch(Action::Testwrite)),
                    (Group::Media, 4) => self.go(Launch(Action::Sanitize)),
                    (Group::Structures, 1) => self.go(Launch(Action::FixGpt)),
                    (Group::Structures, 2) => self.go(Launch(Action::FixBootsector)),
                    _ => self.invalida(key),
                },
                _ => self.invalida(key),
            },
            Launch(a) => match key {
                Key::Enter => match confirmation_required(
                    a,
                    &ConfirmCtx {
                        dest_exists: self.rescue_dest_exists,
                        fix_dry: self.fix_dry,
                    },
                ) {
                    Confirmation::Word { es, en } => {
                        self.confirmation = Some((a, es, en));
                        Transition::AskWord { action: a, es, en }
                    }
                    Confirmation::Overwrite => Transition::AskOverwrite(a),
                    // advertencias (regen-rango, rescue nuevo) y el resto: se LEEN
                    // en el panel; no hay palabra que teclear
                    _ => self.lanzar(a),
                },
                Key::Esc => {
                    self.confirmation = None;
                    self.back()
                }
                // speedtest: las teclas de modo solo eligen (no ejecutan nada)
                Key::Char('s') if a == Action::Speedtest => {
                    self.speed_seek = true;
                    Transition::NoOp
                }
                Key::Char('l') if a == Action::Speedtest => {
                    self.speed_seek = false;
                    Transition::NoOp
                }
                // recover: m/c/a eligen hasta dónde llega el carving (el mismo
                // --carve de la CLI); ninguna de ellas ejecuta por sí sola
                Key::Char('m') if a == Action::Recover => {
                    self.recover_mode = RecoverMode::Metadata;
                    Transition::NoOp
                }
                Key::Char('c') if a == Action::Recover => {
                    self.recover_mode = RecoverMode::Carving;
                    Transition::NoOp
                }
                Key::Char('a') if a == Action::Recover => {
                    self.recover_mode = RecoverMode::Both;
                    Transition::NoOp
                }
                // fix (spec 008): `d` alterna ensayo↔corrida. El ensayo proyecta
                // y no escribe nada, así que no pide palabra; la corrida sí.
                Key::Char('d') if matches!(a, Action::FixGpt | Action::FixBootsector) => {
                    self.fix_dry = !self.fix_dry;
                    Transition::NoOp
                }
                // fix gpt: `m` mete o saca el MBR protector del alcance (D4)
                Key::Char('m') if a == Action::FixGpt => {
                    self.fix_mbr = !self.fix_mbr;
                    Transition::NoOp
                }
                // fix arranque: un número DECLARA qué partición (elige, no
                // ejecuta: mismo contrato que s/l o m/c/a)
                Key::Num(n) if a == Action::FixBootsector && n >= 1 => {
                    self.fix_partition = n;
                    Transition::NoOp
                }
                // T41: en LAUNCH solo tienen papel Enter/Esc/o y las teclas de
                // elección del propio panel (s/l, m/c/a, d/m/número). Un «y»
                // suelto (el tropiezo del campo) merece el aviso, no silencio.
                _ => self.invalida(key),
            },
            Run => match key {
                Key::Char('p') => self.go(Pause),
                // Esc: checkpoint ≤60 s garantizado y al menú (flujo §2)
                Key::Esc => {
                    self.running = None;
                    self.confirmation = None;
                    self.back.clear();
                    self.screen = home_of(self.mode);
                    Transition::FinishCheckpoint
                }
                _ => Transition::NoOp,
            },
            Pause => match key {
                Key::Num(1) | Key::Esc => self.back(),
                Key::Num(2) => self.go(DriveMap),
                Key::Num(3) => match self.running {
                    Some(a) => self.go(Launch(a)), // cambiar rango, mantiene checkpoint
                    None => Transition::NoOp,
                },
                Key::Num(4) => self.go(Screen::Group(Group::Runs)), // cambiar modo de pasada
                Key::Num(5) => Transition::Quit, // checkpoint primero, siempre
                _ => Transition::NoOp,
            },
            Tuning => match key {
                Key::Esc => self.back(),
                // la edición de valores es del ajuste puro (set_bulk & Cía.),
                // no de la navegación
                _ => Transition::NoOp,
            },
            TuningField(_) => match key {
                // el subpanel devuelve SIEMPRE al panel AJUSTE; la aplicación
                // de valores es del ajuste puro, no de la navegación (T29)
                Key::Esc => self.back(),
                _ => Transition::NoOp,
            },
            Status | DriveMap | IslandsWindow | ViewerFs | ViewerMaps(_) | ViewerSmart(_) => {
                match key {
                    Key::Esc => self.back(),
                    _ if self.screen == IslandsWindow && key == Key::Enter => {
                        // El anuncio de la ventana derivada se CONFIRMA en el
                        // panel de LANZAMIENTO (flujo §1: ningún atajo salta ese
                        // panel, que es donde se ven las puertas reales).
                        self.go(Screen::Launch(Action::Regenerate))
                    }
                    _ if self.screen == ViewerMaps(MapsItem::Surfmap) && key == Key::Enter => {
                        Transition::ExecuteLight(Action::Surfmap)
                    }
                    // MEDIO · selftest: la letra manda un mandato smartctl
                    // (registro + iniciar/abortar); la pantalla es el resultado.
                    Key::Char(c) if self.screen == ViewerSmart(SmartItem::Selftest) => {
                        match c {
                            'c' => Transition::ExecuteLight(Action::Selftest(SelftestKind::Short)),
                            'l' => Transition::ExecuteLight(Action::Selftest(SelftestKind::Long)),
                            'v' => Transition::ExecuteLight(Action::Selftest(SelftestKind::Conveyance)),
                            'a' => Transition::ExecuteLight(Action::Selftest(SelftestKind::Abort)),
                            _ => Transition::NoOp,
                        }
                    }
                    _ => Transition::NoOp,
                }
            }
            Resume => match key {
                Key::Num(n) if n >= 1 && n <= self.pending.len() => {
                    self.resume_unit = Some(self.pending[n - 1].unit);
                    self.go(Launch(Action::Resume))
                }
                Key::Esc => self.back(),
                _ => self.invalida(key),
            },
            Islands => match key {
                Key::Num(n) => {
                    // marcar/desmarcar es toggle; la pantalla no cambia. Con
                    // lista paginada la página salta a la fila marcada para
                    // que el ■ quede a la vista (T43).
                    if self.mark_island(n) {
                        self.islands_goto(n - 1);
                        Transition::NoOp
                    } else {
                        self.invalida(key)
                    }
                }
                Key::Char('l') => self.go(IslandsWindow),
                // T43: la lista cabida en pantalla se recorre con páginas
                // honestas (se agotan en los extremos, jamás rodean).
                Key::Char('n') => {
                    self.islands_page_step(1);
                    Transition::NoOp
                }
                Key::Char('p') => {
                    self.islands_page_step(-1);
                    Transition::NoOp
                }
                Key::Esc => self.back(),
                _ => Transition::NoOp,
            },
            Closure { pending: pendientes } => match key {
                Key::Enter | Key::Esc => {
                    if pendientes {
                        // El cierre con pendientes abre ISLOTES SOBRE LA CASA: la
                        // cadena de lanzamiento que terminó (islotes → ventana →
                        // lanzamiento) queda atrás. Si el cierre se queda en la
                        // pila, Esc desde ISLOTES devuelve al mismo cierre y
                        // cierre↔islotes se persiguen sin salida al menú.
                        self.back = vec![home_of(self.mode)];
                        self.screen = Islands;
                        Transition::Go(Islands)
                    } else {
                        self.running = None;
                        self.go(home_of(self.mode))
                    }
                }
                _ => Transition::NoOp,
            },
        }
    }
}

/// Mouse pulse normalized by the renderer (only the left button has parity;
/// the rest is ignored).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MouseTap {
    /// Terminal column of the tap
    pub col: u16,
    /// Terminal row of the tap
    pub row: u16,
}

/// Layout of the painted frame: the rows of ITS body (already wrapped, as they
/// came out to the terminal) and the terminal row where the body starts (the
/// top border occupies row 0).
#[derive(Clone, Debug)]
pub struct FrameLayout {
    /// Body rows as they were printed
    pub body: Vec<String>,
    /// Terminal row where the body starts
    pub body_top: u16,
}

/// Click ≡ key (RF-3): a tap on a numbered option row equals that option's key.
/// An option row starts with `N.` (with or without a selection mark ▶, ■ or □).
/// Any other row —titles, phrases with numbers like "10.5 Gb" or "128/256", or
/// wrap continuations— is not clickable: NO flow requires the mouse, the
/// keyboard is always enough.
pub fn from_mouse(ev: &MouseTap, layout: &FrameLayout) -> Option<Key> {
    let body_row = (ev.row >= layout.body_top).then(|| ev.row - layout.body_top)? as usize;
    let raw = layout.body.get(body_row)?.trim();
    // la marca de selección (▶) y la de islote marcado (■/□) van ANTES del nº:
    // no dejan de ser una fila de opción por llevarla
    let t = raw.trim_start_matches(['▶', '■', '□']).trim_start();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = &t[digits.len()..];
    // `N.` seguido de espacio o fin de fila; «10.5» o «128/256» no cuentan
    if after != "." && !after.starts_with(". ") {
        return None;
    }
    Some(Key::Num(digits.parse().ok()?))
}

fn home_of(m: Mode) -> Screen {
    match m {
        Mode::Simple => Screen::HomeSimple,
        Mode::Expert => Screen::HomeExpert,
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::Objective;
    use super::*;
    use std::path::PathBuf;

    fn ficha_img(name: &str) -> MediaInfo {
        let p = PathBuf::from(name);
        MediaInfo {
            objective: Objective::Image(p.clone()),
            path: p,
            label: name.to_string(),
            sectors: Some(64),
            media: crate::source::MediaKind::Unknown,
            resumable: false,
        }
    }

    fn ficha_raw(name: &str) -> MediaInfo {
        let p = PathBuf::from(name);
        MediaInfo {
            objective: Objective::Raw(p.clone()),
            path: p,
            label: name.to_string(),
            sectors: Some(1000),
            media: crate::source::MediaKind::Hdd,
            resumable: true,
        }
    }

    fn app() -> AppState {
        AppState::new(vec![ficha_raw("/dev/rdisk9"), ficha_img("fase3.img")], vec![])
    }

    #[test]
    fn entrada_objetivo_y_menu_simple_sin_recordar() {
        let mut a = app();
        assert_eq!(a.screen, Screen::Target, "toda sesión abre en OBJETIVO");
        assert_eq!(a.mode, Mode::Simple, "el modo no se recuerda: simple");
        // `r` pide ruta explicita (desde el propio selector)
        assert_eq!(a.next(Key::Char('r')), Transition::AskPath);
        // elegir el segundo objetivo con su número y volver
        assert_eq!(a.next(Key::Num(2)), Transition::Back);
        assert_eq!(a.target, 1);
        assert_eq!(a.current_target().unwrap().label, "fase3.img");
        assert_eq!(a.screen, Screen::HomeSimple);
        // Esc también vuelve
        let mut b = app();
        assert_eq!(b.next(Key::Esc), Transition::Back);
        assert_eq!(b.screen, Screen::HomeSimple);
        // q sale incluso desde el propio selector
        assert_eq!(app().next(Key::Char('q')), Transition::Quit);
    }

    #[test]
    fn simple_lanza_repair_scan_y_regen_sin_palabra() {
        let mut a = app();
        a.screen = Screen::HomeSimple;
        assert_eq!(a.next(Key::Num(1)), Transition::Go(Screen::Launch(Action::Repair)));
        assert_eq!(a.next(Key::Enter), Transition::Execute(Action::Repair));
        // regen-rango: advertencias sí, palabra NO (no es †)
        let mut a = app();
        a.screen = Screen::HomeSimple;
        a.next(Key::Num(3));
        assert_eq!(a.next(Key::Enter), Transition::Execute(Action::Regenerate));
        // Esc desde lanzamiento vuelve al menú
        let mut a = app();
        a.screen = Screen::HomeSimple;
        a.next(Key::Num(2));
        assert_eq!(a.next(Key::Esc), Transition::Back);
        assert_eq!(a.screen, Screen::HomeSimple);
    }

    #[test]
    fn cambiar_rango_en_la_pausa_deja_la_promesa_de_preguntar_el_rango() {
        // T33: la opción 3 de la pausa promete CAMBIAR el rango; la promesa viaja
        // al siguiente lanzamiento y un lanzamiento limpio no la hereda.
        let mut a = app();
        a.screen = Screen::HomeSimple;
        a.next(Key::Num(2));
        assert_eq!(a.next(Key::Enter), Transition::Execute(Action::Scan));
        assert!(!a.replan_range);
        a.pause_quit(PostRun::ChangeRange);
        assert!(a.replan_range, "la pausa deja la promesa de preguntar el rango");
        assert_eq!(a.next(Key::Enter), Transition::Execute(Action::Scan));
        assert!(!a.replan_range, "lanzamiento limpio: promesa consumida");
    }

    #[test]
    fn esc_en_la_raiz_sale_limpio() {
        // T36: en casa/experto ESC caía en invalida y el plano se quejaba con
        // «invalid option». Ahora sale como q/0: la raíz no tiene a dónde volver.
        let mut a = app();
        a.screen = Screen::HomeSimple;
        assert_eq!(a.next(Key::Esc), Transition::Quit);
        let mut a = app();
        a.screen = Screen::HomeExpert;
        assert_eq!(a.next(Key::Esc), Transition::Quit);
        assert!(!a.take_bad_notice(), "salir por ESC jamás termina en queja");
    }

    #[test]
    fn simple_experto_ida_y_vuelta_y_salir() {
        let mut a = app();
        a.screen = Screen::HomeSimple;
        assert_eq!(a.next(Key::Num(9)), Transition::Go(Screen::HomeExpert));
        assert_eq!(a.mode, Mode::Expert);
        assert_eq!(a.next(Key::Char('e')), Transition::Go(Screen::HomeSimple));
        assert_eq!(a.mode, Mode::Simple);
        // 0 sale desde ambas casas; q también
        assert_eq!(a.next(Key::Num(0)), Transition::Quit);
        let mut b = app();
        b.screen = Screen::HomeExpert;
        assert_eq!(b.next(Key::Char('q')), Transition::Quit);
    }

    #[test]
    fn puertas_palabra_clon_testwrite_sanitize() {
        let mut a = app();
        a.screen = Screen::Launch(Action::Clone);
        assert_eq!(
            a.next(Key::Enter),
            Transition::AskWord { action: Action::Clone, es: "COPIAR", en: "COPY" }
        );
        // palabra equivocada: no ejecuta y la † sigue pendiente
        assert_eq!(a.confirm("sí"), Transition::NoOp);
        // en cualquier idioma y en minúsculas vale
        assert_eq!(a.confirm("copiar"), Transition::Execute(Action::Clone));
        assert_eq!(a.confirm("COPY"), Transition::NoOp, "ya no hay † pendiente");

        let mut a = app();
        a.screen = Screen::Launch(Action::Testwrite);
        assert_eq!(a.next(Key::Enter), Transition::AskWord { action: Action::Testwrite, es: "ESCRIBIR", en: "WRITE" });
        let mut a = app();
        a.screen = Screen::Launch(Action::Sanitize);
        assert_eq!(a.next(Key::Enter), Transition::AskWord { action: Action::Sanitize, es: "BORRAR", en: "ERASE" });
    }

    #[test]
    fn rescue_pregunta_solo_si_el_destino_ya_existe() {
        let mut a = app();
        a.screen = Screen::Launch(Action::Rescue);
        a.rescue_dest_exists = false;
        assert_eq!(a.next(Key::Enter), Transition::Execute(Action::Rescue));

        let mut a = app();
        a.screen = Screen::Launch(Action::Rescue);
        a.rescue_dest_exists = true;
        assert_eq!(a.next(Key::Enter), Transition::AskOverwrite(Action::Rescue));
        assert_eq!(a.confirm_overwrite(false), Transition::NoOp);
        assert_eq!(a.confirm_overwrite(true), Transition::Execute(Action::Rescue));
    }

    /// Llegar (O) y salir (q) desde TODAS las pantallas, y el retorno de O.
    /// (Objetivo se prueba aparte: él ES la pantalla de selección.)
    #[test]
    fn o_y_q_desde_todas_las_pantallas() {
        let todas = [
            Screen::HomeSimple,
            Screen::HomeExpert,
            Screen::Group(Group::Runs),
            Screen::Group(Group::Rescue),
            Screen::Group(Group::Forensics),
            Screen::Group(Group::Maps),
            Screen::Group(Group::Media),
            Screen::Launch(Action::Scan),
            Screen::Tuning,
            Screen::TuningField(1),
            Screen::Status,
            Screen::DriveMap,
            Screen::Resume,
            Screen::Islands,
            Screen::IslandsWindow,
            Screen::ViewerFs,
            Screen::ViewerMaps(MapsItem::Stats),
            Screen::ViewerSmart(SmartItem::Smart),
            Screen::Closure { pending: true },
        ];
        for s in todas {
            let mut a = app();
            a.screen = s;
            assert_eq!(a.next(Key::Char('q')), Transition::Quit, "q sale desde {s:?}");
            a.screen = s;
            assert_eq!(a.next(Key::Char('o')), Transition::Go(Screen::Target), "O alcanza objetivo desde {s:?}");
            // elegir objetivo ⇒ volver a la pantalla previa
            a.next(Key::Num(1));
            assert_eq!(a.screen, s, "O vuelve a {s:?}");
        }
    }

    #[test]
    fn la_pausa_del_panel_cambia_rango_o_modo_sin_perder_la_accion() {
        let mut a = app();
        a.screen = Screen::Launch(Action::Regenerate);
        assert_eq!(a.next(Key::Enter), Transition::Execute(Action::Regenerate));
        // pausa 3: volver al lanzamiento de la MISMA acción. El checkpoint ya lo
        // escribió el motor al abortar; lo que se reabre es la elección de rango.
        assert_eq!(
            a.pause_quit(PostRun::ChangeRange),
            Some(Transition::Go(Screen::Launch(Action::Regenerate))),
        );
        assert_eq!(
            a.running,
            Some(Action::Regenerate),
            "la pausa no descarta la pasada en curso"
        );
        // pausa 4: cambiar el modo de pasada ⇒ la lista de pasadas
        assert_eq!(
            a.pause_quit(PostRun::ChangeMode),
            Some(Transition::Go(Screen::Group(Group::Runs))),
        );
        // pausa 5 / ESC: eso lo decide el cierre de la pasada, no la pausa
        assert_eq!(a.pause_quit(PostRun::Aborted), None);
        assert_eq!(a.pause_quit(PostRun::Nothing), None);
    }

    #[test]
    fn ejecucion_esc_checkpoint_p_pausa_y_salir() {
        let mut a = app();
        a.screen = Screen::Run;
        assert_eq!(a.next(Key::Char('p')), Transition::Go(Screen::Pause));
        a.next(Key::Esc); // volver de la pausa
        // E NO cambia el modo mientras hay pasada en curso
        assert_eq!(a.next(Key::Char('e')), Transition::NoOp);
        // Esc: checkpoint garantizado y al menú (no a lanzamiento)
        assert_eq!(a.next(Key::Esc), Transition::FinishCheckpoint);
        assert_eq!(a.screen, Screen::HomeSimple);
        // q también sale (el renderer checkpointa antes)
        assert_eq!(a.next(Key::Char('q')), Transition::Quit);

        // pausa: continuar, volver, drive map y volver a pausa, salir
        let mut a = app();
        a.screen = Screen::Run;
        a.next(Key::Char('p'));
        assert_eq!(a.next(Key::Num(1)), Transition::Back);
        assert_eq!(a.screen, Screen::Run);
        a.next(Key::Char('p'));
        assert_eq!(a.next(Key::Esc), Transition::Back, "Esc continúa");
        assert_eq!(a.screen, Screen::Run);
        a.next(Key::Char('p'));
        assert_eq!(a.next(Key::Num(2)), Transition::Go(Screen::DriveMap));
        assert_eq!(a.next(Key::Esc), Transition::Back);
        assert_eq!(a.screen, Screen::Pause, "el drive map de la pausa vuelve a la pausa");
        assert_eq!(a.next(Key::Num(5)), Transition::Quit);
    }

    #[test]
    fn grupos_navegan_a_lanzamientos_y_vistas() {
        let mut a = app();
        a.screen = Screen::HomeExpert;
        assert_eq!(a.next(Key::Num(1)), Transition::Go(Screen::Group(Group::Runs)));
        assert_eq!(a.next(Key::Num(1)), Transition::Go(Screen::Launch(Action::Scan)));
        assert_eq!(a.next(Key::Esc), Transition::Back);
        assert_eq!(a.screen, Screen::Group(Group::Runs));
        assert_eq!(a.next(Key::Num(2)), Transition::Go(Screen::Launch(Action::Repair)));
        a.next(Key::Esc);
        assert_eq!(a.next(Key::Num(6)), Transition::Go(Screen::Launch(Action::Speedtest)));
        a.next(Key::Esc); // a home
        a.screen = Screen::HomeExpert;
        a.next(Key::Num(2)); // rescate
        assert_eq!(a.next(Key::Num(2)), Transition::Go(Screen::Launch(Action::Clone)));
        a.screen = Screen::Group(Group::Forensics);
        assert_eq!(a.next(Key::Num(1)), Transition::Go(Screen::ViewerFs));
        a.screen = Screen::Group(Group::Forensics);
        assert_eq!(a.next(Key::Num(2)), Transition::Go(Screen::Launch(Action::Recover)));
        a.screen = Screen::Group(Group::Maps);
        assert_eq!(a.next(Key::Num(6)), Transition::Go(Screen::ViewerMaps(MapsItem::Surfmap)));
        a.screen = Screen::Group(Group::Media);
        assert_eq!(a.next(Key::Num(1)), Transition::Go(Screen::ViewerSmart(SmartItem::Smart)));
        a.screen = Screen::Group(Group::Media);
        assert_eq!(a.next(Key::Num(4)), Transition::Go(Screen::Launch(Action::Sanitize)));
        // surfmap: pantalla = resultado, Enter = lectura corta (no EJECUCIÓN VIVA)
        a.screen = Screen::ViewerMaps(MapsItem::Surfmap);
        assert_eq!(a.next(Key::Enter), Transition::ExecuteLight(Action::Surfmap));
        // forense fs: su pantalla ES el resultado; Enter no lanza nada
        a.screen = Screen::ViewerFs;
        assert_eq!(a.next(Key::Enter), Transition::NoOp);
    }

    #[test]
    fn las_estructuras_de_arranque_tienen_grupo_y_lanzamiento_propios() {
        // T13 (spec 008): `fix` llega al menú EXPERT con grupo propio y sus dos
        // objetivos; ningún atajo salta el panel de lanzamiento.
        let mut a = app();
        a.screen = Screen::HomeExpert;
        assert_eq!(a.next(Key::Num(8)), Transition::Go(Screen::Group(Group::Structures)));
        assert_eq!(a.next(Key::Num(1)), Transition::Go(Screen::Launch(Action::FixGpt)));
        a.next(Key::Esc);
        a.screen = Screen::Group(Group::Structures);
        assert_eq!(a.next(Key::Num(2)), Transition::Go(Screen::Launch(Action::FixBootsector)));
        // la tecla 3 del grupo no existe: se declara, no se inventa nada
        a.screen = Screen::Group(Group::Structures);
        assert_eq!(a.next(Key::Num(3)), Transition::NoOp);
        assert!(a.take_bad_notice(), "la tecla sin papel se avisa");
    }

    #[test]
    fn el_panel_de_fix_pide_la_palabra_y_su_palabra_ejecuta() {
        let mut a = app();
        a.screen = Screen::Launch(Action::FixGpt);
        assert_eq!(
            a.next(Key::Enter),
            Transition::AskWord {
                action: Action::FixGpt,
                es: "REPARAR",
                en: "REPAIR",
            },
            "la reparación de estructuras llega con su palabra (D2)",
        );
        // cualquier otra línea aborta con cero ejecuciones
        assert_eq!(a.confirm("sí, claro"), Transition::NoOp);
        assert_eq!(a.confirm(""), Transition::NoOp);
        // la palabra (en cualquier idioma y con espacios) ejecuta
        assert_eq!(a.confirm(" reparar "), Transition::Execute(Action::FixGpt));
        a.confirmation = None;
        a.screen = Screen::Launch(Action::FixBootsector);
        a.next(Key::Enter);
        assert_eq!(a.confirm("REPAIR"), Transition::Execute(Action::FixBootsector));
    }

    #[test]
    fn el_ensayo_de_fix_no_pide_palabra_porque_no_escribe() {
        let mut a = app();
        a.screen = Screen::Launch(Action::FixGpt);
        assert_eq!(a.next(Key::Char('d')), Transition::NoOp);
        assert!(a.fix_dry, "el panel quedó en ensayo");
        assert_eq!(
            a.next(Key::Enter),
            Transition::Execute(Action::FixGpt),
            "RF-5: el ensayo no escribe nada, así que no pide palabra",
        );
        // y volver a `d` devuelve el panel a la corrida real
        a.next(Key::Char('d'));
        assert!(!a.fix_dry);
        assert_eq!(a.confirmation, None);
        assert_eq!(
            a.next(Key::Enter),
            Transition::AskWord {
                action: Action::FixGpt,
                es: "REPARAR",
                en: "REPAIR",
            },
        );
    }

    #[test]
    fn el_panel_de_fix_elige_particion_y_mbr_con_teclas_propias() {
        let mut a = app();
        // arranque: la partición se DECLARA en el panel y se cambia con un número
        a.screen = Screen::Launch(Action::FixBootsector);
        assert_eq!(a.fix_partition, 1, "el panel arranca declarando la partición 1");
        assert_eq!(a.next(Key::Num(3)), Transition::NoOp);
        assert_eq!(a.fix_partition, 3, "la tecla elige, no ejecuta (como s/l o m/c/a)");
        // el número 0 no es una partición
        a.next(Key::Num(0));
        assert_eq!(a.fix_partition, 3, "0 no es una partición: el panel se queda con lo declarado");
        // GPT: el MBR protector queda fuera por defecto (D4) y `m` lo mete
        a.screen = Screen::Launch(Action::FixGpt);
        assert!(!a.fix_mbr, "D4: el MBR protector no se toca por defecto");
        assert_eq!(a.next(Key::Char('m')), Transition::NoOp);
        assert!(a.fix_mbr);
        a.next(Key::Char('m'));
        assert!(!a.fix_mbr, "`m` es toggle");
        // una tecla sin papel en el panel se declara
        assert_eq!(a.next(Key::Char('z')), Transition::NoOp);
        assert!(a.take_bad_notice());
        // en el panel del arranque `m` no tiene papel: ahí no hay MBR que reparar
        a.screen = Screen::Launch(Action::FixBootsector);
        assert_eq!(a.next(Key::Char('m')), Transition::NoOp);
        assert!(a.take_bad_notice(), "la puerta del MBR es solo del GPT");
    }

    #[test]
    fn la_pantalla_selftest_inicia_y_aborta_desde_la_maquina() {
        // MEDIO · selftest: la letra elige la acción; la pantalla no declara
        // nada más (el registro se relee al reentrar).
        let mut a = AppState::new(vec![], vec![]);
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(
            a.next(Key::Char('c')),
            Transition::ExecuteLight(Action::Selftest(SelftestKind::Short))
        );
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(
            a.next(Key::Char('l')),
            Transition::ExecuteLight(Action::Selftest(SelftestKind::Long))
        );
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(
            a.next(Key::Char('v')),
            Transition::ExecuteLight(Action::Selftest(SelftestKind::Conveyance))
        );
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(
            a.next(Key::Char('a')),
            Transition::ExecuteLight(Action::Selftest(SelftestKind::Abort))
        );
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(a.next(Key::Esc), Transition::Back);
        a.screen = Screen::ViewerSmart(SmartItem::Smart);
        assert_eq!(a.next(Key::Char('c')), Transition::NoOp, "SMART no tiene acciones");
    }

    #[test]
    fn el_lanzamiento_speedtest_elige_lineal_o_seek_sin_ejecutar() {
        // speedtest: las teclas de modo no ejecutan nada; Enter sí.
        let mut a = AppState::new(vec![], vec![]);
        a.go(Screen::Launch(Action::Speedtest));
        assert_eq!(a.next(Key::Char('s')), Transition::NoOp);
        assert!(a.speed_seek, "'s' elige el modo seek sin lanzar");
        assert_eq!(a.next(Key::Enter), Transition::Execute(Action::Speedtest));
        let mut b = AppState::new(vec![], vec![]);
        b.go(Screen::Launch(Action::Speedtest));
        b.next(Key::Char('s'));
        assert_eq!(b.next(Key::Char('l')), Transition::NoOp);
        assert!(!b.speed_seek, "'l' devuelve al modo lineal");
        // el conmutador de modo NO existe en ningún otro lanzamiento
        let mut c = AppState::new(vec![], vec![]);
        c.go(Screen::Launch(Action::Scan));
        assert_eq!(c.next(Key::Char('s')), Transition::NoOp);
        assert!(!c.speed_seek);
    }

    #[test]
    fn el_panel_de_recover_conmuta_el_modo_sin_ejecutar() {
        // FORENSE · recover: m/c/a eligen el modo de recuperación (qué tanto
        // llega el carving); ninguna tecla ejecuta nada por sí sola.
        let mut a = AppState::new(vec![], vec![]);
        a.go(Screen::Launch(Action::Recover));
        assert_eq!(a.recover_mode, RecoverMode::Metadata, "default metadatos");
        assert_eq!(a.next(Key::Char('c')), Transition::NoOp);
        assert_eq!(a.recover_mode, RecoverMode::Carving);
        assert_eq!(a.next(Key::Char('a')), Transition::NoOp);
        assert_eq!(a.recover_mode, RecoverMode::Both);
        assert_eq!(a.next(Key::Char('m')), Transition::NoOp);
        assert_eq!(a.recover_mode, RecoverMode::Metadata);
        // el selector de modo recover NO existe en ningún otro lanzamiento
        let mut b = AppState::new(vec![], vec![]);
        b.go(Screen::Launch(Action::Scan));
        assert_eq!(b.next(Key::Char('c')), Transition::NoOp);
        assert_eq!(b.next(Key::Char('a')), Transition::NoOp);
        assert_eq!(b.next(Key::Char('m')), Transition::NoOp);
        assert_eq!(
            b.recover_mode,
            RecoverMode::Metadata,
            "ninguna tecla ajena toca el modo"
        );
    }

    #[test]
    fn reanudar_oferta_detectada_y_lanzamiento() {
        let mut a = AppState::new(
            vec![ficha_raw("/dev/rdisk9")],
            vec![PendingRun { unit: 9, action: Action::Repair }],
        );
        a.screen = Screen::HomeSimple;
        assert_eq!(a.next(Key::Num(5)), Transition::Go(Screen::Resume));
        assert_eq!(a.next(Key::Num(1)), Transition::Go(Screen::Launch(Action::Resume)));
        assert_eq!(a.resume_unit, Some(9), "la pasada a reanudar queda fijada");
        assert_eq!(a.next(Key::Enter), Transition::Execute(Action::Resume));
    }

    #[test]
    fn el_subpanel_de_ajuste_vuelve_al_panel_con_esc() {
        // T29 (RF-5, aclaración 2026-12-03): la pantalla intermedia de un
        // campo es una pantalla de la máquina: Esc vuelve al panel AJUSTE sin
        // cambiar nada; q y O la alcanzan como a todas.
        let mut a = app();
        a.screen = Screen::Tuning;
        a.go(Screen::TuningField(3));
        assert_eq!(a.next(Key::Esc), Transition::Back);
        assert_eq!(a.screen, Screen::Tuning);
        a.screen = Screen::TuningField(1);
        assert_eq!(a.next(Key::Char('q')), Transition::Quit);
    }

    #[test]
    fn ajuste_valida_bulk_sin_dejar_valores_imposibles() {
        let mut a = app();
        a.screen = Screen::HomeExpert;
        assert_eq!(a.next(Key::Num(6)), Transition::Go(Screen::Tuning));
        assert_eq!(a.next(Key::Num(1)), Transition::NoOp, "editar es labor del ajuste puro, no de la navegación");
        assert!(!a.set_bulk(384), "384 no es un bulk del motor");
        assert_eq!(a.tuning.bulk, 1024, "un rechazo no cambia nada");
        assert!(a.set_bulk(256));
        assert_eq!(a.next(Key::Esc), Transition::Back);
        assert_eq!(a.screen, Screen::HomeExpert);
    }

    #[test]
    fn el_ajuste_edita_lo_que_la_cli_acepta_y_rechaza_lo_que_rechazaría() {
        // RF-5: el panel no puede ofrecer ninguna combinación que la CLI
        // rechazaría, ni saltarse ninguno de sus topes.
        let mut a = app();
        a.screen = Screen::HomeExpert;
        a.next(Key::Num(6));

        // prefetch: libre (inofensivo; en secuencial sano no gana, dice el
        // mockup — la decisión final es del motor)
        a.set_prefetch(false);
        assert!(!a.tuning.prefetch);

        // jobs: la puerta es la DETECCIÓN de sólido (exactamente el error de
        // --jobs en la CLI) y el techo es MAX_JOBS (como jobs_decision)
        assert!(!a.set_jobs(4, false), "jobs sin sólido detectado es justo lo que la CLI rechaza");
        assert_eq!(a.tuning.jobs, None, "el rechazo no cambia nada");
        assert!(a.set_jobs(9, true));
        assert_eq!(a.tuning.jobs, Some(crate::engine::MAX_JOBS), "techo del motor, no del capricho");

        // sync: los niveles que acepta --sync; None = auto (decide el modo)
        a.set_sync(Some(crate::engine::SyncLevel::Checkpoint));
        assert_eq!(a.tuning.sync, Some(crate::engine::SyncLevel::Checkpoint));
        a.set_sync(None);
        assert_eq!(a.tuning.sync, None);

        // compare: auto/on/off (la comparación tras reescribir)
        a.set_compare(Some(true));
        assert_eq!(a.tuning.compare, Some(true));
        a.set_compare(None);
        assert_eq!(a.tuning.compare, None);

        // bloque/reintentos: los topes de la CLI (--block 1..=65536, --retry 1..=255)
        a.set_block_cap(256);
        assert_eq!(a.tuning.block_cap, 256);
        a.set_block_cap(70000);
        assert_eq!(a.tuning.block_cap, 65536, "la CLI clampa; el panel ofrece lo mismo, jamás más");
        a.set_block_cap(0);
        assert_eq!(a.tuning.block_cap, 1);
        a.set_retries(300);
        assert_eq!(a.tuning.retries, 255);
        a.set_retries(0);
        assert_eq!(a.tuning.retries, 1);

        // ventana: validada contra el mapa — no mayor que él, y start < end
        assert!(!a.set_window(Some(10), Some(150), 100), "el fin no puede pasar del mapa");
        assert!(!a.set_window(Some(50), Some(50), 100), "rango vacío");
        assert!(!a.set_window(Some(60), Some(50), 100), "start >= end es lo que el motor llamaría rango vacío");
        assert_eq!(a.tuning.window, None, "ningún rechazo toca la ventana");
        assert!(a.set_window(Some(10), Some(100), 100), "el fin puede llegar justo al borde del mapa");
        assert_eq!(a.tuning.window, Some((10, 100)));
        assert!(a.set_window(None, None, 100), "vacío = mapa completo");
        assert_eq!(a.tuning.window, None);
    }

    #[test]
    fn el_ajuste_se_inicializa_desde_lo_que_fijo_la_cli() {
        // «Lo que ves es lo que se aplica»: el panel arranca mostrando los
        // MISMO valores que la CLI fijó para esta sesión (semilla desde la
        // gramática real de parse_common, no un default inventado).
        let o = crate::parse_common(&[
            "img.raw".into(),
            "--id".into(),
            "7".into(),
            "--bulk".into(),
            "256".into(),
            "--no-prefetch".into(),
            "--jobs".into(),
            "2".into(),
            "--compare".into(),
            "on".into(),
            "--sync".into(),
            "checkpoint".into(),
            "--block".into(),
            "512".into(),
            "--retry".into(),
            "2".into(),
            "--start".into(),
            "100".into(),
            "--end".into(),
            "200".into(),
        ]);
        let aj = Tuning::from_opts(&o);
        assert_eq!(aj.bulk, 256);
        assert!(!aj.prefetch);
        assert_eq!(aj.jobs, Some(2));
        assert_eq!(aj.compare, Some(true));
        assert_eq!(aj.sync, Some(crate::engine::SyncLevel::Checkpoint));
        assert_eq!(aj.block_cap, 512);
        assert_eq!(aj.retries, 2);
        assert_eq!(aj.window, Some((100, 200)));
        // sin flags, el panel muestra exactamente los defaults del motor
        let d = crate::parse_common(&["img.raw".into(), "--id".into(), "7".into()]);
        let ad = Tuning::from_opts(&d);
        assert_eq!(ad.bulk, 1024);
        assert!(ad.prefetch);
        assert_eq!(ad.jobs, None);
        assert_eq!(ad.compare, None);
        assert_eq!(ad.sync, None);
        assert_eq!(ad.block_cap, 128);
        assert_eq!(ad.retries, 3);
        assert_eq!(ad.window, None);
    }

    #[test]
    fn el_cierre_deja_saber_si_quedaba_dano() {
        // T34 (campo A5): ISLOTES necesita poder decir «no hay daño
        // registrado» cuando la pasada cerró limpia, en vez de pedir --map.
        let mut a = app();
        a.screen = Screen::Run;
        a.finish_run(false);
        assert_eq!(a.damage_logged, Some(false), "cierre sin pendientes");
        let mut a = app();
        a.screen = Screen::Run;
        a.finish_run(true);
        assert_eq!(a.next(Key::Enter), Transition::Go(Screen::Islands));
        assert_eq!(a.damage_logged, Some(true), "con pendientes sí quedó daño");
        assert_eq!(
            app().damage_logged,
            None,
            "sin pasada reciente no se puede afirmar nada"
        );
    }

    #[test]
    fn cierre_sin_con_pendientes_y_islotes() {
        // sin pendientes: cierre ⇒ menú
        let mut a = app();
        a.screen = Screen::Run;
        a.finish_run(false);
        assert_eq!(a.screen, Screen::Closure { pending: false });
        assert_eq!(a.next(Key::Enter), Transition::Go(Screen::HomeSimple));
        // con pendientes: cierre ⇒ ISLOTES; marcar; ventana derivada
        let mut a = app();
        a.screen = Screen::Run;
        a.finish_run(true);
        assert_eq!(a.next(Key::Enter), Transition::Go(Screen::Islands));
        a.islands = vec![Island { start: 100, end: 140 }, Island { start: 900, end: 905 }];
        assert!(a.mark_island(1));
        assert!(a.mark_island(2));
        assert!(a.mark_island(2), "marcar es un toggle idempotente");
        assert!(!a.mark_island(7), "fuera de la lista no se marca");
        assert_eq!(a.marked, vec![0], "el 2 quedó desmarcado al segundo toque");
        assert_eq!(a.next(Key::Char('l')), Transition::Go(Screen::IslandsWindow));
        // El anuncio de la ventana derivada se confirma en el panel de
        // LANZAMIENTO (ningún atajo salta ese panel): ahí se ven el bisturí y
        // las puertas que la pasada heredó.
        assert_eq!(
            a.next(Key::Enter),
            Transition::Go(Screen::Launch(Action::Regenerate))
        );
        assert_eq!(
            a.next(Key::Enter),
            Transition::Execute(Action::Regenerate),
            "el lanzamiento confirmado sí ejecuta"
        );
    }

    #[test]
    fn un_numero_grande_de_la_lista_marca_y_la_pagina_salta_a_su_fila() {
        // T43 (campo C 2026-12-04, fase3.map con 941 islotes): en vivo la
        // lectura era UNA tecla, así que el número largo no existía y los
        // islotes 23+ quedaban inalcanzables. El número es un entero.
        let mut a = app();
        a.screen = Screen::Islands;
        a.islands = (0..941u64)
            .map(|i| Island {
                start: i * 10,
                end: i * 10 + 5,
            })
            .collect();
        a.fit_islands(20);
        assert_eq!(a.next(Key::Num(147)), Transition::NoOp);
        assert!(a.marked.contains(&146), "el islote 147 quedó marcado");
        assert_eq!(
            a.islands_page, 7,
            "la página salta para que la fila marcada sea visible"
        );
    }

    #[test]
    fn el_paginador_de_islotes_avanza_honesto_y_se_agota_sin_rodear() {
        let mut a = app();
        a.screen = Screen::Islands;
        a.islands = (0..941u64)
            .map(|i| Island {
                start: i * 10,
                end: i * 10 + 5,
            })
            .collect();
        a.fit_islands(20);
        assert_eq!(a.islands_pages(), 48, "ceil(941 / 20)");
        for _ in 0..5 {
            a.next(Key::Char('n'));
        }
        assert_eq!(a.islands_page, 5);
        a.islands_page = 47;
        a.next(Key::Char('n'));
        assert_eq!(a.islands_page, 47, "la última página no se salta ni rodea");
        a.next(Key::Char('p'));
        assert_eq!(a.islands_page, 46);
        for _ in 0..60 {
            a.next(Key::Char('p'));
        }
        assert_eq!(a.islands_page, 0, "el principio es un muro honesto");
    }

    #[test]
    fn un_numero_fuera_de_la_lista_de_islotes_avisa_sin_marcar_nada() {
        // T43 con el aviso que ya existe (T41) y la escala del campo D (972
        // filas): el operador tiene que ver que su número no estaba en la lista,
        // no recibir silencio — y la lista no puede moverse por un número falso.
        let mut a = app();
        a.screen = Screen::Islands;
        a.islands = (0..972)
            .map(|i| Island {
                start: i * 10,
                end: i * 10 + 5,
            })
            .collect();
        a.fit_islands(20);
        a.islands_page = 48; // la última de 49
        assert_eq!(a.next(Key::Num(4000)), Transition::NoOp);
        assert_eq!(a.islands_page, 48, "un número inexistente no mueve la página");
        assert!(a.marked.is_empty(), "fuera de la lista no se marca nada");
        assert!(a.take_bad_notice(), "la pantalla debe decir qué filas hay");
        assert_eq!(a.next(Key::Char('n')), Transition::NoOp);
        assert_eq!(a.islands_page, 48, "la última página se agota: no rodea");
    }

    #[test]
    fn el_cierre_con_pendientes_no_persegue_con_los_islotes() {
        // Cierre con pendientes ⇒ ISLOTES. Desde ISLOTES, Esc tiene que devolver
        // al MENÚ: si el cierre se queda en la pila, Esc reabre el mismo cierre
        // y cierre↔islotes se persiguen sin salida (destapado en el smoke PTY).
        let mut a = app();
        a.mode = Mode::Expert;
        a.screen = Screen::Run;
        a.finish_run(true);
        assert_eq!(a.next(Key::Enter), Transition::Go(Screen::Islands));
        assert_eq!(a.next(Key::Esc), Transition::Back, "Esc desde ISLOTES vuelve a casa");
        assert_eq!(a.screen, Screen::HomeExpert);
        assert_eq!(a.next(Key::Num(0)), Transition::Quit, "desde casa sí se puede salir");
    }

    #[test]
    fn tecla_sin_efecto_no_movio_nada() {
        let mut a = app();
        a.screen = Screen::HomeSimple;
        let antes = a.screen;
        assert_eq!(a.next(Key::Num(8)), Transition::NoOp);
        assert_eq!(a.next(Key::Num(127)), Transition::NoOp);
        assert_eq!(a.next(Key::Char('z')), Transition::NoOp);
        assert_eq!(a.next(Key::Enter), Transition::NoOp, "Enter sin panel activo no lanza");
        assert_eq!(a.screen, antes);
    }

    #[test]
    fn accion_desde_checkpoint_de_checkpoint() {
        // RunMode del motor → acción de la interfaz (para REANUDAR)
        assert_eq!(Action::from_run_mode(RunMode::Repair), Action::Repair);
        assert_eq!(Action::from_run_mode(RunMode::TestWrite), Action::Testwrite);
    }

    // ---------- T8: paridad click ≡ tecla (RF-3) ----------

    /// El renderer construye este layout al pintar el frame (borde superior
    /// en la fila 0 de la terminal: el cuerpo empieza en la 1).
    fn layout_of(body: &[&str]) -> FrameLayout {
        FrameLayout {
            body: body.iter().map(|s| s.to_string()).collect(),
            body_top: 1,
        }
    }

    fn tap(row: u16) -> MouseTap {
        MouseTap { col: 10, row }
    }

    #[test]
    fn click_en_home_simple_equivale_a_su_tecla() {
        // cuerpo igual al que pinta el bucle: barra de objetivo + casa simple
        let body = [
            "regrow · objetivo x · [o]bjetivo [q]salir",
            "MENÚ SIMPLE",
            " 1. Escanear y reparar",
            " 2. Solo escanear",
            " 3. Regenerar rango (con las advertencias del original)",
            " 4. Estado y estadísticas",
            " 5. Reanudar donde quedó",
            " 9. Modo experto",
            " 0. Salir (checkpoint garantizado)",
        ];
        let l = layout_of(&body);
        // fila de terminal → tecla que la máquina debe recibir
        assert_eq!(from_mouse(&tap(1), &l), None, "la barra de objetivo no es clicable");
        assert_eq!(from_mouse(&tap(2), &l), None, "el título no es clicable");
        for (row, n) in [(3u16, 1usize), (4, 2), (5, 3), (6, 4), (7, 5), (8, 9), (9, 0)] {
            assert_eq!(from_mouse(&tap(row), &l), Some(Key::Num(n)), "fila {row}");
        }
        // y la equivalencia es REAL: el mismo next() produce la misma transición
        let mut a = app();
        a.screen = Screen::HomeSimple;
        let k = from_mouse(&tap(6), &l).unwrap(); // "4. Estado"
        assert_eq!(a.next(k), Transition::Go(Screen::Status));
        assert_eq!(from_mouse(&tap(11), &l), None, "click fuera del cuerpo: nada");
    }

    #[test]
    fn click_en_home_experto_y_grupos_equivale_a_su_tecla() {
        let home = [
            "MENÚ EXPERTO",
            " 1. Pasadas (scan · repair · refresh · regenerate · prescan · speedtest)",
            " 2. Rescate / copia",
            " 3. Forense (solo lectura): capa lógica fs · recuperar desde imagen",
            " 4. Mapas y visualización",
            " 5. Medio",
            " 6. Ajuste de la pasada",
            " 7. Islotes pendientes (lista por tamaño; nº marcar · ventana derivada)",
            " 9. Modo simple",
            " 0. Salir (checkpoint garantizado)",
        ];
        let l = layout_of(&home);
        assert_eq!(from_mouse(&tap(2), &l), Some(Key::Num(1)));
        assert_eq!(from_mouse(&tap(6), &l), Some(Key::Num(5)));
        assert_eq!(from_mouse(&tap(7), &l), Some(Key::Num(6)));
        let mut a = app();
        a.screen = Screen::HomeExpert;
        assert_eq!(a.next(from_mouse(&tap(2), &l).unwrap()), Transition::Go(Screen::Group(Group::Runs)));

        let grupo = [
            "GRUPO · PASADAS",
            " 1. Solo escanear",
            " 2. Escanear y reparar",
            " 3. Refrescar sectores lentos",
            " 4. Regenerar rango",
            " 5. Prescan (por ahora desde la CLI)",
            " 6. Speedtest (por ahora desde la CLI)",
            "Esc: volver",
        ];
        let lg = layout_of(&grupo);
        assert_eq!(from_mouse(&tap(2), &lg), Some(Key::Num(1)));
        assert_eq!(from_mouse(&tap(7), &lg), Some(Key::Num(6)));
        assert_eq!(from_mouse(&tap(8), &lg), None, "la fila 'Esc: volver' no es una opción numerada");
        let mut a = app();
        a.screen = Screen::Group(Group::Runs);
        assert_eq!(a.next(from_mouse(&tap(3), &lg).unwrap()), Transition::Go(Screen::Launch(Action::Repair)));
    }

    #[test]
    fn click_en_una_fila_de_islotes_equivale_a_su_numero() {
        // Las filas de ISLOTES llevan la marca ■/□ ANTES del nº: seguir siendo
        // la misma tecla es lo que hace falta para marcar un islote a golpe de
        // click igual que a golpe de nº.
        let body = [
            "objetivo · medio",
            "ISLOTES PENDIENTES · 2 islotes ordenados por tamaño (rango [inicio, fin))",
            "  □ 1. 0..100 · 100 sectores · 0.05 MiB · pendiente",
            "  ■ 2. 400..450 · 50 sectores · 0.02 MiB · pendiente machacada",
            "(el mapa maestro NO se edita: la ventana genera un artefacto derivado)",
        ];
        let l = layout_of(&body);
        assert_eq!(from_mouse(&tap(3), &l), Some(Key::Num(1)), "sin marcar también es clicable");
        assert_eq!(from_mouse(&tap(4), &l), Some(Key::Num(2)), "marcado sigue siendo clicable");
        assert_eq!(from_mouse(&tap(5), &l), None, "la advertencia final no es una opción");
        let mut a = app();
        a.screen = Screen::Islands;
        a.islands = vec![Island { start: 0, end: 100 }, Island { start: 400, end: 450 }];
        assert_eq!(a.next(from_mouse(&tap(3), &l).unwrap()), Transition::NoOp);
        assert_eq!(a.marked, vec![0], "el click marcó el islote 1");
    }

    #[test]
    fn click_en_objetivo_y_lanzamiento() {
        let body = [
            "SELECCIÓN DE OBJETIVO (desde cualquier pantalla con 'o')",
            "▶ 1. /dev/rdisk9 — 1000 · HDD mecánico · reanudable",
            "  2. fase3.img — 64 · medio desconocido · imagen: aviso (gate G)",
            "(o r + ruta para un objetivo explicito · Esc volver al menú)",
        ];
        let l = layout_of(&body);
        assert_eq!(from_mouse(&tap(2), &l), Some(Key::Num(1)), "el marcado ▶ sigue siendo clicable");
        assert_eq!(from_mouse(&tap(3), &l), Some(Key::Num(2)));
        assert_eq!(from_mouse(&tap(4), &l), None);
        let mut a = app();
        assert_eq!(a.next(from_mouse(&tap(3), &l).unwrap()), Transition::Back);
        assert_eq!(a.target, 1);

        // Lanzamiento: sin filas numeradas; el click no inventa ejecuciones
        let launch = [
            "Objetivo: x — 64 sectores",
            "  barrido bulk       128/256/512/1024", // texto con números NO es opción
            "  10.5 Gb — no es una fila de opción",
            "Enter: ejecutar · Esc: volver · o: cambiar objetivo",
        ];
        let ll = layout_of(&launch);
        for row in 1..=4 {
            assert_eq!(from_mouse(&tap(row), &ll), None, "lanzamiento sin numeración: {row}");
        }
    }

    #[test]
    fn flujo_completo_sin_raton() {
        // RF-3: ningún flujo requiere ratón — selector→simple→lanzamiento→
        // ejecución→checkpoint→casa, solo teclas.
        let mut a = AppState::new(vec![ficha_raw("/dev/rdisk9")], vec![]);
        assert_eq!(a.next(Key::Num(1)), Transition::Back); // elegir objetivo
        assert_eq!(a.screen, Screen::HomeSimple);
        assert_eq!(a.next(Key::Num(1)), Transition::Go(Screen::Launch(Action::Repair)));
        assert_eq!(a.next(Key::Enter), Transition::Execute(Action::Repair));
        // el ejecutor pone la app en Run:
        a.screen = Screen::Run;
        assert_eq!(a.next(Key::Esc), Transition::FinishCheckpoint);
        assert_eq!(a.screen, Screen::HomeSimple);
        assert_eq!(a.next(Key::Num(0)), Transition::Quit);
    }

    // ---------- T11: puertas † (confirmación escrita) ----------

    #[test]
    fn confirmacion_requerida_tabla_de_puertas() {
        use crate::menucore::model::Confirmation::{Warnings, Nothing, Word, Overwrite};
        use crate::menucore::model::{confirmation_required as cr, ConfirmCtx};
        let sin = ConfirmCtx::default();
        let con_destino = ConfirmCtx { dest_exists: true, ..ConfirmCtx::default() };
        let ensayo = ConfirmCtx { fix_dry: true, ..ConfirmCtx::default() };

        assert_eq!(cr(Action::Clone, &sin), Word { es: "COPIAR", en: "COPY" });
        assert_eq!(cr(Action::Testwrite, &sin), Word { es: "ESCRIBIR", en: "WRITE" });
        assert_eq!(cr(Action::Sanitize, &sin), Word { es: "BORRAR", en: "ERASE" });
        // rescue: la pregunta SOLO si la imagen destino ya existe
        assert_eq!(cr(Action::Rescue, &sin), Warnings, "destino nuevo: advertencias, sin pregunta");
        assert_eq!(cr(Action::Rescue, &con_destino), Overwrite);
        // regen-rango: las advertencias del original, sin palabra que teclear
        assert_eq!(cr(Action::Regenerate, &sin), Warnings);
        // lo no destructivo no tiene puerta
        for a in [
            Action::Scan,
            Action::Repair,
            Action::Refresh,
            Action::Resume,
            Action::Recover,
            Action::Prescan,
            Action::Speedtest,
            Action::Surfmap,
        ] {
            assert_eq!(cr(a, &sin), Nothing, "{a:?} no debe pedir nada");
        }
        // † estructuras (spec 008): la corrida pide REPARAR/REPAIR; el ensayo no
        // escribe nada y se queda en advertencias para leer
        assert_eq!(cr(Action::FixGpt, &sin), Word { es: "REPARAR", en: "REPAIR" });
        assert_eq!(cr(Action::FixBootsector, &sin), Word { es: "REPARAR", en: "REPAIR" });
        assert_eq!(cr(Action::FixGpt, &ensayo), Warnings, "el ensayo no pide palabra: no escribe");
        assert_eq!(cr(Action::FixBootsector, &ensayo), Warnings);
    }

    #[test]
    fn palabra_erronea_no_ejecuta_la_correcta_si() {
        let mut a = app();
        a.screen = Screen::Launch(Action::Testwrite);
        assert_eq!(
            a.next(Key::Enter),
            Transition::AskWord { action: Action::Testwrite, es: "ESCRIBIR", en: "WRITE" }
        );
        // discrepancia ⇒ puerta cerrada (no ejecuta, no escribe, no pierde la sesión)
        assert_eq!(a.confirm("ESCRIBIRX"), Transition::NoOp);
        assert_eq!(a.confirm("escríbo"), Transition::NoOp);
        assert_eq!(a.confirm(""), Transition::NoOp);
        assert_eq!(a.running, None, "una palabra que no coincide jamás ejecuta");
        // la palabra válida en cualquiera de los dos idiomas y en cualquier caso
        assert_eq!(a.confirm(" Escribir "), Transition::Execute(Action::Testwrite));
        assert_eq!(a.confirmation, None, "la puerta ya no está pendiente");
        assert_eq!(a.running, Some(Action::Testwrite));

        // rescue con destino existente: pregunta de sobrescritura, no palabra
        let mut b = app();
        b.rescue_dest_exists = true;
        b.screen = Screen::Launch(Action::Rescue);
        assert_eq!(b.next(Key::Enter), Transition::AskOverwrite(Action::Rescue));
        assert_eq!(b.confirm_overwrite(false), Transition::NoOp);
        assert_eq!(b.running, None, "un «no» no sobrescribe nada");
        assert_eq!(b.confirm_overwrite(true), Transition::Execute(Action::Rescue));

        // rescue sin destino: se lanza directo (las advertencias se LEEN, no se teclean)
        let mut c = app();
        c.screen = Screen::Launch(Action::Rescue);
        assert_eq!(c.next(Key::Enter), Transition::Execute(Action::Rescue));
    }

    #[test]
    fn el_resize_no_mueve_la_maquina() {
        // T35 (RF-12): cambiar el tamaño de la terminal no es una tecla del
        // operador. La máquina no hace NADA con él — solo ordena repintar.
        // Desde cualquier pantalla, Resize es `Nada` y jamás cambia la pantalla.
        let mut a = app();
        for (screen, nombre) in [
            (Screen::Target, "OBJETIVO"),
            (Screen::HomeSimple, "HOME simple"),
            (Screen::HomeExpert, "HOME experto"),
            (Screen::Group(Group::Runs), "GROUP"),
            (Screen::Launch(Action::Scan), "LAUNCH"),
            (Screen::Tuning, "AJUSTE"),
            (Screen::TuningField(7), "AJUSTE campo"),
            (Screen::Islands, "ISLOTES"),
            (Screen::Closure { pending: true }, "CIERRE"),
        ] {
            a.screen = screen;
            assert_eq!(
                a.next(Key::Resize),
                Transition::NoOp,
                "Resize debe ser Nada en {nombre}"
            );
            assert_eq!(a.screen, screen, "Resize no debe salir de {nombre}");
        }
    }
}
