//! Objectives and medium sheets for the selector (spec 006, RF-1).
//! Pure std, no feature gates: the same sheet serves the live renderer and the
//! degraded one. The machine grammar (log/mapfile/state/tokens) never passes
//! through here.

// La máquina de estados y los renderers (bloques B/C) consumen estas fichas
// en el binario; hasta entonces solo las usan los tests.
#![warn(missing_docs)]
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use super::app::Action;
use crate::engine::{self, RunMode};
use crate::source::{FileImage, MediaKind, NativeDisk, RawDisk, SectorSource};
use crate::state::{load_pending, resume_plan};
use crate::catalog;
use crate::CommonOpts;

/// Where the raw sectors come from: a native unit or a file image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Objective {
    /// Native raw unit (`rdiskN`, `\\.\PhysicalDriveN`, `/dev/sdX`)
    Raw(PathBuf),
    /// File image
    Image(PathBuf),
}

impl Objective {
    /// Opens the objective: (visible label, source). `write` is only for
    /// destructive operations already authorized.
    pub fn open(&self, write: bool) -> std::io::Result<(String, Box<dyn SectorSource>)> {
        match self {
            Objective::Raw(p) => {
                let d = RawDisk::open(p, write)?;
                Ok((p.display().to_string(), Box::new(d)))
            }
            Objective::Image(p) => {
                let f = if write {
                    FileImage::open_rw(p)?
                } else {
                    FileImage::open_ro(p)?
                };
                Ok((p.display().to_string(), Box::new(f)))
            }
        }
    }

    /// Device path when the objective is raw (what smartctl needs).
    pub fn raw_path(&self) -> Option<PathBuf> {
        match self {
            Objective::Raw(p) => Some(p.clone()),
            Objective::Image(_) => None,
        }
    }

    /// Path of the objective (raw node or image).
    pub fn path(&self) -> &PathBuf {
        match self {
            Objective::Raw(p) | Objective::Image(p) => p,
        }
    }
}

/// Raw unit number derived from the node's name: `rdiskN` and `PhysicalDriveN`
/// carry the number directly; `/dev/sdX` (Linux, letter = index as `native_name`
/// generates it) through the letter. None when it is not recognized (the menu
/// keeps the default id; `--id` fixes it).
pub fn raw_unit_number(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    if let Some(rest) = name.strip_prefix("rdisk") {
        return rest.parse::<u32>().ok();
    }
    if let Some(rest) = name.strip_prefix("PhysicalDrive") {
        return rest.parse::<u32>().ok();
    }
    if let Some(rest) = name.strip_prefix("sd") {
        let b = rest.as_bytes();
        if b.len() == 1 && b[0].is_ascii_lowercase() {
            return Some((b[0] - b'a') as u32);
        }
    }
    None
}

/// Resolves a selector entry: a bare number → native raw disk; `/dev/…` or
/// `\\.\…` → explicit raw; anything else → image.
pub fn parse_objective(line: &str) -> Option<Objective> {
    let s = line.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<u32>() {
        return Some(Objective::Raw(PathBuf::from(RawDisk::native_name(n))));
    }
    if s.starts_with("/dev/") || s.starts_with("\\\\.\\") || s.starts_with("\\\\?\\") {
        return Some(Objective::Raw(PathBuf::from(s)));
    }
    Some(Objective::Image(PathBuf::from(s)))
}

/// Resolves a selector entry: an index of the shown list (1..len) over the
/// detected native units; otherwise `parse_objective`.
pub fn resolve_objective(line: &str, natives: &[NativeDisk]) -> Option<Objective> {
    let s = line.trim();
    if let Ok(k) = s.parse::<usize>() {
        if k >= 1 && k <= natives.len() {
            return Some(Objective::Raw(natives[k - 1].path.clone()));
        }
    }
    parse_objective(s)
}

/// Objective fixed by the arguments (what the CLI's target resolution does).
pub fn from_opts(o: &crate::CommonOpts) -> Option<Objective> {
    if let Some(n) = o.raw {
        Some(Objective::Raw(PathBuf::from(crate::source::RawDisk::native_name(n))))
    } else if let Some(p) = &o.dev {
        Some(Objective::Raw(p.clone()))
    } else {
        o.image.as_ref().map(|p| Objective::Image(p.clone()))
    }
}

/// Everything the interface must know about an objective BEFORE asking: detected
/// type, gate G (image ⇒ notice, never a block) and resumability.
#[derive(Clone, Debug)]
pub struct MediaInfo {
    /// What the run reads and writes
    pub objective: Objective,
    /// Path backing it (raw node or image)
    pub path: PathBuf,
    /// Short label for the list (e.g. "rdisk1", "sda", "fase3.img").
    pub label: String,
    /// Logical sectors; None when the objective could not be opened.
    pub sectors: Option<u64>,
    /// Kind of medium; a file image means Unknown (it is not a physical drive).
    pub media: MediaKind,
    /// A `DISKn.state` checkpoint that LEFT sectors pending.
    pub resumable: bool,
}

impl MediaInfo {
    /// Gate G: a file image (not a physical medium) ⇒ notice, never a block
    /// (spec 003 semantics).
    pub fn gate_image(&self) -> bool {
        matches!(self.objective, Objective::Image(_))
    }
}

/// Is there a resumable checkpoint for this unit? Without a known unit there is
/// no way to look for one. `total` `u64::MAX` validates only the checkpoint's
/// range (objective not opened yet, or not openable).
fn is_resumable(unit: Option<u32>, total: u64, log_dir: &Path) -> bool {
    let Some(u) = unit else {
        return false;
    };
    match load_pending(log_dir, u) {
        Ok(Some(cp)) => resume_plan(&cp, cp.mode, total).is_some(),
        // ilegible o inexistente: no se ofrece reanudar (el menú ya avisa
        // del fallo de lectura al abrir la unidad seleccionada)
        Ok(None) | Err(_) => false,
    }
}

/// Sheet of a native unit already enumerated (it is not opened again:
/// `list_native_disks` opened it in read-only mode).
pub fn native_entry(d: &NativeDisk, log_dir: &Path) -> MediaInfo {
    MediaInfo {
        objective: Objective::Raw(d.path.clone()),
        path: d.path.clone(),
        label: d.label.clone(),
        sectors: Some(d.sectors),
        media: d.media,
        resumable: is_resumable(raw_unit_number(&d.path), d.sectors, log_dir),
    }
}

/// Full sheet of an explicit objective (the `r` path of the selector).
pub fn describe(obj: &Objective, unit: Option<u32>, log_dir: &Path) -> MediaInfo {
    let (sectors, media) = match obj.open(false) {
        Ok((_, src)) => (Some(src.sector_count()), src.media()),
        // sin apertura honesta: sin tamaño ni tipo (queda None, no se inventa)
        Err(_) => (None, MediaKind::Unknown),
    };
    // con tamaño validamos el plan real; sin él, solo que el checkpoint
    // exista y deje rango pendiente (u64::MAX como techo neutro).
    let total = sectors.unwrap_or(u64::MAX);
    let label = obj
        .path()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| obj.path().display().to_string());
    MediaInfo {
        objective: obj.clone(),
        path: obj.path().clone(),
        label,
        sectors,
        media,
        resumable: is_resumable(unit, total, log_dir),
    }
}

/// Detected list for the selector: accessible native units plus the invocation's
/// image (when `--dev`/`--raw` fix a raw target, its sheet is already among the
/// natives or comes from its own `describe`).
pub fn detect_list(natives: &[NativeDisk], o: &crate::CommonOpts) -> Vec<MediaInfo> {
    let mut out: Vec<MediaInfo> = natives.iter().map(|d| native_entry(d, &o.log_dir)).collect();
    if let Some(p) = &o.image {
        out.push(describe(&Objective::Image(p.clone()), Some(o.id), &o.log_dir));
    }
    out
}

/// Row of the launch panel: a setting with the value the engine is REALLY going
/// to use, whether it is available for this objective and action, and the
/// legible reason (never a setting turned off without saying why).
/// The decisions come from the engine (`resolve_prescan`, `resolve_jobs`,
/// `resolve_compare`, `resolve_sync`, `bulk_write_enabled`): this layer only
/// presents them, it never duplicates the rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptRow {
    /// Catalog key of the setting
    pub key: &'static str,
    /// Value the engine will use, as text
    pub value: String,
    /// Whether this medium and action can turn it on
    pub available: bool,
    /// Why it is off, or why it takes that value
    pub reason: String,
}

/// Effective settings of an engine run (RF-4, RF-5). `mode` is the mode the
/// action resolves to (Resume takes the checkpoint's) and `surgical` says
/// whether the run walks spans of the map (scalpel).
pub fn effective_options(
    a: Action,
    info: &MediaInfo,
    o: &CommonOpts,
    mode: RunMode,
    surgical: bool,
) -> Vec<OptRow> {
    // Las decisiones son del motor; aquí solo se formulan y se explican.
    let prescan = engine::resolve_prescan(mode, o.prescan, o.no_prescan, surgical);
    let sync = engine::resolve_sync(mode, o.sync);
    let compare = engine::resolve_compare(info.media, mode, o.compare);
    let bulk_chunk = o.bulk.unwrap_or(engine::BULK_CHUNK_DEFAULT);
    // La hebra anticipada vive dentro del barrido bulk del prescan, y el motor
    // la apaga cuando se pide verificación directa.
    let prefetch = !o.no_prefetch && !o.verify && prescan;
    let bulk_write = engine::bulk_write_enabled(mode, sync);
    // Hebras: la MISMA decisión del CLI (jobs_decision), con su aviso o su rechazo.
    let (jobs, jobs_motivo) = match crate::jobs_decision(o.jobs, mode, surgical, info.media) {
        Ok((n, aviso)) => (n, aviso),
        Err(msg) => (1, Some(msg)), // la interfaz muestra lo que el motor respondería
    };
    let continuous_scan = mode == RunMode::Scan && !surgical;

    let mut rows = Vec::new();
    rows.push(OptRow {
        key: "opt_bulk",
        value: catalog::tf("opt_val_bulk", &[&(bulk_chunk)]),
        available: prescan,
        reason: if prescan {
            catalog::t("opt_bulk_m_on")
        } else {
            catalog::t("opt_bulk_m_off")
        },
    });
    rows.push(OptRow {
        key: "opt_prefetch",
        value: if prefetch { "ON" } else { "OFF" }.to_string(),
        available: prefetch,
        reason: if o.verify {
            catalog::t("opt_prefetch_m_verify")
        } else if o.no_prefetch {
            catalog::t("opt_prefetch_m_flag")
        } else if !prescan {
            catalog::t("opt_prefetch_m_no_bulk")
        } else {
            catalog::t("opt_prefetch_m_on")
        },
    });
    rows.push(OptRow {
        key: "opt_jobs",
        value: if jobs > 1 { jobs.to_string() } else { "OFF".to_string() },
        available: jobs > 1,
        reason: match jobs_motivo {
            Some(m) => m, // el motivo es el del motor, palabra por palabra
            None if surgical => catalog::t("opt_jobs_m_surgical"),
            None if jobs > 1 => catalog::tf("opt_jobs_m_ssd", &[&(jobs), &(engine::MAX_JOBS)]),
            None if continuous_scan => match info.media {
                MediaKind::Hdd => catalog::t("opt_jobs_m_hdd"),
                MediaKind::Ssd => catalog::t("opt_jobs_m_one"),
                MediaKind::Unknown => catalog::t("opt_jobs_m_unknown"),
            },
            None => catalog::t("opt_jobs_m_not_cont"),
        },
    });
    rows.push(OptRow {
        key: "opt_durability",
        value: catalog::tf("opt_val_sync", &[&(sync.word())]),
        available: true,
        reason: if mode == RunMode::Scan {
            catalog::t("opt_dur_m_scan")
        } else {
            catalog::t("opt_dur_m_level")
        },
    });
    rows.push(OptRow {
        key: "opt_verify",
        value: if o.verify { "ON" } else { "OFF" }.to_string(),
        available: o.verify && matches!(mode, RunMode::Repair | RunMode::Refresh | RunMode::Regenerate),
        reason: match mode {
            RunMode::Scan => catalog::t("opt_verify_m_scan"),
            RunMode::TestWrite => catalog::t("opt_verify_m_battery"),
            _ if o.verify => catalog::t("opt_verify_m_on"),
            _ => catalog::t("opt_verify_m_off"),
        },
    });
    rows.push(OptRow {
        key: "opt_compare",
        value: if compare { "ON" } else { "OFF" }.to_string(),
        available: compare,
        reason: if o.compare.is_some() {
            catalog::t("opt_cmp_m_explicit")
        } else if compare {
            catalog::t("opt_cmp_m_auto_on")
        } else if mode == RunMode::Scan {
            catalog::t("opt_cmp_m_scan")
        } else if mode == RunMode::TestWrite {
            catalog::t("opt_cmp_m_battery")
        } else {
            catalog::t("opt_cmp_m_auto_off")
        },
    });
    rows.push(OptRow {
        key: "opt_prescan",
        value: if prescan { "ON" } else { "OFF" }.to_string(),
        available: prescan,
        reason: if surgical {
            catalog::t("opt_prescan_m_surgical")
        } else if mode == RunMode::Regenerate {
            catalog::t("opt_prescan_m_regen")
        } else if mode == RunMode::TestWrite {
            catalog::t("opt_prescan_m_battery")
        } else if prescan && mode == RunMode::Scan {
            catalog::t("opt_prescan_m_scan")
        } else if prescan {
            catalog::t("opt_prescan_m_optin")
        } else if o.no_prescan {
            catalog::t("opt_prescan_m_off")
        } else {
            catalog::t("opt_prescan_m_default")
        },
    });
    if mode == RunMode::Regenerate {
        // la única fila extra: cómo escribe el regenerar (bulk_write_enabled)
        rows.push(OptRow {
            key: "opt_bulk_write",
            value: if bulk_write {
                catalog::tf("opt_val_bulk_write_on", &[&(bulk_chunk)])
            } else {
                "OFF".to_string()
            },
            available: bulk_write,
            reason: if bulk_write {
                catalog::t("opt_bulkw_m_regen")
            } else {
                catalog::t("opt_bulkw_m_sync_sector")
            },
        });
    }
    let _ = a; // la acción ya resolvió `mode`; aquí solo selecciona explicaciones por modo
    rows
}

/// Context that decides the gate (not the action): what ALREADY exists out there.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ConfirmCtx {
    /// The rescue destination image already exists ⇒ the overwrite question
    pub dest_exists: bool,
    /// The fix launch was set to a dry run (spec 008): it writes nothing, so it
    /// needs no word — the projection is what the operator reads
    pub fix_dry: bool,
}

/// What must be settled BEFORE an action may execute (flow §2). No destructive
/// action is launched without its gate, and no gate is invented.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Confirmation {
    /// Executes directly (there is nothing to confirm)
    Nothing,
    /// Warnings to READ in the panel, nothing to type
    Warnings,
    /// Type the word (Spanish or English) before executing
    Word {
        /// Word the operator must type (Spanish)
        es: &'static str,
        /// Accepted English equivalent
        en: &'static str,
    },
    /// Yes/no question about overwriting the destination
    Overwrite,
}

/// Gate a run needs before it may execute: a pure function of the action and
/// what already exists. It is the single place where the † live: the machine
/// asks here, the CLI checks here, and no renderer invents its own gate.
///
/// ```
/// use regrow::menucore::app::Action;
/// use regrow::menucore::model::{confirmation_required, Confirmation, ConfirmCtx};
///
/// // cloning a medium is gated by a word the operator types (in either language)
/// assert_eq!(confirmation_required(Action::Clone, &ConfirmCtx::default()),
///            Confirmation::Word { es: "COPIAR", en: "COPY" });
///
/// // rescue asks the overwrite question ONLY when the destination is already there
/// assert_eq!(confirmation_required(Action::Rescue, &ConfirmCtx::default()),
///            Confirmation::Warnings);
/// assert_eq!(confirmation_required(Action::Rescue, &ConfirmCtx { dest_exists: true, ..ConfirmCtx::default() }),
///            Confirmation::Overwrite);
///
/// // reading needs no gate at all
/// assert_eq!(confirmation_required(Action::Scan, &ConfirmCtx::default()),
///            Confirmation::Nothing);
/// ```
pub fn confirmation_required(a: Action, ctx: &ConfirmCtx) -> Confirmation {
    use Confirmation::*;
    match a {
        // †: destructive hasta el punto de pedir una palabra escrita
        Action::Clone => Word { es: "COPIAR", en: "COPY" },
        Action::Testwrite => Word { es: "ESCRIBIR", en: "WRITE" },
        Action::Sanitize => Word { es: "BORRAR", en: "ERASE" },
        // rescue: la pregunta de sobrescritura SOLO si el destino ya existe
        // (no se pregunta por algo que todavía no está)
        Action::Rescue => {
            if ctx.dest_exists {
                Overwrite
            } else {
                Warnings
            }
        }
        // regen-rango: las advertencias del original se LEEN en el panel; no hay palabra
        Action::Regenerate => Warnings,
        // † estructuras (spec 008): reparar escribe, así que pide su palabra. El
        // ensayo (`d`) no escribe nada: se queda en advertencias para leer.
        Action::FixGpt | Action::FixBootsector => {
            if ctx.fix_dry {
                Warnings
            } else {
                Word { es: "REPARAR", en: "REPAIR" }
            }
        }
        _ => Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{EngineStats, RunMode};
    use crate::state::{state_path, Checkpoint};
    use std::fs;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("regrow_t4_{name}"));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn imagen(d: &Path, name: &str, sectors: u64) -> PathBuf {
        let p = d.join(name);
        fs::write(&p, vec![0u8; sectors as usize * 512]).unwrap();
        p
    }

    fn cp(mode: RunMode, end: u32, last: u32, unit: u32) -> Checkpoint {
        Checkpoint {
            mode,
            start: 0,
            end,
            last_sector: last,
            stats: EngineStats {
                scanned: last as u64 + 1,
                ..Default::default()
            },
            unit,
        }
    }

    fn opts(d: &Path, image: &Path) -> crate::CommonOpts {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let mut o = crate::parse_common(&s(&[image.to_str().unwrap()]));
        o.log_dir = d.to_path_buf();
        o
    }

    #[test]
    fn parse_objective_igual_que_hoy() {
        // número solo → crudo nativo por defecto del SO
        assert_eq!(
            parse_objective("4"),
            Some(Objective::Raw(PathBuf::from(RawDisk::native_name(4))))
        );
        // rutas crudas explícitas
        assert_eq!(
            parse_objective("/dev/rdisk9"),
            Some(Objective::Raw(PathBuf::from("/dev/rdisk9")))
        );
        assert_eq!(
            parse_objective("\\\\.\\PhysicalDrive4"),
            Some(Objective::Raw(PathBuf::from("\\\\.\\PhysicalDrive4")))
        );
        // cualquier otra cosa → imagen
        assert_eq!(
            parse_objective("fase3.img"),
            Some(Objective::Image(PathBuf::from("fase3.img")))
        );
        assert_eq!(parse_objective("   "), None, "vacío no es objetivo");
        // raw_unit_number sigue funcionando desde su nuevo hogar
        assert_eq!(raw_unit_number(Path::new("/dev/rdisk2")), Some(2));
        assert_eq!(raw_unit_number(Path::new("/dev/sdb")), Some(1));
        assert_eq!(raw_unit_number(Path::new("fase3.img")), None);
    }

    #[test]
    fn raw_unit_number_tabla_completa() {
        // migrados del menú 0.7.0
        assert_eq!(raw_unit_number(Path::new("/dev/rdisk0")), Some(0));
        assert_eq!(raw_unit_number(Path::new("/dev/sda")), Some(0));
        assert_eq!(raw_unit_number(Path::new("/dev/sdaa")), None);
        assert_eq!(raw_unit_number(Path::new("img.raw")), None);
    }

    #[test]
    fn resolve_objective_lista_o_disco() {
        let disks = vec![NativeDisk {
            path: PathBuf::from("/dev/rdisk2"),
            sectors: 100,
            label: "rdisk2".into(),
            media: MediaKind::Unknown,
        }];
        // Índice de la lista mostrada (1-based).
        assert_eq!(
            resolve_objective("1", &disks),
            Some(Objective::Raw(PathBuf::from("/dev/rdisk2")))
        );
        // Fuera de la lista: se interpreta como número de disco crudo, con el
        // nombre nativo del SO que ejecuta el test.
        assert_eq!(
            resolve_objective("4", &disks),
            Some(Objective::Raw(PathBuf::from(RawDisk::native_name(4))))
        );
        // Ruta explícita e imagen de archivo siguen funcionando.
        assert_eq!(
            resolve_objective("/dev/rdisk9", &disks),
            Some(Objective::Raw(PathBuf::from("/dev/rdisk9")))
        );
        assert_eq!(
            resolve_objective("disco.img", &disks),
            Some(Objective::Image(PathBuf::from("disco.img")))
        );
    }

    #[test]
    fn objective_from_opts_como_target_from_opts() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let mut o = crate::parse_common(&s(&["x.img"]));
        assert_eq!(from_opts(&o), Some(Objective::Image(PathBuf::from("x.img"))));
        o = crate::parse_common(&s(&["--raw", "3"]));
        assert_eq!(from_opts(&o), Some(Objective::Raw(PathBuf::from(RawDisk::native_name(3)))));
        o = crate::parse_common(&s(&["--dev", "/dev/rdisk9"]));
        assert_eq!(from_opts(&o), Some(Objective::Raw(PathBuf::from("/dev/rdisk9"))));
        let o = crate::parse_common(&s(&[]));
        assert_eq!(from_opts(&o), None, "sin objetivo prefijado: el selector pregunta");
    }

    #[test]
    fn imagen_ficha_tipo_desconocido_gate_g() {
        let d = dir("img_ficha");
        let img = imagen(&d, "fase3.img", 64);
        let info = describe(&Objective::Image(img.clone()), Some(1), &d);
        assert_eq!(info.sectors, Some(64), "tamaño = 64 sectores de 512 B");
        assert_eq!(info.media, MediaKind::Unknown, "imagen: tipo desconocido");
        assert!(info.gate_image(), "imagen ⇒ gate G (aviso)");
        assert_eq!(info.label, "fase3.img");
        assert!(!info.resumable, "sin checkpoint no es reanudable");
        // un crudo inexistente degrada con honestidad, no revienta
        let roto = describe(&Objective::Raw(PathBuf::from("/definitivamente/no/existe")), None, &d);
        assert_eq!(roto.sectors, None);
        assert!(!roto.resumable);
        assert!(!roto.gate_image(), "crudo: no es gate G de imagen");
    }

    #[test]
    fn reanudable_por_checkpoint_con_pendientes() {
        let d = dir("img_resume");
        let img = imagen(&d, "x.img", 64);
        // pasada Scan 0..64 interrumpida en el 10: quedan pendientes
        cp(RunMode::Scan, 64, 10, 7).save(&state_path(&d, 7)).unwrap();
        let info = describe(&Objective::Image(img), Some(7), &d);
        assert!(info.resumable, "checkpoint con sectores pendientes ⇒ reanudable");
    }

    #[test]
    fn checkpoint_agotado_o_de_otra_unidad_no_reanuda() {
        let d = dir("img_resume_off");
        let img = imagen(&d, "x.img", 64);
        // rango agotado (completado hasta el final): no queda nada
        cp(RunMode::Scan, 64, 63, 7).save(&state_path(&d, 7)).unwrap();
        let info = describe(&Objective::Image(img.clone()), Some(7), &d);
        assert!(!info.resumable, "checkpoint agotado no ofrece reanudar");
        // checkpoint de otra unidad no cuenta para esta
        let ageno = dir("img_resume_ageno");
        cp(RunMode::Scan, 64, 10, 9).save(&state_path(&ageno, 9)).unwrap();
        let info2 = describe(&Objective::Image(img), Some(7), &ageno);
        assert!(!info2.resumable, "el checkpoint debe corresponder a la unidad");
    }

    #[test]
    fn detect_lista_nativos_mas_imagen_con_fichas() {
        let d = dir("detect_list");
        let img = imagen(&d, "fase3.img", 128);
        // nativos INYECTADOS: la detección real pide root y no se simula aquí
        let natives = vec![
            NativeDisk {
                path: PathBuf::from("/dev/rdisk9"),
                sectors: 1_000,
                label: "rdisk9".into(),
                media: MediaKind::Ssd,
            },
            NativeDisk {
                path: PathBuf::from("/dev/rdisk8"),
                sectors: 2_000,
                label: "rdisk8".into(),
                media: MediaKind::Hdd,
            },
        ];
        // checkpoint pendiente del rdisk9 simulado ⇒ su ficha marca reanudable
        cp(RunMode::Scan, 1_000, 400, 9).save(&state_path(&d, 9)).unwrap();

        let list = detect_list(&natives, &opts(&d, &img));
        assert_eq!(list.len(), 3, "dos nativos + la imagen de la invocación");
        assert_eq!(list[0].label, "rdisk9");
        assert_eq!(list[0].media, MediaKind::Ssd);
        assert!(list[0].resumable, "la unidad con checkpoint se marca reanudable");
        assert!(!list[0].gate_image(), "nativo: no hay gate G de imagen");
        assert_eq!(list[1].label, "rdisk8");
        assert!(!list[1].resumable);
        assert_eq!(list[2].label, "fase3.img");
        assert_eq!(list[2].sectors, Some(128));
        assert!(list[2].gate_image(), "la imagen carga su aviso gate G");
    }

    // ---------- T10: ajustes efectivos con motivos del motor (RF-4/RF-5) ----------

    fn ficha(media: MediaKind, es_imagen: bool) -> MediaInfo {
        let obj = if es_imagen {
            Objective::Image(PathBuf::from("x.img"))
        } else {
            Objective::Raw(PathBuf::from("/dev/rdisk9"))
        };
        MediaInfo {
            label: "x".into(),
            objective: obj.clone(),
            path: obj.path().clone(),
            sectors: Some(1_000),
            media,
            resumable: false,
        }
    }

    fn base_opts() -> CommonOpts {
        crate::parse_common(&[])
    }

    fn row<'a>(rows: &'a [OptRow], key: &str) -> &'a OptRow {
        rows.iter()
            .find(|r| r.key == key)
            .unwrap_or_else(|| panic!("falta la fila {key}: {:?}", rows.iter().map(|r| r.key).collect::<Vec<_>>()))
    }

    #[test]
    fn hdd_mecanico_las_puertas_son_del_motor_con_motivo() {
        let rows = effective_options(Action::Scan, &ficha(MediaKind::Hdd, false), &base_opts(), RunMode::Scan, false);
        assert_eq!(rows.len(), 7, "una fila por ajuste");
        for r in &rows {
            assert!(!r.reason.trim().is_empty(), "{:?} sin motivo", r.key);
        }
        let j = row(&rows, "opt_jobs");
        assert!(!j.available, "en mecánico el paralelismo está apagado");
        assert_eq!(j.value, "OFF");
        assert!(j.reason.contains("mechanical"), "el motivo nombra el medio: {}", j.reason);
        // el barrido bulk es la esencia del scan: disponible y con su chunk real
        let b = row(&rows, "opt_bulk");
        assert!(b.available);
        assert!(b.value.contains(&engine::BULK_CHUNK_DEFAULT.to_string()), "{}", b.value);
        // prescan: ON por defecto en scan
        assert!(row(&rows, "opt_prescan").available);
        assert_eq!(row(&rows, "opt_prescan").value, "ON");
        // scan no escribe: no hay verificación ni comparación que hacer
        assert!(!row(&rows, "opt_verify").available);
        assert!(!row(&rows, "opt_compare").available);
        // durabilidad: el fsync del mapa/estado es siempre garantía del motor
        let d = row(&rows, "opt_durability");
        assert!(d.available);
        assert!(d.reason.contains("always"), "{}", d.reason);
    }

    #[test]
    fn ssd_detectado_jobs_disponibles_con_techo_del_motor() {
        let rows = effective_options(Action::Scan, &ficha(MediaKind::Ssd, false), &base_opts(), RunMode::Scan, false);
        let j = row(&rows, "opt_jobs");
        assert!(j.available, "sólido detectado ⇒ jobs disponible");
        assert_eq!(j.value, "2", "sin flag el motor usa 2 hebras");
        assert!(j.reason.contains("solid"), "{}", j.reason);

        // --jobs 9: el techo es del motor (MAX_JOBS) y el panel lo dice
        let mut o = base_opts();
        o.jobs = Some(9);
        let rows = effective_options(Action::Scan, &ficha(MediaKind::Ssd, false), &o, RunMode::Scan, false);
        let j = row(&rows, "opt_jobs");
        assert!(j.available);
        assert!(j.value.contains(&engine::MAX_JOBS.to_string()), "recortado al techo: {}", j.value);
        assert!(j.reason.contains("ceiling"), "{}", j.reason);

        // --jobs 1 en mecánico es legítimo: forzar mono-hilo, no es un rechazo
        let mut o = base_opts();
        o.jobs = Some(1);
        let rows = effective_options(Action::Scan, &ficha(MediaKind::Hdd, false), &o, RunMode::Scan, false);
        let j = row(&rows, "opt_jobs");
        assert!(!j.available, "con una hebra no hay paralelismo que ofrecer");
        assert!(j.reason.contains("single"), "{}", j.reason);
    }

    #[test]
    fn imagen_con_medio_sin_confirmar_no_inventa_paralelismo() {
        // imagen de archivo: medio Unknown, como siempre (gate G = aviso, no bloqueo)
        let rows = effective_options(Action::Scan, &ficha(MediaKind::Unknown, true), &base_opts(), RunMode::Scan, false);
        let j = row(&rows, "opt_jobs");
        assert!(!j.available);
        assert!(j.reason.contains("NOT DETECTED"), "honestidad de medio: {}", j.reason);
        // sobre la copia sí hay barrido bulk y prescan (es un scan normal)
        assert!(row(&rows, "opt_prescan").available);
        assert!(row(&rows, "opt_bulk").available);
    }

    #[test]
    fn tramo_del_mapa_no_barruea_ni_paraleliza() {
        // bisturí: la pasada visita tramos del mapa (surgical)
        for mode in [RunMode::Scan, RunMode::Repair] {
            let rows = effective_options(Action::Repair, &ficha(MediaKind::Ssd, false), &base_opts(), mode, true);
            let p = row(&rows, "opt_prescan");
            assert!(!p.available, "los tramos YA son la lista corta ({mode:?})");
            assert!(p.reason.contains("map ranges"), "{}", p.reason);
            let j = row(&rows, "opt_jobs");
            assert!(!j.available, "una pasada quirúrgica es medida, no barrido");
            assert_eq!(j.value, "OFF");
            assert!(j.reason.contains("single"), "{}", j.reason);
        }
    }

    #[test]
    fn prefetch_se_apaga_con_verificacion_como_en_el_motor() {
        let mut o = base_opts();
        o.verify = true;
        let rows = effective_options(Action::Repair, &ficha(MediaKind::Hdd, false), &o, RunMode::Repair, false);
        let p = row(&rows, "opt_prefetch");
        assert_eq!(p.value, "OFF");
        assert!(!p.available, "el motor no anticipa lecturas con --verify");
        assert!(p.reason.contains("verification"), "{}", p.reason);
        // sin verificación, con prescan ON, la hebra anticipada está disponible
        let rows = effective_options(Action::Scan, &ficha(MediaKind::Hdd, false), &base_opts(), RunMode::Scan, false);
        assert!(row(&rows, "opt_prefetch").available);
        // --no-prefetch lo apaga y el panel lo atribuye
        let mut o = base_opts();
        o.no_prefetch = true;
        let rows = effective_options(Action::Scan, &ficha(MediaKind::Hdd, false), &o, RunMode::Scan, false);
        assert_eq!(row(&rows, "opt_prefetch").value, "OFF");
    }

    #[test]
    fn compare_auto_solo_en_solido_detectado() {
        // refresh sobre sólido: auto enciende
        let rows = effective_options(Action::Refresh, &ficha(MediaKind::Ssd, false), &base_opts(), RunMode::Refresh, false);
        let c = row(&rows, "opt_compare");
        assert!(c.available);
        assert_eq!(c.value, "ON");
        // refresh sobre mecánico o medio sin confirmar: auto NO enciende
        for media in [MediaKind::Hdd, MediaKind::Unknown] {
            let rows = effective_options(Action::Refresh, &ficha(media, false), &base_opts(), RunMode::Refresh, false);
            let c = row(&rows, "opt_compare");
            assert_eq!(c.value, "OFF");
            assert!(!c.available);
            assert!(c.reason.contains("solid"), "{}", c.reason);
        }
        // un valor explícito manda siempre (igual que el motor)
        let mut o = base_opts();
        o.compare = Some(true);
        let rows = effective_options(Action::Repair, &ficha(MediaKind::Hdd, false), &o, RunMode::Repair, false);
        let c = row(&rows, "opt_compare");
        assert_eq!(c.value, "ON");
        assert!(c.reason.contains("explicit"), "{}", c.reason);
    }

    #[test]
    fn testwrite_y_regenerar_jamas_barruean_y_regen_dice_su_escritura_bulk() {
        // testwrite: battery por sector, jamás barrido
        let rows = effective_options(Action::Testwrite, &ficha(MediaKind::Hdd, false), &base_opts(), RunMode::TestWrite, false);
        assert_eq!(rows.len(), 7);
        let p = row(&rows, "opt_prescan");
        assert!(!p.available);
        assert!(!row(&rows, "opt_bulk").available);
        // regenerar: escribe el rango completo; su escritura sí se acumula en bloques
        let rows = effective_options(Action::Regenerate, &ficha(MediaKind::Hdd, false), &base_opts(), RunMode::Regenerate, false);
        assert_eq!(rows.len(), 8, "regenerar añade la fila de escritura bulk");
        let w = row(&rows, "opt_bulk_write");
        assert!(w.available, "regen acumula escrituras (bulk_write_enabled)");
        assert!(w.value.contains(&engine::BULK_CHUNK_DEFAULT.to_string()), "{}", w.value);
        // …salvo con --sync sector, donde la unidad natural es el sector
        let mut o = base_opts();
        o.sync = Some(engine::SyncLevel::Sector);
        let rows = effective_options(Action::Regenerate, &ficha(MediaKind::Hdd, false), &o, RunMode::Regenerate, false);
        let w = row(&rows, "opt_bulk_write");
        assert!(!w.available);
        assert!(w.reason.contains("sector"), "{}", w.reason);
    }

    #[test]
    fn los_motivos_vienen_del_motor_nunca_de_caprichos_de_la_interfaz() {
        // prueba de fuente única: las filas NO pueden contradecir al motor.
        // Se construye el EngineOptions de verdad y se comparan sus decisiones.
        let combos = [
            (RunMode::Scan, MediaKind::Unknown, false),
            (RunMode::Scan, MediaKind::Ssd, false),
            (RunMode::Scan, MediaKind::Ssd, true),
            (RunMode::Repair, MediaKind::Hdd, false),
            (RunMode::Repair, MediaKind::Ssd, true),
            (RunMode::Refresh, MediaKind::Ssd, false),
            (RunMode::Regenerate, MediaKind::Ssd, false),
            (RunMode::TestWrite, MediaKind::Hdd, false),
        ];
        for (mode, media, surgical) in combos {
            let o = base_opts();
            let e = crate::build_opts(&o, mode, 0, 1_000, media, surgical);
            let (jobs, _) = crate::jobs_decision(o.jobs, mode, surgical, media).unwrap();
            let action = Action::from_run_mode(mode);
            let rows = effective_options(action, &ficha(media, false), &o, mode, surgical);
            let r = |k: &str| row(&rows, k);
            assert_eq!(r("opt_prescan").available, e.prescan, "prescan {:?} {:?} {:?}", mode, media, surgical);
            assert_eq!(r("opt_prescan").value, if e.prescan { "ON" } else { "OFF" });
            assert_eq!(r("opt_compare").value, if e.compare { "ON" } else { "OFF" }, "compare {mode:?} {media:?}");
            assert_eq!(r("opt_compare").available, e.compare);
            assert_eq!(r("opt_verify").value, if e.verify { "ON" } else { "OFF" });
            assert_eq!(r("opt_durability").value, catalog::tf("opt_val_sync", &[&(e.sync.word())]), "sync {mode:?}");
            assert_eq!(
                r("opt_prefetch").available,
                e.prefetch && !e.verify && e.prescan,
                "prefetch {mode:?}"
            );
            assert_eq!(r("opt_bulk").available, e.prescan, "bulk {mode:?}");
            let jobs_row = r("opt_jobs");
            assert_eq!(jobs_row.available, jobs > 1, "jobs {mode:?} {media:?} => {jobs}");
            assert!(jobs_row.value.contains(&jobs.to_string()) || jobs == 1, "valor jobs: {}", jobs_row.value);
        }
    }
}
