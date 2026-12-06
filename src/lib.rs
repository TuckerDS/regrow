// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 TuckerDS
//! regrow — free raw-sector maintenance utility (HDD/SSD/NVMe) that runs from
//! the host OS (macOS/Linux/Windows), no dedicated boot required.
//!
//! Subcommands:
//! - `scan` — read-only inspection (non-destructive).
//! - `repair` — targeted rewrite of problem sectors.
//! - `regenerate` — rewrites an entire range, healthy sectors included.
//! - `prescan` — fast bulk sweep reporting problem zones.
//! - `speedtest` — timed bulk reads and slowest zones.
//! - `smart` — SMART status via smartctl.
//! - `menu` — interactive menu (same engine as the CLI).
//!
//! Non-destructive by default: unreadable sectors are NOT rewritten with zeros
//! unless `--allow-data-loss` is explicit. `--backup DIR` stores the content of
//! each problem sector before rewriting (if the backup fails, nothing is
//! written). Every run (scans included) leaves a checkpoint in
//! `diskstats/DISKn.state`: `--resume` picks it up and the menu offers it for
//! drives with an interrupted run.

// macros de escritura tolerante (T31, RF-13) PRIMERO: las consumen todos los
// módulos declarados abajo — orden textual de `macro_use`.
#![warn(missing_docs)]
#[macro_use]
pub(crate) mod safeprint;

pub(crate) mod ata;
pub(crate) mod backup;
pub(crate) mod carve;
pub(crate) mod config;
pub(crate) mod engine;
pub(crate) mod fill;
pub(crate) mod fix;
pub(crate) mod fsops;
pub(crate) mod log;
pub mod mapfile;
pub(crate) mod mapops;
pub mod menucore;
pub(crate) mod recover;
pub(crate) mod rescue;
pub(crate) mod smart;
pub(crate) mod source;
pub(crate) mod speed;
pub(crate) mod state;
pub(crate) mod surfmap;
pub(crate) mod catalog;
#[cfg(feature = "ui")]
pub(crate) mod ui;
pub(crate) mod tui;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use backup::{FileBackup, SectorBackup};
use config::{format_disk_line, update_disklist};
use engine::{
    band_flag, prescan, resolve_compare, resolve_sync, run, Cell, EngineOptions, EngineStats,
    ProblemKind, RunBuilder, RunHooks, RunMode, SyncLevel, GRID_CELLS,
};
use log::{
    format_asctime, format_hms, merge_logs, overlay_journal, rotate_log_chain, write_log, DiskLog,
    Flag, Record,
};
use smart::{print_status, query as smart_query, TemperatureGuard};
use source::{disk_key, mounted_overlap, FileImage, MediaKind, RawDisk, SectorSource};
use speed::{run_speedtest, SPEED_CHUNK};
use state::{load_pending, resume_note, resume_plan, state_path, Checkpoint};

/// Options shared by the CLI and the interactive menu.
#[derive(Clone, Debug)]
pub struct CommonOpts {
    /// Disk image path (the optional positional argument).
    pub image: Option<PathBuf>,
    /// Native raw unit chosen with `--raw` (macOS `/dev/rdiskN`, Linux
    /// /dev/sdX`, Windows `PhysicalDriveN`).
    pub raw: Option<u32>, // unidad crudo nativa (/dev/rdiskN, /dev/sdX, PhysicalDriveN)
    /// Explicit raw device path given with `--dev`.
    pub dev: Option<PathBuf>, // ruta explícita de dispositivo crudo
    /// First sector of the operating range.
    pub start: u32,
    /// End of the range, exclusive; None means the medium total.
    pub end: Option<u32>, // exclusivo; None = total
    /// Record id binding `DISKn.LOG` / `DISKn.bak.raw` / `DISKn.state`.
    pub id: u32, // identificador de registros (DISKn.LOG, DISKn.bak.raw, DISKn.state)
    /// True when `--id` was given explicitly.
    pub id_explicit: bool, // true si --id se dio explícito 
    /// Directory holding the log chain and the checkpoints.
    pub log_dir: PathBuf,
    /// Skip the DISKn.LOG record chain entirely (`--no-log`).
    pub no_log: bool,
    /// Merge an existing log instead of appending a new pass to it.
    pub merge: bool,
    /// Per-sector delay injected by the repair family, in milliseconds.
    pub delay_ms: u64,
    /// Latency-band thresholds in ms. `None` (`--latency off`) disables
    /// classification: behavior without classification.
    pub bands: Option<[u64; 4]>,
    /// Explicit consent to overwrite unreadable sectors (`--allow-data-loss`).
    pub allow_data_loss: bool,
    /// Directory where each problem sector is backed up before rewriting.
    pub backup_dir: Option<PathBuf>,
    /// Use the bulk prescan inside scan/repair.
    pub prescan: bool, // usar prescan bulk dentro de scan/repair
    /// Turn off the default prescan sweep (`--no-prescan`).
    pub no_prescan: bool, // --no-prescan: apaga el barrido default en scan
    /// Sectors per bulk sweep block (`--bulk N`).
    pub bulk: Option<usize>, // --bulk N: sectores por bloque de barrido bulk
    /// Bulk sweep without the prefetch thread (`--no-prefetch`).
    pub no_prefetch: bool, // --no-prefetch: barrido sin hebra anticipada
    /// Scan threads on solid medium; None lets the engine decide (`--jobs N`).
    pub jobs: Option<usize>, // --jobs N: hebras del scan en sólido (None = decide el motor)
    /// Resume from the DISKn.state checkpoint (`--resume`).
    pub resume: bool,  // retomar desde DISKn.state
    /// Temperature threshold in °C for the SMART guard (`--max-temp`).
    pub max_temp: Option<u64>, // umbral °C para el monitor SMART
    /// fsync level for writes; None takes the mode default (`--sync`).
    pub sync: Option<engine::SyncLevel>, // --sync; None = default del modo
    /// Read-after-write comparison on/off; None decides per medium (`--compare`).
    pub compare: Option<bool>, // --compare on|off|auto; None = auto por medio
    /// Consent to regenerate on a confirmed SSD, accepting the P/E cost.
    pub ssd_wear_ok: bool,     // desbloquea regenerate en SSD 
    // Rescate (rescue): la ruta posicional pasa a ser la IMAGEN DESTINO.
    /// (rescue) Sectors per block in the direct phase.
    pub block: usize,                // sectores por bloque de la fase directa
    /// (rescue) Attempts per sector in the scraping phase.
    pub retries: u8,                 // tentativas por sector en el rascado
    /// (rescue) Seconds of rest between retries / failed blocks.
    pub retry_wait: u64,             // segundos de descanso entre reintentos/bloque fallido
    /// (rescue) Run the reverse pass (active by default).
    pub reverse: bool,               // pasada inversa (activa por defecto)
    /// (rescue) Own mapfile path (default: `<destination image>.map`).
    pub map_path: Option<PathBuf>,   // mapfile propio (def: <imagen-destino>.map)
    /// (rescue) Sidecar backup path (default: `<destination image>.respaldo`).
    pub backup_file: Option<PathBuf>, // sidecar de respaldo (def: <imagen-destino>.respaldo)
    /// (rescue) Turn the sidecar backup off (not recommended).
    pub no_backup: bool,             // desactivar el respaldo (no recomendado)
    /// (rescue) Also export the map in text form.
    pub export_map: Option<PathBuf>, // exportar además el mapa en texto
    /// (rescue) Continue from a foreign text mapfile.
    pub import_map: Option<PathBuf>, // continuar desde un mapfile de texto ajeno
    /// (rescue) Fill donor: a second copy of the source.
    pub fill_from: Option<PathBuf>,  // (rescue) relleno: donante = segunda copia del origen
    /// (rescue) Donor mapfile (own binary or text).
    pub donor_map: Option<PathBuf>,  // (rescue) mapfile del donante (propio o de texto)
    /// (rescue/fill) Also write the donor’s all-zero sectors.
    pub allow_zeros: bool,           // (rescue/fill) escribir también sectores todo-cero del donante
    /// (rescue) Cap on bytes/s copied into the image.
    pub rate_limit: Option<u64>,     // (rescue) techo de bytes/s copiados a la imagen
    /// (rescue) Slow-zone threshold for the direct phase.
    pub min_read_rate: rescue::MinRate, // (rescue) umbral de zona lenta en la fase directa
    /// (rescue) Abort when failed attempts exceed this rate.
    pub max_error_rate: Option<u64>, // (rescue) aborto si los intentos fallidos superan esta tasa
    /// (rescue) Scraped spans go back to pending.
    pub requeue: bool,               // (rescue) los tramos agotados vuelven a pendientes
    /// (rescue) Hex+ASCII advance lines in the state file.
    pub preview: Option<usize>,      // (rescue) avance hex+ASCII en el estado (líneas)
    /// (rescue) Rate log fit for plotting.
    pub log_rates: Option<PathBuf>,  // (rescue) registro de ritmo apto para gráficas
    // Clonado (clone): el origen explícito; el destino es --raw/--dev.
    /// (clone) Explicit source; the destination is `--raw`/`--dev`.
    pub from: Option<PathBuf>,
    // Verificación directa del firmware (prescan/speedtest):
    /// Firmware direct verification: check without transferring data (`--verify`).
    pub verify: bool,                // --verify: comprobar sin transferir datos
    /// Deadline per direct firmware command, in seconds (`--timeout N`).
    pub timeout_secs: u64,           // --timeout N: plazo por comando directo (s)
    /// (speedtest) Seek mode: timed random reads.
    pub seek: bool,                  // (speedtest) modo seek: lecturas aleatorias cronometradas
    // Rescate: variantes ddrescue (U8).
    /// (rescue) `-G`: build an approximate map from the destination image.
    pub generate_map: bool,          // (rescue) -G: mapa aproximado desde la imagen destino
    /// (rescue/clone) `-K`: geometric skip after failed blocks.
    pub skip_adaptive: bool,         // (rescue/clone) -K: salto geométrico tras bloques fallidos
    /// Non-interactive second confirmation for destructive actions (`--yes`).
    pub yes: bool,                   // --yes: segunda confirmación no interactiva (destructivos)
    // Mapa de superficie (surfmap):
    /// (surfmap) Domain in sectors; taken from the checkpoint when absent.
    pub sectors: Option<u64>, // dominio; si falta se toma del checkpoint
    /// (surfmap) Map resolution in cells (default 1024).
    pub cells: usize,         // resolución del mapa (def 1024)
    /// (surfmap) Output path.
    pub out_path: Option<PathBuf>,
    /// Output language override (`--lang es|en`); the default comes from the environment.
    pub lang: Option<catalog::Lang>,           // --lang es|en (por defecto: entorno, e inglés)
}

fn usage() -> ! {
    eprintln_safe!("{}", catalog::t("usage"));
    std::process::exit(2)
}

fn take_num(args: &[String], i: &mut usize, name: &str) -> u64 {
    *i += 1;
    if *i >= args.len() {
        eprintln_safe!("{}", catalog::tf("opt_needs_value", &[&(name)]));
        std::process::exit(2);
    }
    match args[*i].parse::<u64>() {
        Ok(v) => v,
        Err(_) => {
            eprintln_safe!("{}", catalog::tf("opt_invalid_value", &[&(name), &(args[*i])]));
            std::process::exit(2);
        }
    }
}

fn take_path(args: &[String], i: &mut usize, name: &str) -> PathBuf {
    *i += 1;
    if *i >= args.len() {
        eprintln_safe!("{}", catalog::tf("opt_needs_value", &[&(name)]));
        std::process::exit(2);
    }
    PathBuf::from(&args[*i])
}

/// Word value for plain-text flags (languages, verbal modes).
fn take_word(args: &[String], i: &mut usize, name: &str) -> String {
    *i += 1;
    if *i >= args.len() {
        eprintln_safe!("{}", catalog::tf("opt_needs_value", &[&(name)]));
        std::process::exit(2);
    }
    args[*i].clone()
}

/// Bytes/s rate with suffixes: `500K`, `2M`, `1048576`; `off`/`0` disables.
fn parse_rate_str(name: &str, v: &str) -> Option<u64> {
    let v = v.trim().to_lowercase();
    if v == "off" || v == "0" {
        return None;
    }
    let (num, mul) = match v.chars().last() {
        Some('k') => (&v[..v.len() - 1], 1024u64),
        Some('m') => (&v[..v.len() - 1], 1024 * 1024),
        _ => (&v[..], 1u64),
    };
    match num.parse::<u64>() {
        Ok(x) if x > 0 => Some(x.saturating_mul(mul)),
        _ => {
            eprintln_safe!("{}", catalog::tf("opt_invalid_value_rate", &[&(name), &(v)]));
            std::process::exit(2);
        }
    }
}

fn take_rate(args: &[String], i: &mut usize, name: &str) -> Option<u64> {
    *i += 1;
    if *i >= args.len() {
        eprintln_safe!("{}", catalog::tf("opt_needs_value", &[&(name)]));
        std::process::exit(2);
    }
    parse_rate_str(name, &args[*i])
}

/// `--min-read-rate auto|N[|K|M]|off`: slow-zone policy for the direct phase.
fn take_min_rate(args: &[String], i: &mut usize) -> rescue::MinRate {
    *i += 1;
    if *i >= args.len() {
        eprintln_safe!("{}", catalog::t("min_read_needs_value"));
        std::process::exit(2);
    }
    let v = args[*i].trim().to_lowercase();
    if v == "auto" {
        return rescue::MinRate::Auto;
    }
    match parse_rate_str("--min-read-rate", &v) {
        None => rescue::MinRate::Off,
        Some(r) => rescue::MinRate::Bytes(r),
    }
}

/// Hex+ASCII advance of the first sector of the last block read well
/// (`--preview`), in the style of ddrescue’s `-P`.
fn hex_preview(lba: u64, data: &[u8], lines: usize) -> String {
    let lines = lines.clamp(1, 32);
    let mut s = catalog::tf("hex_seen_at", &[&(lba)]);
    for (k, chunk) in data.chunks(16).take(lines).enumerate() {
        let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        let ascii: String = chunk
            .iter()
            .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
            .collect();
        s.push_str(&format!("    {:04x}  {:<47}  |{}|\n", k * 16, hex.join(" "), ascii));
    }
    s
}

/// Error path for `--latency a,b,c,d` (band thresholds T1..T4 in ms,
/// strictly increasing; `off` disables classification — delays still count).
fn latency_error(v: &str) -> ! {
    eprintln_safe!("{}", catalog::tf("latency_needs_four", &[&(v)]));
    std::process::exit(2)
}

/// Bulk sweep sizes accepted by `--bulk` (closed set: 64 KiB..512 KiB
/// read per syscall). None ⇒ engine default.
fn bulk_value(n: u64) -> Option<usize> {
    match n {
        128 | 256 | 512 | 1024 => Some(n as usize),
        _ => None,
    }
}

fn take_sync(args: &[String], i: &mut usize) -> SyncLevel {
    *i += 1;
    if *i >= args.len() {
        eprintln_safe!("{}", catalog::t("sync_needs_value"));
        std::process::exit(2);
    }
    sync_value(&args[*i])
}

/// Value of `--sync`: the spaced form `--sync VAL`; the glued
/// `--sync=VAL` is resolved directly in the match.
fn sync_value(raw: &str) -> SyncLevel {
    match SyncLevel::parse(raw) {
        Some(v) => v,
        None => {
            eprintln_safe!("{}", catalog::tf("sync_invalid", &[&(raw)]));
            std::process::exit(2);
        }
    }
}

/// Value of `--compare`: on|off|auto. `auto` returns None so the default
/// is resolved by `resolve_compare` per medium and mode.
fn take_compare(args: &[String], i: &mut usize) -> Option<bool> {
    *i += 1;
    if *i >= args.len() {
        eprintln_safe!("{}", catalog::t("compare_needs_value"));
        std::process::exit(2);
    }
    compare_value(&args[*i])
}

fn compare_value(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" => Some(true),
        "off" => Some(false),
        "auto" => None,
        _ => {
            eprintln_safe!("{}", catalog::tf("compare_invalid", &[&(raw)]));
            std::process::exit(2);
        }
    }
}

fn take_latency(args: &[String], i: &mut usize) -> Option<[u64; 4]> {
    *i += 1;
    if *i >= args.len() {
        latency_error(&catalog::t("lat_missing_value"));
    }
    let v = args[*i].trim();
    if v.eq_ignore_ascii_case("off") {
        return None;
    }
    let parsed: Option<Vec<u64>> = v
        .split(',')
        .map(|p| p.trim().parse::<u64>())
        .collect::<Result<Vec<u64>, _>>()
        .ok();
    match parsed {
        Some(p) if p.len() == 4 => {
            if p[0] == 0 || p[0] >= p[1] || p[1] >= p[2] || p[2] >= p[3] {
                latency_error(v);
            }
            Some([p[0], p[1], p[2], p[3]])
        }
        _ => latency_error(v),
    }
}

/// Parses the optional positional image plus the common flags (CLI and menu).
pub(crate) fn parse_common(args: &[String]) -> CommonOpts {
    let mut o = CommonOpts {
        image: None,
        raw: None,
        dev: None,
        start: 0,
        end: None,
        id: 1,
        id_explicit: false,
        log_dir: PathBuf::from("diskstats"),
        no_log: false,
        merge: false,
        delay_ms: engine::DEFAULT_DELAY_MS,
        bands: Some(engine::DEFAULT_LATENCY_BANDS),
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
        block: rescue::RESCUE_BLOCK_DEFAULT,
        retries: rescue::RESCUE_RETRIES_DEFAULT,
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
        min_read_rate: rescue::MinRate::Off,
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
        cells: surfmap::SURFMAP_DEFAULT_CELLS,
        out_path: None,
        lang: None,
    };
    let mut i = 0;
    let mut delay_given = false;
    if !args.is_empty() && !args[0].starts_with("--") {
        o.image = Some(PathBuf::from(&args[0]));
        i = 1;
    }
    while i < args.len() {
        match args[i].as_str() {
            "--start" => o.start = take_num(args, &mut i, "--start") as u32,
            "--end" => o.end = Some(take_num(args, &mut i, "--end") as u32),
            "--id" => {
                o.id = take_num(args, &mut i, "--id") as u32;
                o.id_explicit = true;
            }
            "--delay-ms" => {
                o.delay_ms = take_num(args, &mut i, "--delay-ms");
                delay_given = true;
            }
            "--latency" => o.bands = take_latency(args, &mut i),
            "--max-temp" => o.max_temp = Some(take_num(args, &mut i, "--max-temp")),
            "--raw" => o.raw = Some(take_num(args, &mut i, "--raw") as u32),
            "--dev" => o.dev = Some(take_path(args, &mut i, "--dev")),
            "--log-dir" => o.log_dir = take_path(args, &mut i, "--log-dir"),
            "--backup" => o.backup_dir = Some(take_path(args, &mut i, "--backup")),            "--no-log" => o.no_log = true,
            "--merge" => o.merge = true,
            "--allow-data-loss" => o.allow_data_loss = true,
            "--prescan" => o.prescan = true,
            "--no-prescan" => o.no_prescan = true,
            "--bulk" => {
                let n = take_num(args, &mut i, "--bulk");
                match bulk_value(n) {
                    Some(v) => o.bulk = Some(v),
                    None => {
                        eprintln_safe!("{}", catalog::tf("bulk_invalid", &[&(n)]));
                        std::process::exit(2);
                    }
                }
            }
            "--no-prefetch" => o.no_prefetch = true,
            "--jobs" => {
                let n = take_num(args, &mut i, "--jobs");
                if n == 0 {
                    eprintln_safe!("{}", catalog::t("jobs_needs_n"));
                    std::process::exit(2);
                }
                o.jobs = Some(n.min(u32::MAX as u64) as usize);
            }
            "--resume" => o.resume = true,
            "--ssd-wear-ok" => o.ssd_wear_ok = true,
            "--sync" => o.sync = Some(take_sync(args, &mut i)),
            arg if arg.starts_with("--sync=") => o.sync = Some(sync_value(&arg[7..])),
            "--compare" => o.compare = take_compare(args, &mut i),
            arg if arg.starts_with("--compare=") => o.compare = compare_value(&arg[10..]),
            "--block" => o.block = take_num(args, &mut i, "--block").clamp(1, 65536) as usize,
            "--retry" => o.retries = take_num(args, &mut i, "--retry").clamp(1, 255) as u8,
            "--retry-wait" => o.retry_wait = take_num(args, &mut i, "--retry-wait").clamp(0, 3600),
            "--rate-limit" => o.rate_limit = take_rate(args, &mut i, "--rate-limit"),
            "--min-read-rate" => o.min_read_rate = take_min_rate(args, &mut i),
            "--max-error-rate" => o.max_error_rate = take_rate(args, &mut i, "--max-error-rate"),
            "--requeue" => o.requeue = true,
            "--preview" => {
                let n = if i + 1 < args.len()
                    && !args[i + 1].starts_with("--")
                    && args[i + 1].parse::<u64>().is_ok()
                {
                    take_num(args, &mut i, "--preview")
                } else {
                    3
                };
                o.preview = Some(n.clamp(1, 32) as usize);
            }
            "--log-rates" => o.log_rates = Some(take_path(args, &mut i, "--log-rates")),
            "--from" => o.from = Some(take_path(args, &mut i, "--from")),
            "--verify" => o.verify = true,
            "--timeout" => o.timeout_secs = take_num(args, &mut i, "--timeout").clamp(1, 3600),
            "--seek" => o.seek = true,
            "--generate-map" => o.generate_map = true,
            "--skip-adaptive" => o.skip_adaptive = true,
            "--yes" => o.yes = true,
            "--no-reverse" => o.reverse = false,
            "--map" => o.map_path = Some(take_path(args, &mut i, "--map")),
            "--backup-file" => o.backup_file = Some(take_path(args, &mut i, "--backup-file")),
            "--no-backup" => o.no_backup = true,
            "--export-map" => o.export_map = Some(take_path(args, &mut i, "--export-map")),
            "--import-map" => o.import_map = Some(take_path(args, &mut i, "--import-map")),
            "--fill-from" => o.fill_from = Some(take_path(args, &mut i, "--fill-from")),
            "--donor-map" => o.donor_map = Some(take_path(args, &mut i, "--donor-map")),
            "--allow-zeros" => o.allow_zeros = true,
            "--sectors" => o.sectors = Some(take_num(args, &mut i, "--sectors")),
            "--cells" => o.cells = take_num(args, &mut i, "--cells").clamp(16, 8192) as usize,
            "--out" => o.out_path = Some(take_path(args, &mut i, "--out")),
            "--lang" => {
                let v = take_word(args, &mut i, "--lang");
                match catalog::parse_lang(&v) {
                    Some(l) => {
                        // El override global solo se aplica en la CLI real;
                        // en tests queda solo en CommonOpts (sin efecto global).
                        #[cfg(not(test))]
                        catalog::set_override(l);
                        o.lang = Some(l);
                    }
                    None => {
                        eprintln_safe!("{}", catalog::tf("lang_err", &[&v.as_str()]));
                        usage();
                    }
                }
            }
            other => {
                eprintln_safe!("{}", catalog::tf("opt_unknown", &[&(other)]));
                usage();
            }
        }
        i += 1;
    }
    // Interacción --delay-ms / --latency : la banda superior
    // (T4) es SIEMPRE el umbral de retardo. Con --delay-ms se reemplaza T4;
    // sin él, T4 define el retardo. `--latency off` deja el umbral único sin bandas.
    if let Some(b) = o.bands {
        if delay_given {
            if o.delay_ms <= b[2] {
                eprintln_safe!("{}", catalog::tf("delay_below_t3", &[&(o.delay_ms), &(b[2])]));
                std::process::exit(2);
            }
            o.bands = Some([b[0], b[1], b[2], o.delay_ms]);
        } else {
            o.delay_ms = b[3];
        }
    }
    // por defecto el id de registros sigue al número de unidad
    // crudo (`--raw N` ⇒ DISK N), salvo `--id` explícito. Antes el orden de
    // los argumentos importaba y el menú no lo aplicaba (informe de campo:
    // rdisk2 escribía DISK1.LOG).
    if o.raw.is_some() && !o.id_explicit {
        o.id = o.raw.unwrap();
    }
    o
}

/// Permission note only when the error is a permission error (not for
/// ioctl/medium failures, which already carry their own cause).
fn perm_note(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        catalog::t("perm_root")
    } else {
        String::new()
    }
}

/// Opens the destination per the options. Returns (label, optional raw
/// path, source). The raw path only exists for device destinations (needed
/// by smartctl).
pub(crate) fn open_target(
    o: &CommonOpts,
    write: bool,
) -> Result<(String, Option<PathBuf>, Box<dyn SectorSource>), (String, ExitCode)> {
    if let Some(n) = o.raw {
        let name = RawDisk::native_name(n);
        return match RawDisk::open(Path::new(&name), write) {
            Ok(s) => Ok((name.clone(), Some(PathBuf::from(&name)), Box::new(s))),
            Err(e) => Err((
                catalog::tf("open_err_named", &[&(name), &(e), &(perm_note(&e))]),
                ExitCode::from(1),
            )),
        };
    }
    if let Some(p) = &o.dev {
        return match RawDisk::open(p, write) {
            Ok(s) => Ok((p.display().to_string(), Some(p.clone()), Box::new(s))),
            Err(e) => Err((
                catalog::tf("open_err_path_note", &[&(p.display()), &(e), &(perm_note(&e))]),
                ExitCode::from(1),
            )),
        };
    }
    if let Some(p) = &o.image {
        let opened = if write {
            FileImage::open_rw(p)
        } else {
            FileImage::open_ro(p)
        };
        return match opened {
            Ok(s) => Ok((p.display().to_string(), None, Box::new(s))),
            Err(e) => Err((catalog::tf("open_err_path", &[&(p.display()), &(e)]), ExitCode::from(2))),
        };
    }
    Err((catalog::t("needs_image_or_raw"), ExitCode::from(2)))
}

/// Factory of independent readers for the parallel scan: reopens the same
/// target read-only (image: `open_ro`; raw: a plain read open — the scan
/// never writes, so it does not request the exclusive access `--raw` reserves
/// for passes with writing).
fn parallel_opener(
    o: &CommonOpts,
) -> impl Fn() -> std::io::Result<Box<dyn SectorSource>> + Send + Sync + 'static {
    let image = o.image.clone();
    let raw = o.raw;
    let dev = o.dev.clone();
    move || {
        if let Some(n) = raw {
            let name = RawDisk::native_name(n);
            return RawDisk::open(std::path::Path::new(&name), false)
                .map(|s| Box::new(s) as Box<dyn SectorSource>);
        }
        if let Some(p) = &dev {
            return RawDisk::open(p, false).map(|s| Box::new(s) as Box<dyn SectorSource>);
        }
        if let Some(p) = &image {
            return FileImage::open_ro(p).map(|s| Box::new(s) as Box<dyn SectorSource>);
        }
        Err(std::io::Error::other(catalog::t("no_scan_target")))
    }
}

/// Effective [start, end) range validated against the real size.
fn resolve_range(src: &dyn SectorSource, o: &CommonOpts) -> Result<(u32, u32), ExitCode> {    let total = src.sector_count();
    let total32 = total.min(u32::MAX as u64) as u32;
    let end = o.end.unwrap_or(total32).min(total32);
    if o.start >= end {
        eprintln_safe!("{}", catalog::tf("range_empty", &[&(o.start), &(end), &(total)]));
        return Err(ExitCode::from(1));
    }
    Ok((o.start, end))
}

/// Command-line entry point: the bin target only calls this. Installs the
/// clean-abort signals (Ctrl+C/kill finish the pass with its partial record
/// and checkpoint instead of killing the process), then dispatches the
/// subcommands; a bare startup opens the interactive menu. Exit codes: 0
/// success, 1 runtime failure, 2 bad usage.
pub fn run_cli() -> ExitCode {
    // Ctrl+C / kill abortan la pasada de forma limpia (registro parcial +
    // checkpoint), no matan el proceso dejando el progreso obsoleto.
    catalog::init_env();
    tui::install_signals();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        // Arranque pelado: abre el menú interactivo (la herramienta se maneja
        // principalmente por él; equivale a `regrow menu`). La ayuda para
        // scripting o modo por lotes sigue en `regrow --help`.
        // Equivalencia REAL (campo A1, 2026-12-03): pasar directo al renderer
        // de texto rompía la promesa del verbo `menu` — la capacidad de la
        // terminal la decide `run_menu`, no el atajo.
        println_safe!("{}", version_line());
        return run_menu(&parse_common(&[]));
    }
    match args[0].as_str() {
        "--version" | "-V" | "version" => {
            println_safe!("{}", version_line());
            ExitCode::SUCCESS
        }
        "menu" => run_menu(&parse_common(&args[1..])),
        "smart" => cli_smart(&args[1..]),
        "selftest" => cli_selftest(&args[1..]),
        "sanitize" => cli_sanitize(&args[1..]),
        "rescue" => cli_rescue(&parse_common(&args[1..])),
        "clone" => cli_clone(&parse_common(&args[1..])),
        "surfmap" => cli_surfmap(&parse_common(&args[1..])),
        "maps" => mapops::cli_maps(&args[1..]),
        "fs" => fsops::cli_fs(&args[1..]),
        "recover" => recover::cli_recover(&args[1..]),
        "fix" => fix::cli_fix(&args[1..]),
        "prescan" => cli_prescan(&parse_common(&args[1..])),
        "speedtest" => cli_speedtest(&parse_common(&args[1..])),
        "scan" => cli_pass(&parse_common(&args[1..]), RunMode::Scan),
        "repair" => cli_pass(&parse_common(&args[1..]), RunMode::Repair),
        "refresh" => cli_pass(&parse_common(&args[1..]), RunMode::Refresh),
        "regenerate" => cli_pass(&parse_common(&args[1..]), RunMode::Regenerate),
        "testwrite" => cli_pass(&parse_common(&args[1..]), RunMode::TestWrite),
        _ => usage(),
    }
}

/// Read-only ATA forensics (IDENTIFY + READ NATIVE MAX(48)) for the
/// headers. `compacto`: one line (scan/repair); detailed: full block (smart
/// verb). A None means “this node does not count”, not “the disk is bad”.
pub(crate) fn ata_forensics_lines(src: &dyn SectorSource, compacto: bool) -> Vec<String> {
    let Some(f) = src.ata_forensics() else {
        return Vec::new();
    };
    let id = &f.identity;
    let unk = catalog::t("ata_unknown");
    let model = if id.model.is_empty() { unk.clone() } else { id.model.clone() };
    let user = crate::ata::user_sectors(id);
    let nat_total = f.native_max.map(|m| m + 1);
    let hpa_txt = match (nat_total, user, f.hpa_active) {
        (Some(n), Some(u), Some(true)) => catalog::tf("hpa_active", &[&(n), &(u), &(f.hpa_hidden.unwrap_or(0))]),
        (Some(n), Some(u), _) => catalog::tf("hpa_user_native", &[&(u), &(n)]),
        (Some(n), None, Some(true)) => catalog::tf("hpa_native_undeclared", &[&(n)]),
        (Some(n), None, _) => catalog::tf("hpa_native", &[&(n)]),
        (None, Some(u), _) => catalog::tf("hpa_user_max_undeclared", &[&(u)]),
        (None, None, _) => catalog::t("hpa_none"),
    };
    let mut feats: Vec<&str> = Vec::new();
    if id.hpa_supported {
        feats.push("HPA");
    }
    if id.dco_supported {
        feats.push("DCO");
    }
    if id.aam_supported {
        feats.push("AAM");
    }
    if id.apm_supported {
        feats.push("APM");
    }
    if compacto {
        return vec![catalog::tf("ata_forensic", &[&(model), &(hpa_txt), &(if feats.is_empty() {
                String::new()
            } else {
                catalog::tf("ata_sets", &[&(feats.join("/"))])
            })])];
    }
    let mut out = vec![catalog::tf("ata_ident", &[&(model), &(if id.firmware.is_empty() { unk.clone() } else { id.firmware.clone() })])];
    out.push(catalog::tf("ata_capacity", &[&(hpa_txt)]));
    if !feats.is_empty() {
        out.push(catalog::tf("ata_sets_list", &[&(feats.join(", "))]));
    }
    if let Some(a) = id.aam_recommended {
        out.push(catalog::tf("ata_acoustic", &[&(a)]));
    }
    out.push(catalog::t("ata_note_readonly"));
    out
}

fn run_menu(o: &CommonOpts) -> ExitCode {
    #[cfg(feature = "ui")]
    {
        ui::menu_entry(o)
    }
    #[cfg(not(feature = "ui"))]
    {
        menucore::render_text::run(o)
    }
}

pub(crate) fn cli_smart(args: &[String]) -> ExitCode {
    let o = parse_common(args);
    let (_label, dev, src) = match open_target(&o, false) {
        Ok(v) => v,
        Err((msg, code)) => {
            eprintln_safe!("{msg}");
            return code;
        }
    };
    let Some(dev) = dev else {
        eprintln_safe!("{}", catalog::t("smart_needs_device"));
        return ExitCode::from(2);
    };
    let smart_ok = match smart_query(&dev) {
        Ok(info) => {
            print_status(&info, &dev.display().to_string());
            true
        }
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("smart_query_err", &[&(dev.display()), &(e)]));
            false
        }
    };
    let forense = ata_forensics_lines(&*src, false);
    if !forense.is_empty() {
        for line in forense {
            println_safe!("{line}");
        }
    } else if !smart_ok {
        eprintln_safe!("{}", catalog::tf("smart_no_ata", &[&(dev.display())]));
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

pub(crate) fn cli_selftest(args: &[String]) -> ExitCode {
    let (action, rest): (String, Vec<String>) = match args.first().map(|s| s.as_str()) {
        Some(a @ ("status" | "short" | "long" | "conveyance" | "abort")) => (a.to_string(), args[1..].to_vec()),
        _ => ("status".to_string(), args.to_vec()),
    };
    let o = parse_common(&rest);
    let Some(dev) = o
        .raw
        .map(|n| PathBuf::from(RawDisk::native_name(n)))
        .or_else(|| o.dev.clone())
    else {
        eprintln_safe!("{}", catalog::t("selftest_needs_device"));
        return ExitCode::from(2);
    };
    if !smart::smart_available() {
        eprintln_safe!("{}", catalog::t("selftest_needs_smartctl"));
        return ExitCode::from(1);
    }
    match action.as_str() {
        "status" => match smart::selftest_log(&dev) {
            Ok(entries) => smart::print_selftests(&entries, &dev.display().to_string()),
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("selftest_log_err", &[&(e), &(perm_note(&e))]));
                return ExitCode::from(1);
            }
        },
        "abort" => match smart::selftest_abort(&dev) {
            Ok(true) => println_safe!("{}", catalog::tf("selftest_aborted", &[&(dev.display())])),
            Ok(false) => {
                println_safe!("{}", catalog::t("selftest_abort_rejected"));
                return ExitCode::from(1);
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("selftest_abort_err", &[&(e), &(perm_note(&e))]));
                return ExitCode::from(1);
            }
        },
        kind => match smart::selftest_start(&dev, kind) {
            Ok((true, text)) => {
                println_safe!("{}", catalog::tf("selftest_started", &[&(kind), &(dev.display())]));
                for l in text.lines().filter(|l| l.contains("Estimated") || l.contains("Duration")).take(2) {
                    println_safe!("  {l}");
                }
                println_safe!("{}", catalog::t("selftest_solo_note"));
                println_safe!("{}", catalog::tf("selftest_progress_cmd", &[&(dev.display())]));
            }
            Ok((false, text)) => {
                eprintln_safe!("{}", catalog::tf("selftest_start_failed", &[&(kind)]));
                for l in text.lines().take(4) {
                    eprintln_safe!("  {l}");
                }
                return ExitCode::from(1);
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("selftest_start_err", &[&(e), &(perm_note(&e))]));
                return ExitCode::from(1);
            }
        },
    }
    ExitCode::SUCCESS
}

/// Full sanitization of the physical medium, **delegated** to the system’s
/// tools: we do not reinvent the firmware mechanism — smartctl (first choice)
/// or hdparm invoke it with their guarantees. Mandatory double confirmation
/// (`--allow-data-loss` + typing SANEAR, or `--yes` in non-interactive use)
/// and never on a disk part of a mount. On macOS and Windows the delegation
/// is documented, not executed.
fn cli_sanitize(args: &[String]) -> ExitCode {
    let (mode, rest): (String, Vec<String>) = match args.first().map(|s| s.as_str()) {
        Some(m @ ("block-erase" | "block-erase-enhanced" | "crypto-erase" | "overwrite")) => {
            (m.to_string(), args[1..].to_vec())
        }
        _ => {
            eprintln_safe!("{}", catalog::t("sanitize_needs_mode"));
            return ExitCode::from(2);
        }
    };
    let o = parse_common(&rest);
    let dev: PathBuf = match (o.dev.clone(), o.raw.map(RawDisk::native_name)) {
        (Some(p), _) => p,
        (None, Some(n)) => PathBuf::from(n),
        (None, None) => {
            eprintln_safe!("{}", catalog::t("sanitize_needs_device"));
            return ExitCode::from(2);
        }
    };
    if let Some(mp) = mounted_overlap(&dev) {
        eprintln_safe!("{}", catalog::tf("sanitize_mounted", &[&(dev.display()), &(mp)]));
        return ExitCode::from(3);
    }
    if !o.allow_data_loss {
        eprintln_safe!("{}", catalog::t("sanitize_destructive"));
        return ExitCode::from(3);
    }
    if o.yes {
        // Uso no interactivo: la doble autorización son las dos banderas.
        eprintln_safe!("{}", catalog::tf("sanitize_accepted", &[&(mode), &(dev.display())]));
    } else {
        println_safe!("{}", catalog::tf("sanitize_warn", &[&(dev.display()), &(mode)]));
        println_safe!("{}", catalog::t("sanitize_word_prompt"));
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => {
                eprintln_safe!("{}", catalog::t("no_terminal_confirm"));
                return ExitCode::from(3);
            }
            Ok(_) if matches!(line.trim().to_uppercase().as_str(), "SANEAR" | "SANITIZE") => {}
            Ok(_) => {
                eprintln_safe!("{}", catalog::t("sanitize_no_confirm"));
                return ExitCode::from(3);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let exists = |cmd: &str| {
            std::process::Command::new(cmd).arg("--version").output().is_ok()
        };
        let (tool, tool_args): (String, Vec<String>) = if smart::smart_available() {
            (
                "smartctl".to_string(),
                vec![format!("--sanitize={mode}"), "--yes".to_string(), dev.display().to_string()],
            )
        } else if exists("hdparm") {
            let flag = match mode.as_str() {
                "block-erase" => "--sanitize-block-erase",
                "block-erase-enhanced" => "--sanitize-block-erase-enhanced",
                "crypto-erase" => "--sanitize-crypto-sector",
                "overwrite" => {
                    eprintln_safe!("{}", catalog::t("overwrite_needs_smartctl"));
                    return ExitCode::from(2);
                }
                _ => unreachable!(),
            };
            (
                "hdparm".to_string(),
                vec![flag.to_string(), "--yes".to_string(), dev.display().to_string()],
            )
        } else {
            eprintln_safe!("{}", catalog::t("no_ata_tool"));
            return ExitCode::from(1);
        };
        eprintln_safe!("{}", catalog::tf("sanitize_delegating", &[&(tool), &(mode), &(dev.display())]));
        match std::process::Command::new(&tool).args(&tool_args).status() {
            Ok(st) if st.success() => {
                println_safe!("{}", catalog::tf("sanitize_delegated_done", &[&(tool), &(dev.display())]));
                ExitCode::SUCCESS
            }
            Ok(st) => {
                eprintln_safe!("{}", catalog::tf("sanitize_exit_code", &[&(tool), &(st.code().unwrap_or(-1))]));
                ExitCode::from(1)
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("sanitize_exec_err", &[&(tool), &(e), &(perm_note(&e))]));
                ExitCode::from(1)
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (mode, dev);
        eprintln_safe!("{}", catalog::t("sanitize_macos"));
        ExitCode::from(3)
    }
    #[cfg(windows)]
    {
        let _ = (mode, dev);
        eprintln_safe!("{}", catalog::t("sanitize_windows"));
        ExitCode::from(3)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (mode, dev);
        eprintln_safe!("{}", catalog::t("sanitize_no_os"));
        ExitCode::from(3)
    }
}

fn cli_rescue(o: &CommonOpts) -> ExitCode {
    if o.fill_from.is_some() {
        return cli_fill(o);
    }
    if o.raw.is_none() && o.dev.is_none() {
        eprintln_safe!("{}", catalog::t("rescue_needs_source"));
        return ExitCode::from(2);
    }
    let Some(dest) = o.image.clone() else {
        eprintln_safe!("{}", catalog::t("rescue_needs_image"));
        return ExitCode::from(2);
    };
    if o.generate_map {
        if o.resume {
            eprintln_safe!("{}", catalog::t("genmap_vs_resume"));
            return ExitCode::from(2);
        }
        if o.import_map.is_some() {
            eprintln_safe!("{}", catalog::t("genmap_vs_import"));
            return ExitCode::from(2);
        }
        if !dest.exists() {
            eprintln_safe!("{}", catalog::t("genmap_needs_existing"));
            return ExitCode::from(2);
        }
    }
    let (display, dev, mut src) = match open_target(o, false) {
        Ok(v) => v,
        Err((msg, code)) => {
            eprintln_safe!("{msg}");
            return code;
        }
    };
    let total = src.sector_count();
    let total32 = total.min(u32::MAX as u64) as u32;
    let end = o.end.unwrap_or(total32).min(total32);
    if o.start >= end {
        eprintln_safe!("{}", catalog::tf("range_empty", &[&(o.start), &(end), &(total)]));
        return ExitCode::from(1);
    }

    let mut img = match rescue::prepare_image(&dest, total) {
        Ok(im) => im,
        Err(e) => {
            eprintln_safe!("error: {e}");
            return ExitCode::from(1);
        }
    };

    let map_path = o.map_path.clone().unwrap_or_else(|| {
        let mut s = dest.to_string_lossy().into_owned();
        s.push_str(".map");
        PathBuf::from(s)
    });
    let mut map = if o.generate_map {
        match rescue::generate_map_from_image(&mut img) {
            Ok(m) => {
                let (g, f, s, u) = m.stats();
                println_safe!("{}", catalog::tf("genmap_result", &[&(g), &(f + s + u)]));
                println_safe!("{}", catalog::t("genmap_warning"));
                if map_path.exists() {
                    println_safe!("{}", catalog::tf("genmap_overwrite", &[&(map_path.display())]));
                }
                m
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("genmap_err", &[&(e)]));
                return ExitCode::from(1);
            }
        }
    } else if let Some(imp) = &o.import_map {
        match mapfile::MapFile::import_text(imp, total) {
            Ok(m) => {
                let (g, _, _, _) = m.stats();
                println_safe!("{}", catalog::tf("import_map_good", &[&(imp.display()), &(g)]));
                m
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("import_map_err", &[&(e)]));
                return ExitCode::from(2);
            }
        }
    } else if map_path.exists() {
        if o.resume {
            match mapfile::MapFile::load(&map_path) {
                Ok(m) => {
                    if m.sector_count != total {
                        eprintln_safe!("{}", catalog::tf("map_domain_source", &[&(m.sector_count), &(total)]));
                        return ExitCode::from(1);
                    }
                    let (g, _, _, _) = m.stats();
                    println_safe!("{}", catalog::tf("resume_from_map", &[&(map_path.display()), &(g)]));
                    m
                }
                Err(e) => {
                    eprintln_safe!("{}", catalog::tf("read_map_err", &[&(e)]));
                    return ExitCode::from(1);
                }
            }
        } else {
            eprintln_safe!("{}", catalog::tf("map_ignored", &[&(map_path.display())]));
            mapfile::MapFile::new(total)
        }
    } else {
        mapfile::MapFile::new(total)
    };

    if o.requeue {
        let n = map.requeue_scraped();
        println_safe!("{}", catalog::tf("requeue_note", &[&(n)]));
    }
    if let Some(h) = import_scraped_hint(&map, o.import_map.is_some(), o.requeue) {
        eprintln_safe!("{}", h);
    }
    println_safe!("{}", catalog::tf("rescue_start", &[&(display), &(total), &(o.start), &(end), &(dest.display()), &(map_path.display())]));
    let ropts = rescue::RescueOptions {
        start: o.start as u64,
        end: end as u64,
        block: o.block.max(1),
        retries: o.retries.max(1),
        reverse: o.reverse,
        save_every_ops: rescue::RESCUE_SAVE_EVERY_OPS,
        retry_wait: Duration::from_secs(o.retry_wait),
        max_temp: o.max_temp,
        device: dev.clone(),
        backup: if o.no_backup {
            None
        } else {
            Some(o.backup_file.clone().unwrap_or_else(|| {
                let mut s = dest.to_string_lossy().into_owned();
                s.push_str(".respaldo");
                PathBuf::from(s)
            }))
        },
        rate_limit: o.rate_limit,
        min_read_rate: o.min_read_rate,
        max_error_rate: o.max_error_rate,
        preview_lines: o.preview.unwrap_or(0),
        verify_dest: false, // rescue escribe en una imagen de archivo
        skip_adaptive: o.skip_adaptive,
    };
    match &ropts.backup {
        Some(p) => println_safe!("{}", catalog::tf("backup_sector_note", &[&(p.display())])),
        None => println_safe!("{}", catalog::t("no_backup_warn")),
    }
    if o.skip_adaptive {
        println_safe!("{}", catalog::t("skip_adaptive_full"));
    }
    let mut rates_log: Option<fs::File> = o.log_rates.as_ref().and_then(|p| {
        match fs::OpenOptions::new().create(true).append(true).open(p) {
            Ok(mut f) => {
                if f.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
                    let _ = writeln!(f, "# segundos sector buenos pendientes bloques_ok bloques_err KiBps");
                }
                Some(f)
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("rates_log_err", &[&(p.display()), &(e)]));
                None
            }
        }
    });
    let t0 = Instant::now();
    let mut last_line = Instant::now();
    let rep = match rescue::run_rescue(&mut *src, &mut img, &mut map, &ropts, &map_path, |p: &rescue::Progress| {
        if last_line.elapsed().as_secs() >= 30 {
            last_line = Instant::now();
            let rate_kibs =
                p.copied_bytes as f64 / (t0.elapsed().as_secs().max(1) as f64) / 1024.0;
            println_safe!("{}", catalog::tf("rescue_progress", &[&(p.phase.label()), &(p.cur), &(p.good), &(p.pending), &(p.blocks_ok), &(p.block_errors), &format!("{:.0}", rate_kibs), &(if p.slow_deferred > 0 { catalog::tf("slow_frag", &[&(p.slow_deferred)]) } else { String::new() }), &(format_hms(t0.elapsed().as_secs()))]));
            if let Some((lba, data)) = &p.preview {
                print_safe!("{}", hex_preview(*lba, data, o.preview.unwrap_or(3)));
            }
            if let Some(f) = &mut rates_log {
                let _ = writeln!(
                    f,
                    "{} {} {} {} {} {} {:.1}",
                    t0.elapsed().as_secs(),
                    p.cur,
                    p.good,
                    p.pending,
                    p.blocks_ok,
                    p.block_errors,
                    rate_kibs
                );
                let _ = f.flush();
            }
        }
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("rescue_err", &[&(e)]));
            if e.kind() == std::io::ErrorKind::Interrupted {
                eprintln_safe!("{}", catalog::tf("map_saved_resume", &[&(map_path.display())]));
            }
            return ExitCode::from(1);
        }
    };
    if let Some(x) = &o.export_map {
        match map.export_text(x) {
            Ok(()) => println_safe!("{}", catalog::tf("map_exported", &[&(x.display())])),
            Err(e) => eprintln_safe!("{}", catalog::tf("map_export_err", &[&(e)])),
        }
    }
    println_safe!("{}", catalog::tf("rescue_done", &[&(format_hms(rep.seconds))]));
    println_safe!("{}", catalog::tf("rescue_counts", &[&(rep.good), &(rep.failed), &(rep.scraped), &(rep.untried)]));
    if rep.slow_deferred > 0 {
        println_safe!("{}", catalog::tf("slow_deferred_line", &[&(rep.slow_deferred)]));
    }
    if rep.adaptive_leaps > 0 {
        println_safe!("{}", catalog::tf("adaptive_leaps_line", &[&(rep.adaptive_leaps)]));
    }
    if rep.failed + rep.scraped + rep.untried > 0 {
        println_safe!("{}", catalog::tf("rescue_pending", &[&(map_path.display())]));
    }
    ExitCode::SUCCESS
}

/// Opens the `clone` source: a block node opens as a raw read-only disk;
/// a plain file, as an image. On Windows only the `\\.\` prefix designates a
/// device.
fn open_clone_source(path: &Path) -> Result<(Box<dyn SectorSource>, Option<PathBuf>), String> {
    #[cfg(windows)]
    let is_device = path.display().to_string().starts_with("\\\\.\\");
    #[cfg(not(windows))]
    let is_device = {
        use std::os::unix::fs::FileTypeExt;
        matches!(fs::metadata(path), Ok(m) if m.file_type().is_block_device())
    };
    if is_device {
        return match RawDisk::open(path, false) {
            Ok(s) => Ok((Box::new(s), Some(path.to_path_buf()))),
            Err(e) => Err(catalog::tf("open_err_path_note", &[&(path.display()), &(e), &(perm_note(&e))])),
        };
    }
    match FileImage::open_ro(path) {
        Ok(s) => Ok((Box::new(s), None)),
        Err(e) => Err(catalog::tf("open_err_path", &[&(path.display()), &(e)])),
    }
}

/// Do source and destination point at the same physical disk? Same node
/// after links, or a partition of the source disk: in both cases “clone”
/// would be a destructive self-copy. Only compared between devices (an image
/// is never “the same disk” as a node).
fn same_device(a: &Path, b: &Path) -> bool {
    let key = |p: &Path| disk_key(&p.to_string_lossy());
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb || key(&ca) == key(&cb),
        _ => key(a) == key(b),
    }
}

/// `clone`: copies sector by sector a SOURCE (image or raw disk) onto a
/// raw DESTINATION, with the rescue phases and the resumable mapfile — the
/// ddrescue way of “putting the data back on a disk” (e.g. dumping the
/// rescued image onto a replacement disk, or disk to disk). The destination
/// gets NO sidecar: backing up what was there is `rescue`’s job. Mandatory
/// destructive double confirmation.
fn cli_clone(o: &CommonOpts) -> ExitCode {
    let Some(from) = o.from.clone() else {
        eprintln_safe!("{}", catalog::t("clone_needs_from"));
        return ExitCode::from(2);
    };
    if o.raw.is_none() && o.dev.is_none() {
        eprintln_safe!("{}", catalog::t("clone_needs_dest"));
        return ExitCode::from(2);
    }
    if o.image.is_some() {
        eprintln_safe!("{}", catalog::t("clone_pos_path"));
        return ExitCode::from(2);
    }
    if o.backup_file.is_some() || !o.no_backup {
        eprintln_safe!("{}", catalog::t("clone_no_backup"));
        return ExitCode::from(2);
    }
    let (mut src, src_dev) = match open_clone_source(&from) {
        Ok(v) => v,
        Err(msg) => {
            eprintln_safe!("{msg}");
            return ExitCode::from(1);
        }
    };
    let total = src.sector_count();
    let total32 = total.min(u32::MAX as u64) as u32;
    let end = o.end.unwrap_or(total32).min(total32);
    if o.start >= end {
        eprintln_safe!("{}", catalog::tf("range_empty_source", &[&(o.start), &(end), &(total)]));
        return ExitCode::from(1);
    }

    // Puerta de identidad ANTES de abrir nada en escritura.
    let dst_name = o
        .dev
        .clone()
        .unwrap_or_else(|| PathBuf::from(RawDisk::native_name(o.raw.unwrap_or_default())));
    if same_device(&from, &dst_name) {
        eprintln_safe!("{}", catalog::tf("clone_same_disk", &[&(from.display()), &(dst_name.display())]));
        return ExitCode::from(2);
    }
    if disk_key(&dst_name.to_string_lossy()).starts_with("loop") {
        eprintln_safe!("{}", catalog::t("clone_loop_device"));
    }

    // Destino: disco crudo en escritura (la capa aplica la puerta de montaje,
    // O_EXCL y la lectura de solo-lectura si el nodo está protegido).
    let (dst_label, dst_dev, mut dst) = match open_target(&o, true) {
        Ok(v) => v,
        Err((msg, code)) => {
            eprintln_safe!("{msg}");
            return code;
        }
    };
    // Puerta de tamaño: los offsets del clonado son los LBAs del origen; el
    // destino debe cubrir el rango (un destino más pequeño que el origen solo
    // vale recortando con --end).
    if dst.sector_count() < end as u64 {
        eprintln_safe!("{}", catalog::tf("clone_dst_small", &[&(dst_label), &(dst.sector_count()), &(end), &(dst.sector_count())]));
        return ExitCode::from(2);
    }

    // Confirmación destructiva doble (misma filosofía que sanitize).
    if !o.allow_data_loss {
        eprintln_safe!("{}", catalog::tf("clone_overwrite", &[&(dst_label), &(end)]));
        return ExitCode::from(3);
    }
    if o.yes {
        eprintln_safe!("{}", catalog::tf("clone_accepted", &[&(dst_label)]));
    } else {
        println_safe!("{}", catalog::tf("clone_warn", &[&(from.display()), &(dst_label), &(o.start), &(end)]));
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => {
                eprintln_safe!("{}", catalog::t("no_terminal_confirm"));
                return ExitCode::from(3);
            }
            Ok(_) if matches!(line.trim().to_uppercase().as_str(), "CLONAR" | "CLONE") => {}
            Ok(_) => {
                eprintln_safe!("{}", catalog::t("clone_no_confirm"));
                return ExitCode::from(3);
            }
        }
    }

    // Mapfile: dominio = sectores del origen; reanudación igual que rescue.
    let map_path = o.map_path.clone().unwrap_or_else(|| {
        let name = from
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "origen".to_string());
        PathBuf::from(format!("{name}.clone.map"))
    });
    let mut map = if let Some(imp) = &o.import_map {
        match mapfile::MapFile::import_text(imp, total) {
            Ok(m) => {
                let (g, _, _, _) = m.stats();
                println_safe!("{}", catalog::tf("import_map_good", &[&(imp.display()), &(g)]));
                m
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("import_map_err", &[&(e)]));
                return ExitCode::from(2);
            }
        }
    } else if map_path.exists() {
        if o.resume {
            match mapfile::MapFile::load(&map_path) {
                Ok(m) => {
                    if m.sector_count != total {
                        eprintln_safe!("{}", catalog::tf("map_domain_source", &[&(m.sector_count), &(total)]));
                        return ExitCode::from(1);
                    }
                    let (g, _, _, _) = m.stats();
                    println_safe!("{}", catalog::tf("clone_resume", &[&(map_path.display()), &(g)]));
                    m
                }
                Err(e) => {
                    eprintln_safe!("{}", catalog::tf("read_map_err", &[&(e)]));
                    return ExitCode::from(1);
                }
            }
        } else {
            eprintln_safe!("{}", catalog::tf("map_ignored", &[&(map_path.display())]));
            mapfile::MapFile::new(total)
        }
    } else {
        mapfile::MapFile::new(total)
    };
    if o.requeue {
        let n = map.requeue_scraped();
        println_safe!("{}", catalog::tf("requeue_note", &[&(n)]));
    }
    if let Some(h) = import_scraped_hint(&map, o.import_map.is_some(), o.requeue) {
        eprintln_safe!("{}", h);
    }

    println_safe!("{}", catalog::tf("clone_start", &[&(from.display()), &(dst_label), &(o.start), &(end), &(total), &(dst.sector_count()), &(src.media().label()), &(if dst.sector_count() < total {
            catalog::tf("clone_tail_note", &[&(total - dst.sector_count())])
        } else {
            String::new()
        })]));
    if o.verify {
        println_safe!("{}", catalog::t("clone_verify_note"));
    }
    for line in ata_forensics_lines(&*dst, true) {
        println_safe!("{line}");
    }
    println_safe!("{}", catalog::tf("clone_no_dst_backup", &[&(dst_label)]));
    if o.skip_adaptive {
        println_safe!("{}", catalog::t("skip_adaptive_short"));
    }

    let ropts = rescue::RescueOptions {
        start: o.start as u64,
        end: end as u64,
        block: o.block.max(1),
        retries: o.retries.max(1),
        reverse: o.reverse,
        save_every_ops: rescue::RESCUE_SAVE_EVERY_OPS,
        retry_wait: Duration::from_secs(o.retry_wait),
        max_temp: o.max_temp,
        device: src_dev.or_else(|| dst_dev.clone()),
        backup: None,
        rate_limit: o.rate_limit,
        min_read_rate: o.min_read_rate,
        max_error_rate: o.max_error_rate,
        preview_lines: o.preview.unwrap_or(0),
        verify_dest: o.verify,
        skip_adaptive: o.skip_adaptive,
    };
    let mut rates_log: Option<fs::File> = o.log_rates.as_ref().and_then(|p| {
        match fs::OpenOptions::new().create(true).append(true).open(p) {
            Ok(mut f) => {
                if f.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
                    let _ = writeln!(f, "# segundos sector buenos pendientes bloques_ok bloques_err KiBps");
                }
                Some(f)
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("rates_log_err", &[&(p.display()), &(e)]));
                None
            }
        }
    });
    let t0 = Instant::now();
    let mut last_line = Instant::now();
    let rep = match rescue::run_rescue(&mut *src, &mut *dst, &mut map, &ropts, &map_path, |p: &rescue::Progress| {
        if last_line.elapsed().as_secs() >= 30 {
            last_line = Instant::now();
            let rate_kibs =
                p.copied_bytes as f64 / (t0.elapsed().as_secs().max(1) as f64) / 1024.0;
            println_safe!("{}", catalog::tf("rescue_progress", &[&(p.phase.label()), &(p.cur), &(p.good), &(p.pending), &(p.blocks_ok), &(p.block_errors), &format!("{:.0}", rate_kibs), &(if p.slow_deferred > 0 { catalog::tf("slow_frag", &[&(p.slow_deferred)]) } else { String::new() }), &(format_hms(t0.elapsed().as_secs()))]));
            if let Some(f) = &mut rates_log {
                let _ = writeln!(
                    f,
                    "{} {} {} {} {} {} {:.1}",
                    t0.elapsed().as_secs(),
                    p.cur,
                    p.good,
                    p.pending,
                    p.blocks_ok,
                    p.block_errors,
                    rate_kibs
                );
                let _ = f.flush();
            }
        }
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("clone_err", &[&(e)]));
            if e.kind() == std::io::ErrorKind::Interrupted {
                eprintln_safe!("{}", catalog::tf("clone_map_saved", &[&(map_path.display())]));
            }
            return ExitCode::from(1);
        }
    };
    if let Some(x) = &o.export_map {
        match map.export_text(x) {
            Ok(()) => println_safe!("{}", catalog::tf("map_exported", &[&(x.display())])),
            Err(e) => eprintln_safe!("{}", catalog::tf("map_export_err", &[&(e)])),
        }
    }
    println_safe!("{}", catalog::tf("clone_done", &[&(format_hms(rep.seconds))]));
    println_safe!("{}", catalog::tf("clone_counts", &[&(rep.good), &(rep.failed), &(rep.scraped), &(rep.untried)]));
    if rep.failed + rep.scraped + rep.untried > 0 {
        if rep.adaptive_leaps > 0 {
            println_safe!("{}", catalog::tf("adaptive_leaps_line", &[&(rep.adaptive_leaps)]));
        }
        println_safe!("{}", catalog::tf("clone_pending", &[&(map_path.display())]));
    }
    ExitCode::SUCCESS
}

/// `rescue --fill-from`: additive fill of an image’s pending gaps from a
/// second copy of the source (the “donor”). Non-destructive on disks: these
/// are two files. The domain is set by the existing image (or `--sectors` to
/// create it sparse). The image never receives a byte that did not come from
/// the donor, and only at positions pending in the destination map.
fn cli_fill(o: &CommonOpts) -> ExitCode {
    let Some(donor_path) = o.fill_from.clone() else {
        return ExitCode::from(2);
    };
    let Some(dest) = o.image.clone() else {
        eprintln_safe!("{}", catalog::t("fill_needs_image"));
        return ExitCode::from(2);
    };
    let sec = source::SECTOR_SIZE as u64;
    let total: u64 = if dest.exists() {
        match fs::metadata(&dest) {
            Ok(m) if m.len() % sec == 0 => m.len() / sec,
            Ok(m) => {
                eprintln_safe!("{}", catalog::tf("fill_not_multiple", &[&(dest.display()), &(m.len())]));
                return ExitCode::from(1);
            }
            Err(e) => {
                eprintln_safe!("error: {e}");
                return ExitCode::from(1);
            }
        }
    } else {
        match o.sectors {
            Some(n) if n > 0 => n,
            _ => {
                eprintln_safe!("{}", catalog::t("fill_no_image"));
                return ExitCode::from(2);
            }
        }
    };
    let mut img = match rescue::prepare_image(&dest, total) {
        Ok(im) => im,
        Err(e) => {
            eprintln_safe!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let mut donor = match FileImage::open_ro(&donor_path) {
        Ok(d) => d,
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("fill_donor_open", &[&(donor_path.display()), &(e)]));
            return ExitCode::from(2);
        }
    };
    let donor_total = donor.sector_count();

    // Mapa destino: import de texto ajeno, el propio existente (el relleno es
    // aditivo por diseño: se respeta siempre), o todo pendiente (imagen nueva).
    let map_path = o.map_path.clone().unwrap_or_else(|| {
        let mut s = dest.to_string_lossy().into_owned();
        s.push_str(".map");
        PathBuf::from(s)
    });
    let mut map = if let Some(imp) = &o.import_map {
        match mapfile::MapFile::import_text(imp, total) {
            Ok(m) => {
                let (g, f, s, u) = m.stats();
                println_safe!("{}", catalog::tf("fill_import", &[&(imp.display()), &(g), &(f + s + u)]));
                m
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("import_map_err", &[&(e)]));
                return ExitCode::from(2);
            }
        }
    } else if map_path.exists() {
        match mapfile::MapFile::load(&map_path) {
            Ok(m) => {
                if m.sector_count != total {
                    eprintln_safe!("{}", catalog::tf("map_domain_image", &[&(m.sector_count), &(total)]));
                    return ExitCode::from(1);
                }
                let (g, f, s, u) = m.stats();
                println_safe!("{}", catalog::tf("fill_using_map", &[&(map_path.display()), &(g), &(f + s + u)]));
                m
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("read_map_err", &[&(e)]));
                return ExitCode::from(1);
            }
        }
    } else {
        mapfile::MapFile::new(total)
    };

    // Mapa del donante: binario propio (RGROWMP1) o de texto estilo ddrescue.
    let dmap = match &o.donor_map {
        Some(dp) => match mapfile::MapFile::load(dp)
            .or_else(|_| mapfile::MapFile::import_text(dp, total))
        {
            Ok(m) => {
                let (g, _, _, _) = m.stats();
                println_safe!("{}", catalog::tf("donor_map_note", &[&(dp.display()), &(g)]));
                Some(m)
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("donor_map_err", &[&(e)]));
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    let total32 = total.min(u32::MAX as u64) as u32;
    let start = o.start;
    let end = o.end.unwrap_or(total32).min(total32);
    if start >= end {
        eprintln_safe!("{}", catalog::tf("range_empty_total", &[&(start), &(end), &(total32)]));
        return ExitCode::from(1);
    }

    println_safe!("{}", catalog::tf("fill_start", &[&(dest.display()), &(total), &(donor_path.display()), &(donor_total), &(start), &(end), &(map_path.display())]));
    if donor_total < total {
        println_safe!("{}", catalog::tf("donor_short", &[&(donor_total)]));
    }
    if dmap.is_none() {
        println_safe!("{}", catalog::t("donor_no_map"));
    }
    let backup_path = if o.no_backup {
        None
    } else {
        Some(o.backup_file.clone().unwrap_or_else(|| {
            let mut s = dest.to_string_lossy().into_owned();
            s.push_str(".respaldo");
            PathBuf::from(s)
        }))
    };
    match &backup_path {
        Some(p) => println_safe!("{}", catalog::tf("fill_backup", &[&(p.display())])),
        None => println_safe!("{}", catalog::t("fill_no_backup")),
    }

    let fopts = fill::FillOptions {
        start: start as u64,
        end: end as u64,
        block: o.block.max(1),
        allow_zeros: o.allow_zeros,
        backup: backup_path,
        save_every_ops: fill::FILL_SAVE_EVERY_OPS,
    };
    let t0 = Instant::now();
    let mut last_line = Instant::now();
    let rep = match fill::run_fill(
        &mut donor,
        &mut img,
        &mut map,
        dmap.as_ref(),
        &fopts,
        &map_path,
        |p: &fill::FillProgress| {
            if last_line.elapsed().as_secs() >= 30 {
                last_line = Instant::now();
                println_safe!("{}", catalog::tf("fill_progress", &[&(p.cur), &(p.filled), &(p.zero_skipped), &(p.donor_missing), &(p.pending), &(format_hms(t0.elapsed().as_secs()))]));
            }
        },
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("fill_err", &[&(e)]));
            if e.kind() == std::io::ErrorKind::Interrupted {
                eprintln_safe!("{}", catalog::tf("fill_map_saved", &[&(map_path.display())]));
            }
            return ExitCode::from(1);
        }
    };
    if let Some(x) = &o.export_map {
        match map.export_text(x) {
            Ok(()) => println_safe!("{}", catalog::tf("map_exported", &[&(x.display())])),
            Err(e) => eprintln_safe!("{}", catalog::tf("map_export_err", &[&(e)])),
        }
    }
    println_safe!("{}", catalog::tf("fill_done", &[&(format_hms(rep.seconds))]));
    println_safe!("{}", catalog::tf("fill_counts", &[&(rep.filled), &(rep.zero_skipped), &(rep.donor_missing), &(rep.donor_errors)]));
    let (g, f, s, u) = map.stats();
    println_safe!("{}", catalog::tf("fill_image_now", &[&(g), &(f + s + u)]));
    ExitCode::SUCCESS
}

fn cli_surfmap(o: &CommonOpts) -> ExitCode {
    // Con --import-map el mapa se dibuja desde un mapfile de texto (propio o
    // de ddrescue) en lugar del registro DISKn.LOG: es el estado completo del
    // rescate — verde a salvo, rojo/naranja dominio pendiente.
    if let Some(mp) = &o.import_map {
        let total = match o.sectors {
            Some(t) => t,
            None => {
                eprintln_safe!("{}", catalog::t("import_needs_sectors"));
                return ExitCode::from(2);
            }
        };
        let map = match mapfile::MapFile::import_text(mp, total) {
            Ok(m) => m,
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("import_map_err", &[&(e)]));
                return ExitCode::from(2);
            }
        };
        let from = o.start as u64;
        let to = o.end.map(|e| e as u64).unwrap_or(total);
        let html = match surfmap::render_mapfile(&map, o.cells, from, to) {
            Ok(h) => h,
            Err(e) => {
                eprintln_safe!("{e}");
                return ExitCode::from(1);
            }
        };
        let out = o.out_path.clone().unwrap_or_else(|| {
            let mut s = mp.to_string_lossy().into_owned();
            s.push_str(".surfmap.html");
            PathBuf::from(s)
        });
        if let Err(e) = std::fs::write(&out, html.as_bytes()) {
            eprintln_safe!("{}", catalog::tf("write_err", &[&(out.display()), &(e)]));
            return ExitCode::from(1);
        }
        println_safe!("{}", catalog::tf("rescue_state_written", &[&(out.display())]));
        return ExitCode::SUCCESS;
    }
    let total = match o.sectors {
        Some(t) => t,
        None => match load_pending(&o.log_dir, o.id) {
            Ok(Some(cp)) => cp.end as u64,
            Ok(None) => {
                eprintln_safe!("{}", catalog::tf("no_sectors_no_checkpoint", &[&(o.id)]));
                return ExitCode::from(2);
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("checkpoint_read_err", &[&(e)]));
                return ExitCode::from(1);
            }
        },
    };
    match surfmap::write_surfmap(&o.log_dir, o.id, total, o.cells, o.out_path.as_deref()) {
        Ok(p) => {
            println_safe!("{}", catalog::tf("surfmap_written", &[&(p.display())]));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln_safe!("{e}");
            ExitCode::from(1)
        }
    }
}

/// How `--verify` translates in practice for this backend: direct firmware
/// verification (ATA READ VERIFY, Linux on a whole-disk node) or degradation
/// to normal reads. A “not supported” is never logged as a damaged sector.
fn verify_note(o: &CommonOpts, src: &dyn SectorSource) -> String {
    if !o.verify {
        return String::new();
    }
    if src.supports_direct_verify() {
        catalog::t("verify_direct_frag")
    } else {
        catalog::t("verify_degrade_frag")
    }
}

/// Medium RPM from SMART, to give context to the `--seek` figures (8 ms is
/// an excellent seek at 5400 rpm and a decent one at 7200). Where there is no
/// smartctl or the node does not answer SMART, it simply is not shown:
/// absence of information, never an error.
fn rotation_note(dev: Option<&Path>) -> String {
    let Some(d) = dev else {
        return String::new();
    };
    if !smart::smart_available() {
        return String::new();
    }
    match smart::query(d) {
        Ok(info) => match info.rotation_rate.as_deref() {
            Some(r) => catalog::tf("smart_rotation_frag", &[&(r)]),
            None => String::new(),
        },
        Err(_) => String::new(),
    }
}

fn cli_prescan(o: &CommonOpts) -> ExitCode {
    let (label, _dev, mut src) = match open_target(o, false) {
        Ok(v) => v,
        Err((msg, code)) => {
            eprintln_safe!("{msg}");
            return code;
        }
    };
    let (start, end) = match resolve_range(&*src, o) {
        Ok(v) => v,
        Err(c) => return c,
    };
    // Sondeo con el primer sector (comando no-data inocuo) para que la
    // cabecera refleje la realidad: hay nodos que responden a la consulta
    // de versión pero rechazan la orden real — el sondeo los apaga aquí.
    if o.verify && src.supports_direct_verify() {
        let _ = src.verify_chunk(start as u64, 1, Duration::from_secs(o.timeout_secs));
    }
    println_safe!("{}", catalog::tf("prescan_head", &[&(label), &(src.sector_count()), &(src.media().label()), &(start), &(end), &(verify_note(o, &*src))]));

    let mut last_bar = String::new();
    let mut hooks = RunHooks::empty();
    let t_start = Instant::now();
    // Umbrales coherentes con el motor: delay = banda T4 .
    let mut eo = EngineOptions::new(RunMode::Scan, start, end);
    eo.set_bands(o.bands);
    eo.verify = o.verify;
    eo.bulk = o.bulk;
    eo.prefetch = !o.no_prefetch;
    eo.op_timeout = Duration::from_secs(o.timeout_secs);
    eo.delay = Duration::from_millis(o.delay_ms);
    let pre = prescan(
        &mut *src,
        &eo,
        &mut hooks,
        |cells: &[Cell; GRID_CELLS]| {
            let bar: String = cells.iter().map(|c| c.glyph()).collect();
            if bar != last_bar {
                last_bar = bar.clone();
                let _ = write!(std::io::stdout(), "\r|{bar}|");
                let _ = std::io::stdout().flush();
            }
        },
    );
    let _ = writeln!(std::io::stdout());

    let unreadable = pre.problems.iter().filter(|(_, k)| matches!(k, ProblemKind::Unreadable)).count();
    let slow = pre.problems.len() - unreadable;
    // Contaje por banda  .
    let mut bands = [0u64; 4];
    for (_, k) in &pre.problems {
        if let ProblemKind::Slow(b) = k {
            bands[(*b - 1) as usize] += 1;
        }
    }
    println_safe!("{}", catalog::tf("time_elapsed", &[&(format_hms(t_start.elapsed().as_secs()))]));
    println_safe!("{}", catalog::tf("bulk_isolation_counts", &[&(pre.bulk_chunks), &(pre.retried_chunks)]));
    println_safe!("{}", catalog::tf("illegible_slow_counts", &[&(unreadable), &(slow)]));
    if o.bands.is_some() && slow > 0 {
        println_safe!("{}", catalog::tf("bands_line", &[&(bands[0]), &(bands[1]), &(bands[2]), &(bands[3])]));
    }
    let show = pre.problems.len().min(20);
    for (sector, kind) in pre.problems.iter().take(show) {
        let k = match kind {
            ProblemKind::Unreadable => "ilegible".to_string(),
            ProblemKind::Slow(b) if o.bands.is_some() => catalog::tf("slow_band_t", &[&(b)]),
            ProblemKind::Slow(_) => "lento".to_string(),
        };
        println_safe!("  sector {sector}: {k}");
    }
    if pre.problems.len() > show {
        println_safe!("{}", catalog::tf("more_problematic", &[&(pre.problems.len() - show)]));
    }

    if !o.no_log {
        // El prescan registra ilegibles como B y, con bandas activas, los
        // lentos con su flag de banda T/U/V/X (igual que Scan.
        let mut runs = RunBuilder::default();
        for (sector, kind) in &pre.problems {
            match kind {
                ProblemKind::Unreadable => runs.push(*sector, Flag::B),
                ProblemKind::Slow(b) if o.bands.is_some() => runs.push(*sector, band_flag(*b)),
                ProblemKind::Slow(_) => {}
            }
        }
        let mut records = vec![Record { sector: start, flag: Flag::S, run: 1 }];
        records.extend(runs.finish());
        if !pre.aborted {
            records.push(Record { sector: end - 1, flag: Flag::L, run: 1 });
        }
        records.sort_by_key(|r| (r.sector, r.flag.char()));
        let unit = o.id;
        // Esta orden no journaliza durante su pasada: cualquier cola que haya
        // en el disco es de una anterior, así que se lee aquí mismo.
        write_chain(o, unit, records, src.sector_count(), prior_queue(o, unit));
    }
    ExitCode::SUCCESS
}

pub(crate) fn cli_speedtest(o: &CommonOpts) -> ExitCode {
    let (label, dev, mut src) = match open_target(o, false) {
        Ok(v) => v,
        Err((msg, code)) => {
            eprintln_safe!("{msg}");
            return code;
        }
    };
    let (start, end) = match resolve_range(&*src, o) {
        Ok(v) => v,
        Err(c) => return c,
    };
    if o.seek {
        // Modo seek (cosecha Victoria): tiempos de posicionamiento con
        // lecturas individuales en posiciones aleatorias. Solo lectura.
        println_safe!("{}", catalog::tf("seek_head", &[&(label), &(src.sector_count()), &(src.media().label()), &(start), &(end), &(speed::SEEK_SAMPLES), &(rotation_note(dev.as_deref()))]));
        if src.media() == MediaKind::Ssd {
            println_safe!("{}", catalog::t("seek_solid_note"));
        }
        if o.verify {
            println_safe!("{}", catalog::t("seek_verify_note"));
        }
        let rep = speed::run_seektest(
            &mut *src,
            start,
            end,
            speed::SEEK_SAMPLES,
            0, // semilla interna fija: el mapa de sondeos es reproducible
            |s| {
                let _ = write!(std::io::stdout(), "\r{}", catalog::tf("probe_progress", &[&s.len()]));
                let _ = std::io::stdout().flush();
            },
        );
        let _ = writeln!(std::io::stdout());
        println_safe!("{}", catalog::tf("seek_stats", &[&format!("{:.2}", rep.avg_ms()), &format!("{:.2}", rep.median_ms()), &format!("{:.2}", rep.p95_ms()), &format!("{:.2}", rep.max_ms()), &(rep.samples.len()), &format!("{:.1}", rep.elapsed.as_secs_f64()), &(rep.errors)]));
        if !rep.samples.is_empty() {
            println_safe!("{}", catalog::t("slow_probes"));
            for s in rep.slowest(5) {
                println_safe!("  sector {}: {:.2} ms", s.lba, s.secs * 1000.0);
            }
        }
        return ExitCode::SUCCESS;
    }
    // Sondeo de realidad antes de la cabecera (ver nota en cli_prescan).
    if o.verify && src.supports_direct_verify() {
        let _ = src.verify_chunk(start as u64, 1, Duration::from_secs(o.timeout_secs));
    }
    println_safe!("{}", catalog::tf("bulk_head", &[&(label), &(src.sector_count()), &(src.media().label()), &(start), &(end), &(SPEED_CHUNK * 512 / 1024), &(verify_note(o, &*src))]));
    let rep = run_speedtest(
        &mut *src,
        start,
        end,
        o.verify,
        Duration::from_secs(o.timeout_secs),
        |zones| {
            let done: u64 = zones.iter().map(|_| SPEED_CHUNK as u64).sum();
            let _ = write!(std::io::stdout(), "\r{}", catalog::tf("read_progress", &[&(done.min((end - start) as u64))]));
            let _ = std::io::stdout().flush();
        },
    );
    let _ = writeln!(std::io::stdout());
    println_safe!("{}", catalog::tf("bulk_stats", &[&format!("{:.1}", rep.avg_mb_per_s()), &(rep.chunk_secs.len()), &(rep.scanned), &(rep.errors)]));
    println_safe!("{}", catalog::t("slow_zones"));
    for z in rep.slowest(5) {
        println_safe!("  sector {}: {:.3} s", z.start, z.secs);
    }
    ExitCode::SUCCESS
}

/// Plan of a **surgical pass** on disk (`scan|repair|refresh|regenerate`
/// with `--import-map`): the run walks ONLY the spans a foreign mapfile
/// declared pending, and records the result in its own mapfile.
pub(crate) struct SurgicalPlan {
    /// Spans to touch `[start, end)`, ascending and disjoint.
    pub ranges: Vec<(u32, u32)>,
    /// Total pending sectors: base for the percentage and the ETA.
    pub total: u64,
    /// Result map (None in `scan`: reading fixes nothing).
    pub map: Option<mapfile::MapFile>,
    pub map_path: PathBuf,
    pub export_path: Option<PathBuf>,
    /// Effective window of the pass: from the first to the last span (the bar
    /// and the counters zoom on the damaged zone, not on the whole disk).
    pub window: (u32, u32),
}

/// Map where a surgical pass records what it repaired, when no `--map` was given.
fn default_result_map(import: &Path) -> PathBuf {
    let mut s = import.to_string_lossy().into_owned();
    s.push_str(".regrow.map");
    PathBuf::from(s)
}

/// Wording for «1 pending span» / «7 pending spans»: the noun agrees with the count.
fn pending_spans(n: usize) -> String {
    if n == 1 {
        catalog::t("tramos_1")
    } else {
        catalog::tf("tramos_pendentes", &[&(n)])
    }
}

/// Builds the surgical plan for the pass.
///
/// - Resuming: the saved plan rules (`diskstats/DISKn.ranges`), trimmed to the
///   checkpoint point. Thus `--resume` does not depend on passing the original
///   mapfile again.
/// - Fresh start: imports the foreign mapfile and takes its pending spans
///   inside the requested window.
///
/// `Ok(None)` = normal pass (continuous range).
fn build_surgical_plan(
    o: &CommonOpts,
    mode: RunMode,
    total: u64,
    win: (u32, u32),
) -> Result<Option<SurgicalPlan>, ExitCode> {
    let rp = state::ranges_path(&o.log_dir, o.id);
    let write_mode = matches!(mode, RunMode::Repair | RunMode::Refresh | RunMode::Regenerate | RunMode::TestWrite);
    let pending_status = [mapfile::MapStatus::Failed, mapfile::MapStatus::Scraped];

    // 1) ¿Hay un plan guardado que reanudar?
    if o.resume {
        match state::RangePlan::load(&rp) {
            Ok(saved) if saved.unit == o.id && saved.mode == mode => {
                let ranges = saved.clamped(win.0, win.1);
                let map_path = PathBuf::from(&saved.result_map);
                let map = match mapfile::MapFile::load(&map_path) {
                    Ok(m) if m.sector_count == total => Some(m),
                    Ok(m) => {
                        eprintln_safe!("{}", catalog::tf("result_map_domain", &[&(map_path.display()), &(m.sector_count), &(total)]));
                        return Err(ExitCode::from(1));
                    }
                    Err(e) => {
                        eprintln_safe!("{}", catalog::tf("surgical_resume_read_err", &[&(map_path.display()), &(e)]));
                        return Err(ExitCode::from(1));
                    }
                };
                let pend: u64 = ranges.iter().map(|&(a, b)| (b - a) as u64).sum();
                println_safe!("{}", catalog::tf("surgical_resume", &[&(mode_word(mode)), &(pending_spans(ranges.len())), &(pend), &(rp.display())]));
                let window = match (ranges.first(), ranges.last()) {
                    (Some(f), Some(l)) => (f.0, l.1),
                    _ => win,
                };
                return Ok(Some(SurgicalPlan {
                    ranges,
                    total: pend,
                    map,
                    map_path,
                    export_path: o.export_map.clone(),
                    window,
                }));
            }
            Ok(saved) => {
                eprintln_safe!("{}", catalog::tf("plan_of_other_unit", &[&(rp.display()), &(mode_word(saved.mode)), &(saved.unit)]));
                return Err(ExitCode::from(1));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("plan_read_err", &[&(rp.display()), &(e)]));
                return Err(ExitCode::from(1));
            }
        }
    }

    // 2) Sin plan guardado: se construye desde el mapfile ajeno, si se pidió.
    let Some(import) = &o.import_map else {
        // Pasada continua: no debe quedar ningún plan de tramos rezagado que
        // confunda a un `--resume` posterior.
        state::RangePlan::remove(&rp);
        return Ok(None);
    };
    let map = match mapfile::MapFile::import_text(import, total) {
        Ok(m) => m,
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("import_map_err_path", &[&(import.display()), &(e)]));
            return Err(ExitCode::from(2));
        }
    };
    let (good, _, scraped, _) = map.stats();
    // `pending_ranges` devuelve (inicio, LONGITUD): aquí se guarda (inicio, fin).
    let raw = map.pending_ranges(win.0 as u64, win.1 as u64, &pending_status);
    let mut ranges: Vec<(u32, u32)> = Vec::with_capacity(raw.len());
    let mut pend: u64 = 0;
    for &(a, len) in &raw {
        if a + len > u32::MAX as u64 {
            eprintln_safe!("{}", catalog::tf("map_above_domain", &[&(a + len), &(u32::MAX)]));
            return Err(ExitCode::from(1));
        }
        ranges.push((a as u32, (a + len) as u32));
        pend += len;
    }
    println_safe!("{}", catalog::tf("import_no_touch", &[&(import.display()), &(good)]));
    let ventana = if win.0 == 0 && win.1 as u64 == total.min(u32::MAX as u64) {
        catalog::t("whole_disk")
    } else {
        catalog::tf("sectores_window", &[&(win.0), &(win.1)])
    };
    println_safe!("{}", catalog::tf("bisturi_note", &[&(pending_spans(ranges.len())), &(pend), &format!("{:.2}", pend as f64 * 512.0 / 1e9), &(scraped), &(ventana)]));
    let map_path = o.map_path.clone().unwrap_or_else(|| default_result_map(import));
    let window = match (ranges.first(), ranges.last()) {
        (Some(f), Some(l)) => (f.0, l.1),
        _ => win,
    };
    // El plan viaja en su sidecar para que un `--resume` posterior no necesite
    // ni el mapfile original ni repetir la ventana.
    let saved = state::RangePlan {
        mode,
        unit: o.id,
        window_start: win.0,
        window_end: win.1,
        source: import.to_string_lossy().into_owned(),
        result_map: map_path.to_string_lossy().into_owned(),
        ranges: ranges.clone(),
    };
    if let Err(e) = saved.save(&rp) {
        eprintln_safe!("{}", catalog::tf("plan_save_err", &[&(rp.display()), &(e)]));
        return Err(ExitCode::from(1));
    }
    Ok(Some(SurgicalPlan {
        ranges,
        total: pend,
        map: write_mode.then_some(map),
        map_path,
        export_path: o.export_map.clone(),
        window,
    }))
}

fn cli_pass(o0: &CommonOpts, mode: RunMode) -> ExitCode {
    // Checkpoint: ¿retomar? (un checkpoint solo reanuda su propio
    // modo y su rango debe seguir siendo válido en el disco que se abra).
    let mut o = o0.clone();
    let pending: Option<Checkpoint> = if o.resume {
        let sp = state_path(&o.log_dir, o.id);
        match load_pending(&o.log_dir, o.id) {
            Ok(Some(cp)) => Some(cp),
            Ok(None) => {
                eprintln_safe!("{}", catalog::tf("no_checkpoint_zero", &[&(sp.display())]));
                None
            }
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("checkpoint_read_err_bare", &[&(e)]));
                return ExitCode::from(1);
            }
        }
    } else {
        None
    };
    if let Some(cp) = &pending {
        if cp.mode != mode {
            eprintln_safe!("{}", catalog::tf("checkpoint_other_mode", &[&(mode_word(cp.mode)), &(resume_note(cp)), &(state_path(&o.log_dir, o.id).display())]));
            return ExitCode::from(1);
        }
    }

    let write_mode = matches!(mode, RunMode::Repair | RunMode::Refresh | RunMode::Regenerate | RunMode::TestWrite);
    let (display, dev_path, mut src) = match open_target(&o, write_mode) {
        Ok(v) => v,
        Err((msg, code)) => {
            eprintln_safe!("{msg}");
            return code;
        }
    };

    let mut prev: Option<Checkpoint> = None;
    if let Some(cp) = pending {
        match resume_plan(&cp, mode, src.sector_count()) {
            Some(plan) => {
                o.start = plan.start;
                o.end = Some(plan.end);
                o.merge = true; // retomar implica preservar el histórico
                println_safe!("{}", catalog::tf("resume_completed", &[&(mode_word(mode)), &(plan.done), &(plan.start), &(plan.end)]));
                prev = Some(cp);
            }
            None => {
                eprintln_safe!("{}", catalog::tf("checkpoint_exhausted", &[&(resume_note(&cp)), &(state_path(&o.log_dir, o.id).display())]));
                return ExitCode::from(1);
            }
        }
    }
    let (start, end) = match resolve_range(&*src, &o) {
        Ok(v) => v,
        Err(c) => return c,
    };

    // Pasada quirúrgica (`--import-map`): la pasada recorre solo los tramos
    // pendientes del mapa ajeno, y su ventana se ciñe al primer y último tramo.
    let plan = match build_surgical_plan(&o, mode, src.sector_count(), (start, end)) {
        Ok(p) => p,
        Err(c) => return c,
    };
    let plan = match plan {
        None => None,
        Some(p) if p.ranges.is_empty() => {
            println_safe!("{}", catalog::t("window_nothing"));
            Checkpoint::remove(&state_path(&o.log_dir, o.id));
            state::RangePlan::remove(&state::ranges_path(&o.log_dir, o.id));
            return ExitCode::SUCCESS;
        }
        Some(p) => {
            o.start = p.window.0;
            o.end = Some(p.window.1);
            Some(p)
        }
    };
    let (run_start, run_end) = match &plan {
        Some(p) => p.window,
        None => (start, end),
    };

    process_run(
        &mut *src,
        &display,
        dev_path.as_deref(),
        &o,
        run_start,
        run_end,
        mode,
        prev.as_ref(),
        plan,
    )
}

/// Identity + version + license on screen. Only ReGrow, the author and the
/// license appear.
pub(crate) fn version_line() -> String {
    catalog::tf("version_note", &[&(env!("CARGO_PKG_VERSION"))])
}

fn mode_word(mode: RunMode) -> String {
    match mode {
        RunMode::Scan => catalog::t("mode_scan"),
        RunMode::Repair => catalog::t("mode_repair"),
        RunMode::Refresh => catalog::t("mode_refresh"),
        RunMode::Regenerate => catalog::t("mode_regenerate"),
        RunMode::TestWrite => catalog::t("mode_testwrite"),
    }
}

/// Verdict of the `regenerate` gate:
/// - HDD: allowed.
/// - confirmed SSD: BLOCKED unless explicit `--ssd-wear-ok` (rewriting healthy
///   pages costs 1 P/E cycle of the whole NAND with no benefit).
/// - SSD with flag: allowed with a warning (SMART cost).
/// - unknown: allowed with a warning (never blocked by doubtful detectors;
///   the menu asks for explicit confirmation).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Regate {
    Allow,
    Warn,
    Block,
}

pub(crate) fn gate_regenerate(media: MediaKind, ssd_wear_ok: bool) -> Regate {
    match media {
        MediaKind::Hdd => Regate::Allow,
        MediaKind::Ssd if !ssd_wear_ok => Regate::Block,
        MediaKind::Ssd => Regate::Warn,
        MediaKind::Unknown => Regate::Warn,
    }
}

/// Current wear cost of a solid medium (for the gate warnings).
fn wear_note(si: &smart::SmartInfo) -> String {
    let f = |v: Option<u64>| v.map(|x| x.to_string()).unwrap_or_else(|| "?".into());
    catalog::tf("wear_attr", &[&(f(si.percentage_used)), &(f(si.media_errors)), &(f(si.wear_leveling))])
}

/// Severity used to aggregate cells when compressing the bar (WriteFail
/// and Bad outrank Delay/Rec/Scan/Empty; marginal outranks the slow bands
/// around it: T1 < marginal < T3 < T4; the bands order T1 < T2 < T3 < T4).
fn cell_rank(c: Cell) -> u8 {
    match c {
        Cell::WriteFail => 9,
        Cell::Bad => 8,
        Cell::Delay => 7,
        Cell::Band3 => 6,
        Cell::Marginal => 5,
        Cell::Band2 => 4,
        Cell::Band1 => 3,
        Cell::Rec => 2,
        Cell::Scan => 1,
        Cell::Empty => 0,
    }
}

/// Bar compressed to `bar_w` cells: each output cell aggregates the group
/// of source cells it represents and shows the most severe one.
fn fit_bar(cells: &[Cell; GRID_CELLS], bar_w: usize) -> String {
    let n = cells.len();
    if bar_w >= n {
        return cells.iter().map(|c| c.glyph()).collect();
    }
    (0..bar_w)
        .map(|i| {
            let lo = i * n / bar_w;
            let hi = ((i + 1) * n / bar_w).max(lo + 1);
            cells[lo..hi]
                .iter()
                .max_by_key(|c| cell_rank(**c))
                .copied()
                .unwrap_or(Cell::Empty)
                .glyph()
        })
        .collect()
}

/// Live rows of the panel: bar (50 cells or fewer on a narrow terminal) +
/// % + ETA and colored counters (damaged red, recovered cyan, delays amber).
/// Shared by the initial paint and every `ui` hook tick. **Every row fits the
/// terminal width**: if a line wraps, the `ESC[nA` erase misaligns and the
/// panel would cascade (field bug 2026-11-19); `clip` in `Paint::rows` is the
/// safety net.
fn live_rows(
    mode: RunMode,
    cells: &[Cell; GRID_CELLS],
    stats: &EngineStats,
    span: u64,
    elapsed: u64,
    dur: &str,
    paint: &tui::Paint,
) -> Vec<String> {
    let pct = stats.scanned.saturating_mul(100) / span.max(1);
    let eta = if stats.scanned > 0 {
        elapsed.saturating_mul(span.saturating_sub(stats.scanned)) / stats.scanned
    } else {
        0
    };
    // "|{bar}| {pct}%  restante HH:MM:SS": el espacio libre tras el prefijo
    // fijo decide el ancho de la barra (mínimo 10 celdas, máximo 50).
    let tail = catalog::tf("panel_remaining", &[&(pct), &(format_hms(eta))]);
    let bar_w = paint
        .width()
        .saturating_sub(tail.chars().count() + 1) // + la '|' inicial
        .min(GRID_CELLS)
        .max(10);
    let bar = fit_bar(cells, bar_w);
    let danados = if mode == RunMode::TestWrite {
        // En la battery, "dañado" es lo que quedó malo o sospechoso tras la prueba.
        stats.bad + stats.write_fail + stats.marginal
    } else {
        stats.bad + stats.recovered
    };
    let linea_danados = catalog::tf("danados_detectados", &[&(danados)]);
    let ultima = if mode == RunMode::Scan {
        let bands = stats.slow1 + stats.slow2 + stats.slow3;
        let d = if bands > 0 {
            // Bandas: T1..T3 aparte; `delays` es la banda T4 (retardo).
            catalog::tf("retardos_bands", &[&(stats.delays), &(stats.slow1), &(stats.slow2), &(stats.slow3)])
        } else {
            catalog::tf("retardos_detectados", &[&(stats.delays)])
        };
        if stats.delays > 0 || bands > 0 {
            paint.yellow(&d)
        } else {
            d
        }
    } else if mode == RunMode::TestWrite {
        let r = catalog::tf("battery_split", &[&(stats.tested_ok), &(stats.marginal), &(stats.write_fail)]);
        if stats.marginal + stats.write_fail > 0 {
            paint.yellow(&r)
        } else {
            paint.cyan(&r)
        }
    } else {
        let r = catalog::tf("danados_recuperados", &[&(stats.recovered)]);
        if stats.recovered > 0 {
            paint.cyan(&r)
        } else {
            r
        }
    };
    // RF-6: última fila del panel — declara la garantía REAL del
    // destino y su coste medido (descargas y ya-buenas), sin promesas.
    let mut sync_tail = String::new();
    if stats.already_good > 0 {
        sync_tail.push_str(&catalog::tf("ya_buenas_frag", &[&(stats.already_good)]));
    }
    if stats.sync_writes > 0 {
        sync_tail.push_str(&catalog::tf("descargas_frag", &[&(stats.sync_writes), &(stats.sync_ms)]));
    }
    let dur_line: String = format!("{dur}{sync_tail}").chars().take(paint.width()).collect();
    vec![
        format!("|{bar}{tail}"),
        catalog::tf("sectores_inspeccionados", &[&(stats.scanned)]),
        if danados > 0 {
            paint.red(&linea_danados)
        } else {
            linea_danados
        },
        ultima,
        dur_line,
    ]
}

/// What a previous pass left in the resilience queue `DISKn.journal`. The
/// queue is read when the pass OPENS, never when its `.LOG` is written: read
/// at the end, a pass would absorb itself and tell the operator its own
/// records as if they came from a hard cut.
enum Queue {
    /// No file existed: whatever the pass journals is its own and lives in its `.LOG`.
    None,
    /// Verdicts from a previous hard cut; the queue is removed when the `.LOG` is written.
    Loaded(Vec<Record>),
    /// There is a file but it could not be read: it is KEPT — resilience
    /// cannot depend on the read having succeeded.
    Unreadable,
}

/// Reads the queue a previous pass may have left undumped.
fn prior_queue(o: &CommonOpts, unit: u32) -> Queue {
    let journal = log::LogJournal::new(log::LogJournal::journal_path(&o.log_dir, unit));
    if !journal.exists() {
        return Queue::None;
    }
    match journal.read_records() {
        Ok(v) => Queue::Loaded(v),
        Err(e) => {
            eprintln_safe!("{}", catalog::tf("read_file_err", &[&(journal.path().display()), &(e)]));
            Queue::Unreadable
        }
    }
}

/// Writes the complete record chain (rotation + merge + disklist). Returns
/// how many records it absorbed from a previous hard-cut queue.
fn write_chain(
    o: &CommonOpts,
    unit: u32,
    records: Vec<Record>,
    sectors: u64,
    queue: Queue,
) -> usize {
    let disk_line = format_disk_line(unit, sectors);
    let created = format!(
        "Created={}",
        format_asctime(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
        )
    );
    let footer = DiskLog::make_footer(&disk_line, &[], &created);
    let mut new_log = DiskLog {
        records,
        raw_footer: footer,
    };

    let log_path = o.log_dir.join(format!("DISK{unit}.LOG"));
    // Absorción de la cola de resistencia (RF-10): si una pasada anterior murió
    // por un corte duro, sus records volcados son veredictos reales que no están
    // en ningún `.LOG`. Se plantan sobre la cadena ANTES de fusionar la pasada de
    // hoy (un journal no tiene marcas `S`/`L`, así que NO puede pasar por
    // `merge_logs`: ese necesitaría el span del pase y descartaría lo recuperado).
    let journal = log::LogJournal::new(log::LogJournal::journal_path(&o.log_dir, unit));
    // `retirable` se decide ANTES de mover la cola: un journal que no pudimos
    // leer no se borra.
    let retirable = !matches!(queue, Queue::Unreadable);
    let recovered = match queue {
        Queue::Loaded(v) => v,
        _ => Vec::new(),
    };
    let mut absorbed = false;
    if o.merge || o.resume {
        match fs::read(&log_path).ok().and_then(|b| DiskLog::parse(&b).ok()) {
            Some(old) => {
                if recovered.is_empty() {
                    new_log = merge_logs(&old, &new_log);
                } else {
                    new_log = merge_logs(&overlay_journal(&old, &recovered), &new_log);
                    absorbed = true;
                }
            }
            // Sin histórico legible, la cola se planta sobre la pasada de hoy.
            None if !recovered.is_empty() => {
                new_log = overlay_journal(&new_log, &recovered);
                absorbed = true;
            }
            None => {}
        }
    } else if !recovered.is_empty() {
        // Pasada nueva sin fusión: el `.LOG` que se escribe hoy es el que
        // conserva el histórico, así que los veredictos huérfanos viven en él.
        new_log = overlay_journal(&new_log, &recovered);
        absorbed = true;
    }
    if absorbed {
        println_safe!("{}", catalog::tf("records_recovered", &[&(recovered.len()), &(journal.path().display())]));
    }
    if let Err(e) = rotate_log_chain(&log_path, 5) {
        eprintln_safe!("{}", catalog::tf("log_rotate_err", &[&(e)]));
        return 0;
    }
    if let Err(e) = write_log(&log_path, &new_log) {
        eprintln_safe!("{}", catalog::tf("log_write_err", &[&(log_path.display()), &(e)]));
        return 0;
    }
    // La cola ya está representada en el `.LOG`: se retira. Si la escritura
    // falló arriba, este punto no se alcanza y lo medido sobrevive en el journal.
    if retirable {
        if let Err(e) = journal.remove() {
            eprintln_safe!("{}", catalog::tf("retire_err", &[&(journal.path().display()), &(e)]));
        }
    }
    if let Err(e) = update_disklist(&o.log_dir.join("disklist.cfg"), unit, sectors) {
        eprintln_safe!("{}", catalog::tf("disklist_err", &[&(e)]));
        return 0;
    }
    println_safe!("{}", catalog::tf("log_written", &[&(log_path.display())]));
    recovered.len()
}

/// Runs the engine and produces summary + record chain + checkpoint.
/// Shared by the CLI and the menu: one single engine+records logic. Builds
/// the engine options from the common ones, applying the decision rules
/// (prescan, sync, compare). The CLI and the menu use the same constructor:
/// a single authority for these rules.
pub(crate) fn build_opts(
    o: &CommonOpts,
    mode: RunMode,
    start: u32,
    end: u32,
    media: MediaKind,
    surgical: bool,
) -> EngineOptions {
    let mut opts = EngineOptions::new(mode, start, end);
    opts.delay = Duration::from_millis(o.delay_ms);
    opts.bands = o.bands;
    opts.allow_data_loss = o.allow_data_loss;
    opts.prescan = engine::resolve_prescan(mode, o.prescan, o.no_prescan, surgical);
    opts.verify = o.verify;
    opts.bulk = o.bulk;
    opts.prefetch = !o.no_prefetch; // el motor además lo apaga con --verify
    opts.op_timeout = Duration::from_secs(o.timeout_secs);
    // el default lo fija el modo; `--sync` explícito manda.
    opts.sync = resolve_sync(mode, o.sync);
    // --compare auto solo enciende en refresh/regenerate sobre
    // medio sólido detectado.
    opts.compare = resolve_compare(media, mode, o.compare);
    opts
}

/// Effective threads of the pass (RF-5; decision D3). Only the continuous
/// `scan` sweeps in parallel and only on detected SOLID medium: on mechanical
/// or unconfirmed medium `--jobs N>1` is refused (NF-3: several threads would
/// only fight over one disk head). The scalpel and the other modes stay
/// single-threaded on purpose (a surgical pass is measured, not swept).
/// `Err` = refusal; `Ok((threads, optional note))`.
pub(crate) fn jobs_decision(
    requested: Option<usize>,
    mode: RunMode,
    surgical: bool,
    media: MediaKind,
) -> Result<(usize, Option<String>), String> {
    let continuous_scan = mode == RunMode::Scan && !surgical;
    match requested {
        Some(n) if continuous_scan => {
            let jobs = engine::resolve_jobs(media, Some(n))?;
            let aviso = if jobs != n {
                Some(catalog::tf("jobs_clamped", &[&(n), &(jobs)]))
            } else {
                None
            };
            Ok((jobs, aviso))
        }
        Some(n) if n > 1 => Ok((
            1,
            Some(catalog::t("jobs_mono_note")),
        )),
        Some(_) => Ok((1, None)),
        None if continuous_scan => Ok((engine::resolve_jobs(media, None).unwrap_or(1), None)),
        None => Ok((1, None)),
    }
}

/// Note about imported mapfiles (field-case lesson, December 2026):
/// ddrescue 1.29 uses `/` for “not yet scraped 1:1” — zones its skipping
/// strategy (`-a` slowness and `-K` skip) left untried sector by sector.
/// Importing them as `Scraped` is conservative (never blindly written over)
/// but may hide a mass never scraped 1:1. The warning fires unless the pass
/// already requeues them with `--requeue`.
fn import_scraped_hint(map: &mapfile::MapFile, imported: bool, requeued: bool) -> Option<String> {
    if !imported || requeued {
        return None;
    }
    let scraped = map.stats().2;
    if scraped == 0 {
        return None;
    }
    Some(catalog::tf("import_scraped_hint", &[&scraped]))
}

// El puente lo consume la capa viva (`ui`). En el build de campo, sin feature,
// no hay panel que lo lea: las piezas se conservan igual (son la única puerta
// de progreso y cancelación), así que aquí el código muerto es esperado.
#[allow(dead_code)]
/// Maximum refresh cadence of the live panel: the engine emits a tick every
/// `UI_TICK` (100 ms), so the panel never runs slower than 250 ms.
pub(crate) const PANEL_REFRESCO_MS: u64 = 250;

/// A panel tick: exactly what the engine’s `ui` hook already emits.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct PanelTick {
    /// Sector reached at the tick.
    pub sector: u32,
    /// Engine counters at the tick.
    pub stats: engine::EngineStats,
    /// Snapshot of the grid cells.
    pub cells: [engine::Cell; engine::GRID_CELLS],
}

/// What the pass tells the live interface: its progress and its text lines
/// (the header, the warnings and the summary come from the SAME `say` as
/// always, in the same order).
#[derive(Clone)]
pub enum PanelMsg {
    /// Progress tick from the engine’s `ui` hook.
    #[allow(dead_code)]
    Tick(PanelTick),
    /// A text line printed by the run (the same `say` stream as the CLI).
    #[allow(dead_code)]
    Line(String),
    /// End of the pass: the SAME counters used to print the summary (the
    /// closing panel does not reinvent them).
    #[allow(dead_code)]
    End(PanelEnd),
}

/// Closing report of the pass: final counters and whether it finished or was aborted.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PanelEnd {
    /// Final counters, identical to the ones used to print the summary.
    pub totals: engine::EngineStats,
    /// True when the pass was aborted before finishing.
    pub aborted: bool,
}

/// Handle the live interface installs BEFORE launching a pass. The engine
/// changes nothing: `cancel` uses the same door as the CLI panel’s ESC (the
/// hook returns `false` ⇒ the engine aborts and its final `progress` call
/// leaves the checkpoint on the exact sector). `pause` freezes the pass at the
/// tick boundary: nothing advances, so the last checkpoint written stays
/// exact for the whole pause.
#[derive(Clone)]
pub struct PanelBridge {
    /// Channel to the live panel.
    pub tx: std::sync::mpsc::Sender<PanelMsg>,
    /// Shared abort flag: the same door as the CLI panel’s ESC.
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Shared pause flag, applied at the tick boundary.
    pub pause: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

thread_local! {
    /// The bridge lives in the pass THREAD: only `process_run` running on that
    /// thread sees it, so neither other concurrent passes nor the CLI are aware.
    static PANEL: std::cell::RefCell<Option<PanelBridge>> =
        const { std::cell::RefCell::new(None) };
}

#[allow(dead_code)]
pub(crate) fn panel_install(b: PanelBridge) {
    PANEL.with(|p| *p.borrow_mut() = Some(b));
}

/// Copy of the current thread’s bridge (None = no panel: CLI or degraded menu).
pub(crate) fn panel_take() -> Option<PanelBridge> {
    PANEL.with(|p| p.borrow().clone())
}

#[allow(dead_code)]
pub(crate) fn panel_remove() {
    PANEL.with(|p| *p.borrow_mut() = None);
}

pub(crate) fn process_run(
    src: &mut dyn SectorSource,
    display: &str,
    dev_path: Option<&Path>,
    o: &CommonOpts,
    start: u32,
    end: u32,
    mode: RunMode,
    prev: Option<&Checkpoint>,
    mut plan: Option<SurgicalPlan>,
) -> ExitCode {
    // Una interrupción pendiente de una pasada anterior (menú) no debe
    // abortar esta.
    tui::clear_interrupted();
    // Puente con la interfaz viva (spec 006): si hay panel pintando, la salida
    // de texto de esta pasada va al canal y su cancelación usa la misma puerta
    // que el ESC del panel de CLI. El motor y sus hooks no cambian.
    let bridge = panel_take();
    let panelled = bridge.is_some();
    let mut opts = build_opts(o, mode, start, end, src.media(), plan.is_some());
    // Panel honesto (RF-6): garantía efectivamente aplicada en este destino
    // (resultado de la sonda de laboratorio), nada más que eso.
    let dur_panel = catalog::tf(
        "dur_panel",
        &[
            &(opts.sync.word()),
            &(if opts.compare { "on" } else { "off" }),
            &(src.durability_note()),
        ],
    );

    // Red de seguridad: una pasada quirúrgica interrumpida NO se reanuda como
    // barrido continuo (el menú no trae plan). Barrer el rango volvería a leer
    // —y en `regenerate` a reescribir— zonas que el mapa declara sanas.
    if prev.is_some() && plan.is_none() {
        let rp = state::ranges_path(&o.log_dir, o.id);
        if let Ok(saved) = state::RangePlan::load(&rp) {
            if saved.unit == o.id && saved.mode == mode {
                eprintln_safe!("{}", catalog::tf("surgical_pending_cli", &[&(mode_word(mode)), &(saved.total()), &(pending_spans(saved.ranges.len())), &(rp.display())]));
                return ExitCode::from(1);
            }
        }
    }

    // Bisturí: la pasada visita solo los tramos del plan quirúrgico.
    let sparse_total: Option<u64> = plan.as_ref().map(|p| p.total);    let plan_ranges = plan.as_ref().map(|p| p.ranges.len()).unwrap_or(0);
    let surgical = plan.is_some();
    if let Some(p) = &plan {
        opts.ranges = Some(p.ranges.clone());
    }
    // El mapa de resultados se desprende del plan (los hooks prestan cada
    // pieza por separado). En `scan` no hay mapa: leer no arregla nada.
    let mut result: Option<(mapfile::MapFile, PathBuf, Option<PathBuf>)> = plan
        .as_mut()
        .and_then(|p| p.map.take().map(|m| (m, p.map_path.clone(), p.export_path.clone())));

    // Escaneo paralelo (RF-5; decisión D3): la decisión es pura y testeable;
    // aquí solo se convierte el rechazo en un exit 2 con motivo claro.
    opts.jobs = match jobs_decision(o.jobs, mode, surgical, src.media()) {
        Ok((jobs, aviso)) => {
            if let Some(a) = aviso {
                // el aviso del techo también llega al panel si lo hay
                match &bridge {
                    Some(b) => {
                        let _ = b.tx.send(PanelMsg::Line(a));
                    }
                    None => println_safe!("{a}"),
                }
            }
            jobs
        }
        Err(msg) => {
            eprintln_safe!("error: {msg}");
            return ExitCode::from(2);
        }
    };

    // Los mensajes largos se envuelven al ancho REAL de la terminal: el
    // envoltado automático mezclándose con las filas vivas desalinea el
    // panel (bug de campo 2026-11-19, mensaje PASE ABORTADO de ~100 col).
    let paint = tui::paint();
    // Con puente vivo el panel es el que pinta: el panel de CLI se aparta para
    // no pelearse con el frame (la barra y las filas las dibuja el panel).
    let live = paint.on && !panelled;
    // Con raw activo (interfaz viva) un \n pelado escalona: el texto de la
    // pasada viaja por el puente y se imprime al final, en modo cooked.
    let say = |s: String| {
        if let Some(b) = &bridge {
            let _ = b.tx.send(PanelMsg::Line(s));
            return;
        }
        if paint.on {
            let text = if paint.cols > 0 {
                tui::wrap_text(&s, paint.cols)
            } else {
                s
            };
            let _ = write!(std::io::stdout(), "{text}\r\n");
            let _ = std::io::stdout().flush();
        } else {
            println_safe!("{s}");
        }
    };
    // Instantánea SMART ANTES de la pasada : solo dispositivo con
    // smartctl; sirve para los deltas del final y, en SSD, para informar el
    // coste de desgaste antes de escrituras masivas.
    let smart_before = match (dev_path, smart::smart_available()) {
        (Some(p), true) => smart_query(p).ok().filter(|si| si.available),
        _ => None,
    };
    // Tipo de medio: la detección de la fuente, refinada por la `Rotation
    // Rate` de SMART cuando quedó Unknown .
    let media = match src.media() {
        MediaKind::Unknown => match &smart_before {
            Some(si) => smart::media_hint(si),
            None => MediaKind::Unknown,
        },
        m => m,
    };
    let phys = src.phys_block();

    // Sondeo de realidad antes de la cabecera (ver nota en cli_prescan): el
    // prescan interno usará la verificación directa solo si el nodo la admite.
    if o.verify && opts.prescan && src.supports_direct_verify() {
        let _ = src.verify_chunk(start as u64, 1, opts.op_timeout);
    }
    say(catalog::tf("pass_head", &[&(display), &(src.sector_count()), &(media.label()), &(start), &(end), &(mode_word(mode)), &(if o.verify && opts.prescan {
            verify_note(o, src)
        } else {
            String::new()
        })]));
    // Forense ATA de solo lectura (solo donde hay paso directo en disco
    // entero): capacidad real, área oculta HPA, conjuntos declarados.
    for line in ata_forensics_lines(src, true) {
        say(line);
    }
    if surgical {
        say(catalog::tf("surgical_note", &[&(pending_spans(plan_ranges)), &(sparse_total.unwrap_or(0))]));
    }
    if phys != 512 {
        say(catalog::tf("phys_block_note", &[&(phys)]));
    }

    // Puerta de regenerate : bloqueada en SSD salvo flag.
    if mode == RunMode::Regenerate {
        match gate_regenerate(media, o.ssd_wear_ok) {
            Regate::Block => {
                say(catalog::t("gate_ssd_block"));
                return ExitCode::from(3);
            }
            Regate::Warn => {
                if media == MediaKind::Ssd {
                    match &smart_before {
                        Some(si) => say(catalog::tf("ssd_wear_warn", &[&(wear_note(si))])),
                        None => say(catalog::t("gate_ssd_warn")),
                    }
                } else {
                    say(catalog::t("gate_media_warn"));
                }
            }
            Regate::Allow => {}
        }
    }

    // Puertas de `testwrite` (battery multi-patrón):
    // 1) JAMÁS sobre un dispositivo montado: la battery reescribe sectores con
    //    patrones adversarios mientras el sistema de archivos los lee y escribe.
    // 2) Rango completo toca sectores SANOS: exige consentimiento (sidecar que
    //    permita restaurar, o permiso explícito de pérdida de datos).
    // 3) SSD: el mismo gate de desgaste que `regenerate` en rango completo;
    //    en la quirúrgica solo aviso (el gasto se limita a los pendientes).
    if mode == RunMode::TestWrite {
        if let Some(p) = dev_path {
            if let Some(mp) = mounted_overlap(p) {
                say(catalog::tf("battery_mounted", &[&(p.display()), &(mp)]));
                return ExitCode::from(3);
            }
        }
        // Ambas variantes escriben contenido adversario sobre sectores que
        // pueden guardar dato rescatable: exigen sidecar o consentimiento.
        if o.backup_dir.is_none() && !o.allow_data_loss {
            say(if surgical {
                catalog::t("battery_block_surg")
            } else {
                catalog::t("battery_block_full")
            });
            return ExitCode::from(3);
        }
        if !surgical {
            match gate_regenerate(media, o.ssd_wear_ok) {
                Regate::Block => {
                    say(catalog::t("battery_gate_block"));
                    return ExitCode::from(3);
                }
                Regate::Warn => {
                    if media == MediaKind::Ssd {
                        say(catalog::t("battery_gate_warn"));
                    } else {
                        say(catalog::t("battery_gate_media_warn"));
                    }
                }
                Regate::Allow => {}
            }
        } else if media == MediaKind::Ssd && !o.ssd_wear_ok {
            say(catalog::t("battery_surg_warn"));
        }
    }

    // Respaldo preventivo.
    let mut backup = match &o.backup_dir {
        Some(d) => match FileBackup::open(d, o.id) {
            Ok(b) => Some(b),
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("backup_open_err", &[&(d.display()), &(e)]));
                return ExitCode::from(1);
            }
        },
        None => None,
    };

    // Monitor de temperatura (solo con --max-temp sobre dispositivo real).
    let mut guard = match (o.max_temp, dev_path) {
        (Some(t), Some(p)) => {
            if !smart::smart_available() {
                say(catalog::tf("maxtemp_no_smartctl", &[&(t)]));
            }
            Some(TemperatureGuard::new(p, t))
        }
        (Some(t), None) => {
            println_safe!("{}", catalog::tf("maxtemp_image", &[&(t)]));
            None
        }
        _ => None,
    };

    // Checkpoint automático en TODAS las pasadas : el progreso
    // vale igual en ESCANEO que en las de escritura, y cuesta una escritura de
    // ~250 B cada POLL_SECTORS (8192 sectores ≈ 4 MB leídos).
    let sp = state_path(&o.log_dir, o.id);
    let unit = o.id;

    // Cola de resistencia dejada por una pasada anterior: se lee ANTES de arrancar
    // la de hoy. Leída al final (dentro de write_chain), la pasada absorbería sus
    // propios records y los contaría al operador como un corte duro que no ocurrió.
    let queue = if o.no_log {
        Queue::None
    } else {
        prior_queue(o, unit)
    };

    let t_start = Instant::now();

    // Panel vivo: en tty reescribe 5 filas (barra+%, ETA, contadores
    // coloreados y durabilidad aplicada) sondeando ESC con poll(0) en cada
    // tick; sin tty degrada a la barra simple con \r (pipes/tests no ven
    // códigos ANSI). El raw de
    // stdin dura solo la pasada: los menús de línea vuelven en modo cooked.
    // Orden corregido (bug de campo 2026-11-19): la cabecera se imprime ANTES
    // de entrar en raw, y el RawGuard se crea y destruye DENTRO del bloque de
    // la pasada, para que el resumen salga con el terminal ya restaurado
    // (cfmakeraw apaga ONLCR: imprimir con el raw activo escalona las filas).
    if live {
        if mode == RunMode::Regenerate {
            println_safe!("{}", paint.green(&catalog::t("regen_running")));
        }
        println_safe!("{}", paint.yellow(&catalog::t("esc_hint")));
        let rows = live_rows(
            mode,
            &[Cell::Empty; GRID_CELLS],
            &EngineStats::default(),
            sparse_total.unwrap_or((end - start) as u64),
            0,
            &dur_panel,
            &paint,
        );
        paint.rows(0, &rows);
    }

    let report;
    {
        // El raw dura exactamente la pasada: el guard se suelta al cerrar este
        // bloque, antes del resumen (bug escalera 2026-11-19).
        let _raw = if live { tui::RawGuard::new() } else { None };
        let mut last_bar = String::new();
        // Sin tty (nohup, pipe, log): cada ~30 s se emite una LÍNEA de estado
        // legible con `tail -f` — sector exacto, %, contadores por banda,
        // tiempo y ETA. En tty no hace falta: el panel vivo ya lo pinta.
        let mut last_status = Instant::now();
        let mut progress = |sector: u32, stats: &EngineStats| {
            let cp = Checkpoint {
                mode,
                start,
                end,
                last_sector: sector,
                stats: prev
                    .map(|p| Checkpoint::merge_stats(p.stats, *stats))
                    .unwrap_or(*stats),
                unit,
            };
            if let Err(e) = cp.save(&sp) {
                eprintln_safe!("{}", catalog::tf("checkpoint_save_err", &[&(e)]));
            }
        };
        // Hook ui: sondea interrupciones (ESC en el panel vivo; bandera SIGINT/
        // SIGTERM en cualquier modo) y reescribe las filas. Su `false` aborta
        // el pase; la llamada final de `progress` deja el checkpoint en el
        // sector exacto de la pausa (--resume). Sin tty además emite aquí la
        // línea de estado de los ~30 s: el hook vive cada tick del motor, así
        // que la línea fluye incluso cuando el disco va lentísimo en un clúster
        // malo (con `progress` se secaría: solo va por polls de 8192 sectores).
        let mut ui = |cells: &[Cell; GRID_CELLS], stats: &EngineStats, sector: u32| -> bool {
            if tui::interrupted() {
                return false;
            }
            if let Some(b) = &bridge {
                // Cancelación del panel (ESC/Ctrl+C leídos por la interfaz):
                // la misma salida que el ESC del panel de CLI, con su
                // checkpoint garantizado por la llamada final de `progress`.
                if b.cancel.load(std::sync::atomic::Ordering::SeqCst) {
                    return false;
                }
                // Pausa del menú: el hook espera EN la frontera del tick, así
                // que el motor se para de verdad (no es un truco de render).
                // Sin avance no hay nada nuevo que checkpointear: el último
                // estado escrito sigue siendo exacto. Si durante la pausa se
                // pide salir, se aborta por la misma puerta que ESC.
                while b.pause.load(std::sync::atomic::Ordering::SeqCst) {
                    if b.cancel.load(std::sync::atomic::Ordering::SeqCst) {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = b.tx.send(PanelMsg::Tick(PanelTick {
                    sector,
                    stats: *stats,
                    cells: *cells,
                }));
            }
            if live {
                if let Some(k) = tui::poll_key(0) {
                    if k == tui::ESC {
                        return false;
                    }
                }
            }
            if !live && !panelled && last_status.elapsed().as_secs() >= 30 {
                last_status = Instant::now();
                // Con tramos del mapa, el % y el ETA se miden sobre los sectores
                // pendientes: el rango del disco no es el trabajo real.
                let (range, done) = match sparse_total {
                    Some(t) => (t, stats.scanned),
                    None => ((end - start) as u64, (sector - start) as u64),
                };
                let el = t_start.elapsed().as_secs().max(1);
                let pct = 100.0 * done as f64 / range.max(1) as f64;
                let eta = if done > 0 {
                    format_hms((range - done) * el / done)
                } else {
                    "?".to_string()
                };
                let battery = if mode == RunMode::TestWrite {
                    format!(" · W {} · M {}", stats.write_fail, stats.marginal)
                } else {
                    String::new()
                };
                // RF-6: en modo degradado la línea de estado también declara
                // la actividad de durabilidad (descargas y ya-buenas).
                let sync_extra = if stats.sync_writes > 0 || stats.already_good > 0 {
                    catalog::tf("descargas_yabuenas_frag", &[&(stats.sync_writes), &(stats.already_good)])
                } else {
                    String::new()
                };
                println_safe!("{}", catalog::tf("live_line", &[&(sector), &format!("{:.2}", pct), &(stats.slow1), &(stats.slow2), &(stats.slow3), &(stats.delays), &(stats.bad), &(battery), &(sync_extra), &format!("{:.1}", done as f64 * 512.0 / 1e6), &(format_hms(el)), &(eta)]));
            }
            if live {
                let rows = live_rows(
                    mode,
                    cells,
                    stats,
                    sparse_total.unwrap_or((end - start) as u64),
                    t_start.elapsed().as_secs(),
                    &dur_panel,
                    &paint,
                );
                let n = rows.len();
                paint.rows(n, &rows);
            }
            true
        };
        // Cola de resistencia (RF-10): los records cerrados se descargan en
        // DISKn.journal para que un `kill -9` o un apagón no se lleve lo medido
        // desde el último `.LOG`. Sin registro no hay cola que alimentar.
        let mut journal_store = if o.no_log {
            None
        } else {
            Some(log::LogJournal::new(log::LogJournal::journal_path(
                &o.log_dir, o.id,
            )))
        };
        let mut journal_hook = |recs: &[Record]| {
            if let Some(j) = journal_store.as_mut() {
                if let Err(e) = j.append(recs) {
                    eprintln_safe!("{}", catalog::tf("queue_dump_err", &[&(j.path().display()), &(e)]));
                }
            }
        };
        let hooks = RunHooks {
            backup: backup.as_mut().map(|b| b as &mut dyn SectorBackup),
            monitor: guard.as_mut().map(|g| g as &mut dyn engine::HealthMonitor),
            progress: Some(&mut progress),
            // El hook vive SIEMPRE: aporta la comprobación de interrupción
            // (Ctrl+C/kill limpios sin tty) y la línea de estado degradada.
            ui: Some(&mut ui),
            journal: if o.no_log {
                None
            } else {
                Some(&mut journal_hook as &mut dyn FnMut(&[Record]))
            },
        };
        let draw_bar = |cells: &[Cell; GRID_CELLS]| {
            if live || panelled {
                return; // la barra la pinta el panel vivo (o el panel del menú)
            }
            let bar: String = cells.iter().map(|c| c.glyph()).collect();
            if bar != last_bar {
                last_bar = bar.clone();
                let _ = write!(std::io::stdout(), "\r|{bar}|");
                let _ = std::io::stdout().flush();
            }
        };
        if opts.jobs > 1 {
            // El motor paralelo reabre el objetivo en lectura independiente por
            // hebra; la fuente principal queda intacta para el after de la pasada.
            say(catalog::tf("parallel_note", &[&(opts.jobs)]));
            report = engine::scan_parallel(parallel_opener(o), &opts, hooks, draw_bar);
        } else {
            report = run(src, &opts, hooks, draw_bar);
        }
        // El RawGuard se suelta aquí: el resumen, la cadena de logs y los
        // hints posteriores se imprimen con el modo cooked restaurado.
    }
    if !live && !panelled {
        // La barra degradada de pipe no termina en \n: cerrar la fila.
        let _ = writeln!(std::io::stdout());
    }

    // Resultado de la pasada quirúrgica anotado en su mapa: lo verificado tras
    // reescribir (`R`) pasa a bueno; lo que sigue malo (`B`) queda pendiente con
    // un reintento más contabilizado. Se anota también en un pase abortado (sus
    // registros parciales son válidos): un SIGKILL brutal es lo único que
    // perdería esta anotación, y solo cuesta repetir sectores, no perderlos.
    if let Some((map, map_path, export_path)) = result.as_mut() {
        let (mut certified, mut still) = (0u64, 0u64);
        for r in &report.records {
            match r.flag {
                Flag::R => {
                    map.set(r.sector as u64, r.run as u64, mapfile::MapStatus::Good, 0);
                    certified += r.run as u64;
                }
                Flag::B | Flag::W | Flag::M => {
                    // `W` (escritura mala) y `M` (marginal) siguen pendientes:
                    // ambos merecen otra tentativa en un pase posterior. La
                    // clasificación fina vive en DISKn.LOG para los humanos.
                    let s = r.sector as u64;
                    let rt = map.retries_at(s).saturating_add(1);
                    map.set(s, r.run as u64, mapfile::MapStatus::Failed, rt);
                    still += r.run as u64;
                }
                _ => {}
            }
        }
        match map.save(map_path.as_path()) {
            Ok(()) => say(catalog::tf("result_map_note", &[&(certified), &(still), &(map_path.display())])),
            Err(e) => {
                eprintln_safe!("{}", catalog::tf("result_map_save_err", &[&(map_path.display()), &(e)]))
            }
        }
        if let Some(x) = export_path.as_ref() {
            match map.export_text(x) {
                Ok(()) => say(catalog::tf("map_exported", &[&(x.display())])),
                Err(e) => eprintln_safe!("{}", catalog::tf("map_export_err", &[&(e)])),
            }
        }
    }

    // Resumen (los contadores del checkpoint previo se acumulan).
    let totals = match prev {
        Some(p) => Checkpoint::merge_stats(p.stats, report.stats),
        None => report.stats,
    };
    say(catalog::tf("time_elapsed", &[&(format_hms(t_start.elapsed().as_secs()))]));
    say(catalog::tf("sectores_inspeccionados", &[&(totals.scanned)]));
    say(catalog::tf("danados_detectados", &[&(totals.bad + totals.recovered)]));
    say(catalog::tf("danados_recuperados", &[&(totals.recovered)]));
    if mode == RunMode::TestWrite {
        say(catalog::tf("battery_full", &[&(totals.tested_ok)]));
        if totals.marginal > 0 {
            say(catalog::tf("marginal_warn", &[&(totals.marginal)]));
        }
        if totals.write_fail > 0 {
            say(catalog::tf("badwrite_warn", &[&(totals.write_fail)]));
        }
    }
    if mode == RunMode::Scan {
        say(catalog::tf("retardos_detectados", &[&(totals.delays)]));
        if totals.slow1 + totals.slow2 + totals.slow3 > 0 {
            if let Some(b) = o.bands {
                say(catalog::tf("bands_slow_line", &[&(b[0]), &(totals.slow1), &(b[1]), &(totals.slow2), &(b[2]), &(totals.slow3)]));
            }
        }
    }
    if totals.healthy_skipped > 0 {
        say(catalog::tf("skipped_good", &[&(totals.healthy_skipped)]));
    }
    if totals.already_good > 0 {
        // RF-4: escrituras omitidas porque el destino ya contenía
        // exactos esos bytes — sin fingir escritura ni registro.
        say(catalog::tf("already_good_units", &[&(totals.already_good)]));
        if mode == RunMode::Repair {
            // RF-9: honestidad por diseño — en repair omitir la
            // escritura es contraproducente: no reescribir un sector pendiente
            // no fuerza su remapeo.
            say(catalog::t("compare_skip_note"));
        }
    }
    if totals.sync_writes > 0 {
        // RF-6: coste REAL medido de las descargas en esta pasada.
        say(catalog::tf("durability_note", &[&(totals.sync_writes), &(totals.sync_ms)]));
    }
    if totals.backed_up > 0 {
        say(catalog::tf("backed_up_note", &[&(totals.backed_up)]));
    }
    if totals.data_lost > 0 {
        say(catalog::tf("zeros_written_warn", &[&(totals.data_lost)]));
    }
    if let Some(g) = &guard {
        if let Some(si) = &g.last {
            say(catalog::tf("smart_end", &[&(si.deltas_note())]));
        }
    }
    // Deltas SMART de la pasada : primera instantánea → última.
    if let (Some(p), Some(before)) = (dev_path, &smart_before) {
        match smart_query(p) {
            Ok(after) => {
                if let Some(d) = smart::delta_note(before, &after) {
                    // RF-3: en los modos quirúrgicos con sync, el
                    // delta va junto al contador de escrituras forzosas: es la
                    // prueba documental del efecto remapeante (5/197/198).
                    let fw = if matches!(mode, RunMode::Repair | RunMode::Refresh)
                        && totals.sync_writes > 0
                    {
                        catalog::tf("forced_writes_frag", &[&(totals.sync_writes)])
                    } else {
                        String::new()
                    };
                    say(catalog::tf("smart_during", &[&(d), &(fw)]));
                }
            }
            Err(_) => {}
        }
    }

    if let Some(e) = &report.error {
        // RF-5: aborto limpio por fallo de escritura de
        // infraestructura (descarga del destino).
        eprintln_safe!("error: {e}");
    }
    // El panel de cierre necesita los mismos números que acaban de imprimirse:
    // viajan como mensaje aparte, con los contadores del resumen (el panel no
    // los reinventa ni los recalcula).
    if let Some(b) = &bridge {
        let _ = b.tx.send(PanelMsg::End(PanelEnd {
            totals,
            aborted: report.aborted || report.error.is_some(),
        }));
    }
    if report.aborted || report.error.is_some() {
        // Los registros de una pasada interrumpida NO se pierden: se escribe
        // el log parcial a la cadena (S + runs parciales, SIN L — igual que
        // los registros históricos interrumpidos, que se iban escribiendo
        // incrementalmente). La reanudación con `--merge`/`--resume` fusiona
        // los flags sobre la cadena.
        if !o.no_log {
            write_chain(o, unit, report.records.clone(), src.sector_count(), queue);
        }
        say(catalog::tf("pass_aborted", &[&(report.last_sector), &(sp.display())]));
        if surgical {
            say(catalog::tf("ranges_saved", &[&(state::ranges_path(&o.log_dir, unit).display())]));
        }
        return ExitCode::from(1);
    }

    if !o.no_log {
        write_chain(o, unit, report.records.clone(), src.sector_count(), queue);
    }

    // Pasada completa: el checkpoint ya no hace falta.
    Checkpoint::remove(&sp);
    if surgical {
        // Idem el plan de tramos: la pasada quirúrgica terminó los suyos.
        state::RangePlan::remove(&state::ranges_path(&o.log_dir, unit));
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use log::{Flag, Record};

    fn opts(dir: &Path, id: u32, merge: bool) -> CommonOpts {
        CommonOpts {
            image: None,
            raw: None,
            dev: None,
            start: 0,
            end: None,
            id,
            log_dir: dir.to_path_buf(),
            id_explicit: false,
            no_log: false,
            merge,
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
            block: rescue::RESCUE_BLOCK_DEFAULT,
            retries: rescue::RESCUE_RETRIES_DEFAULT,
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
            min_read_rate: rescue::MinRate::Off,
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
            cells: surfmap::SURFMAP_DEFAULT_CELLS,
            out_path: None,
            lang: None,
        }
    }

    /// `--import-map` en las pasadas: los tramos pendientes se guardan como
    /// (inicio, FIN) — no (inicio, longitud) — y la ventana se ciñe a ellos.
    #[test]
    fn plan_quirurgico_convierte_longitudes_en_fines() {
        let dir = std::env::temp_dir().join(format!("regrow_plan_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let map = dir.join("map.log");
        fs::write(
            &map,
            "# Mapfile. Created by GNU ddrescue version 1.29\n\
             #      pos        size  status\n\
             0x00000000  0x00100000  +\n\
             0x00100000  0x00000400  ?\n\
             0x00100400  0x000ff000  +\n\
             0x001ff400  0x00000c00  /\n\
             0x00200000  0x00200000  +\n",
        )
        .unwrap();
        let mut o = opts(&dir, 7, false);
        o.import_map = Some(map.clone());
        // Dominio 8192 sectores: el mapa cubre todo (lo no mapeado cuenta pendiente).
        let plan = build_surgical_plan(&o, RunMode::Repair, 8192, (0, 8192))
            .unwrap()
            .expect("el mapa deja tramos");
        assert_eq!(plan.ranges, vec![(2048, 2050), (4090, 4096)]);
        assert_eq!(plan.total, 8);
        assert_eq!(plan.window, (2048, 4096));
        assert_eq!(plan.map_path, default_result_map(&map));
        assert!(plan.map.is_some(), "repair sí anota su resultado");
        // El sidecar queda escrito y es reparseable (base del `--resume`).
        let saved = state::RangePlan::load(&state::ranges_path(&dir, 7)).unwrap();
        assert_eq!(saved.ranges, plan.ranges);
        assert_eq!(saved.mode, RunMode::Repair);
        assert_eq!(saved.window_end, 8192);
        state::RangePlan::remove(&state::ranges_path(&dir, 7));
        fs::remove_dir_all(&dir).ok();
    }

    /// En `scan` no hay mapa de resultados: leer no arregla nada.
    #[test]
    fn plan_quirurgico_scan_no_anota_mapa() {
        let dir = std::env::temp_dir().join(format!("regrow_plan_scan_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let map = dir.join("map.log");
        fs::write(&map, "0x00000000  0x00000400  -\n").unwrap();
        let mut o = opts(&dir, 8, false);
        o.import_map = Some(map);
        let plan = build_surgical_plan(&o, RunMode::Scan, 2, (0, 2))
            .unwrap()
            .expect("hay tramos");
        assert_eq!(plan.ranges, vec![(0, 2)]);
        assert!(plan.map.is_none());
        state::RangePlan::remove(&state::ranges_path(&dir, 8));
        fs::remove_dir_all(&dir).ok();
    }

    /// Puerta de regenerate : SSD bloqueado sin flag; con flag,
    /// aviso; desconocido solo aviso; HDD libre.
    #[test]
    fn gate_regenerate_ssd() {
        assert_eq!(gate_regenerate(MediaKind::Hdd, false), Regate::Allow);
        assert_eq!(gate_regenerate(MediaKind::Hdd, true), Regate::Allow);
        assert_eq!(gate_regenerate(MediaKind::Ssd, false), Regate::Block);
        assert_eq!(gate_regenerate(MediaKind::Ssd, true), Regate::Warn);
        assert_eq!(gate_regenerate(MediaKind::Unknown, false), Regate::Warn);
    }

    /// título, autor y licencia deben verse en pantalla.
    #[test]
    fn version_line_muestra_version_y_licencia() {
        let v = version_line();
        assert!(v.starts_with("ReGrow "), "{v}");
        assert!(v.contains("TuckerDS"), "{v}");
        assert!(v.contains(env!("CARGO_PKG_VERSION")), "{v}");
        assert!(v.contains("GPL-3.0-or-later"), "{v}");
    }

    /// Techos de rescate: sufijos K/M, 'off' desactiva, 'auto' en el umbral
    /// de zona lenta.
    #[test]
    fn parse_controles_de_tasa_rescue() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["x.raw", "--raw", "1"]));
        assert_eq!(o.rate_limit, None);
        assert_eq!(o.max_error_rate, None);
        assert_eq!(o.min_read_rate, rescue::MinRate::Off);
        let o = parse_common(&s(&[
            "x.raw", "--raw", "1", "--rate-limit", "500K", "--max-error-rate", "2M",
            "--min-read-rate", "auto",
        ]));
        assert_eq!(o.rate_limit, Some(500 * 1024));
        assert_eq!(o.max_error_rate, Some(2 * 1024 * 1024));
        assert_eq!(o.min_read_rate, rescue::MinRate::Auto);
        let o = parse_common(&s(&["x.raw", "--raw", "1", "--min-read-rate", "64K"]));
        assert_eq!(o.min_read_rate, rescue::MinRate::Bytes(65536));
        let o = parse_common(&s(&["x.raw", "--raw", "1", "--rate-limit", "off"]));
        assert_eq!(o.rate_limit, None);
        let o = parse_common(&s(&["x.raw", "--raw", "1", "--requeue"]));
        assert!(o.requeue);
        let o = parse_common(&s(&["x.raw", "--raw", "1", "--preview"]));
        assert_eq!(o.preview, Some(3));
        let o = parse_common(&s(&["x.raw", "--raw", "1", "--preview", "8", "--log-rates", "ritmos.dat"]));
        assert_eq!(o.preview, Some(8));
        assert_eq!(o.log_rates, Some(PathBuf::from("ritmos.dat")));
    }

    #[test]
    fn hex_preview_estilo_ddrescue() {
        let data = b"Hola mundo!\0\0\0\0\0\0";
        let s = hex_preview(7, data, 1);
        assert!(s.contains("sector 7"), "{s}");
        assert!(s.contains("48 6f 6c 61 20 6d 75 6e 64 6f 21 00"), "{s}");
        assert!(s.contains("|Hola mundo!.....|"), "{s}");
    }

    /// --latency parsea cuatro umbrales crecientes; 'off'
    /// desactiva la clasificación; --delay-ms fija la banda superior (T4).
    #[test]
    fn parse_latencia_bandas() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["scan"]));
        assert_eq!(o.bands, Some([5, 20, 50, 200]));
        assert_eq!(o.delay_ms, 200);
        let o = parse_common(&s(&["scan", "--latency", "10,30,70,300"]));
        assert_eq!(o.bands, Some([10, 30, 70, 300]));
        assert_eq!(o.delay_ms, 300); // T4 es el umbral de retardo
        let o = parse_common(&s(&["scan", "--latency", "off"]));
        assert_eq!(o.bands, None);
        assert_eq!(o.delay_ms, 200);
        let o = parse_common(&s(&["scan", "--delay-ms", "500"]));
        assert_eq!(o.bands, Some([5, 20, 50, 500])); // --delay-ms reemplaza T4
    }

    #[test]
    fn parse_sync_flag_nivel_de_durabilidad() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        // forma espaciada y forma unida por '='
        let o = parse_common(&s(&["repair", "--sync", "off"]));
        assert_eq!(o.sync, Some(engine::SyncLevel::Off));
        let o = parse_common(&s(&["repair", "--sync=sector"]));
        assert_eq!(o.sync, Some(engine::SyncLevel::Sector));
        let o = parse_common(&s(&["scan"]));
        assert_eq!(o.sync, None); // sin flag: el default lo resuelve el modo
    }

    #[test]
    fn parse_compare_flag_auto_no_es_on() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["refresh", "--compare", "on"]));
        assert_eq!(o.compare, Some(true));
        let o = parse_common(&s(&["refresh", "--compare=off"]));
        assert_eq!(o.compare, Some(false));
        // auto == no pedir nada: el default lo resuelve resolve_compare
        let o = parse_common(&s(&["refresh", "--compare", "auto"]));
        assert_eq!(o.compare, None);
        let o = parse_common(&s(&["refresh"]));
        assert_eq!(o.compare, None);
    }

    /// el id de registros sigue al número de unidad crudo
    /// (`--raw 2` ⇒ DISK 2) salvo `--id` explícito, sin importar el orden.
    #[test]
    fn parse_id_por_defecto_sigue_a_raw() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["scan", "--raw", "2"]));
        assert_eq!((o.id, o.id_explicit), (2, false));
        // --id explícito gana aunque vaya antes que --raw.
        let o = parse_common(&s(&["scan", "--id", "1", "--raw", "2"]));
        assert_eq!((o.id, o.id_explicit), (1, true));
        // Imagen sin --raw: id 1 por defecto.
        let o = parse_common(&s(&["img.raw"]));
        assert_eq!((o.id, o.id_explicit), (1, false));
    }

    /// `--verify` enciende la comprobación directa; `--timeout` fija el plazo
    /// por comando (defecto 30 s, acotado a un rango sensato).
    #[test]
    fn parse_verify_y_timeout() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["speedtest"]));
        assert!(!o.verify);
        assert_eq!(o.timeout_secs, 30);
        let o = parse_common(&s(&["speedtest", "--verify", "--timeout", "90"]));
        assert!(o.verify);
        assert_eq!(o.timeout_secs, 90);
        let o = parse_common(&s(&["prescan", "--verify", "--timeout", "0"]));
        assert_eq!(o.timeout_secs, 1, "el plazo se acota al menos a 1 s");
    }

    /// `--seek` activa el modo de sondeo de posicionamiento en speedtest.
    #[test]
    fn parse_seek() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["speedtest"]));
        assert!(!o.seek);
        let o = parse_common(&s(&["speedtest", "--seek"]));
        assert!(o.seek);
        assert!(!o.verify, "seek no activa verify por sí solo");
    }

    /// sanitize exige modo y destino crudo; sin --allow-data-loss se rechaza
    /// antes de tocar nada (el dispositivo de prueba no existe a propósito).
    #[test]
    fn sanitize_exige_modo_destino_y_permiso() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        assert_eq!(cli_sanitize(&s(&[])), ExitCode::from(2), "falta el modo");
        assert_eq!(
            cli_sanitize(&s(&["sin-modo", "--dev", "/dev/x"])),
            ExitCode::from(2)
        );
        assert_eq!(
            cli_sanitize(&s(&["block-erase", "--id", "9"])),
            ExitCode::from(2),
            "sin --dev/--raw no hay medio que sanear"
        );
        assert_eq!(
            cli_sanitize(&s(&["block-erase", "--dev", "/dev/regrow-no-existe-zz"])),
            ExitCode::from(3),
            "sin --allow-data-loss no se llega ni a pedir confirmación"
        );
    }

    /// `--from` alimenta el origen del clonado.
    #[test]
    fn parse_from_origen_de_clone() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["clone", "--from", "src.raw", "--dev", "/dev/loop0"]));
        assert_eq!(o.from.as_deref(), Some(Path::new("src.raw")));
        let o = parse_common(&s(&["clone"]));
        assert!(o.from.is_none());
    }

    /// Gates de `clone` que abortan antes de tocar nada: sin origen, sin
    /// destino crudo, ruta posicional (eso es rescue), sin aceptar la ausencia
    /// de sidecar, y autocopia sobre el mismo disco.
    #[test]
    fn clone_gates_previos() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        // Sin --from.
        assert_eq!(
            cli_clone(&parse_common(&s(&["--dev", "/dev/regrow-no-existe-zz"]))),
            ExitCode::from(2)
        );
        // Sin destino crudo.
        assert_eq!(cli_clone(&parse_common(&s(&["--from", "src.raw"]))), ExitCode::from(2));
        // Ruta posicional: en clone no es el destino (eso es rescue).
        assert_eq!(
            cli_clone(&parse_common(&s(&["dest.raw", "--from", "src.raw", "--dev", "/dev/x"]))),
            ExitCode::from(2)
        );
        // Sin aceptar explícitamente la ausencia de sidecar.
        assert_eq!(
            cli_clone(&parse_common(&s(&["--from", "src.raw", "--dev", "/dev/x"]))),
            ExitCode::from(2),
            "falta --no-backup: clone no respalda el destino"
        );
        // Autocopia: origen y destino son literalmente el mismo nodo (se usa
        // un archivo real para que el origen abra y la puerta actúe).
        let tmp = std::env::temp_dir().join(format!("regrow_same_{}", std::process::id()));
        fs::write(&tmp, vec![0u8; 4096]).unwrap();
        assert_eq!(
            cli_clone(&parse_common(&s(&[
                "--from",
                &tmp.display().to_string(),
                "--dev",
                &tmp.display().to_string(),
                "--allow-data-loss",
                "--no-backup",
                "--yes",
            ]))),
            ExitCode::from(2),
            "mismo nodo: bloqueado antes de abrir el destino"
        );
        let _ = fs::remove_file(&tmp);
        // Partición del disco origen: la clave de disco unifica ambos nodos.
        assert!(same_device(Path::new("/dev/sdb"), Path::new("/dev/sdb5")));
        assert!(same_device(Path::new("/dev/nvme0n1"), Path::new("/dev/nvme0n1p2")));
        assert!(!same_device(Path::new("/dev/sda"), Path::new("/dev/sdb")));
    }

    /// Flujo completo de `clone` sobre archivos: en macOS RawDisk abre un
    /// archivo sin banderas especiales y el destino crudo puede ser un archivo
    /// normal. En Linux esta ruta se valida en campo contra dispositivos de
    /// bucle reales (las banderas O_DIRECT/O_SYNC/O_EXCL no son para archivos).
    #[cfg(target_os = "macos")]
    #[test]
    fn clone_completo_sobre_archivos_y_reanudacion() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let dir = std::env::temp_dir().join(format!("regrow_clone_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("origen.raw");
        let dst = dir.join("destino.raw");
        let map = dir.join("clon.map");
        let sectors = 1000u64;
        // Origen con patrón reconocible; destino preexistente con basura.
        let data: Vec<u8> = (0..(sectors as usize * 512)).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &data).unwrap();
        fs::write(&dst, vec![0x5Au8; sectors as usize * 512]).unwrap();

        let code = cli_clone(&parse_common(&s(&[
            "--from",
            &src.display().to_string(),
            "--dev",
            &dst.display().to_string(),
            "--map",
            &map.display().to_string(),
            "--block",
            "64",
            "--allow-data-loss",
            "--no-backup",
            "--yes",
        ])));
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&dst).unwrap(), data, "el destino quedó byte a byte igual al origen");
        assert!(map.exists(), "el mapfile del clonado se escribe");

        // Reanudación: todo bueno ⇒ segunda corrida no relee ni reescribe nada
        // (el mapa lo impide) y el destino sigue idéntico.
        let code = cli_clone(&parse_common(&s(&[
            "--from",
            &src.display().to_string(),
            "--dev",
            &dst.display().to_string(),
            "--map",
            &map.display().to_string(),
            "--resume",
            "--allow-data-loss",
            "--no-backup",
            "--yes",
        ])));
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&dst).unwrap(), data);

        // Con --verify (contraste bloque a bloque) sobre un destino honesto.
        let dst2 = dir.join("dest2.raw");
        fs::write(&dst2, vec![0u8; sectors as usize * 512]).unwrap();
        let code = cli_clone(&parse_common(&s(&[
            "--from",
            &src.display().to_string(),
            "--dev",
            &dst2.display().to_string(),
            "--map",
            &dir.join("clon2.map").display().to_string(),
            "--verify",
            "--allow-data-loss",
            "--no-backup",
            "--yes",
        ])));
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&dst2).unwrap(), data, "el contraste no altera el resultado");

        // Destino más pequeño que el rango: puerta de tamaño (exit 2).
        let small = dir.join("pequeno.raw");
        fs::write(&small, vec![0u8; 200 * 512]).unwrap();
        let code = cli_clone(&parse_common(&s(&[
            "--from",
            &src.display().to_string(),
            "--dev",
            &small.display().to_string(),
            "--map",
            &dir.join("clon3.map").display().to_string(),
            "--allow-data-loss",
            "--no-backup",
            "--yes",
        ])));
        assert_eq!(code, ExitCode::from(2), "el destino debe cubrir el rango clonado");
        assert!(fs::read(&small).unwrap().iter().all(|&b| b == 0), "no se tocó nada");

        // Sin --allow-data-loss pero con todo lo demás: puerta 3, intacto.
        // (usa un destino del tamaño correcto para llegar hasta la puerta).
        let code = cli_clone(&parse_common(&s(&[
            "--from",
            &src.display().to_string(),
            "--dev",
            &dst.display().to_string(),
            "--map",
            &dir.join("clon4.map").display().to_string(),
            "--no-backup",
        ])));
        assert_eq!(code, ExitCode::from(3));
        assert_eq!(fs::read(&dst).unwrap(), data, "sin permiso no se toca nada");

        let _ = fs::remove_dir_all(&dir);
    }

    /// La rama de abort del process_run vuelca los records parciales a la
    /// cadena (S + runs, SIN L). Test directo sobre write_chain simulando
    /// las dos pasadas (interrumpida → reanudada con merge).
    #[test]
    fn log_parcial_en_abort_se_conserva_y_el_merge_lo_recupera() {
        let dir = std::env::temp_dir().join(format!("regrow_partial_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // Pasada 1 interrumpida en el sector 40: S(0) y B(10)x2 ya detectados.
        let o = opts(&dir, 5, false);
        write_chain(
            &o,
            5,
            vec![
                Record {
                    sector: 0,
                    flag: Flag::S,
                    run: 1,
                },
                Record {
                    sector: 10,
                    flag: Flag::B,
                    run: 2,
                },
            ],
            100,
            Queue::None,
        );
        let t = fs::read_to_string(dir.join("DISK5.LOG")).unwrap();
        assert!(t.contains("0=S1"), "log parcial: {t}");
        assert!(t.contains("10=B2"), "flag conservado: {t}");
        assert!(!t.contains("=L1"), "pasada interrumpida: sin L: {t}");
        assert!(dir.join("disklist.cfg").exists());

        // Pasada 2 reanudada (merge): span 50..100 completo.
        let o2 = CommonOpts {
            merge: true,
            ..o.clone()
        };
        write_chain(
            &o2,
            5,
            vec![
                Record {
                    sector: 50,
                    flag: Flag::S,
                    run: 1,
                },
                Record {
                    sector: 99,
                    flag: Flag::L,
                    run: 1,
                },
            ],
            100,
            Queue::None,
        );
        let t2 = fs::read_to_string(dir.join("DISK5.LOG")).unwrap();
        assert!(t2.contains("10=B2"), "merge conserva el flag de la pasada cortada: {t2}");
        // el span fusionado es el HISTÓRICO — el reanudar en 50
        // no borra el hecho de que el disco se empezó a escanear en 0.
        assert!(t2.contains("0=S1"), "span histórico preservado: {t2}");
        assert!(!t2.contains("50=S1"), "no se duplica el borde S: {t2}");
        assert!(t2.contains("99=L1"));
        // La rotación en cascada conserva el log parcial previo en .001.
        let t001 = fs::read_to_string(dir.join("DISK5.001")).unwrap();
        assert!(t001.contains("10=B2"));
        fs::remove_dir_all(&dir).ok();
    }

    /// Los números ioctl se DERIVAN de su codificación oficial
    /// (_IOR en BSD / _IO en Linux), no de transcribir constantes a mano.
    #[test]
    fn tiocgwinsz_derivada_no_transcrita() {
        // BSD/Darwin: _IOR('t', 104, struct winsize) → 0x40087468.
        assert_eq!(tui::_ior(b't', 104, 8), 0x4008_7468);
        // Linux: _IO('T', 0x13) → 0x5413.
        assert_eq!(tui::_io(b'T', 0x13), 0x5413);
        // El winsize real hace sizeof() = 8 (4×u16) en macOS y Linux.
        assert_eq!(core::mem::size_of::<std::mem::MaybeUninit<[u16; 4]>>(), 8);
    }

    /// Panel en terminal estrecha: NINGUNA fila puede superar el ancho
    /// (si envuelve, el ESC[nA desalinea y cascadearía — bug de campo).
    #[test]
    fn live_rows_caben_en_terminal_estrecha() {
        let paint = tui::Paint {
            on: false,
            cols: 72,
        };
        let stats = EngineStats {
            scanned: 489833,
            bad: 3,
            recovered: 1,
            delays: 2,
            // contadores de durabilidad inflados a propósito: la fila extra
            // debe recortarse al ancho del terminal (RF-6 sin romper el panel)
            sync_writes: 999,
            sync_ms: 123456,
            already_good: 7777777,
            ..Default::default()
        };
        let dur = "sync off · compare off · nodo crudo: fsync (caché del medio n/a)";
        let rows = live_rows(
            RunMode::Scan,
            &[Cell::Scan; GRID_CELLS],
            &stats,
            15_974_400,
            4500,
            &dur,
            &paint,
        );
        for r in &rows {
            assert!(
                r.chars().count() <= paint.width(),
                "fila de {} cols no cabe en {}: {r}",
                r.chars().count(),
                paint.width()
            );
        }
        assert_eq!(rows.len(), 5, "el panel añade la fila de durabilidad");
        assert!(rows[4].contains("sync off"), "durabilidad declarada en el panel: {}", rows[4]);
        // Con 72 cols la barra debe comprimirse por debajo de 50 celdas.
        let bar_len = rows[0].split('|').nth(1).unwrap().chars().count();
        assert!(bar_len < GRID_CELLS, "barra no comprimida: {}", rows[0]);
        // En terminal ancha la barra conserva las 50 celdas.
        let wide = tui::Paint {
            on: false,
            cols: 200,
        };
        let rows_w = live_rows(
            RunMode::Scan,
            &[Cell::Scan; GRID_CELLS],
            &stats,
            15_974_400,
            4500,
            &dur,
            &wide,
        );
        assert!(rows_w[0].starts_with(&format!("|{}", "\u{2588}".repeat(GRID_CELLS))));
    }

    /// `fit_bar` agrega la celda más severa del segmento que representa.
    #[test]
    fn fit_bar_preserva_los_marcadores_severos() {
        let mut cells = [Cell::Empty; GRID_CELLS];
        for c in cells.iter_mut() {
            *c = Cell::Scan;
        }
        // Bad y Delay en segmentos distintos de la barra comprimida (10
        // celdas = 5 celdas de origen por celda).
        cells[20] = Cell::Bad;
        cells[27] = Cell::Delay;
        let bar = fit_bar(&cells, 10);
        assert_eq!(bar.chars().count(), 10);
        assert!(bar.contains('B'), "se perdió el Bad: {bar}");
        assert!(bar.contains('D'), "se perdió el Delay: {bar}");
        // El Bad manda sobre un Scan en su mismo segmento.
        let mut cells2 = [Cell::Scan; GRID_CELLS];
        cells2[23] = Cell::Bad;
        assert!(fit_bar(&cells2, 10).contains('B'));
    }

    #[test]
    fn clip_cuenta_columnas_visibles_no_escapes() {
        let s = tui::clip("\x1b[31m12345678\x1b[0m", 4);
        assert_eq!(s, "\x1b[31m1234\x1b[0m");
        assert_eq!(tui::clip("abcd", 10), "abcd");
    }

    #[test]
    fn wrap_text_reparte_mensajes_largos() {
        let msg = "PASE ABORTADO en sector 489833 — registros parciales \
                   escritos; reanuda con --start 489834 --merge.";
        let w = tui::wrap_text(msg, 72);
        for l in w.lines() {
            assert!(l.chars().count() <= 71, "línea de {}: {l}", l.chars().count());
        }
        assert!(w.replace('\n', " ").contains("--merge."));
    }

    #[test]
    fn cli_parse_modo_relleno() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        // parse_common recibe args[1..]: el primer token es la imagen posicional.
        let o = parse_common(&s(&[
            "img.raw",
            "--fill-from",
            "don.img",
            "--donor-map",
            "d.log",
            "--allow-zeros",
        ]));
        assert_eq!(o.fill_from.as_deref(), Some(Path::new("don.img")));
        assert_eq!(o.donor_map.as_deref(), Some(Path::new("d.log")));
        assert!(o.allow_zeros);
        assert_eq!(o.image.as_deref(), Some(Path::new("img.raw")));
    }

    // ---- Puertas de `testwrite` (M16; la detección de montaje vive ahora en
    // la capa de dispositivo, con sus tests en source.rs) ----

    /// Imagen de prueba con contenido reconocible (no todo-cero).
    fn fixture_image(dir: &Path, sectors: u64) -> PathBuf {
        let p = dir.join("img.raw");
        let mut data = vec![0u8; (sectors * 512) as usize];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        fs::write(&p, &data).unwrap();
        p
    }

    fn tw_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("regrow_tw_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Solo la sección de registros del log (hasta la primera línea en blanco).
    /// Contar banderas sobre el texto completo es un error de medida: el pie
    /// `Created=<asctime>` contiene `=T` los martes y los jueves (`Created=Tue`,
    /// `Created=Thu`) y `=S` sábado y domingo, y el conteo dependería del día.
    fn solo_registros(text: &str) -> String {
        text.lines()
            .take_while(|l| !l.trim().is_empty())
            .collect::<Vec<&str>>()
            .join("\r\n")
    }

    #[test]
    fn testwrite_rango_completo_sin_sidecar_ni_permiso_queda_bloqueado() {
        let dir = tw_dir("full");
        let img = fixture_image(&dir, 8);
        let before = fs::read(&img).unwrap();
        let mut o = opts(&dir, 9, false);
        o.image = Some(img.clone());
        let mut src = FileImage::open_rw(&img).unwrap();
        let code = process_run(&mut src, "img", None, &o, 0, 8, RunMode::TestWrite, None, None);
        assert_eq!(code, ExitCode::from(3));
        assert_eq!(fs::read(&img).unwrap(), before, "bloqueado significa NO tocar nada");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn testwrite_quirurgica_sin_sidecar_tambien_queda_bloqueada() {
        let dir = tw_dir("surg");
        let img = fixture_image(&dir, 8);
        let mut o = opts(&dir, 10, false);
        o.image = Some(img.clone());
        let plan = SurgicalPlan {
            ranges: vec![(2, 4)],
            total: 2,
            map: None,
            map_path: dir.join("m.map"),
            export_path: None,
            window: (2, 4),
        };
        let mut src = FileImage::open_rw(&img).unwrap();
        let code = process_run(&mut src, "img", None, &o, 0, 8, RunMode::TestWrite, None, Some(plan));
        assert_eq!(code, ExitCode::from(3));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn testwrite_con_sidecar_escribe_patrones_y_deja_la_imagen_igual() {
        let dir = tw_dir("ok");
        let img = fixture_image(&dir, 8);
        let before = fs::read(&img).unwrap();
        let mut o = opts(&dir, 11, false);
        o.image = Some(img.clone());
        o.backup_dir = Some(dir.join("bk"));
        let mut src = FileImage::open_rw(&img).unwrap();
        let code = process_run(&mut src, "img", None, &o, 0, 8, RunMode::TestWrite, None, None);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(
            fs::read(&img).unwrap(),
            before,
            "tras la battery cada sector debe estar como su contenido original"
        );
        // El sidecar guarda copia de cada sector reescrito (5 escrituras × 8 sectores).
        assert!(dir.join("bk").join("DISK11.bak.raw").exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// `--generate-map` y `--skip-adaptive` se reconocen y no encienden nada más.
    #[test]
    fn parse_generate_map_y_skip_adaptive() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["d.raw", "--raw", "9"]));
        assert!(!o.generate_map);
        assert!(!o.skip_adaptive);
        let o = parse_common(&s(&[
            "d.raw",
            "--raw",
            "9",
            "--generate-map",
            "--skip-adaptive",
        ]));
        assert!(o.generate_map);
        assert!(o.skip_adaptive);
        assert!(!o.resume, "generate-map no implica resume");
    }

    /// Puertas de `--generate-map` ANTES de abrir origen ni destino: el mapa se
    /// deduce de una imagen que ya existe, así que choca con --resume (mapa
    /// continuo) y con --import-map (mapa ajeno), y exige la imagen.
    #[test]
    fn generate_map_gates_antes_de_tocar_nada() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let dir = std::env::temp_dir().join(format!("regrow_gmap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("no-existe.raw").display().to_string();
        let exists = dir.join("herencia.raw");
        fs::write(&exists, vec![0u8; 4096]).unwrap();
        let exists = exists.display().to_string();
        let dev = "/dev/regrow-no-existe-zz";

        // Imagen inexistente: no hay de dónde deducir el mapa.
        assert_eq!(
            cli_rescue(&parse_common(&s(&[&missing, "--dev", dev, "--generate-map"]))),
            ExitCode::from(2)
        );
        // Choca con --resume.
        assert_eq!(
            cli_rescue(&parse_common(&s(&[&exists, "--dev", dev, "--generate-map", "--resume"]))),
            ExitCode::from(2)
        );
        // Choca con --import-map.
        assert_eq!(
            cli_rescue(&parse_common(&s(&[
                &exists,
                "--dev",
                dev,
                "--generate-map",
                "--import-map",
                "otro.map",
            ]))),
            ExitCode::from(2)
        );
        // Ninguna puerta tocó la imagen ni creó mapa.
        assert_eq!(fs::read(&exists).unwrap(), vec![0u8; 4096]);
        assert!(!dir.join("herencia.raw.map").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// `--bulk` solo admite tamaños de barrido válidos (presupuesto de flags:
    /// un solo ajuste, valores cerrados).
    #[test]
    fn bulk_flag_valida_valores_cerrados() {
        assert_eq!(bulk_value(128), Some(128));
        assert_eq!(bulk_value(256), Some(256));
        assert_eq!(bulk_value(512), Some(512));
        assert_eq!(bulk_value(1024), Some(1024));
        assert_eq!(bulk_value(100), None);
        assert_eq!(bulk_value(2048), None);
        assert_eq!(bulk_value(0), None);

        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["x.raw", "--bulk", "512"]));
        assert_eq!(o.bulk, Some(512));
        let o = parse_common(&s(&["x.raw"]));
        assert_eq!(o.bulk, None, "sin --bulk manda el default del motor (1024)");
    }

    /// El escaneo barre por defecto (con bisturí jamás); `--no-prescan` lo
    /// apaga; en repair/refresh el barrido sigue siendo opt-in.
    #[test]
    fn scan_escanea_con_prescan_por_defecto_y_no_prescan_lo_apaga() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let eo = build_opts(
            &parse_common(&s(&["x.raw"])),
            RunMode::Scan,
            0,
            100,
            MediaKind::Unknown,
            false,
        );
        assert!(eo.prescan, "scan prescanea por defecto");
        assert_eq!(eo.bulk, None);

        let o = parse_common(&s(&["x.raw", "--no-prescan"]));
        assert!(!build_opts(&o, RunMode::Scan, 0, 100, MediaKind::Unknown, false).prescan);

        let o = parse_common(&s(&["x.raw"]));
        assert!(
            !build_opts(&o, RunMode::Repair, 0, 100, MediaKind::Unknown, false).prescan,
            "repair conserva el sector a sector por defecto"
        );
        let o = parse_common(&s(&["x.raw", "--prescan"]));
        assert!(build_opts(&o, RunMode::Repair, 0, 100, MediaKind::Unknown, false).prescan);
        assert!(build_opts(&o, RunMode::Refresh, 0, 100, MediaKind::Unknown, false).prescan);
        assert!(!build_opts(&o, RunMode::Regenerate, 0, 100, MediaKind::Unknown, false).prescan);
        assert!(
            !build_opts(&o, RunMode::Scan, 0, 100, MediaKind::Unknown, true).prescan,
            "la pasada quirúrgica no barre"
        );

        let o = parse_common(&s(&["x.raw", "--bulk", "256"]));
        assert_eq!(
            build_opts(&o, RunMode::Scan, 0, 100, MediaKind::Unknown, false).bulk,
            Some(256)
        );
    }

    /// El barrido anticipado viene activado por defecto; `--no-prefetch` lo
    /// apaga (el motor lo apaga además siempre que hay `--verify`).
    #[test]
    fn prefetch_anticipado_por_defecto_y_no_prefetch_lo_apaga() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let o = parse_common(&s(&["x.raw"]));
        assert!(
            build_opts(&o, RunMode::Scan, 0, 100, MediaKind::Unknown, false).prefetch,
            "el barrido bulk anticipa por defecto"
        );
        let o = parse_common(&s(&["x.raw", "--no-prefetch"]));
        assert!(
            !build_opts(&o, RunMode::Scan, 0, 100, MediaKind::Unknown, false).prefetch,
            "--no-prefetch lee en seco"
        );
    }

    // ---- El flag `--jobs` y su puerta (RF-5; decisión D3) ----

    #[test]
    fn jobs_se_parsea_como_entero_opcional() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        assert_eq!(parse_common(&s(&["x.raw"])).jobs, None, "sin flag decide el motor");
        assert_eq!(parse_common(&s(&["x.raw", "--jobs", "3"])).jobs, Some(3));
    }

    /// El flag --lang se acepta (es/en, case-insensitive) y queda en CommonOpts;
    /// sin flag, None (el idioma se resolverá por entorno).
    #[test]
    fn flag_lang_se_parsea_es_en_y_ausente() {
        let o = parse_common(&["x.bin", "--lang", "es"].map(String::from));
        assert_eq!(o.lang, Some(catalog::Lang::Es));
        let o2 = parse_common(&["x.bin", "--lang", "EN"].map(String::from));
        assert_eq!(o2.lang, Some(catalog::Lang::En));
        let o3 = parse_common(&["x.bin"].map(String::from));
        assert_eq!(o3.lang, None);
    }

    #[test]
    fn jobs_rechaza_medio_sin_confirmar_y_no_toca_nada() {
        let dir = tw_dir("jobs_reject");
        let img = fixture_image(&dir, 64);
        let before = fs::read(&img).unwrap();
        let mut o = opts(&dir, 21, false);
        o.image = Some(img.clone());
        o.jobs = Some(2);
        let mut src = FileImage::open_ro(&img).unwrap();
        let code = process_run(&mut src, "img", None, &o, 0, 64, RunMode::Scan, None, None);
        assert_eq!(
            code,
            ExitCode::from(2),
            "sin medio sólido confirmado se rechaza: no se asume que es SSD"
        );
        assert_eq!(fs::read(&img).unwrap(), before, "rechazar no significa escanear igual");
        assert!(
            !state_path(&o.log_dir, o.id).exists(),
            "un rechazo no deja checkpoint ni estado"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// Regresión del caso de campo (MEMORY §126): el `/` de un mapfile
    /// ddrescue 1.29 llega como agotado pero puede ser masa jamás raspada
    /// 1:1; la pasada debe decirlo claro salvo que ya se haya reencolado.
    #[test]
    fn el_mapfile_importado_con_agotados_avisa_del_rascado_pendiente() {
        let mut m = mapfile::MapFile::new(10);
        m.set(1, 4, mapfile::MapStatus::Scraped, 2);
        let h = import_scraped_hint(&m, true, false);
        assert!(h.is_some(), "import con `/` heredado: hay aviso");
        assert!(h.unwrap().contains("--requeue"), "el aviso nombra la corrección");
        assert!(import_scraped_hint(&m, true, true).is_none(), "con --requeue no hace falta avisar");
        assert!(import_scraped_hint(&m, false, false).is_none(), "mapa propio de regrow: no se avisa");
        assert!(import_scraped_hint(&mapfile::MapFile::new(10), true, false).is_none(), "import sin agotados: silencio");
    }

    #[test]
    fn jobs_uno_hace_el_escaneo_de_siempre() {
        let dir = tw_dir("jobs_one");
        let img = fixture_image(&dir, 64);
        let before = fs::read(&img).unwrap();
        let mut o = opts(&dir, 22, false);
        o.image = Some(img.clone());
        o.jobs = Some(1);
        let mut src = FileImage::open_ro(&img).unwrap();
        let code = process_run(&mut src, "img", None, &o, 0, 64, RunMode::Scan, None, None);
        assert_eq!(code, ExitCode::SUCCESS, "--jobs 1 es el escaneo mono-hilo");
        assert_eq!(fs::read(&img).unwrap(), before, "scan no escribe");
        fs::remove_dir_all(&dir).ok();
    }

    /// Fuera del escaneo continuo el flag no tiene sentido: se avisa y la
    /// pasada sigue mono-hilo (el bisturí es quirúrgico, no un barrido).
    #[test]
    fn jobs_fuera_del_escaneo_avisa_y_sigue_mono_hilo() {
        let dir = tw_dir("jobs_mode");
        let img = fixture_image(&dir, 64);
        let mut o = opts(&dir, 23, false);
        o.image = Some(img.clone());
        o.jobs = Some(2);
        let mut src = FileImage::open_ro(&img).unwrap();
        let code = process_run(&mut src, "img", None, &o, 0, 64, RunMode::Repair, None, None);
        assert_eq!(code, ExitCode::SUCCESS, "otro modo: aviso y mono-hilo, no rechazo");
        fs::remove_dir_all(&dir).ok();
    }

    /// La decisión de hebras es pura: medio, modo y bisturí deciden; el techo es
    /// del motor y fuera del sólido detectado se rechaza.
    #[test]
    fn jobs_decision_elige_por_medio_modo_y_bisturi() {
        // Escaneo continuo: sólido 2 por defecto; mecánico o sin confirmar, 1.
        assert_eq!(
            jobs_decision(None, RunMode::Scan, false, MediaKind::Ssd),
            Ok((2, None))
        );
        assert_eq!(
            jobs_decision(None, RunMode::Scan, false, MediaKind::Hdd),
            Ok((1, None))
        );
        assert_eq!(
            jobs_decision(None, RunMode::Scan, false, MediaKind::Unknown),
            Ok((1, None))
        );
        // El techo es del motor y se avisa; 1 hebra es el escaneo de siempre.
        let (j, a) = jobs_decision(Some(9), RunMode::Scan, false, MediaKind::Ssd).unwrap();
        assert_eq!(j, engine::MAX_JOBS);
        assert!(a.unwrap().contains("clamped"), "el recorte se dice");
        assert_eq!(
            jobs_decision(Some(1), RunMode::Scan, false, MediaKind::Hdd),
            Ok((1, None))
        );
        // Rechazo explícito cuando el medio no es sólido confirmado.
        assert!(jobs_decision(Some(2), RunMode::Scan, false, MediaKind::Hdd).is_err());
        assert!(jobs_decision(Some(2), RunMode::Scan, false, MediaKind::Unknown).is_err());
        // Bisturí y otros modos: mono-hilo, con aviso si se pidió paralelizar.
        let (j, a) = jobs_decision(Some(3), RunMode::Scan, true, MediaKind::Ssd).unwrap();
        assert_eq!((j, a.is_some()), (1, true), "el bisturí es quirúrgico, no barrido");
        let (j, a) = jobs_decision(Some(2), RunMode::Regenerate, false, MediaKind::Ssd).unwrap();
        assert_eq!((j, a.is_some()), (1, true));
        // Sin pedirlo, ningún aviso.
        assert_eq!(
            jobs_decision(None, RunMode::Regenerate, false, MediaKind::Ssd),
            Ok((1, None))
        );
    }

    // ---- Cola de registros ante cortes duros (RF-10) ----

    fn rec(sector: u32, flag: Flag, run: u32) -> Record {
        Record { sector, flag, run }
    }

    /// Un `kill -9` dejó DISKn.journal con lo ya medido y ningún `.LOG`. La
    /// siguiente pasada lo planta sobre su registro y retira la cola.
    #[test]
    fn journal_huerfano_de_un_corte_duro_se_absorbe_en_el_log() {
        let dir = tw_dir("journal_absorb");
        let o = opts(&dir, 31, false);
        let jp = log::LogJournal::journal_path(&dir, 31);
        fs::write(&jp, b"10=B2\r\n30=R1\r\n").unwrap();
        // La cola se captura al abrir la pasada, como hace process_run.
        write_chain(&o, 31, vec![rec(0, Flag::S, 1), rec(63, Flag::L, 1)], 64, prior_queue(&o, 31));
        let text = fs::read_to_string(dir.join("DISK31.LOG")).unwrap();
        assert!(text.contains("10=B2"), "se perdió lo recuperado:\n{text}");
        assert!(text.contains("30=R1"), "se perdió el recuperado:\n{text}");
        assert!(
            text.contains("0=S1") && text.contains("63=L1"),
            "la pasada sigue declarando su propio rango:\n{text}"
        );
        assert!(
            !text.contains("=L2") && solo_registros(&text).matches("=L").count() == 1,
            "absorber inventó un cierre:\n{text}"
        );
        assert!(!jp.exists(), "la cola se retira solo tras escribir el .LOG");
        fs::remove_dir_all(&dir).ok();
    }

    /// Reanudando sobre la cadena: la cola se planta sobre el histórico ANTES de
    /// fusionar la pasada de hoy, y el cierre histórico no se mueve.
    #[test]
    fn journal_absorbido_se_fusiona_con_el_historico_sin_mover_el_cierre() {
        let dir = tw_dir("journal_resume");
        let o = opts(&dir, 32, false);
        // Pasada 1 (histórico cerrado).
        write_chain(
            &o,
            32,
            vec![rec(0, Flag::S, 1), rec(5, Flag::B, 5), rec(99, Flag::L, 1)],
            100,
            Queue::None,
        );
        // Corte duro de una pasada intermedia: solo quedó su cola.
        let jp = log::LogJournal::journal_path(&dir, 32);
        fs::write(&jp, b"5=B3\r\n60=R2\r\n").unwrap();
        // Pasada 3 reanudada (merge): barrido limpio del mismo rango.
        let om = opts(&dir, 32, true);
        write_chain(&om, 32, vec![rec(0, Flag::S, 1), rec(99, Flag::L, 1)], 100, prior_queue(&om, 32));
        let text = fs::read_to_string(dir.join("DISK32.LOG")).unwrap();
        assert!(text.contains("60=R2"), "se perdió el recuperado:\n{text}");
        assert!(
            solo_registros(&text).matches("=L").count() == 1 && text.contains("99=L1"),
            "el cierre histórico se movió o se inventó otro:\n{text}"
        );
        assert!(
            fs::read_to_string(dir.join("DISK32.001")).unwrap().contains("5=B5"),
            "la rotación de la cadena cambió de comportamiento"
        );
        assert!(!jp.exists(), "la cola sigue ahí después de volcada");
        fs::remove_dir_all(&dir).ok();
    }

    /// Una pasada real del CLI journaliza lo que mide y, al escribir su `.LOG`,
    /// retira la cola: sin ese retiro el journal crecería sin fin.
    #[test]
    fn una_pasada_completa_journaliza_y_retira_su_cola() {
        let dir = tw_dir("journal_retira");
        let img = fixture_image(&dir, 64);
        let mut o = opts(&dir, 33, false);
        o.image = Some(img.clone());
        let mut src = FileImage::open_ro(&img).unwrap();
        // El rango declarado excede la imagen: los sectores sin contenido salen
        // ilegibles y producen records que la pasada debe journalizar.
        let code = process_run(&mut src, "img", None, &o, 0, 128, RunMode::Scan, None, None);
        assert_eq!(code, ExitCode::SUCCESS);
        let text = fs::read_to_string(dir.join("DISK33.LOG")).unwrap();
        assert!(text.contains("=B"), "la pasada no registró los ilegibles:\n{text}");
        assert!(
            !log::LogJournal::journal_path(&dir, 33).exists(),
            "la pasada terminó y su cola sigue suelta"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// Con `--no-log` no hay registro que alimentar: tampoco cola.
    #[test]
    fn sin_registro_no_hay_cola_de_resistencia() {
        let dir = tw_dir("journal_nolog");
        let img = fixture_image(&dir, 64);
        let mut o = opts(&dir, 34, false);
        o.no_log = true;
        o.image = Some(img.clone());
        let mut src = FileImage::open_ro(&img).unwrap();
        let code = process_run(&mut src, "img", None, &o, 0, 128, RunMode::Scan, None, None);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!dir.join("DISK34.LOG").exists());
        assert!(!log::LogJournal::journal_path(&dir, 34).exists());
        fs::remove_dir_all(&dir).ok();
    }
    /// La pasada journaliza sus propios records durante el barrido (el hook
    /// vuelca a `DISKn.journal`). Al cerrar, `write_chain` NO releé ese
    /// archivo: absorbe solo lo capturado al abrir la pasada. Si se releyera,
    /// la pasada se absorbería a sí misma y contaría al operador sus propios
    /// veredictos como «un corte duro previo» que no ocurrió (defecto visto
    /// en campo: una pasada sana avisaba de 41 records recuperados).
    #[test]
    fn una_pasada_no_absorbe_lo_que_ella_misma_journaliza() {
        let dir = tw_dir("journal_no_self");
        let o = opts(&dir, 35, false);
        // Al abrir la pasada no había cola previa.
        let queue = prior_queue(&o, 35);
        assert!(matches!(queue, Queue::None));
        // Durante el barrido el hook va volcando veredictos a la cola...
        let mut j = log::LogJournal::new(log::LogJournal::journal_path(&dir, 35));
        j.append(&[rec(10, Flag::T, 1), rec(20, Flag::U, 1)]).unwrap();
        // ...y la pasada cierra con esos mismos records en su informe.
        let absorbed = write_chain(
            &o,
            35,
            vec![
                rec(0, Flag::S, 1),
                rec(10, Flag::T, 1),
                rec(20, Flag::U, 1),
                rec(63, Flag::L, 1),
            ],
            64,
            queue,
        );
        assert_eq!(absorbed, 0, "la pasada se absorbió a sí misma");
        let text = fs::read_to_string(dir.join("DISK35.LOG")).unwrap();
        assert!(
            text.contains("10=T1") && text.contains("20=U1"),
            "el cierre perdió lo journalizado:\n{text}"
        );
        assert!(
            solo_registros(&text).matches("=T").count() == 1
                && solo_registros(&text).matches("=U").count() == 1,
            "la autoabsorción duplicó veredictos:\n{text}"
        );
        assert!(
            !log::LogJournal::journal_path(&dir, 35).exists(),
            "la cola propia sigue suelta tras un cierre limpio"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// La absorción cuenta solo los veredictos capturados al ABRIR la pasada:
    /// lo que esta journaliza después no se suma.
    #[test]
    fn la_absorcion_cuenta_solo_lo_previo_a_la_pasada() {
        let dir = tw_dir("journal_previo");
        let o = opts(&dir, 37, false);
        let jp = log::LogJournal::journal_path(&dir, 37);
        fs::write(&jp, b"10=B2\r\n").unwrap(); // corte duro previo: 1 record
        let queue = prior_queue(&o, 37); // leído ANTES de journalizar lo propio
        assert!(matches!(queue, Queue::Loaded(_)));
        // Y durante esta pasada el hook sigue volcando lo suyo en la misma cola.
        log::LogJournal::new(&jp)
            .append(&[rec(30, Flag::T, 1)])
            .unwrap();
        let absorbed = write_chain(
            &o,
            37,
            vec![rec(0, Flag::S, 1), rec(30, Flag::T, 1), rec(63, Flag::L, 1)],
            64,
            queue,
        );
        assert_eq!(absorbed, 1, "contó también lo journalizado por esta pasada");
        let text = fs::read_to_string(dir.join("DISK37.LOG")).unwrap();
        assert!(text.contains("10=B2"), "se perdió el corte duro:\n{text}");
        assert!(
            solo_registros(&text).matches("=T").count() == 1,
            "el veredicto propio quedó duplicado:\n{text}"
        );
        assert!(!jp.exists(), "la cola sigue ahí tras volcada");
        fs::remove_dir_all(&dir).ok();
    }

    /// Un journal que existe pero no se pudo leer se CONSERVA intacto: la
    /// resistencia no puede depender de que la lectura haya salido bien.
    #[cfg(unix)]
    #[test]
    fn journal_no_leible_se_conserva_y_no_se_absorbe() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tw_dir("journal_noleible");
        let o = opts(&dir, 36, false);
        let jp = log::LogJournal::journal_path(&dir, 36);
        fs::write(&jp, b"10=B2\r\n").unwrap();
        fs::set_permissions(&jp, fs::Permissions::from_mode(0o000)).unwrap();
        let queue = prior_queue(&o, 36);
        assert!(matches!(queue, Queue::Unreadable), "un journal ilegible debe conservarse");
        let absorbed = write_chain(&o, 36, vec![rec(0, Flag::S, 1), rec(63, Flag::L, 1)], 64, queue);
        assert_eq!(absorbed, 0, "se absorbió un journal que no pudimos leer");
        fs::set_permissions(&jp, fs::Permissions::from_mode(0o644)).ok();
        assert!(jp.exists(), "se retiró un journal que no pudimos leer");
        fs::remove_dir_all(&dir).ok();
    }

    // ---------- puente del panel vivo (progreso + cancelación con checkpoint) ----------

    /// Fuente sintética lenta: permite ver el progreso crecer y cancelarlo a mitad.
    struct SlowSrc {
        n: u64,
        tick: Duration,
    }
    impl SectorSource for SlowSrc {
        fn sector_count(&self) -> u64 {
            self.n
        }
        fn read_sector(&mut self, _lba: u64, buf: &mut [u8; source::SECTOR_SIZE]) -> std::io::Result<()> {
            let t0 = Instant::now();
            for b in buf.iter_mut() {
                *b = 0x5A;
            }
            // Pacing con reloj de pared, no con la función de sueño: el
            // scheduler de Windows da a Sleep() quanta de decenas de ms y
            // aquí se mide la CADENCIA del motor, no la puntualidad del SO
            // durmiendo (hallazgo CI Windows 2026-12-04: la cadencia subió
            // a ~1,1 s por sector con sleep de 30 µs).
            while t0.elapsed() < self.tick {
                std::hint::spin_loop();
            }
            Ok(())
        }
        fn write_sector(&mut self, _lba: u64, buf: &[u8; source::SECTOR_SIZE]) -> std::io::Result<()> {
            let _ = buf;
            Ok(())
        }
    }

    fn panel_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("regrow_panel_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    // Fuente sintética: 30 µs por sector ⇒ un bloque bulk de 1024 tarda ~31 ms,
    // así que el motor emite su tick cada `UI_TICK` (como con un medio real
    // rápido) y el rango da para varios ticks antes de cancelar.
    const PANEL_SECTORES: u32 = 100_000;
    const PANEL_TICK: Duration = Duration::from_micros(30);

    #[test]
    fn el_puente_entrega_progreso_y_cancelar_deja_checkpoint() {
        let dir = panel_dir("cancel");
        let o = opts(&dir, 4242, false);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<PanelMsg>();
        let cancel_hilo = cancel.clone();
        let h = std::thread::spawn(move || {
            // el puente se instala EN el hilo de la pasada: solo él lo ve
            panel_install(PanelBridge {
                tx,
                cancel: cancel_hilo,
                pause: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            });
            let mut src = SlowSrc { n: PANEL_SECTORES as u64, tick: PANEL_TICK };
            let code = process_run(&mut src, "lento.img", None, &o, 0, PANEL_SECTORES, RunMode::Scan, None, None);
            panel_remove();
            code
        });
        let mut sectores = Vec::new();
        let mut lineas = Vec::new();
        let mut huecos: Vec<Duration> = Vec::new();
        let mut ultimo = Instant::now();
        let mut primer_tick = true;
        let mut vistos_mapa = false;
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(60) {
            match rx.recv_timeout(Duration::from_millis(400)) {
                Ok(PanelMsg::Tick(t)) => {
                    if primer_tick {
                        // la cadencia se mide entre ticks consecutivos: el arranque
                        // de la pasada (sondas, cabecera) no es refresco del panel
                        primer_tick = false;
                    } else {
                        huecos.push(ultimo.elapsed());
                    }
                    ultimo = Instant::now();
                    sectores.push(t.sector);
                    if t.cells.iter().any(|c| *c != Cell::Empty) {
                        vistos_mapa = true;
                    }
                    if sectores.len() >= 5 {
                        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                Ok(PanelMsg::Line(l)) => lineas.push(l),
                Ok(PanelMsg::End(_)) => {}
                Err(_) => {
                    if h.is_finished() {
                        break;
                    }
                }
            }
        }
        let code = h.join().unwrap();
        assert!(sectores.len() >= 5, "el panel recibe ticks de progreso");
        assert!(
            sectores.windows(2).all(|w| w[1] >= w[0]),
            "el progreso avanza: {sectores:?}"
        );
        assert!(vistos_mapa, "los ticks llegan con el mapa del motor pintado");
        // La garantía de cadencia se comprueba sobre la MEDIANA, no sobre el
        // peor hueco: bajo la carga de la suite el SO añade cientos de ms de
        // jitter a un solo intervalo. Si el panel bloqueara al motor, un hueco
        // se iría a segundos, y eso lo corta la segunda aserción.
        let mut sorted = huecos.clone();
        sorted.sort();
        let mediana = sorted[sorted.len() / 2];
        let peor = *sorted.last().unwrap();
        assert!(
            mediana <= Duration::from_millis(PANEL_REFRESCO_MS + 150),
            "el motor emite cada {:?}: el panel nunca va más lento de {PANEL_REFRESCO_MS} ms \
             (mediana {mediana:?}, peor {peor:?})",
            engine::UI_TICK
        );
        assert!(
            peor <= Duration::from_secs(2),
            "ningún hueco de refresco se estanca en segundos (peor {peor:?})"
        );
        assert!(
            lineas.iter().any(|l| l.contains("SCAN mode")),
            "la cabecera de la pasada llega al panel: {lineas:?}"
        );
        assert_ne!(code, ExitCode::SUCCESS, "cancelada: la pasada no se completó");
        assert!(
            lineas.iter().any(|l| l.contains("PASS ABORTED")),
            "el panel ve el aviso honesto de abortado: {lineas:?}"
        );
        // semántica 0.7.0 intacta: checkpoint en el sector exacto de la pausa
        let cp = state::load_pending(&dir, 4242)
            .unwrap()
            .expect("cancelar debe dejar checkpoint");
        assert!(
            cp.last_sector > 0 && cp.last_sector < PANEL_SECTORES,
            "checkpoint a mitad del rango: {}",
            cp.last_sector
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn la_pausa_detiene_el_avance_y_reanudar_lo_retoma() {
        // La pausa del menú (RF-6) es una puerta del puente, no un truco de
        // render: el hook deja de avanzar, así que el motor se para de verdad.
        let dir = panel_dir("pausa");
        let o = opts(&dir, 4243, false);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pause = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<PanelMsg>();
        let (c2, p2) = (
            cancel.clone(),
            pause.clone(),
        );
        let h = std::thread::spawn(move || {
            panel_install(PanelBridge {
                tx,
                cancel: c2,
                pause: p2,
            });
            let mut src = SlowSrc {
                n: PANEL_SECTORES as u64,
                tick: PANEL_TICK,
            };
            let code = process_run(
                &mut src,
                "lento.img",
                None,
                &o,
                0,
                PANEL_SECTORES,
                RunMode::Scan,
                None,
                None,
            );
            panel_remove();
            code
        });
        let mut sectores: Vec<u32> = Vec::new();
        while sectores.len() < 3 {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(PanelMsg::Tick(t)) => sectores.push(t.sector),
                Ok(_) => {}
                Err(_) => panic!("el panel no recibió progreso"),
            }
        }
        pause.store(true, std::sync::atomic::Ordering::SeqCst);
        let quieto = Instant::now();
        let mut siguio = None;
        while quieto.elapsed() < Duration::from_millis(900) {
            if let Ok(PanelMsg::Tick(t)) = rx.recv_timeout(Duration::from_millis(150)) {
                siguio = Some(t.sector);
                break;
            }
        }
        assert!(
            siguio.is_none(),
            "en pausa el motor siguió avanzando (llegó el sector {:?})",
            siguio
        );
        pause.store(false, std::sync::atomic::Ordering::SeqCst);
        let mut retomo = None;
        while retomo.is_none() && Instant::now().elapsed() < Duration::from_secs(30) {
            if let Ok(PanelMsg::Tick(t)) = rx.recv_timeout(Duration::from_millis(500)) {
                if t.sector > *sectores.last().unwrap() {
                    retomo = Some(t.sector);
                }
            }
        }
        assert!(retomo.is_some(), "reanudada, la pasada no volvió a avanzar");
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        let code = h.join().unwrap();
        assert_ne!(code, ExitCode::SUCCESS, "cancelada tras reanudar: sin completar");
        // pausa + salida: el checkpoint sigue siendo válido y está dentro del rango
        let cp = state::load_pending(&dir, 4243)
            .unwrap()
            .expect("salir de una pausa deja checkpoint");
        assert!(
            cp.last_sector > 0 && cp.last_sector < PANEL_SECTORES,
            "checkpoint dentro del rango tras pausar: {}",
            cp.last_sector
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pausar_y_salir_deja_checkpoint_en_el_sector_donde_se_pauso() {
        // Pausar congela la pasada en la frontera del tick: al salir, el
        // checkpoint queda en ese mismo sector (no se pierde trabajo hecho).
        let dir = panel_dir("pausa_salir");
        let o = opts(&dir, 4244, false);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pause = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<PanelMsg>();
        let (c2, p2) = (cancel.clone(), pause.clone());
        let h = std::thread::spawn(move || {
            panel_install(PanelBridge {
                tx,
                cancel: c2,
                pause: p2,
            });
            let mut src = SlowSrc {
                n: PANEL_SECTORES as u64,
                tick: PANEL_TICK,
            };
            let code = process_run(
                &mut src,
                "lento.img",
                None,
                &o,
                0,
                PANEL_SECTORES,
                RunMode::Scan,
                None,
                None,
            );
            panel_remove();
            code
        });
        let mut ultimo = 0u32;
        let mut pausada = false;
        loop {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(PanelMsg::Tick(t)) => {
                    ultimo = t.sector;
                    if !pausada {
                        pausada = true;
                        pause.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    if h.is_finished() {
                        break;
                    }
                }
            }
            if pausada {
                // deja de llegar progreso y entonces se sale
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_millis(900) {
                    if let Ok(PanelMsg::Tick(t)) = rx.recv_timeout(Duration::from_millis(150)) {
                        panic!("pausada: llegó un tick más (sector {})", t.sector);
                    }
                }
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let code = h.join().unwrap();
        assert_ne!(code, ExitCode::SUCCESS, "salir de la pausa aborta la pasada");
        let cp = state::load_pending(&dir, 4244)
            .unwrap()
            .expect("salir de la pausa deja checkpoint");
        assert!(
            cp.last_sector >= ultimo && cp.last_sector < PANEL_SECTORES,
            "el checkpoint no pierde lo ya recorrido (pausado tras el sector {ultimo}, \
             checkpoint {})",
            cp.last_sector
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn el_panel_no_ralentiza_la_pasada() {
        // mismo trabajo, dos caminos: con panel activo y sin él (como `tail` de CLI)
        let correr = |dir: &PathBuf, con_panel: bool| {
            let o = opts(dir, 4343, false);
            let (tx, rx) = std::sync::mpsc::channel::<PanelMsg>();
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let t0 = Instant::now();
            let h = std::thread::spawn(move || {
                if con_panel {
                    panel_install(PanelBridge {
                        tx,
                        cancel: cancel.clone(),
                        pause: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    });
                } else {
                    drop(tx);
                }
                let mut src = SlowSrc { n: PANEL_SECTORES as u64, tick: PANEL_TICK };
                let code = process_run(&mut src, "lento.img", None, &o, 0, PANEL_SECTORES, RunMode::Scan, None, None);
                panel_remove();
                code
            });
            if con_panel {
                // el panel drena su canal sin bloquear al motor (try_send del hook)
                while !h.is_finished() {
                    let _ = rx.recv_timeout(Duration::from_millis(50));
                }
                while rx.try_recv().is_ok() {}
            }
            let code = h.join().unwrap();
            let el = t0.elapsed();
            assert_eq!(code, ExitCode::SUCCESS, "pasada completa sin cancelación");
            el
        };
        let dir_a = panel_dir("sintecho");
        let dir_b = panel_dir("conpanel");
        let sin = correr(&dir_a, false);
        let con = correr(&dir_b, true);
        // tolerancia holgada: el puente no puede costar más de la mitad del trabajo
        let techo = sin + sin / 2 + Duration::from_millis(400);
        assert!(
            con <= techo,
            "con panel {:?} vs sin panel {:?} (techo {:?})",
            con,
            sin,
            techo
        );
        fs::remove_dir_all(&dir_a).ok();
        fs::remove_dir_all(&dir_b).ok();
    }
}
