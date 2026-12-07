//! Capa lógica de escritura (spec 008): reparación de estructuras de arranque
//! desde sus contrapartes sanas. El flujo de `run_fix` es: abrir dominio (con
//! puerta de montaje) → localizar y dictaminar contrapartes → plan → puerta de
//! caché → vista previa → ensayo (`--dry-run`) → palabra REPARAR → respaldo
//! sector a sector → escrituras con flush → manifiesto JSONL → revalidación
//! con relectura y re-dictamen. El retroceso `--restore-from` rearma el mismo
//! flujo desde los registros de ese manifiesto (`tipo=retroceso`). Las acciones
//! de menú llegan en T13. Ninguna escritura ocurre fuera del plan proyectado, y
//! ninguna sin respaldo previo.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::backup::{FileBackup, SectorBackup};
use crate::catalog;
use crate::engine::SyncLevel;
use crate::fsops;
use crate::mapfile::{crc32, MapFile};
use crate::source::{FileImage, RawDisk, SectorSource, SECTOR_SIZE};

/// Banco de pruebas sintético (T2): solo existe para los tests.
#[cfg(test)]
pub(crate) mod lab;

/// Qué estructura se va a reparar (D1: verbo propio `fix` con objetivo).
enum Target {
    Gpt,
    Bootsector,
}

/// Pedido de reparación parseado. El dominio es exactamente uno (imagen,
/// --raw o --dev). `--restore-from` rearma el mismo flujo sobre los registros
/// de un manifiesto previo (T12): misma proyección, misma palabra, manifiesto
/// propio con `tipo=retroceso`.
struct FixArgs {
    target: Target,
    image: Option<String>,
    raw: Option<u32>,
    dev: Option<String>,
    partition: Option<usize>,
    /// Ensayo (RF-5): proyectar y mostrar; cero escrituras, cero sidecars.
    dry_run: bool,
    /// D4: el protective MBR solo bajo petición explícita.
    fix_mbr: bool,
    backup_dir: Option<PathBuf>,
    backup_file: Option<PathBuf>,
    /// Solo lectura: el mapa del rescate anota la vista previa (D3).
    map: Option<PathBuf>,
    /// Durabilidad; el default de este verbo es Every (RF-6).
    sync: Option<SyncLevel>,
    /// Reemplaza teclear la palabra; no salta el resto del flujo (D2).
    yes: bool,
    /// Retroceso (T12): revertir una reparación previa desde su manifiesto.
    restore_from: Option<PathBuf>,
}

pub(crate) fn cli_fix(args: &[String]) -> ExitCode {
    cli_fix_with(args, &read_stdin_line)
}

/// El lector de la palabra es inyectable para que el flujo completo sea
/// ensayable sin terminal (T10–T12).
pub(crate) fn cli_fix_with(args: &[String], ask: &dyn Fn() -> Option<String>) -> ExitCode {
    if args.is_empty() || matches!(args[0].as_str(), "help" | "--help" | "-h") {
        return usage_fix();
    }
    let target = match args[0].as_str() {
        "gpt" => Target::Gpt,
        "bootsector" => Target::Bootsector,
        _ => return usage_fix(),
    };
    let a = match parse_fix_args(target, &args[1..]) {
        Ok(a) => a,
        Err(e) => return fix_err(format!("error: {e}")),
    };
    run_fix_with(&a, ask)
}

fn parse_fix_args(target: Target, rest: &[String]) -> Result<FixArgs, String> {
    let mut a = FixArgs {
        target,
        image: None,
        raw: None,
        dev: None,
        partition: None,
        dry_run: false,
        fix_mbr: false,
        backup_dir: None,
        backup_file: None,
        map: None,
        sync: None,
        yes: false,
        restore_from: None,
    };
    let mut i = 0usize;
    while i < rest.len() {
        let flag = rest[i].as_str();
        // consume el valor del flag: avanza i sobre él (como los CLI de fs/recover)
        let mut next = |name: &str| -> Result<String, String> {
            if i + 1 < rest.len() {
                i += 1;
                Ok(rest[i].clone())
            } else {
                Err(catalog::tf("rec_missing_value", &[&(name)]))
            }
        };
        match flag {
            "--dev" => a.dev = Some(next("--dev")?),
            "--raw" => a.raw = Some(next("--raw")?.parse::<u32>().map_err(|_| catalog::t("fs_raw_bad"))?),
            "--partition" => {
                let n: usize =
                    next("--partition")?.parse().map_err(|_| catalog::t("rec_need_partition"))?;
                if n == 0 {
                    return Err(catalog::t("fix_partition_one"));
                }
                a.partition = Some(n);
            }
            "--dry-run" => a.dry_run = true,
            "--fix-mbr" => a.fix_mbr = true,
            "--yes" => a.yes = true,
            "--backup" => a.backup_dir = Some(PathBuf::from(next("--backup")?)),
            "--backup-file" => a.backup_file = Some(PathBuf::from(next("--backup-file")?)),
            "--map" => a.map = Some(PathBuf::from(next("--map")?)),
            "--restore-from" => a.restore_from = Some(PathBuf::from(next("--restore-from")?)),
            "--sync" => {
                let raw = next("--sync")?;
                a.sync = Some(
                    SyncLevel::parse(&raw).ok_or_else(|| catalog::tf("sync_invalid", &[&raw]))?,
                );
            }
            _ if flag.starts_with('-') => return Err(catalog::tf("rec_bad_flag", &[&(flag)])),
            _ => {
                if a.image.is_some() {
                    return Err(catalog::t("fix_two_sources"));
                }
                a.image = Some(rest[i].clone());
            }
        }
        i += 1;
    }
    // Dominio exactamente uno (imagen | --raw | --dev), como en fs.
    let dominios = [a.image.is_some(), a.raw.is_some(), a.dev.is_some()]
        .iter()
        .filter(|x| **x)
        .count();
    if dominios == 0 {
        return Err(catalog::t("fs_need_source"));
    }
    if dominios > 1 {
        return Err(catalog::t("fix_two_sources"));
    }
    match a.target {
        // GPT pertenece a la tabla del disco: la partición solo aplica a bootsector.
        Target::Gpt => {
            if a.partition.is_some() {
                return Err(catalog::t("fix_gpt_no_partition"));
            }
        }
        Target::Bootsector => {
            if a.partition.is_none() {
                return Err(catalog::t("rec_need_partition"));
            }
        }
    }
    Ok(a)
}

// ---- Dictamen (T3, RF-1) -------------------------------------------------
// El estado de cada copia GPT, determinado solo por su firma y sus CRC
// propios (jamás por suposiciones). Consumido por run_fix en C4; hasta
// entonces solo lo ejercitan los tests — el allow está declarado con
// justificación, como `resolve_lang` en el bloque 007.

/// Veredicto de una copia GPT: presente (firma `EFI PART`) y salud de cada
/// CRC por separado. Un header podrido no invalida el array: son hechos
/// independientes, cada uno con su CRC propio.
#[derive(Debug)]
pub(crate) struct CopyVerdict {
    present: bool,
    header_crc_ok: bool,
    entries_crc_ok: bool,
    gpt: Option<fsops::Gpt>,
    /// Los bytes tal como fueron leídos: el plan copia de aquí sin volver al dominio.
    header: Vec<u8>,
    entries: Vec<u8>,
}

impl CopyVerdict {
    fn healthy(&self) -> bool {
        self.present && self.header_crc_ok && self.entries_crc_ok
    }
}

/// Veredicto del par de copias GPT (RF-10: son dos estructuras independientes).
#[derive(Debug)]
pub(crate) struct GptVerdict {
    primary: CopyVerdict,
    backup: CopyVerdict,
}

impl GptVerdict {
    /// Ninguna copia sirve de contraparte: no hay reparación posible (RF-1).
    fn no_healthy_copy(&self) -> bool {
        !self.primary.healthy() && !self.backup.healthy()
    }
}

fn verdict_copy(header: &[u8], entries: &[u8]) -> CopyVerdict {
    match fsops::parse_gpt(header, entries) {
        Some(g) => CopyVerdict {
            present: true,
            header_crc_ok: g.header_crc_ok,
            entries_crc_ok: g.entries_crc_ok,
            gpt: Some(g),
            header: header.to_vec(),
            entries: entries.to_vec(),
        },
        None => CopyVerdict {
            present: false,
            header_crc_ok: false,
            entries_crc_ok: false,
            gpt: None,
            header: header.to_vec(),
            entries: entries.to_vec(),
        },
    }
}

/// Dictamen del GPT completo a partir de los bytes ya leídos de ambas copias.
/// Función pura: sin reloj, sin dominio, sin efectos.
fn verdict_gpt(
    primary_header: &[u8],
    primary_entries: &[u8],
    backup_header: &[u8],
    backup_entries: &[u8],
) -> GptVerdict {
    GptVerdict {
        primary: verdict_copy(primary_header, primary_entries),
        backup: verdict_copy(backup_header, backup_entries),
    }
}

// ---- Plan GPT (T4, RF-2/10/11) --------------------------------------------

/// Una escritura proyectada: sector exacto, contenido exacto, clase y origen.
/// Nada se ejecuta sin haber aparecido aquí (RF-2: ninguna escritura fuera de
/// estos rangos; RF-5: todo visible en la vista previa).
#[derive(Debug)]
pub(crate) struct SectorWrite {
    lba: u64,
    bytes: Vec<u8>,
    kind: WriteKind,
    origin: OriginRef,
    /// Hash del contenido actual en ese mismo span: lo que el respaldo guarda
    /// y lo que el manifiesto registra como `anterior` (T9/T12).
    current_hash: u32,
}

/// Hash del contenido actual sobre el span que se va a sobrescribir.
fn current_hash_of(current: &[u8], span: usize) -> u32 {
    crc32(&current[..span.min(current.len())])
}

/// Clase de la escritura; se corresponde con el `tipo` del manifiesto (T9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteKind {
    Header,
    Array,
    Mbr,
    BootPrimary,
    BootBackup,
    /// Retroceso (T12): devolver el span a sus bytes «anterior» guardados.
    Rollback,
}

/// De dónde sale el contenido propuesto: una copia sana contraria o la
/// geometría de una copia sana. Ningún otro origen existe (sala limpia:
/// regrow repara desde contrapartes verificadas, no inventa).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OriginRef {
    PrimaryCopy,
    BackupCopy,
    HealthyGeometry,
    /// El contenido sale del sidecar de respaldo por sector (retroceso, T12).
    StoredBackup,
}

/// Por qué no hay plan: negativa diagnosticada (RF-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanRefusal {
    /// Ninguna copia pasa su CRC de header: no hay header del que reconstruir.
    HeaderSourceLost,
    /// Ninguna copia tiene un array sano que copiar: un array no se inventa.
    ArrayNotRestorable,
    /// Ninguna copia del arranque parsea y concuerda con la geometría de la
    /// partición: no hay contraparte verificada de la que copiar.
    NoBootCounterpart,
}

fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn healthy_anchor(v: &GptVerdict) -> Option<&fsops::Gpt> {
    v.primary.gpt.as_ref().filter(|_| v.primary.header_crc_ok).or_else(|| {
        v.backup.gpt.as_ref().filter(|_| v.backup.header_crc_ok)
    })
}

/// Repara un lado del par a partir de su contraparte (RF-10: cada lado es una
/// reparación independiente). Orden dentro del lado: array primero y header
/// después — interrumpida entre los dos, el header viejo sigue apuntando a su
/// propio array intacto en la contraparte sana (plan 008).
fn plan_side(
    copy: &CopyVerdict,
    counterpart: &CopyVerdict,
    origin: OriginRef,
    is_primary: bool,
    sector_size: usize,
) -> Result<Vec<SectorWrite>, PlanRefusal> {
    let header_needs = !(copy.present && copy.header_crc_ok);
    let array_needs = !(copy.present && copy.entries_crc_ok);
    if !header_needs && !array_needs {
        return Ok(Vec::new()); // RF-11: lado sano, cero escrituras
    }
    let mut out = Vec::new();

    // ── array: se copia tal cual el de la contraparte (con su CRC verificado).
    let mut dest_array_lba: Option<u64> = None;
    if array_needs {
        if !counterpart.entries_crc_ok || counterpart.entries.is_empty() {
            return Err(PlanRefusal::ArrayNotRestorable);
        }
        dest_array_lba = Some(if !header_needs {
            // nuestro header está sano (CRC pasó): su entries_lba declarado es digno de fe
            copy.gpt.as_ref().expect("header sano implica parse reciente").entries_lba
        } else if is_primary {
            // reconstruiremos el header: colocación canónica — el array primario
            // ocupa los sectores justo detrás de su header
            dest_header_lba_of(counterpart, true) + 1
        } else {
            // el array backup termina justo antes de su header
            let array_sectors = counterpart.entries.len().div_ceil(sector_size) as u64;
            dest_header_lba_of(counterpart, false) - array_sectors
        });
        out.push(SectorWrite {
            lba: dest_array_lba.expect("calculado arriba"),
            bytes: counterpart.entries.clone(),
            kind: WriteKind::Array,
            origin,
            current_hash: current_hash_of(&copy.entries, counterpart.entries.len()),
        });
    }

    // ── header: reconstrucción desde el header sano de la contraparte.
    if header_needs {
        let anchor = match counterpart.gpt.as_ref() {
            Some(g) if counterpart.header_crc_ok => g,
            _ => return Err(PlanRefusal::HeaderSourceLost),
        };
        let dest_header_lba = anchor.alternate_lba; // el alternate sano dice dónde vive nuestro header
        let array_lba = dest_array_lba.unwrap_or_else(|| {
            // solo el header se reconstruye: el array sano sigue donde estaba
            let array_sectors = copy.entries.len().div_ceil(sector_size) as u64;
            if is_primary {
                dest_header_lba + 1
            } else {
                dest_header_lba - array_sectors
            }
        });
        let mut hdr = counterpart.header.clone();
        put_u32(&mut hdr, 16, 0); // CRC propio a cero durante el cálculo
        put_u64(&mut hdr, 24, dest_header_lba); // my_lba
        put_u64(&mut hdr, 32, anchor.my_lba); // alternate: la copia sana
        put_u64(&mut hdr, 72, array_lba);
        // el CRC del array es el que la contraparte declaró para ESAS mismas bytes
        hdr[88..92].copy_from_slice(&counterpart.header[88..92]);
        let hdr_size = u32::from_le_bytes(hdr[12..16].try_into().unwrap()).clamp(92, 512) as usize;
        let hdr_crc = crc32(&hdr[..hdr_size]);
        put_u32(&mut hdr, 16, hdr_crc);
        out.push(SectorWrite {
            lba: dest_header_lba,
            bytes: hdr.clone(),
            kind: WriteKind::Header,
            origin,
            current_hash: current_hash_of(&copy.header, hdr.len()),
        });
    }
    Ok(out)
}

/// Posición canónica del header de este lado, dicha por la contraparte sana.
fn dest_header_lba_of(counterpart: &CopyVerdict, _is_primary: bool) -> u64 {
    counterpart.gpt.as_ref().map(|g| g.alternate_lba).unwrap_or(0)
}

/// Plan completo del GPT (y protective MBR solo bajo petición explícita, D4).
/// Función pura: dictámenes dentro, `SectorWrite`s fuera; cero efectos.
fn plan_gpt(
    v: &GptVerdict,
    want_mbr: bool,
    sector_size: usize,
    mbr0: Option<&[u8]>,
) -> Result<Vec<SectorWrite>, PlanRefusal> {
    let mut plan = plan_side(&v.primary, &v.backup, OriginRef::BackupCopy, true, sector_size)?;
    plan.extend(plan_side(&v.backup, &v.primary, OriginRef::PrimaryCopy, false, sector_size)?);
    if want_mbr {
        if let Some(bytes0) = mbr0 {
            // solo declarado incoherente: sin tabla alguna no se escribe sector 0 a ciegas
            let incoherent = fsops::Mbr::parse(bytes0).map(|m| !m.is_gpt_protective()).unwrap_or(false);
            if incoherent {
                let anchor = healthy_anchor(v).ok_or(PlanRefusal::HeaderSourceLost)?;
                let total = anchor.my_lba.max(anchor.alternate_lba) + 1;
                let mut mbr = vec![0u8; sector_size];
                put_u16(&mut mbr, 510, 0xAA55); // marca al final (little endian: 55 AA)
                mbr[446 + 4] = 0xEE; // entrada 0: protector GPT
                put_u32(&mut mbr, 446 + 8, 1);
                put_u32(&mut mbr, 446 + 12, (total - 1) as u32);
                plan.insert(
                    0,
                    SectorWrite {
                        lba: 0,
                        bytes: mbr.clone(),
                        kind: WriteKind::Mbr,
                        origin: OriginRef::HealthyGeometry,
                        current_hash: current_hash_of(bytes0, mbr.len()),
                    },
                );
            }
        }
    }
    Ok(plan)
}

// ---- Dictamen y plan de boot sectors (T5, RF-1/2/10) ----------------------
// Un sector de arranque no tiene CRC propio: su salud se dictamina por dos
// hechos comprobables — que el BPB parseé y que lo que declara concuerde con
// la geometría de la partición (dicha por la tabla de particiones, no por
// él mismo). Y dos copias que difieren byte a byte son, las dos, una señal:
// en FAT32 y en NTFS el respaldo es una copia idéntica del arranque.

/// Qué par de copias se dictamina: NTFS (arranque + último sector del
/// volumen) o FAT32 (arranque + respaldo en el offset declarado, `+6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootFixKind {
    Ntfs,
    Fat32,
}

/// La partición dentro de la imagen: primer y último sector (inclusive).
#[derive(Debug, Clone, Copy)]
pub(crate) struct BootGeom {
    base: u64,
    end: u64,
}

/// Veredicto de una copia del arranque: parsea su BPB y concuerda con la
/// geometría de la partición. `differ` registra que las dos copias no son
/// idénticas: es un hecho observado, jamás una suposición (RF-5 lo muestra).
#[derive(Debug)]
pub(crate) struct SideVerdict {
    parses: bool,
    consistent: bool,
    bytes: Vec<u8>,
}

impl SideVerdict {
    fn healthy(&self) -> bool {
        self.parses && self.consistent
    }
}

/// Dictamen del par de arranque. Función pura sobre los bytes ya leídos.
#[derive(Debug)]
pub(crate) struct BootVerdict {
    geom: BootGeom,
    primary: SideVerdict,
    backup: SideVerdict,
    /// Las dos copias difieren byte a byte: el manifiesto y la vista previa
    /// lo declaran; regrow no decide cuál miente por su cuenta.
    differ: bool,
}

/// Concuerda lo declarado con la geometría: NTFS dice que su volumen mide
/// `sectors_nbr + 1` sectores y su respaldo vive al final; FAT32 declara su
/// total de sectores y dónde guarda el respaldo.
fn side_consistent(kind: BootFixKind, geom: &BootGeom, bytes: &[u8]) -> bool {
    let span = geom.end - geom.base;
    match kind {
        BootFixKind::Ntfs => match fsops::parse_ntfs_bpb(bytes) {
            Some(b) => b.sectors_nbr == span,
            None => false,
        },
        BootFixKind::Fat32 => match fsops::parse_fat32_bpb(bytes) {
            Some(b) => {
                b.total_sectors == span + 1
                    && b.backup_boot_offset > 0
                    && b.backup_boot_offset as u64 <= span
            }
            None => false,
        },
    }
}

fn side_verdict(kind: BootFixKind, geom: &BootGeom, bytes: &[u8]) -> SideVerdict {
    SideVerdict {
        parses: match kind {
            BootFixKind::Ntfs => fsops::parse_ntfs_bpb(bytes).is_some(),
            BootFixKind::Fat32 => fsops::parse_fat32_bpb(bytes).is_some(),
        },
        consistent: side_consistent(kind, geom, bytes),
        bytes: bytes.to_vec(),
    }
}

fn verdict_boot(kind: BootFixKind, primary: &[u8], backup: &[u8], geom: BootGeom) -> BootVerdict {
    let primary = side_verdict(kind, &geom, primary);
    let backup = side_verdict(kind, &geom, backup);
    let differ = primary.bytes != backup.bytes;
    BootVerdict { geom, primary, backup, differ }
}

/// Sector donde vive el respaldo FAT32 según una copia sana: si el arranque
/// está podrido lo dice el propio respaldo (donde efectivamente lo encontramos).
fn fat32_backup_lba(v: &BootVerdict) -> Option<u64> {
    let offset = fsops::parse_fat32_bpb(&v.primary.bytes)
        .or_else(|| fsops::parse_fat32_bpb(&v.backup.bytes))
        .map(|b| b.backup_boot_offset as u64)?;
    if offset == 0 || v.geom.base + offset > v.geom.end {
        return None; // declarado fuera de la partición: no se escribe a ciegas
    }
    Some(v.geom.base + offset)
}

/// Plan del par de arranque (RF-10: cada copia es una reparación independiente;
/// RF-2: solo los dos sectores del par; RF-11: si ya son idénticos y sanos,
/// cero escrituras). El FSInfo FAT32 no entra: no es una copia de nadie.
fn plan_boot_fix(
    kind: BootFixKind,
    primary: &[u8],
    backup: &[u8],
    geom: &BootGeom,
) -> Result<Vec<SectorWrite>, PlanRefusal> {
    let v = verdict_boot(kind, primary, backup, *geom);
    // Par sano e idéntico: nada que escribir (RF-11).
    if !v.differ && v.primary.healthy() && v.backup.healthy() {
        return Ok(Vec::new());
    }
    // Dónde vive cada copia. El arranque siempre en `base`; el respaldo lo
    // declara una copia sana (FAT32) o lo dice la geometría (NTFS: último
    // sector del volumen).
    let backup_lba = match kind {
        BootFixKind::Ntfs => geom.end,
        BootFixKind::Fat32 => fat32_backup_lba(&v).ok_or(PlanRefusal::NoBootCounterpart)?,
    };
    let mut plan = Vec::new();
    // Fuente digna de fe: la copia que parsea y concuerda con la geometría.
    // Si ambas concuerdan pero difieren, se prefiere el arranque como fuente
    // del respaldo — el respaldo es por definición su copia — y la divergencia
    // se declara en la vista previa y el manifiesto (RF-5), con los bytes
    // previos guardados para el retroceso (T12).
    let from_backup = v.backup.healthy() && !v.primary.healthy();
    let (source, origin) = if from_backup {
        (&v.backup.bytes, OriginRef::BackupCopy)
    } else if v.primary.healthy() {
        (&v.primary.bytes, OriginRef::PrimaryCopy)
    } else {
        return Err(PlanRefusal::NoBootCounterpart); // ninguna contraparte verificada
    };
    let primary_needs = !v.primary.healthy();
    // El respaldo se reescribe si está caído, o si el par difiere y el
    // arranque es la copia digna de fe: el respaldo es por definición su copia.
    let backup_needs = !v.backup.healthy() || (v.differ && !primary_needs);
    if primary_needs {
        plan.push(SectorWrite {
            lba: geom.base,
            bytes: source.clone(),
            kind: WriteKind::BootPrimary,
            origin,
            current_hash: current_hash_of(&v.primary.bytes, source.len()),
        });
    }
    if backup_needs {
        plan.push(SectorWrite {
            lba: backup_lba,
            bytes: source.clone(),
            kind: WriteKind::BootBackup,
            origin,
            current_hash: current_hash_of(&v.backup.bytes, source.len()),
        });
    }
    Ok(plan)
}

// ---- Vista previa (T7, RF-5) ----------------------------------------------

/// Etiqueta de la clase de escritura, dicha por el catálogo: ni una cadena
/// cocida en el código (NFR-2).
fn kind_label(k: WriteKind) -> String {
    catalog::t(match k {
        WriteKind::Header => "fix_kind_header",
        WriteKind::Array => "fix_kind_array",
        WriteKind::Mbr => "fix_kind_mbr",
        WriteKind::BootPrimary => "fix_kind_boot_primary",
        WriteKind::BootBackup => "fix_kind_boot_backup",
        WriteKind::Rollback => "fix_kind_retroceso",
    })
}

/// Etiqueta del origen del contenido propuesto — la prueba de que regrow copia
/// de una contraparte verificada y no inventa.
fn origin_label(o: OriginRef) -> String {
    catalog::t(match o {
        OriginRef::PrimaryCopy => "fix_origin_primary",
        OriginRef::BackupCopy => "fix_origin_backup",
        OriginRef::HealthyGeometry => "fix_origin_geometry",
        OriginRef::StoredBackup => "fix_origin_stored",
    })
}

fn hash_hex(v: u32) -> String {
    format!("{v:08x}")
}

/// Vista previa sector a sector (RF-5): una línea por escritura proyectada con
/// su span, su clase, su origen y los hashes actual→propuesto; más una
/// anotación por cada tramo de sectores que el mapa del rescate declara no
/// buenos («la reparación escribirá bytes reconstruidos sobre un original
/// declarado ilegible»). Función pura y determinista: mismo plan ⇒ mismas
/// líneas. `map_state` devuelve el carácter del mapa para un sector — `None`
/// cuando no hay `--map` — y vive desacoplado de `MapFile` para que el ensayo
/// se pueda probar sin dominio alguno.
fn render_preview(plan: &[SectorWrite], sector_size: usize, map_state: &dyn Fn(u64) -> Option<char>) -> Vec<String> {
    let mut out = vec![catalog::tf("fix_preview_header", &[&plan.len()])];
    let ss = sector_size.max(1);
    for w in plan {
        out.push(catalog::tf(
            "fix_preview_row",
            &[
                &w.lba,
                &kind_label(w.kind),
                &origin_label(w.origin),
                &hash_hex(w.current_hash),
                &hash_hex(crc32(&w.bytes)),
            ],
        ));
        let secs = (w.bytes.len().div_ceil(ss)) as u64;
        let end = w.lba + secs;
        let mut at = w.lba;
        while at < end {
            match map_state(at) {
                Some(c) if c != '+' => {
                    let mut run = at + 1;
                    while run < end && map_state(run) == Some(c) {
                        run += 1;
                    }
                    out.push(catalog::tf("fix_preview_map_note", &[&at, &(run - 1), &c]));
                    at = run;
                }
                _ => at += 1,
            }
        }
    }
    out
}

// ---- Puerta de caché de escritura (T8, RF-6, D5) -------------------------

/// Qué camino hay hasta el medio, según lo que el nodo reportó al abrirse
/// (jamás supuesto). `Ata` es el único caso cuya caché de escritura regrow
/// puede gobernar con SET FEATURES.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevKind {
    /// Imagen o archivo: no hay caché de medio que gobernar.
    Image,
    /// ATA alcanzable con SG_IO: la caché del disco se puede desactivar.
    Ata,
    /// NVMe u otro controlador sin puente SAT: no hay SET FEATURES que enviar.
    Nvme,
    /// ATA tras un puente (USB, RAID): el puente puede retener su propia caché.
    UsbBridge,
    /// El nodo no reportó qué hay delante.
    Unknown,
}

/// Decisión de la puerta. `Disabled`: apagar la caché del disco antes de
/// escribir. `Degraded(clave)`: no se puede gobernar la caché y se DECLARA el
/// motivo (clave del catálogo, con su texto en ambos idiomas) — degradar y
/// seguir, jamás refusar (D5). `NotApplicable`: destino de archivo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CacheDecision {
    Disabled,
    /// Clave del catálogo que explica la degradación.
    Degraded(&'static str),
    NotApplicable,
}

/// Puerta pura: decide a partir de lo que el nodo reportó. El efecto físico
/// vive en `ata::set_write_cache`, que run_fix llama después de esta decisión
/// y cuyo rechazo (`Unsupported`) se registra como `fix_cache_set_failed`.
fn cache_gate(kind: &DevKind) -> CacheDecision {
    match kind {
        DevKind::Image => CacheDecision::NotApplicable,
        DevKind::Ata => CacheDecision::Disabled,
        DevKind::Nvme => CacheDecision::Degraded("fix_cache_nvme"),
        DevKind::UsbBridge => CacheDecision::Degraded("fix_cache_usb_bridge"),
        DevKind::Unknown => CacheDecision::Degraded("fix_cache_unknown"),
    }
}

// ---- Manifiesto JSONL de la reparación (T9, RF-3, RF-8, D3) --------------
// El manifiesto es el único sitio donde una reparación queda anotada (D3: la
// gramática del mapfile no cambia). Sus claves son literales fijas en español
// — gramática de datos byte-estable, como la del manifiesto de `recover` — y
// los valores viajero son tokens ASCII estables. El reloj entra como
// parámetro explícito: la capa de reloj jamás se cuela en una función pura.

/// Qué clase de estructura se escribió, en token estable para el manifiesto.
fn kind_token(k: WriteKind) -> &'static str {
    match k {
        WriteKind::Header => "gpt-cabecera",
        WriteKind::Array => "gpt-array",
        WriteKind::Mbr => "mbr-protector",
        WriteKind::BootPrimary => "arranque",
        WriteKind::BootBackup => "arranque-respaldo",
        WriteKind::Rollback => "retroceso",
    }
}

/// De dónde salió el contenido, en token estable.
fn origin_token(o: OriginRef) -> &'static str {
    match o {
        OriginRef::PrimaryCopy => "copia-primaria",
        OriginRef::BackupCopy => "copia-backup",
        OriginRef::HealthyGeometry => "geometria-sana",
        OriginRef::StoredBackup => "respaldo-guardado",
    }
}

/// Una escritura de reparación registrada: sector exacto, hash del contenido
/// que había (el que el respaldo guarda), hash de lo escrito, clase, origen,
/// dominio y hora dicha por el llamador.
#[derive(Debug, Clone)]
pub(crate) struct FixRecord {
    sector: u64,
    /// Span de la escritura en sectores. El identificador es inglés; la clave
    /// serializada del manifiesto sigue siendo `sectores` (gramática de datos).
    span: usize,
    prev_hash: String,
    new_hash: String,
    kind: WriteKind,
    origin: OriginRef,
    domain: String,
    at: String,
    /// Degradación de caché declarada en esta reparación (RF-6, D5), si la hubo.
    degraded: Option<&'static str>,
}

/// Cabecera de sesión del manifiesto: qué se fue a reparar, sobre qué dominio,
/// cuántas escrituras se proyectaron y con qué degradación de caché.
#[derive(Debug, Clone)]
pub(crate) struct FixSession {
    target: &'static str,
    domain: String,
    at: String,
    planned: usize,
    degraded: Option<&'static str>,
}

impl FixRecord {
    /// Registro derivado de una escritura proyectada: `anterior` sale del hash
    /// del span actual (lo que el respaldo debe conservar) y `posterior` del
    /// contenido propuesto.
    fn of(w: &SectorWrite, domain: &str, at: &str, degraded: Option<&'static str>) -> Self {
        FixRecord {
            sector: w.lba,
            span: w.bytes.len().div_ceil(SECTOR_SIZE),
            prev_hash: hash_hex(w.current_hash),
            new_hash: hash_hex(crc32(&w.bytes)),
            kind: w.kind,
            origin: w.origin,
            domain: domain.to_string(),
            at: at.to_string(),
            degraded,
        }
    }
}

/// Clave con valor literal, escrita como la gramática de datos exige.
fn json_kv(key: &str, value: &str) -> String {
    format!("\"{}\":\"{}\"", key, crate::fsops::json_escape(value))
}

/// Línea de la cabecera de sesión. Sin degradación, el campo `degradacion` se
/// omite (no se escribe null: el manifiesto dice hechos, nunca huecos).
fn fix_session_line(s: &FixSession) -> String {
    let mut out = String::from("{");
    out.push_str(&json_kv("registro", "sesion"));
    out.push(',');
    out.push_str(&json_kv("objetivo", s.target));
    out.push(',');
    out.push_str(&json_kv("dominio", &s.domain));
    out.push(',');
    out.push_str(&json_kv("hora", &s.at));
    out.push_str(&format!(",\"escrituras\":{}", s.planned));
    if let Some(k) = s.degraded {
        out.push(',');
        out.push_str(&json_kv("degradacion", k));
    }
    out.push('}');
    out
}

/// Línea JSONL de una escritura reparada (RF-3): sector, anterior, posterior,
/// origen, tipo, dominio, hora y, si la había, la degradación declarada.
fn fix_manifest_line(r: &FixRecord) -> String {
    let mut out = String::from("{");
    out.push_str(&json_kv("registro", "escritura"));
    out.push_str(&format!(",\"sector\":{}", r.sector));
    out.push_str(&format!(",\"sectores\":{}", r.span));
    out.push(',');
    out.push_str(&json_kv("anterior", &r.prev_hash));
    out.push(',');
    out.push_str(&json_kv("posterior", &r.new_hash));
    out.push(',');
    out.push_str(&json_kv("origen", origin_token(r.origin)));
    out.push(',');
    out.push_str(&json_kv("tipo", kind_token(r.kind)));
    out.push(',');
    out.push_str(&json_kv("dominio", &r.domain));
    out.push(',');
    out.push_str(&json_kv("hora", &r.at));
    if let Some(k) = r.degraded {
        out.push(',');
        out.push_str(&json_kv("degradacion", k));
    }
    out.push('}');
    out
}

/// Manifiesto completo: cabecera de sesión + una línea por escritura, en el
/// orden en que se van a ejecutar. Determinista: mismas entradas ⇒ mismos bytes.
fn fix_manifest_text(s: &FixSession, records: &[FixRecord]) -> String {
    let mut out = String::new();
    out.push_str(&fix_session_line(s));
    out.push('\n');
    for r in records {
        out.push_str(&fix_manifest_line(r));
        out.push('\n');
    }
    out
}

// ---- Ejecución (T10, RF-2..7, RF-11, D1, D2, D6) -------------------------
// Ninguna escritura ocurre fuera del plan proyectado; ninguna sin respaldo
// previo; ninguna sin la palabra (o --yes). El reloj entra como parámetro
// capturado una sola vez por corrida.

/// Dominio abierto para escribir. La puerta de montaje ya pasó en la apertura
/// (RF-4): ninguna reparación escribe sobre un destino vivo.
struct FixDomain {
    src: Box<dyn SectorSource>,
    kind: DevKind,
}

fn open_fix(a: &FixArgs) -> Result<(String, FixDomain), String> {
    if let Some(p) = &a.image {
        let path = PathBuf::from(p);
        // Imagen bajo un montaje vivo (p. ej. montada por loop): el mismo
        // gate que los nodos crudos (RF-4).
        if let Some(mp) = crate::source::mounted_overlap(&path) {
            return Err(catalog::tf("src_mounted", &[&path.display(), &mp]));
        }
        return match FileImage::open_rw(&path) {
            Ok(s) => Ok((p.clone(), FixDomain { src: Box::new(s), kind: DevKind::Image })),
            Err(e) => Err(catalog::tf("rec_open_err", &[&p, &e])),
        };
    }
    let name = match (&a.raw, &a.dev) {
        (Some(n), _) => RawDisk::native_name(*n),
        (None, Some(d)) => d.clone(),
        _ => return Err(catalog::t("fs_need_source")),
    };
    // RawDisk::open(write=true) trae su propia puerta de montaje (RF-4).
    match RawDisk::open(Path::new(&name), true) {
        Ok(d) => {
            let governs = d.governs_write_cache();
            let kind = dev_kind_for(&name, governs);
            Ok((name, FixDomain { src: Box::new(d), kind }))
        }
        Err(e) => Err(catalog::tf("rec_open_err", &[&name, &e])),
    }
}

fn read_stdin_line() -> Option<String> {
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line),
    }
}

/// Clase del camino, dicha por lo que el nodo reporta en su nombre y por el
/// passthrough que él mismo validó al abrirse — jamás supuesta (D5).
fn dev_kind_for(name: &str, governs: bool) -> DevKind {
    let n = name.to_lowercase();
    if n.contains("usb") {
        DevKind::UsbBridge
    } else if n.contains("nvme") {
        DevKind::Nvme
    } else if governs {
        DevKind::Ata
    } else {
        DevKind::Unknown
    }
}

/// Las cuatro piezas GPT, leídas en sus posiciones candidatas: las canónicas
/// de la UEFI (header primario en LBA 1, su array detrás; la copia backup al
/// final del dominio). La posición definitiva la declara el plan.
struct GptCopies {
    mbr0: [u8; SECTOR_SIZE],
    primary_header: Vec<u8>,
    primary_entries: Vec<u8>,
    backup_header: Vec<u8>,
    backup_entries: Vec<u8>,
}

fn read_sector_of(src: &mut dyn SectorSource, lba: u64) -> Option<[u8; SECTOR_SIZE]> {
    let mut b = [0u8; SECTOR_SIZE];
    src.read_sector(lba, &mut b).ok().map(|_| b)
}

fn read_span(src: &mut dyn SectorSource, lba: u64, sectors: usize) -> Option<Vec<u8>> {
    if sectors == 0 {
        return Some(Vec::new());
    }
    let mut v = vec![0u8; sectors * SECTOR_SIZE];
    src.read_chunk(lba, sectors, &mut v).ok().map(|_| v)
}

/// Dónde y cuánto array leer: lo declarado por el propio header si es
/// plausible y el dominio lo alcanza; si no, la colocación canónica.
fn array_layout(header: &[u8], domain: u64, fallback_lba: u64, fallback_sectors: u64) -> (u64, usize) {
    if header.len() >= 92 && header[0..8] == *b"EFI PART" {
        let num = u32::from_le_bytes(header[80..84].try_into().unwrap()) as u64;
        let esz = u32::from_le_bytes(header[84..88].try_into().unwrap()) as u64;
        let elba = u64::from_le_bytes(header[72..80].try_into().unwrap());
        let sectors = (num * esz).div_ceil(SECTOR_SIZE as u64);
        if elba < domain && sectors > 0 && elba + sectors <= domain {
            return (elba, sectors as usize);
        }
    }
    let sectors = fallback_sectors.min(domain.saturating_sub(fallback_lba)) as usize;
    (fallback_lba, sectors)
}

fn read_gpt_copies(src: &mut dyn SectorSource) -> GptCopies {
    let n = src.sector_count();
    let mbr0 = read_sector_of(src, 0).unwrap_or([0u8; SECTOR_SIZE]);
    let primary_header = if n >= 2 {
        read_sector_of(src, 1).map(|b| b.to_vec()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let (pe_lba, pe_secs) = array_layout(&primary_header, n, 2, 32);
    let primary_entries = read_span(src, pe_lba, pe_secs).unwrap_or_default();
    // La cabecera backup es la primera firma «EFI PART» buscando desde el
    // final hacia atrás, en la ventana canónica de 33 sectores finales.
    let mut backup_header = Vec::new();
    let mut bh_lba: Option<u64> = None;
    let floor = n.saturating_sub(34);
    let mut l = n;
    while l > floor {
        l -= 1;
        if let Some(b) = read_sector_of(src, l) {
            if b[0..8] == *b"EFI PART" {
                backup_header = b.to_vec();
                bh_lba = Some(l);
                break;
            }
        }
    }
    let backup_entries = match bh_lba {
        Some(h) => {
            let (be_lba, be_secs) = array_layout(&backup_header, n, h.saturating_sub(32), 32);
            read_span(src, be_lba, be_secs).unwrap_or_default()
        }
        None => Vec::new(),
    };
    GptCopies { mbr0, primary_header, primary_entries, backup_header, backup_entries }
}

fn refusal_text(r: PlanRefusal) -> String {
    match r {
        PlanRefusal::HeaderSourceLost => catalog::t("fix_refusal_header_lost"),
        PlanRefusal::ArrayNotRestorable => catalog::t("fix_refusal_array_lost"),
        PlanRefusal::NoBootCounterpart => catalog::t("fix_refusal_no_boot_counterpart"),
    }
}

/// Anuncia (sin clamps) lo que el dominio no alcanza, dicho por T6.
fn announce_beyond(lb: &fsops::StructureLbas) {
    if !lb.beyond_domain.is_empty() {
        eprintln_safe!("{}", catalog::tf("fix_beyond_domain", &[&lb.beyond_domain.join(", ")]));
    }
}

/// Dictamen y plan del GPT. `announce` controla si se declara lo que el
/// dominio no alcanza: la primera pasada sí; la revalidación no, porque lo que
/// hay que oír ya se dijo al proyectar.
fn fix_plan_gpt(a: &FixArgs, dom: &mut FixDomain, announce: bool) -> Result<Vec<SectorWrite>, String> {
    let c = read_gpt_copies(&mut *dom.src);
    let v = verdict_gpt(&c.primary_header, &c.primary_entries, &c.backup_header, &c.backup_entries);
    if v.no_healthy_copy() {
        return Err(catalog::t("fix_no_healthy_copy"));
    }
    let lb = fsops::structure_lbas(
        dom.src.sector_count(),
        SECTOR_SIZE,
        v.primary.gpt.as_ref(),
        v.backup.gpt.as_ref(),
        None,
        // Sin partición declarada para este objetivo: la regla no se consulta.
        fsops::BootBackupRule::LastSectorOfVolume,
    );
    if announce {
        announce_beyond(&lb);
    }
    plan_gpt(&v, a.fix_mbr, SECTOR_SIZE, Some(&c.mbr0[..])).map_err(refusal_text)
}

/// Geometría de la partición, dicha por una tabla legible: la GPT manda
/// cuando vive (misma numeración que muestra `fs`); el MBR solo cuando no
/// hay tabla GPT parseada alguna. Las entradas solo valen si caben dentro
/// del medio y declaran al menos dos sectores: el ensayo sobre la imagen
/// del caso (2026-12-07) mostró que, en una copia de partición sin tabla,
/// las cuatro «entradas» MBR no eran tabla sino el bootstrap del propio
/// sector de arranque NTFS, y su geometría apuntaba a sectores inexistentes.
fn partition_geometry(v: &GptVerdict, mbr0: &[u8; SECTOR_SIZE], n: usize, domain_sectors: u64) -> Option<(u64, u64)> {
    let gpts: Vec<&fsops::Gpt> = [v.primary.gpt.as_ref(), v.backup.gpt.as_ref()]
        .into_iter()
        .flatten()
        .collect();
    if !gpts.is_empty() {
        for g in &gpts {
            if let Some(p) = g.partitions.get(n.wrapping_sub(1)) {
                if p.start_lba > 0 || p.end_lba > 0 {
                    if p.start_lba < p.end_lba && p.end_lba < domain_sectors {
                        return Some((p.start_lba, p.end_lba));
                    }
                    return None; // la tabla vive pero declara fuera de este medio
                }
            }
        }
        return None; // la tabla GPT vive pero esa entrada está vacía
    }
    if let Some(m) = fsops::Mbr::parse(mbr0) {
        if let Some(e) = m.entries.get(n.wrapping_sub(1)).filter(|e| e.sectors > 0) {
            if let Some(end) = e.start_lba.checked_add(e.sectors - 1) {
                if e.start_lba < end && end < domain_sectors {
                    return Some((e.start_lba, end));
                }
            }
            return None; // entradas fuera del medio: bootstrap, no tabla
        }
    }
    None
}

/// Sin tabla legible, el dominio puede ser él mismo el volumen: la copia de
/// una partición rescatada o un volumen sin tabla. No es una suposición de
/// geometría sino una lectura declarada, y solo cuando una copia de arranque
/// parsea de verdad en sus colocaciones canónicas: el sector 0, el último
/// sector (copia NTFS del volumen) o el +6 (reserva FAT32). Otra partición
/// que no sea la 1: refus — ningún número obliga al medio a ser un volumen.
fn whole_volume_geometry(dom: &mut FixDomain, mbr0: &[u8; SECTOR_SIZE], part_n: usize, n: u64, announce: bool) -> Option<(u64, u64)> {
    if part_n != 1 || n < 2 {
        return None;
    }
    let ntfs = |b: &[u8]| fsops::parse_ntfs_bpb(b).is_some();
    let fat32 = |b: &[u8]| fsops::parse_fat32_bpb(b).is_some();
    let at_0 = ntfs(mbr0) || fat32(mbr0);
    let at_end = read_sector_of(&mut *dom.src, n - 1).map(|b| ntfs(&b[..])).unwrap_or(false);
    let at_6 = read_sector_of(&mut *dom.src, 6).map(|b| fat32(&b[..])).unwrap_or(false);
    if !(at_0 || at_end || at_6) {
        return None;
    }
    if announce {
        eprintln_safe!("{}", catalog::t("fix_geom_whole_volume"));
    }
    Some((0, n - 1))
}

/// Dictamen y plan del par de arranque. El booleano que devuelve declara que
/// las dos copias difieren byte a byte — `run_fix` lo muestra solo la primera
/// pasada. `announce` sigue la regla del GPT: lo declarado (leer el medio
/// como volumen único cuando no hay tabla) se dice al proyectar, no en la
/// revalidación; lo que el dominio no alcanza sigue siendo refus, no declaración.
fn fix_plan_boot(a: &FixArgs, dom: &mut FixDomain, announce: bool) -> Result<(Vec<SectorWrite>, bool), String> {
    let n = dom.src.sector_count();
    let part_n = a.partition.expect("parse lo exige");
    let c = read_gpt_copies(&mut *dom.src);
    let v = verdict_gpt(&c.primary_header, &c.primary_entries, &c.backup_header, &c.backup_entries);
    let (base, end) = match partition_geometry(&v, &c.mbr0, part_n, n) {
        Some(g) => g,
        None => match whole_volume_geometry(dom, &c.mbr0, part_n, n, announce) {
            Some(g) => g,
            None => return Err(catalog::tf("fix_no_partition_found", &[&part_n])),
        },
    };
    let geom = BootGeom { base, end };
    let boot0 = read_sector_of(&mut *dom.src, base).ok_or_else(|| catalog::t("fs_sector0_read_err"))?;
    let backup_lba = match fsops::detect_boot(&boot0) {
        // El respaldo NTFS vive en el último sector del volumen; el de FAT32
        // lo declara un BPB sano (o, si ninguna copia parsea aún, el canónico
        // +6 de la especificación pública FAT32).
        fsops::BootKind::Ntfs => Some(end),
        fsops::BootKind::Fat32 => match fsops::parse_fat32_bpb(&boot0) {
            Some(l) => Some(base + l.backup_boot_offset as u64),
            None => Some(base + 6),
        },
        _ => {
            // El arranque primario no se reconoce: la contraparte puede ser
            // la sana; se detecta desde ella antes de refusar.
            let cand = base + 6;
            match read_sector_of(&mut *dom.src, cand) {
                Some(b) if fsops::detect_boot(&b) == fsops::BootKind::Fat32 => match fsops::parse_fat32_bpb(&b) {
                    Some(l) => Some(base + l.backup_boot_offset as u64),
                    None => Some(cand),
                },
                Some(b) if fsops::detect_boot(&b) == fsops::BootKind::Ntfs => Some(end),
                // Ni el +6 ni el primario parsean: la copia NTFS del volumen
                // puede ser la única sana — se comprueba en su sitio canónico,
                // el último sector del dominio, antes de refusar.
                _ => read_sector_of(&mut *dom.src, end)
                    .filter(|b| fsops::detect_boot(b) == fsops::BootKind::Ntfs)
                    .map(|_| end),
            }
        }
    };
    let backup_lba = match backup_lba {
        Some(l) if l < n && l > base => Some(l),
        Some(_) => return Err(catalog::tf("fix_beyond_domain", &[&"boot_backup".to_string()])),
        None => return Err(catalog::t("fix_boot_fs_unsupported")),
    }.expect("filtrado arriba");
    let boot_b = read_sector_of(&mut *dom.src, backup_lba).ok_or_else(|| catalog::t("fs_sector0_read_err"))?;
    let kind = match (fsops::detect_boot(&boot0), fsops::detect_boot(&boot_b)) {
        (fsops::BootKind::Ntfs, _) | (_, fsops::BootKind::Ntfs) => BootFixKind::Ntfs,
        (fsops::BootKind::Fat32, _) | (_, fsops::BootKind::Fat32) => BootFixKind::Fat32,
        _ => return Err(catalog::t("fix_boot_fs_unsupported")),
    };
    let differ = verdict_boot(kind, &boot0, &boot_b, geom).differ;
    plan_boot_fix(kind, &boot0, &boot_b, &geom)
        .map(|plan| (plan, differ))
        .map_err(refusal_text)
}

/// Puerta de la palabra (RF-5, D2): REPARAR o REPAIR, en cualquier caso y con
/// espacios de sobra. `--yes` la reemplaza pero no salta el resto del flujo.
fn word_ok(w: &str) -> bool {
    let up = w.trim().to_uppercase();
    up == "REPARAR" || up == "REPAIR"
}

fn ask_repair(a: &FixArgs, ask: &dyn Fn() -> Option<String>) -> bool {
    if a.yes {
        return true;
    }
    println_safe!("{}", catalog::t("fix_ask_prompt"));
    ask().map(|w| word_ok(&w)).unwrap_or(false)
}

/// Lectura del manifiesto (lado del retroceso, T12): valor de una clave
/// literal; `None` si la línea no la declara.
fn manifest_value(line: &str, key: &str) -> Option<String> {
    let marca = format!("\"{key}\":\"");
    line.split(&marca)
        .nth(1)
        .map(|resto| resto.split('"').next().unwrap_or_default().to_string())
}

/// Lectura del manifiesto: valor numérico de una clave; `None` si falta o no
/// son dígitos.
fn manifest_num(line: &str, key: &str) -> Option<u64> {
    let marca = format!("\"{key}\":");
    let resto = line.split(&marca).nth(1)?;
    let digitos: String = resto.chars().take_while(|c| c.is_ascii_digit()).collect();
    digitos.parse().ok()
}

/// ¿El re-dictamen de la revalidación (RF-7) sigue pidiendo reparaciones? Un
/// dictamen que no proyecta ninguna escritura es la prueba de que la reparación
/// quedó completa; cualquier otra cosa —incluido un dictamen que no se pudo
/// leer— declara la reparación incompleta.
fn sigue_incompleta(nuevo: &Result<Vec<SectorWrite>, String>) -> bool {
    match nuevo {
        Ok(p) => !p.is_empty(),
        Err(_) => true,
    }
}

/// Un hash como los que escribe el manifiesto: ocho hex minúsculas.
fn hex8_ok(v: &str) -> bool {
    v.len() == 8 && v.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// Manifiesto atómico: tmp + fsync + rename. Mismas entradas, mismos bytes.
fn finish_manifest(path: &Path, session: &FixSession, records: &[FixRecord]) -> std::io::Result<()> {
    let mut tmp = path.to_string_lossy().into_owned();
    tmp.push_str(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
        f.write_all(fix_manifest_text(session, records).as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

fn run_fix_with(a: &FixArgs, ask: &dyn Fn() -> Option<String>) -> ExitCode {
    // 1. Dominio abierto para escribir, con la puerta de montaje (RF-4).
    let (dominio, mut dom) = match open_fix(a) {
        Ok(x) => x,
        Err(e) => return fix_refusal(e),
    };
    // Retroceso (T12): el mismo flujo, con los registros del manifiesto como plan.
    if let Some(man) = &a.restore_from {
        return run_restore(a, &dominio, &mut dom, man, ask);
    }
    // 2–4. Localizar, dictaminar y proyectar; plan vacío ⇒ estructura sana.
    let (plan, differ) = match a.target {
        Target::Gpt => match fix_plan_gpt(a, &mut dom, true) {
            Ok(p) => (p, false),
            Err(e) => return fix_refusal(e),
        },
        Target::Bootsector => match fix_plan_boot(a, &mut dom, true) {
            Ok(x) => x,
            Err(e) => return fix_refusal(e),
        },
    };
    if plan.is_empty() {
        println_safe!("{}", catalog::t("fix_healthy"));
        return ExitCode::SUCCESS; // RF-11: cero escrituras, cero artefactos
    }
    if differ {
        eprintln_safe!("{}", catalog::t("fix_boot_differ"));
    }
    // 5. Puerta de caché (RF-6, D5): gobernarla o declararla — jamás refus.
    let cache = cache_step(&mut dom, a.dry_run);
    execute_plan(
        a,
        &mut dom,
        ask,
        RunPlan {
            dominio: &dominio,
            plan: &plan,
            degraded: cache.degraded,
            disabled: cache.disabled,
            target_token: match a.target {
                Target::Gpt => "gpt",
                Target::Bootsector => "bootsector",
            },
            manifest_path: PathBuf::from(format!("{dominio}.fix-manifiesto")),
            revalidate: true,
        },
    )
}

/// Puerta de caché: gobernar la caché del disco o declarar la degradación
/// (jamás refus, D5). Devuelve la clave del catálogo de la degradación
/// declarada, si la hubo — el manifiesto la registra antes de escribir.
/// Qué resultó de la puerta de caché: la degradación declarada (un hecho del
/// medio, dicho también en ensayo) y si regrow logró apagar la caché — el cierre
/// tiene que anunciar que quedó apagada (RF-6).
struct CacheRun {
    degraded: Option<&'static str>,
    disabled: bool,
}

fn cache_step(dom: &mut FixDomain, dry: bool) -> CacheRun {
    match cache_gate(&dom.kind) {
        CacheDecision::Disabled => {
            // Un ensayo no empuja una orden SET FEATURES: la puerta se declara.
            if dry {
                println_safe!("{}", catalog::t("fix_cache_dry"));
                return CacheRun { degraded: None, disabled: false };
            }
            println_safe!("{}", catalog::t("fix_cache_disabled"));
            match dom.src.disable_write_cache(Duration::from_secs(30)) {
                Ok(()) => CacheRun { degraded: None, disabled: true },
                Err(_) => {
                    eprintln_safe!("{}", catalog::t("fix_cache_set_failed"));
                    CacheRun {
                        degraded: Some("fix_cache_set_failed"),
                        disabled: false,
                    }
                }
            }
        }
        // D5: el medio que no deja gobernar su caché se DECLARA degradado y la
        // corrida sigue; jamás es refus. Es un hecho del medio, así que se dice
        // también en el ensayo.
        CacheDecision::Degraded(k) => {
            eprintln_safe!("{}", catalog::t(k));
            CacheRun { degraded: Some(k), disabled: false }
        }
        CacheDecision::NotApplicable => CacheRun { degraded: None, disabled: false },
    }
}

/// Decisión de cierre (RF-6): si regrow apagó la caché del medio, la deja
/// apagada y lo dice. No existe camino que la re-active a escondidas — el
/// operario decide. Si no se tocó nada, no se anuncia nada.
fn cache_close(disabled: bool) -> Option<&'static str> {
    if disabled {
        Some("fix_cache_left_off")
    } else {
        None
    }
}

/// La vista previa con la degradación de caché pegada a la cabecera: la
/// proyección y su degradación se leen juntas (RF-6). Sin degradación no se
/// inventa ninguna fila.
fn preview_block(
    plan: &[SectorWrite],
    map_state: &dyn Fn(u64) -> Option<char>,
    degraded: Option<&'static str>,
) -> Vec<String> {
    let mut v = render_preview(plan, SECTOR_SIZE, map_state);
    if let Some(k) = degraded {
        v.insert(1, catalog::tf("fix_preview_degraded", &[&catalog::t(k)]));
    }
    v
}

/// Ruta del respaldo por sector. Por defecto un sidecar junto al dominio;
/// `--backup`/`--backup-file` la manda el operario. El retroceso usa un sidecar
/// PROPIO: jamás pisa los bytes «anterior» del respaldo de la reparación que
/// está revirtiendo (la cadena de auditoría de los dos manifiestos se sostiene
/// en discos distintos).
fn backup_path_for(a: &FixArgs, dominio: &str, retroceso: bool) -> PathBuf {
    match (&a.backup_file, &a.backup_dir) {
        (Some(f), _) => f.clone(),
        (None, Some(d)) if retroceso => d.join("DISK0.bak-retroceso.raw"),
        (None, Some(d)) => d.join("DISK0.bak.raw"),
        (None, None) if retroceso => PathBuf::from(format!("{dominio}.fix-retroceso-respaldo")),
        (None, None) => PathBuf::from(format!("{dominio}.fix-respaldo")),
    }
}

/// Un plan ya proyectado, listo para ejecutar: sobre qué dominio, con qué
/// avisos de caché, con qué manifiesto y si debe re-dictaminarse al final.
struct RunPlan<'a> {
    dominio: &'a str,
    plan: &'a [SectorWrite],
    /// Degradación de caché declarada (RF-6), si la hubo.
    degraded: Option<&'static str>,
    /// La puerta logró apagar la caché del medio: el cierre debe decir que
    /// quedó apagada (RF-6).
    disabled: bool,
    /// Token del objetivo para la cabecera del manifiesto (`retroceso` en el
    /// retroceso).
    target_token: &'static str,
    manifest_path: PathBuf,
    /// La reparación sí se re-dictamina; el retroceso no (devuelve a un estado
    /// anterior declarado).
    revalidate: bool,
}

/// Pasos 6–11 compartidos por la reparación y el retroceso: preview, ensayo,
/// palabra, respaldo, escrituras, manifiesto y revalidación (esta solo para la
/// reparación: el retroceso devuelve a un estado previo DECLARADO y su prueba
/// es el hash escrito, ya comprobado en el bucle).
fn execute_plan(
    a: &FixArgs,
    dom: &mut FixDomain,
    ask: &dyn Fn() -> Option<String>,
    run: RunPlan<'_>,
) -> ExitCode {
    let RunPlan { dominio, plan, degraded, disabled, target_token, manifest_path, revalidate } = run;
    // 6. Vista previa sector a sector, anotada con el mapa si se dio (RF-5).
    let map = match &a.map {
        Some(p) => match MapFile::load(p) {
            Ok(m) => Some(m),
            Err(e) => return fix_refusal(e),
        },
        None => None,
    };
    let map_state = |lba: u64| -> Option<char> {
        map.as_ref()
            .and_then(|m| m.entries().iter().find(|e| e.start <= lba && lba < e.start + e.len))
            .map(|e| e.status.char())
    };
    for line in preview_block(plan, &map_state, degraded) {
        println_safe!("{}", line);
    }
    // 7. Ensayo: cero escrituras, cero respaldos, cero manifiestos.
    if a.dry_run {
        return ExitCode::SUCCESS;
    }
    // 8. La palabra (RF-5, D2).
    if !ask_repair(a, ask) {
        eprintln_safe!("{}", catalog::t("fix_ask_aborted"));
        return ExitCode::from(1);
    }
    // 9. Reloj de la corrida (una captura, viaje explícito al manifiesto) y
    //    ruta de respaldo/manifiesto.
    let at = crate::log::format_asctime_utc(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    );
    let session = FixSession {
        target: target_token,
        domain: dominio.to_string(),
        at,
        planned: plan.len(),
        degraded,
    };
    let backup_path = backup_path_for(a, dominio, target_token == "retroceso");
    // 10. Respaldo antes de cada escritura; escrituras solo del plan.
    let mut backup = match FileBackup::open_at(&backup_path) {
        Ok(b) => b,
        Err(e) => return fix_refusal(catalog::tf("backup_open_err", &[&backup_path.display(), &e])),
    };
    let sync = a.sync.unwrap_or(SyncLevel::Every);
    let flush_unit = matches!(sync, SyncLevel::Checkpoint | SyncLevel::Every | SyncLevel::Sector);
    let flush_sector = matches!(sync, SyncLevel::Sector);
    let mut records: Vec<FixRecord> = Vec::new();
    let abort = |records: &[FixRecord], msg: String| -> ExitCode {
        if !records.is_empty() {
            // lo ya ejecutado queda declarado aunque la corrida se corte
            let _ = finish_manifest(&manifest_path, &session, records);
        }
        // RF-6: aunque la corrida se corte, lo que la puerta hizo al medio se
        // dice: una caché apagada queda apagada también en el abort.
        if let Some(k) = cache_close(disabled) {
            eprintln_safe!("{}", catalog::t(k));
        }
        fix_refusal(msg)
    };
    for w in plan {
        let sectors = w.bytes.len().div_ceil(SECTOR_SIZE);
        let cur = match read_span(&mut *dom.src, w.lba, sectors) {
            Some(c) => c,
            None => return abort(&records, catalog::t("fix_drift")),
        };
        if crc32(&cur[..cur.len().min(w.bytes.len())]) != w.current_hash {
            return abort(&records, catalog::t("fix_drift"));
        }
        for (i, chunk) in w.bytes.chunks(SECTOR_SIZE).enumerate() {
            let lba = w.lba + i as u64;
            let mut sec_cur = [0u8; SECTOR_SIZE];
            sec_cur.copy_from_slice(&cur[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE]);
            // RF-3: si el respaldo falla, NO se escribe.
            if let Err(e) = backup.put(lba, &sec_cur) {
                return abort(&records, catalog::tf("backup_open_err", &[&backup_path.display(), &e]));
            }
            let mut sec_new = [0u8; SECTOR_SIZE];
            sec_new.copy_from_slice(chunk);
            if let Err(e) = dom.src.write_sector(lba, &sec_new) {
                return abort(&records, catalog::tf("write_err", &[&dominio, &e]));
            }
            if flush_sector && dom.src.sync_to_media(false).is_err() {
                return abort(&records, catalog::tf("write_err", &[&dominio, &"flush falló"]));
            }
        }
        if flush_unit && dom.src.sync_to_media(false).is_err() {
            return abort(&records, catalog::tf("write_err", &[&dominio, &"flush falló"]));
        }
        records.push(FixRecord::of(w, dominio, &session.at, degraded));
    }
    // Descarga final del medio (la caché del disco ya quedó apagada arriba;
    // regrow no la re-activa: RF-6).
    let _ = dom.src.sync_to_media(true);
    if let Err(e) = finish_manifest(&manifest_path, &session, &records) {
        if let Some(k) = cache_close(disabled) {
            eprintln_safe!("{}", catalog::t(k));
        }
        return fix_refusal(catalog::tf("write_err", &[&manifest_path.display(), &e]));
    }
    // RF-6: lo que la puerta hizo al medio se dice al cerrar, antes de cualquier
    // otra conclusión. regrow no re-activa la caché: el operario decide.
    if let Some(k) = cache_close(disabled) {
        println_safe!("{}", catalog::t(k));
    }
    // 11. Relectura + re-dictamen completo (T12, RF-7): la reparación queda
    // confirmada cuando el nuevo dictamen no proyecta ninguna escritura. Si
    // algo sigue pidiendo reparación se declara fallida: respaldo y manifiesto
    // se conservan y se imprime el comando de retroceso. El retroceso no se
    // re-dictamina a sí mismo: devuelve deliberadamente a un estado anterior
    // declarado, y su prueba es el hash escrito, comprobado en el bucle.
    if revalidate {
        let nuevo = match a.target {
            Target::Gpt => fix_plan_gpt(a, dom, false),
            Target::Bootsector => fix_plan_boot(a, dom, false).map(|(p, _)| p),
        };
        if sigue_incompleta(&nuevo) {
            let cmd = format!(
                "regrow fix {} {} --restore-from {}",
                target_token,
                dominio,
                manifest_path.display()
            );
            eprintln_safe!("{}", catalog::tf("fix_revalidation_failed", &[&cmd]));
            return ExitCode::from(1);
        }
    }
    println_safe!("{}", catalog::tf("fix_done", &[&records.len(), &backup_path.display(), &manifest_path.display()]));
    ExitCode::SUCCESS
}

/// Retroceso (T12, RF-7): rearma el flujo con los registros de escrituras del
/// manifiesto — para cada sector declarado cuyo hash actual no es el
/// `anterior` registrado, se proyecta escribir los bytes guardados en el
/// respaldo por sector. Misma vista previa, misma palabra, misma disciplina;
/// su manifiesto declara `tipo=retroceso` y su origen es el propio respaldo.
fn run_restore(
    a: &FixArgs,
    dominio: &str,
    dom: &mut FixDomain,
    man_path: &Path,
    ask: &dyn Fn() -> Option<String>,
) -> ExitCode {
    let texto = match std::fs::read_to_string(man_path) {
        Ok(t) => t,
        Err(e) => return fix_refusal(catalog::tf("fix_restore_bad", &[&man_path.display(), &e])),
    };
    // El manifiesto declara qué reparación es la suya: el retroceso revierte
    // ESA reparación y no otra, y los manifiestos de retroceso no se retrocen.
    let declarado = texto
        .lines()
        .find(|l| l.contains("\"registro\":\"sesion\""))
        .and_then(|l| manifest_value(l, "objetivo"));
    let esperado = match a.target {
        Target::Gpt => "gpt",
        Target::Bootsector => "bootsector",
    };
    if declarado.as_deref() != Some(esperado) {
        let d = declarado.unwrap_or_else(|| "?".to_string());
        return fix_refusal(catalog::tf("fix_restore_target_mismatch", &[&man_path.display(), &d, &esperado]));
    }
    // Solo las líneas de escritura del manifiesto son instrucciones de retroceso.
    let mut wants: Vec<(u64, usize, String)> = Vec::new();
    for linea in texto.lines() {
        if !linea.contains("\"registro\":\"escritura\"") {
            continue;
        }
        let (Some(lba), Some(sectores), Some(anterior)) = (
            manifest_num(linea, "sector"),
            manifest_num(linea, "sectores"),
            manifest_value(linea, "anterior"),
        ) else {
            return fix_refusal(catalog::tf("fix_restore_line", &[&man_path.display()]));
        };
        if !hex8_ok(&anterior) {
            return fix_refusal(catalog::tf("fix_restore_line", &[&man_path.display()]));
        }
        // Un span imposible (cero sectores o más grande que el dominio) es un
        // manifiesto ajeno o manipulado: se declara, no se interpreta.
        if sectores == 0 || sectores > dom.src.sector_count() {
            return fix_refusal(catalog::tf("fix_restore_line", &[&man_path.display()]));
        }
        wants.push((lba, sectores as usize, anterior));
    }
    if wants.is_empty() {
        return fix_refusal(catalog::t("fix_restore_empty"));
    }
    // El contenido del retroceso sale del respaldo por sector de la reparación:
    // jamás se supone. El respaldo que este retroceso vaya guardando va en su
    // propio sidecar, para no borrar esos bytes «anterior».
    let origen_back = backup_path_for(a, dominio, false);
    let respaldo = match std::fs::read(&origen_back) {
        Ok(b) => b,
        Err(e) => return fix_refusal(catalog::tf("fix_restore_no_backup", &[&origen_back.display(), &e])),
    };
    let declaradas = wants.len();
    let mut plan: Vec<SectorWrite> = Vec::new();
    let mut ya_restaurados = 0usize;
    for (lba, sectores, anterior) in wants {
        let span = sectores * SECTOR_SIZE;
        let cur = match read_span(&mut *dom.src, lba, sectores) {
            Some(c) => c,
            None => return fix_refusal(catalog::tf("fix_restore_missing_sector", &[&lba])),
        };
        if hash_hex(crc32(&cur[..cur.len().min(span)])) == anterior {
            ya_restaurados += 1; // ese span ya guarda su anterior declarado
            continue;
        }
        let off = (lba as usize) * SECTOR_SIZE;
        if off + span > respaldo.len() {
            return fix_refusal(catalog::tf("fix_restore_missing_sector", &[&lba]));
        }
        plan.push(SectorWrite {
            lba,
            bytes: respaldo[off..off + span].to_vec(),
            kind: WriteKind::Rollback,
            origin: OriginRef::StoredBackup,
            current_hash: crc32(&cur[..cur.len().min(span)]),
        });
    }
    if plan.is_empty() {
        println_safe!("{}", catalog::t("fix_restore_already"));
        return ExitCode::SUCCESS;
    }
    if ya_restaurados > 0 {
        eprintln_safe!("{}", catalog::tf("fix_restore_skipped", &[&ya_restaurados, &declaradas]));
    }
    let cache = cache_step(dom, a.dry_run);
    execute_plan(
        a,
        dom,
        ask,
        RunPlan {
            dominio,
            plan: &plan,
            degraded: cache.degraded,
            disabled: cache.disabled,
            target_token: "retroceso",
            manifest_path: PathBuf::from(format!("{dominio}.fix-retroceso-manifiesto")),
            revalidate: false,
        },
    )
}

fn usage_fix() -> ExitCode {
    eprintln_safe!("{}", catalog::t("fix_usage"));
    ExitCode::from(2)
}

fn fix_err(msg: String) -> ExitCode {
    eprintln_safe!("{msg}");
    ExitCode::from(2)
}

/// Refus de ejecución (no de parseo): el pedido era válido y se niega con el
/// motivo; código 1, como los refus del resto de la casa.
fn fix_refusal(msg: String) -> ExitCode {
    eprintln_safe!("error: {msg}");
    ExitCode::from(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::ExitCode;

    fn arg(s: &str) -> String {
        s.to_string()
    }

    #[test]
    fn fix_sin_subcomando_describe_con_codigo_2() {
        assert_eq!(cli_fix(&[]), ExitCode::from(2));
    }

    #[test]
    fn fix_ayuda_describe_con_codigo_2() {
        assert_eq!(cli_fix(&[arg("help")]), ExitCode::from(2));
        assert_eq!(cli_fix(&[arg("--help")]), ExitCode::from(2));
    }

    #[test]
    fn fix_subcomando_desconocido_describe() {
        assert_eq!(cli_fix(&[arg("nada")]), ExitCode::from(2));
    }

    #[test]
    fn fix_gpt_sin_destino_refusa() {
        assert_eq!(cli_fix(&[arg("gpt")]), ExitCode::from(2));
    }

    #[test]
    fn fix_gpt_con_dos_destinos_refusa() {
        assert_eq!(
            cli_fix(&[arg("gpt"), arg("img.raw"), arg("--dev"), arg("/dev/disk4")]),
            ExitCode::from(2)
        );
    }

    #[test]
    fn fix_bootsector_exige_particion_valida() {
        assert_eq!(cli_fix(&[arg("bootsector"), arg("img.raw")]), ExitCode::from(2));
        assert_eq!(
            cli_fix(&[arg("bootsector"), arg("img.raw"), arg("--partition"), arg("0")]),
            ExitCode::from(2)
        );
        assert_eq!(
            cli_fix(&[arg("bootsector"), arg("img.raw"), arg("--partition"), arg("x")]),
            ExitCode::from(2)
        );
    }

    #[test]
    fn fix_gpt_rechaza_particion() {
        assert_eq!(
            cli_fix(&[arg("gpt"), arg("img.raw"), arg("--partition"), arg("1")]),
            ExitCode::from(2)
        );
    }

    #[test]
    fn fix_bandera_desconocida_refusa() {
        assert_eq!(cli_fix(&[arg("gpt"), arg("img.raw"), arg("--inventada")]), ExitCode::from(2));
    }

    #[test]
    fn fix_gpt_valido_refusa_honesto_sin_tocar_nada() {
        // T10: el pedido válido ya se ejecuta, y sobre un disco sin ninguna
        // copia sana recibe refus honesto con código 1 sin tocar NADA: ni el
        // dominio ni su alrededor (ni respaldo ni manifiesto).
        let dir = std::env::temp_dir().join(format!("regrow_fix_t1_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("img.raw");
        std::fs::write(&img, vec![0u8; 1024]).unwrap();
        let code = cli_fix(&[arg("gpt"), img.to_string_lossy().into_owned()]);
        assert_eq!(code, ExitCode::from(1), "C0: pedido válido refus honesto con código 1");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "solo la imagen de prueba: sin sidecars ni manifiestos");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fix_bootsector_valido_refusa_honesto() {
        assert_eq!(
            cli_fix(&[arg("bootsector"), arg("img.raw"), arg("--partition"), arg("1")]),
            ExitCode::from(1)
        );
        // los dominios crudos también se parsean y refus igual. La unidad 99
        // se elige a propósito: ningún SO de CI tiene una unidad 99 (la 1 SÍ
        // existe en los runners Windows — PhysicalDrive1 — y un test jamás
        // debe dictaminar ni rozar un disco real de la máquina que lo ejecuta).
        assert_eq!(cli_fix(&[arg("gpt"), arg("--raw"), arg("99")]), ExitCode::from(1));
        assert_eq!(cli_fix(&[arg("gpt"), arg("--dev"), arg("/dev/disk9")]), ExitCode::from(1));
    }

    // ---- dictamen GPT (T3, RF-1) ------------------------------------------

    use super::lab::*;

    /// Veredicto sobre el disco del banco, sin corromper nada.
    fn verdict_del(disk: &[u8]) -> GptVerdict {
        let n = DISK_SECTORS as usize; // todo en sectores; los bytes al final
        verdict_gpt(
            &disk[SS..2 * SS],
            &disk[2 * SS..2 * SS + 128 * 128],
            &disk[(n - 1) * SS..n * SS],
            &disk[(n - 33) * SS..(n - 33) * SS + 128 * 128],
        )
    }

    #[test]
    fn verdict_gpt_ambas_copias_sanas() {
        let v = verdict_del(&disco_gpt_ntfs_fat());
        assert!(v.primary.healthy() && v.backup.healthy(), "el banco nace sano");
        assert!(!v.no_healthy_copy());
    }

    #[test]
    fn verdict_gpt_primario_muerto_backup_sano() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, SS + 24); // un byte del my_lba primario: el CRC propio lo detecta
        let v = verdict_del(&disk);
        assert!(v.primary.present, "la firma EFI PART sigue ahí");
        assert!(!v.primary.header_crc_ok, "el header podrido no pasa su CRC");
        assert!(v.primary.entries_crc_ok, "el array primario en sí sigue intacto");
        assert!(v.backup.healthy(), "la copia backup está sana");
        assert!(!v.no_healthy_copy());
    }

    #[test]
    fn verdict_gpt_array_dañado_con_header_ok() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, 2 * SS + 32); // un byte del array primario de entradas
        let v = verdict_del(&disk);
        assert!(v.primary.header_crc_ok, "el header primario sigue pasando su CRC");
        assert!(!v.primary.entries_crc_ok, "el array podrido no pasa su CRC");
        assert!(v.backup.healthy());
    }

    #[test]
    fn verdict_gpt_ambas_copias_caídas() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, SS + 24); // header primario
        corromper(&mut disk, (DISK_SECTORS as usize - 1) * SS + 24); // header backup
        let v = verdict_del(&disk);
        assert!(!v.primary.healthy() && !v.backup.healthy());
        assert!(v.no_healthy_copy(), "sin contraparte sana no hay reparación posible (RF-1)");
    }

    #[test]
    fn verdict_gpt_copias_ausentes() {
        let cero = vec![0u8; SS];
        let nada = vec![0u8; 128 * 128];
        let v = verdict_gpt(&cero, &nada, &cero, &nada);
        assert!(!v.primary.present && !v.backup.present, "sin firma EFI PART no hay copia");
        assert!(v.no_healthy_copy());
    }

    #[test]
    fn verdict_gpt_respeta_recuento_no_estándar() {
        // 200 entradas declaradas con su array y sus CRC reales: el dictamen
        // debe informar lo declarado, no suponer el layout canónico de 128.
        let (hdr, entries) = gpt_copy_with_entries(200);
        let v = verdict_gpt(&hdr, &entries, &cero_vec(), &cero_vec());
        assert!(v.primary.healthy());
        assert_eq!(v.primary.gpt.as_ref().unwrap().entries_declared, 200);
    }

    // ---- plan GPT (T4, RF-2/10/11) ----------------------------------------

    fn plan_del(disk: &[u8], want_mbr: bool) -> Result<Vec<SectorWrite>, PlanRefusal> {
        let v = verdict_del(disk);
        plan_gpt(&v, want_mbr, SS, Some(&disk[..SS]))
    }

    #[test]
    fn plan_gpt_diff_vacio_si_ambas_copias_sanas() {
        let plan = plan_del(&disco_gpt_ntfs_fat(), false).expect("estructura sana: plan vacío");
        assert!(plan.is_empty(), "idempotencia RF-11: estructura sana no escribe nada");
    }

    #[test]
    fn plan_gpt_repara_solo_el_header_cuando_el_array_pasa_crc() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, SS + 24); // header primario podrido; array intacto
        let plan = plan_del(&disk, false).expect("hay contraparte sana");
        assert_eq!(plan.len(), 1, "solo el header primario");
        let w = &plan[0];
        assert_eq!(w.lba, 1);
        assert!(matches!(w.kind, WriteKind::Header));
        assert!(matches!(w.origin, OriginRef::BackupCopy));
        // lo propuesto debe parsear sano y con la geometría del disco
        let g = fsops::parse_gpt(&w.bytes, &disk[2 * SS..2 * SS + 128 * 128]).unwrap();
        assert!(g.header_crc_ok && g.entries_crc_ok);
        assert_eq!(g.my_lba, 1);
        assert_eq!(g.alternate_lba, DISK_SECTORS - 1);
    }

    #[test]
    fn plan_gpt_repara_solo_el_array_cuando_el_header_pasa_crc() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, 2 * SS + 32); // un byte del array primario
        let plan = plan_del(&disk, false).expect("hay contraparte sana");
        assert_eq!(plan.len(), 1, "solo el array primario");
        let w = &plan[0];
        assert_eq!(w.lba, 2);
        assert!(matches!(w.kind, WriteKind::Array));
        assert_eq!(w.bytes.len(), 128 * 128);
        assert_eq!(&w.bytes[..], &disk[DISK_SECTORS as usize * SS - 33 * SS..DISK_SECTORS as usize * SS - 33 * SS + 128 * 128][..], "copia exacta del array sano");
    }

    #[test]
    fn plan_gpt_repara_header_y_array_cuando_mueren_juntos() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, SS + 24); // header primario
        corromper(&mut disk, 2 * SS + 32); // y su array
        let plan = plan_del(&disk, false).expect("hay contraparte sana");
        assert_eq!(plan.len(), 2, "array primero y header después (orden del plan)");
        assert!(matches!(plan[0].kind, WriteKind::Array));
        assert!(matches!(plan[1].kind, WriteKind::Header));
        // el header reconstruido debe parsear sano contra el array propuesto
        let g = fsops::parse_gpt(&plan[1].bytes, &plan[0].bytes).unwrap();
        assert!(g.header_crc_ok && g.entries_crc_ok, "header reconstruido con CRC coherente");
        assert_eq!(g.my_lba, 1);
        assert_eq!(g.entries_lba, 2);
    }

    #[test]
    fn plan_gpt_repara_la_copia_backup_en_espejo() {
        let mut disk = disco_gpt_ntfs_fat();
        let n = DISK_SECTORS as usize;
        corromper(&mut disk, (n - 1) * SS + 24); // header backup
        corromper(&mut disk, (n - 33) * SS + 32); // y su array
        let plan = plan_del(&disk, false).expect("hay contraparte sana");
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].lba, n as u64 - 33, "el array backup termina justo antes de su header");
        assert_eq!(plan[1].lba, n as u64 - 1);
        assert!(matches!(plan[1].origin, OriginRef::PrimaryCopy));
        let g = fsops::parse_gpt(&plan[1].bytes, &plan[0].bytes).unwrap();
        assert!(g.header_crc_ok && g.entries_crc_ok);
        assert_eq!(g.my_lba, DISK_SECTORS - 1);
        assert_eq!(g.alternate_lba, 1);
    }

    #[test]
    fn plan_gpt_refusa_cuando_ambas_copias_cayeron() {
        let mut disk = disco_gpt_ntfs_fat();
        let n = DISK_SECTORS as usize;
        corromper(&mut disk, SS + 24);
        corromper(&mut disk, (n - 1) * SS + 24);
        let r = plan_del(&disk, false);
        assert!(matches!(r, Err(PlanRefusal::HeaderSourceLost)), "sin contraparte no hay reparación (RF-1)");
    }

    #[test]
    fn plan_gpt_refusa_cuando_ambos_arrays_cayeron() {
        let mut disk = disco_gpt_ntfs_fat();
        let n = DISK_SECTORS as usize;
        corromper(&mut disk, 2 * SS + 32);
        corromper(&mut disk, (n - 33) * SS + 32);
        let r = plan_del(&disk, false);
        assert!(matches!(r, Err(PlanRefusal::ArrayNotRestorable)), "no se inventa un array: refusal");
    }

    #[test]
    fn plan_gpt_respeta_entradas_no_estándar_en_el_copiado() {
        // par de copias con 200 entradas declaradas: el array propuesto cubre
        // lo declarado (200×128), no el canónico de 128.
        let (hdr_p, ent_p) = gpt_copy_with_entries(200);
        let (mut hdr_b, mut ent_b) = gpt_copy_with_entries(200);
        hdr_b[24] ^= 0xFF; // header backup caído (CRC propio roto)…
        ent_b[0] ^= 0xFF; // …y su array caído con el CRC viejo
        let v = verdict_gpt(&hdr_p, &ent_p, &hdr_b, &ent_b);
        assert!(!v.backup.healthy() && v.primary.healthy());
        let plan = plan_gpt(&v, false, SS, None).expect("contraparte primaria sana");
        assert_eq!(plan.len(), 2, "repara header y array backup");
        let array_write = plan.iter().find(|w| matches!(w.kind, WriteKind::Array)).unwrap();
        assert_eq!(array_write.bytes.len(), 200 * 128, "respeta lo declarado");
        assert!(matches!(array_write.origin, OriginRef::PrimaryCopy));
    }

    #[test]
    fn plan_gpt_no_toca_el_protector_sin_petición() {
        let mut disk = disco_gpt_ntfs_fat();
        disk[446 + 4] = 0x07; // protective MBR incoherente (GPT declarado, tipo 0x07)
        let plan = plan_del(&disk, false).expect("GPT sano: no hay nada que reparar");
        assert!(plan.is_empty(), "D4: sin --fix-mbr el protective MBR se declara pero no se toca");
        // y con MBR sano ni bajo petición explícita
        let plan2 = plan_del(&disco_gpt_ntfs_fat(), true).expect("MBR coherente: nada");
        assert!(plan2.is_empty(), "MBR ya coherente no se reescribe ni pedido");
    }

    #[test]
    fn plan_gpt_propone_el_protector_bajo_petición_explícita() {
        let mut disk = disco_gpt_ntfs_fat();
        disk[446 + 4] = 0x07; // incoherente con el GPT sano
        let plan = plan_del(&disk, true).expect("petición explícita atendida");
        assert_eq!(plan.len(), 1);
        let w = &plan[0];
        assert_eq!(w.lba, 0);
        assert!(matches!(w.kind, WriteKind::Mbr));
        assert!(matches!(w.origin, OriginRef::HealthyGeometry));
        let mbr = fsops::Mbr::parse(&w.bytes).unwrap();
        assert!(mbr.is_gpt_protective(), "entrada 0xEE cubriendo el disco");
        assert_eq!(mbr.entries[0].start_lba, 1);
        assert_eq!(mbr.entries[0].sectors, DISK_SECTORS - 1);
    }

    // ---- dictamen y plan de boot sectors (T5, RF-1/2/10) ------------------

    fn geom_ntfs() -> BootGeom {
        BootGeom { base: NTFS_BASE, end: NTFS_LAST }
    }
    fn geom_fat() -> BootGeom {
        BootGeom { base: FAT_BASE, end: 3583 }
    }
    fn sector(disk: &[u8], lba: u64) -> Vec<u8> {
        disk[lba as usize * SS..(lba as usize + 1) * SS].to_vec()
    }

    #[test]
    fn plan_boot_ntfs_diff_vacio_si_ambos_sanos() {
        let disk = disco_gpt_ntfs_fat();
        let plan = plan_boot_fix(BootFixKind::Ntfs, &sector(&disk, NTFS_BASE), &sector(&disk, NTFS_LAST), &geom_ntfs()).unwrap();
        assert!(plan.is_empty(), "boot y backup sanos: cero escrituras");
    }

    #[test]
    fn plan_boot_ntfs_repara_boot_desde_backup() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, NTFS_BASE as usize * SS + 0x28); // sectors_nbr podrido
        let plan = plan_boot_fix(BootFixKind::Ntfs, &sector(&disk, NTFS_BASE), &sector(&disk, NTFS_LAST), &geom_ntfs()).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].lba, NTFS_BASE);
        assert!(matches!(plan[0].kind, WriteKind::BootPrimary));
        assert!(matches!(plan[0].origin, OriginRef::BackupCopy));
        assert_eq!(&plan[0].bytes[..], &sector(&disk, NTFS_LAST)[..]);
    }

    #[test]
    fn plan_boot_ntfs_repara_backup_desde_boot() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, NTFS_LAST as usize * SS + 13); // un byte del backup boot
        let plan = plan_boot_fix(BootFixKind::Ntfs, &sector(&disk, NTFS_BASE), &sector(&disk, NTFS_LAST), &geom_ntfs()).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].lba, NTFS_LAST, "el backup NTFS vive en el último sector de la partición");
        assert!(matches!(plan[0].kind, WriteKind::BootBackup));
        assert!(matches!(plan[0].origin, OriginRef::PrimaryCopy));
    }

    #[test]
    fn plan_fat32_repara_respaldo_seis_desde_cero() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, (FAT_BASE as usize + 6) * SS + 0x24); // el respaldo +6 podrido
        let plan = plan_boot_fix(BootFixKind::Fat32, &sector(&disk, FAT_BASE), &sector(&disk, FAT_BASE + 6), &geom_fat()).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].lba, FAT_BASE + 6, "el respaldo FAT32 vive en el +6 declarado");
        assert!(matches!(plan[0].kind, WriteKind::BootBackup));
        assert!(matches!(plan[0].origin, OriginRef::PrimaryCopy));
    }

    #[test]
    fn plan_fat32_repara_cero_desde_respaldo_seis() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, FAT_BASE as usize * SS + 13); // el boot podrido
        let plan = plan_boot_fix(BootFixKind::Fat32, &sector(&disk, FAT_BASE), &sector(&disk, FAT_BASE + 6), &geom_fat()).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].lba, FAT_BASE);
        assert!(matches!(plan[0].kind, WriteKind::BootPrimary));
        assert!(matches!(plan[0].origin, OriginRef::BackupCopy));
    }

    #[test]
    fn plan_boot_rechaza_bpb_incoherente_con_geometría() {
        // un BPB que parsea pero miente sobre el tamaño del volumen no es
        // contraparte: se repara DESDE el sano; si ambos mienten, refusal.
        let disk = disco_gpt_ntfs_fat();
        let mut boot = sector(&disk, NTFS_BASE);
        boot[0x2B] = 0x7F; // sectors_nbr enorme: parsea pero miente sobre el volumen
        let plan = plan_boot_fix(BootFixKind::Ntfs, &boot, &sector(&disk, NTFS_LAST), &geom_ntfs()).unwrap();
        assert_eq!(plan.len(), 1, "el mentiroso se repara desde el coherente");
        assert_eq!(plan[0].lba, NTFS_BASE);
        assert!(matches!(plan[0].origin, OriginRef::BackupCopy));
        // ambos mentirosos ⇒ refusal sin reparación
        let r = plan_boot_fix(BootFixKind::Ntfs, &boot, &boot, &geom_ntfs());
        assert!(matches!(r, Err(PlanRefusal::NoBootCounterpart)), "ninguna contraparte coherente");
    }

    #[test]
    fn plan_boot_refusa_cuando_ambos_cayeron() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, FAT_BASE as usize * SS + 13);
        corromper(&mut disk, (FAT_BASE as usize + 6) * SS + 13);
        let r = plan_boot_fix(BootFixKind::Fat32, &sector(&disk, FAT_BASE), &sector(&disk, FAT_BASE + 6), &geom_fat());
        assert!(matches!(r, Err(PlanRefusal::NoBootCounterpart)));
    }

    // ---- vista previa (T7, RF-5) ------------------------------------------

    fn sin_mapa(_: u64) -> Option<char> {
        None
    }

    #[test]
    fn render_preview_lista_cada_escritura_con_origen_y_hashes() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, SS + 24); // header primario podrido
        let plan = plan_del(&disk, false).unwrap();
        let lineas = render_preview(&plan, SS, &sin_mapa);
        assert_eq!(lineas.len(), 2, "cabecera + una escritura proyectada: {lineas:?}");
        assert!(lineas[0].contains("planned writes: 1"), "cabecera contadora: {:?}", lineas[0]);
        let fila = &lineas[1];
        assert!(fila.contains("sector 1"), "el sector exacto: {fila}");
        assert!(fila.contains("GPT header"), "la clase de escritura: {fila}");
        assert!(fila.contains("healthy backup copy"), "el origen declarado: {fila}");
        let anterior = format!("{:08x}", crc32(&disk[SS..2 * SS]));
        let propuesto = format!("{:08x}", crc32(&plan[0].bytes));
        let n = DISK_SECTORS as usize;
        assert!(fila.contains(&anterior) && fila.contains(&propuesto), "hashes actual->propuesto: {fila}");
        assert_ne!(anterior, propuesto, "lo podrido y lo propuesto no pueden coincidir");
        assert_ne!(propuesto, format!("{:08x}", crc32(&disk[(n - 1) * SS..n * SS])), "el header propuesto es la reconstrucción para ESTE lado, no un pegado literal del backup");
    }

    #[test]
    fn render_preview_es_determinista_para_el_mismo_plan() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, 2 * SS + 32);
        let a = render_preview(&plan_del(&disk, false).unwrap(), SS, &sin_mapa);
        let b = render_preview(&plan_del(&disk, false).unwrap(), SS, &sin_mapa);
        assert_eq!(a, b, "mismo plan, mismas líneas: {a:?} vs {b:?}");
    }

    #[test]
    fn render_preview_anota_lo_ilegible_y_no_lo_bueno() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, SS + 24);
        let plan = plan_del(&disk, false).unwrap();
        let bueno = |lba: u64| Some(if lba == 1 { '+' } else { '-' });
        assert_eq!(render_preview(&plan, SS, &bueno).len(), 2, "sector bueno: sin anotación");
        let ilegible = |_l: u64| Some('?');
        let anotado = render_preview(&plan, SS, &ilegible);
        assert_eq!(anotado.len(), 3, "una anotación por el sector declarado ilegible: {anotado:?}");
        assert!(anotado[2].contains("«?»") && anotado[2].contains("sectors 1..1"), "{:?}", anotado[2]);
        assert_eq!(render_preview(&plan, SS, &sin_mapa).len(), 2, "sin --map: cero anotaciones");
    }

    #[test]
    fn render_preview_anota_el_span_entero_de_un_array() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, 2 * SS + 32);
        let plan = plan_del(&disk, false).unwrap(); // array primario: 32 sectores desde 2
        let pendiente = |l: u64| Some(if l < 34 { '-' } else { '+' });
        let lineas = render_preview(&plan, SS, &pendiente);
        assert_eq!(lineas.len(), 3, "un solo tramo anotado: {lineas:?}");
        assert!(lineas[2].contains("sectors 2..33"), "el span completo del array: {:?}", lineas[2]);
        // tramos partidos por leyenda: `?` agotado y `-` pendiente se declaran aparte
        let mixto = |l: u64| Some(if l < 10 { '?' } else if l < 20 { '+' } else { '-' });
        let mix = render_preview(&plan, SS, &mixto);
        assert_eq!(mix.len(), 4, "dos tramos anotados: {mix:?}");
        assert!(mix[2].contains("sectors 2..9") && mix[3].contains("sectors 20..33"), "{mix:?}");
    }

    /// Los marcadores {0}..{n} de una fila, ordenados: la gramática no cambia
    /// de idioma.
    fn marcadores(s: &str) -> Vec<String> {
        let mut v: Vec<String> = s
            .match_indices('{')
            .map(|(i, _)| s[i + 1..].split('}').next().unwrap_or_default().to_string())
            .collect();
        v.sort();
        v
    }

    // ---- manifiesto JSONL de la reparación (T9, RF-3, RF-8, D3) -----------

    /// Plan GPT sobre el banco con el header primario podrido, convertido a
    /// registros de manifiesto con dominio y hora explícitos (el reloj entra
    /// como parámetro: la capa pura no lo consulta).
    fn registros_del_plan_gpt(disk: &mut [u8], dominio: &str, hora: &str) -> (FixSession, Vec<FixRecord>) {
        corromper(disk, SS + 24); // header primario podrido
        let plan = plan_del(disk, false).unwrap();
        let ses = FixSession {
            target: "gpt",
            domain: dominio.to_string(),
            at: hora.to_string(),
            planned: plan.len(),
            degraded: None,
        };
        (ses, plan.iter().map(|w| FixRecord::of(w, dominio, hora, None)).collect())
    }

    /// Valor de una clave literal en una línea del manifiesto.
    fn valor(linea: &str, clave: &str) -> String {
        let marca = format!("\"{clave}\":\"");
        let resto = linea.split(&marca).nth(1).unwrap_or_default();
        resto.split('"').next().unwrap_or_default().to_string()
    }

    #[test]
    fn fix_manifest_anota_cada_escritura_con_las_claves_fijas() {
        let mut disk = disco_gpt_ntfs_fat();
        let (ses, regs) = registros_del_plan_gpt(&mut disk, "disco.raw", "2026-12-06T12:00:00Z");
        let linea = fix_manifest_line(&regs[0]);
        // claves literales en español, gramática byte-estable (D3)
        for k in ["registro", "sector", "sectores", "anterior", "posterior", "origen", "tipo", "dominio", "hora"] {
            assert!(linea.contains(&format!("\"{k}\":")), "clave {k}: {linea}");
        }
        assert!(linea.contains("\"registro\":\"escritura\""), "{linea}");
        assert!(linea.contains("\"sector\":1"), "el sector exacto: {linea}");
        assert!(linea.contains("\"sectores\":1"), "el span cubierto por el hash (base del retroceso, T12): {linea}");
        assert!(linea.contains("\"origen\":\"copia-backup\""), "el origen declarado: {linea}");
        assert!(linea.contains("\"tipo\":\"gpt-cabecera\""), "la clase: {linea}");
        assert!(linea.contains("\"dominio\":\"disco.raw\"") && linea.contains("\"hora\":\"2026-12-06T12:00:00Z\""), "{linea}");
        assert!(!linea.contains("degradacion"), "sin degradación no se escribe el campo: {linea}");
        // los hashes son hex de 8 y distintos (lo podrido vs lo propuesto)
        let anterior = valor(&linea, "anterior");
        let posterior = valor(&linea, "posterior");
        assert_eq!(anterior.len(), 8);
        assert_eq!(posterior.len(), 8);
        assert_ne!(anterior, posterior);
        assert_eq!(ses.planned, 1);
    }

    #[test]
    fn fix_manifest_cabecera_de_sesión_anuncia_el_pedido() {
        let mut disk = disco_gpt_ntfs_fat();
        let (ses, regs) = registros_del_plan_gpt(&mut disk, "disco.raw", "2026-12-06T12:00:00Z");
        let texto = fix_manifest_text(&ses, &regs);
        let cabecera = texto.lines().next().unwrap();
        assert!(cabecera.contains("\"registro\":\"sesion\""), "{cabecera}");
        assert!(cabecera.contains("\"objetivo\":\"gpt\""), "{cabecera}");
        assert!(cabecera.contains("\"dominio\":\"disco.raw\""), "{cabecera}");
        assert!(cabecera.contains("\"escrituras\":1"), "{cabecera}");
        assert_eq!(texto.lines().count(), 2, "cabecera + una escritura");
        assert!(texto.ends_with('\n'), "cada línea termina en salto: {texto}");
    }

    #[test]
    fn fix_manifest_declara_la_degradación_de_caché_cuando_la_hay() {
        let mut disk = disco_gpt_ntfs_fat();
        let (mut ses, mut regs) = registros_del_plan_gpt(&mut disk, "/dev/sdb", "2026-12-06T12:00:00Z");
        ses.degraded = Some("fix_cache_usb_bridge");
        for r in regs.iter_mut() {
            r.degraded = Some("fix_cache_usb_bridge");
        }
        let texto = fix_manifest_text(&ses, &regs);
        assert_eq!(
            texto.matches("\"degradacion\":\"fix_cache_usb_bridge\"").count(),
            2,
            "cabecera y escritura la declaran: {texto}"
        );
    }

    #[test]
    fn fix_manifest_es_determinista_y_coherente_con_el_plan() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, SS + 24); // header primario podrido
        let plan = plan_del(&disk, false).unwrap();
        let ses = FixSession {
            target: "gpt",
            domain: "disco.raw".to_string(),
            at: "2026-12-06T12:00:00Z".to_string(),
            planned: plan.len(),
            degraded: None,
        };
        let regs: Vec<FixRecord> = plan.iter().map(|w| FixRecord::of(w, "disco.raw", "2026-12-06T12:00:00Z", None)).collect();
        // mismas entradas ⇒ mismos bytes
        assert_eq!(fix_manifest_text(&ses, &regs), fix_manifest_text(&ses, &regs));
        // `anterior` es el hash del contenido actual del span (lo que el
        // respaldo debe conservar)
        assert_eq!(regs[0].prev_hash, hash_hex(crc32(&disk[SS..2 * SS])), "anterior = lo que había");
        // `posterior` es el hash de lo que quedará en el sector tras aplicar el plan
        let mut aplicado = disk.clone();
        aplicado[SS..SS + plan[0].bytes.len()].copy_from_slice(&plan[0].bytes);
        assert_eq!(regs[0].new_hash, hash_hex(crc32(&aplicado[SS..2 * SS])), "posterior = lo que quedará escrito");
    }

    #[test]
    fn fix_manifest_golden_de_forma() {
        let mut disk = disco_gpt_ntfs_fat();
        corromper(&mut disk, SS + 24);
        let plan = plan_del(&disk, false).unwrap();
        let ses = FixSession {
            target: "gpt",
            domain: "disco.raw".to_string(),
            at: "2026-12-06T12:00:00Z".to_string(),
            planned: plan.len(),
            degraded: None,
        };
        let regs: Vec<FixRecord> = plan.iter().map(|w| FixRecord::of(w, "disco.raw", "2026-12-06T12:00:00Z", None)).collect();
        let texto = fix_manifest_text(&ses, &regs);
        // golden verbatim: cabecera de sesión + una escritura, claves literales
        // en español, hashes hex de 8, hora dicha por el llamador
        let esperado = "{\"registro\":\"sesion\",\"objetivo\":\"gpt\",\"dominio\":\"disco.raw\",\"hora\":\"2026-12-06T12:00:00Z\",\"escrituras\":1}\n\
                        {\"registro\":\"escritura\",\"sector\":1,\"sectores\":1,\"anterior\":\"a4d754db\",\"posterior\":\"2dd3f3a3\",\"origen\":\"copia-backup\",\"tipo\":\"gpt-cabecera\",\"dominio\":\"disco.raw\",\"hora\":\"2026-12-06T12:00:00Z\"}\n";
        assert_eq!(texto, esperado);
    }

    // ---- puerta de caché de escritura (T8, RF-6, D5) ----------------------

    #[test]
    fn cache_gate_ata_controlable_desactiva_la_caché() {
        assert_eq!(cache_gate(&DevKind::Ata), CacheDecision::Disabled);
    }

    #[test]
    fn la_decisión_de_cierre_deja_la_caché_apagada_y_lo_declara() {
        // RF-6: si regrow apagó la caché, la deja apagada y lo dice. No existe
        // camino alguno que la re-active: el operario decide.
        assert_eq!(cache_close(true), Some("fix_cache_left_off"), "apagada: aviso explícito");
        assert_eq!(cache_close(false), None, "si no se tocó, no se anuncia nada");
        // el aviso existe en los dos idiomas del catálogo
        assert!(catalog::text_for(catalog::Lang::En, "fix_cache_left_off").contains("does not re-enable"));
        assert!(catalog::text_for(catalog::Lang::Es, "fix_cache_left_off").contains("no la re-activa"));
    }

    #[test]
    fn la_vista_previa_lleva_la_degradación_de_caché_en_el_mismo_bloque() {
        let plan = vec![SectorWrite {
            lba: 1,
            bytes: vec![0u8; SS],
            kind: WriteKind::Header,
            origin: OriginRef::BackupCopy,
            current_hash: 0,
        }];
        let sin = |_: u64| None;
        let v = preview_block(&plan, &sin, Some("fix_cache_nvme"));
        assert!(v[0].contains("planned writes"), "la cabecera primero: {v:#?}");
        assert!(v[1].contains("nvme") || v[1].contains("cache"), "la degradación pegada a la proyección: {v:#?}");
        assert!(v.iter().any(|l| l.contains("sector 1")), "la fila sector a sector sigue: {v:#?}");
        // sin degradación, el bloque no inventa ninguna fila
        let limpio = preview_block(&plan, &sin, None);
        assert_eq!(limpio.len(), v.len() - 1, "{limpio:#?} vs {v:#?}");
        assert!(!limpio.iter().any(|l| l.contains("cache") || l.contains("caché")), "{limpio:#?}");
    }

    #[test]
    fn el_nodo_crudo_sin_control_de_caché_se_declara_y_aún_así_repara() {
        // D5 / RF-6 sobre un nodo crudo sintético (archivo, sin SG_IO): la puerta
        // DECLARA su degradación y la corrida sigue; jamás es refus.
        let dir = std::env::temp_dir().join(format!("regrow_fix_lab_t14_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let nodo = dir.join("nodo-sintetico.raw");
        std::fs::write(&nodo, disco_gpt_ntfs_fat()).unwrap();
        // podrir el header primario: hay contraparte sana
        {
            let mut v = std::fs::read(&nodo).unwrap();
            corromper(&mut v, SS + 24);
            std::fs::write(&nodo, &v).unwrap();
        }
        let corruptos = std::fs::read(&nodo).unwrap();
        let dev = nodo.to_string_lossy().into_owned();
        let code = cli_fix_with(&[arg("gpt"), arg("--dev"), dev.clone(), arg("--yes")], &|| None);
        assert_eq!(code, ExitCode::SUCCESS, "la degradación no puede ser un refus: {dev}");
        let man = std::fs::read_to_string(format!("{dev}.fix-manifiesto")).unwrap();
        assert!(man.contains("\"degradacion\":\"fix_cache_unknown\""), "la degradación queda en el manifiesto: {man}");
        let sesion = man.lines().next().unwrap();
        assert!(sesion.contains("\"registro\":\"sesion\""), "{sesion}");
        // y cada escritura la carga también
        let linea = man.lines().find(|l| l.contains("\"registro\":\"escritura\"")).unwrap();
        assert!(linea.contains("\"degradacion\":\"fix_cache_unknown\""), "{linea}");
        // el destino quedó reparado pese a la degradación declarada
        assert_ne!(std::fs::read(&nodo).unwrap(), corruptos);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_ensayo_sobre_nodo_crudo_declara_la_degradación_sin_tocar_nada() {
        let dir = std::env::temp_dir().join(format!("regrow_fix_lab_t14_dry_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let nodo = dir.join("nodo-sintetico.raw");
        std::fs::write(&nodo, disco_gpt_ntfs_fat()).unwrap();
        {
            let mut v = std::fs::read(&nodo).unwrap();
            corromper(&mut v, SS + 24);
            std::fs::write(&nodo, &v).unwrap();
        }
        let antes = std::fs::read(&nodo).unwrap();
        let dev = nodo.to_string_lossy().into_owned();
        let code = cli_fix_with(
            &[arg("gpt"), arg("--dev"), dev.clone(), arg("--dry-run")],
            &ask_reparar,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(std::fs::read(&nodo).unwrap(), antes, "el ensayo no escribe");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "ensayo: cero sidecars ni manifiestos");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_gate_nvme_degrada_con_motivo() {
        assert_eq!(cache_gate(&DevKind::Nvme), CacheDecision::Degraded("fix_cache_nvme"));
    }

    #[test]
    fn cache_gate_puente_usb_degrada_con_motivo() {
        assert_eq!(cache_gate(&DevKind::UsbBridge), CacheDecision::Degraded("fix_cache_usb_bridge"));
    }

    #[test]
    fn cache_gate_sin_reporte_degrada_y_nunca_refusa() {
        assert_eq!(cache_gate(&DevKind::Unknown), CacheDecision::Degraded("fix_cache_unknown"));
        assert_eq!(cache_gate(&DevKind::Image), CacheDecision::NotApplicable, "en imagen no hay caché de medio");
    }

    #[test]
    fn las_filas_de_caché_degradada_están_en_ambos_idiomas() {
        use crate::catalog::Lang;
        for k in [
            "ata_no_sg_runtime",
            "fix_cache_disabled",
            "fix_cache_set_failed",
            "fix_cache_nvme",
            "fix_cache_usb_bridge",
            "fix_cache_unknown",
        ] {
            let en = catalog::text_for(Lang::En, k);
            let es = catalog::text_for(Lang::Es, k);
            assert_ne!(en, es, "{k} debe estar realmente traducida");
            assert!(!en.contains('{') && !es.contains('{'), "{k} no debe dejar marcadores sin valor: {en}");
            assert!(en.contains("flush") || en.contains("SG_IO"), "{k} debe decir qué compensa o por qué: {en}");
            assert!(es.contains("vaci") || es.contains("SG_IO"), "{k} debe decir qué compensa o por qué: {es}");
        }
    }

    // ---- revalidación y retroceso (T12, RF-7) ----------------------------

    /// FixArgs de laboratorio para el objetivo gpt sobre una imagen.
    fn args_gpt(img: &std::path::Path, extra: &[&str]) -> FixArgs {
        let mut v = vec![img.to_string_lossy().into_owned()];
        v.extend(extra.iter().map(|s| s.to_string()));
        parse_fix_args(Target::Gpt, &v).expect("el pedido del banco es válido")
    }

    fn ruta_manifiesto(img: &std::path::Path, sufijo: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("{}.{sufijo}", img.to_string_lossy()))
    }

    fn borrar_respaldo(img: &std::path::Path) {
        std::fs::remove_file(ruta_manifiesto(img, "fix-respaldo")).unwrap();
    }

    fn sector_write_de_muestra() -> SectorWrite {
        SectorWrite {
            lba: 1,
            bytes: vec![0u8; SS],
            kind: WriteKind::Header,
            origin: OriginRef::BackupCopy,
            current_hash: 0,
        }
    }

    #[test]
    fn sigue_incompleta_solo_cuando_quedan_escrituras_o_falta_el_dictamen() {
        assert!(!sigue_incompleta(&Ok(vec![])), "dictamen limpio: reparación confirmada");
        assert!(sigue_incompleta(&Ok(vec![sector_write_de_muestra()])), "quedan escrituras");
        assert!(sigue_incompleta(&Err("no se pudo dictaminar".to_string())), "sin dictamen no se confirma");
    }

    #[test]
    fn la_revalidación_redictamina_el_destino_ya_escrito_y_queda_limpio() {
        let img = img_corrupta("t12_reval", &[SS + 24]);
        let a = args_gpt(&img, &[]);
        // antes de reparar: el dictamen pide escrituras (revalidar ahora fallaría)
        let (_d, mut dom) = open_fix(&a).unwrap();
        let antes = fix_plan_gpt(&a, &mut dom, false).unwrap();
        assert!(!antes.is_empty(), "el dominio podrido sí pide reparación");
        assert!(sigue_incompleta(&Ok(antes)));
        drop(dom);
        // reparación real
        assert_eq!(
            cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None),
            ExitCode::SUCCESS,
        );
        // re-dictamen sobre el destino ya escrito: cero escrituras proyectadas
        let (_d, mut dom) = open_fix(&a).unwrap();
        let despues = fix_plan_gpt(&a, &mut dom, false).unwrap();
        assert!(despues.is_empty(), "RF-7: el re-dictamen no proyecta ninguna escritura");
        assert!(!sigue_incompleta(&Ok(despues)), "la reparación quedó confirmada");
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_devuelve_el_destino_a_lo_que_había_y_lo_manifiesta() {
        let img = img_corrupta("t12_retro", &[SS + 24]);
        let podrido = std::fs::read(&img).unwrap();
        assert_eq!(
            cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None),
            ExitCode::SUCCESS,
        );
        let reparado = std::fs::read(&img).unwrap();
        assert_ne!(reparado, podrido);
        let dir = img.parent().unwrap();
        let man = ruta_manifiesto(&img, "fix-manifiesto");
        let code = cli_fix_with(
            &[
                arg("gpt"),
                img.to_string_lossy().into_owned(),
                arg("--restore-from"),
                man.to_string_lossy().into_owned(),
                arg("--yes"),
            ],
            &|| None,
        );
        assert_eq!(code, ExitCode::SUCCESS, "el retroceso se ejecutó: {:?}", dir);
        assert_eq!(std::fs::read(&img).unwrap(), podrido, "el destino volvió a lo que había");
        // el manifiesto del retroceso declara su clase y su origen
        let texto = std::fs::read_to_string(ruta_manifiesto(&img, "fix-retroceso-manifiesto")).unwrap();
        let lineas: Vec<&str> = texto.lines().collect();
        assert_eq!(lineas.len(), 2, "cabecera + la escritura revertida: {texto}");
        assert!(lineas[0].contains("\"objetivo\":\"retroceso\""), "cabecera: {}", lineas[0]);
        assert!(lineas[1].contains("\"tipo\":\"retroceso\""), "la clase: {}", lineas[1]);
        assert!(lineas[1].contains("\"origen\":\"respaldo-guardado\""), "el origen: {}", lineas[1]);
        // cadena auditable: el posterior del retroceso es el anterior de la reparación
        let man1 = std::fs::read_to_string(&man).unwrap();
        let escritura1 = man1.lines().find(|l| l.contains("\"registro\":\"escritura\"")).unwrap();
        assert_eq!(
            valor(lineas[1], "posterior"),
            valor(escritura1, "anterior"),
            "el retroceso restituye exactamente lo declarado como anterior",
        );
        // la cadena sigue auditable: el sidecar de la reparación conserva los
        // bytes «anterior» y el retroceso respaldó lo que borró en el suyo
        let sidecar = std::fs::read(dir.join("disco.raw.fix-respaldo")).unwrap();
        assert_eq!(
            crc32(&sidecar[SS..2 * SS]),
            crc32(&podrido[SS..2 * SS]),
            "el sidecar original no se pisó",
        );
        let retro_back = std::fs::read(dir.join("disco.raw.fix-retroceso-respaldo")).unwrap();
        assert_eq!(
            crc32(&retro_back[SS..2 * SS]),
            crc32(&reparado[SS..2 * SS]),
            "el sidecar del retroceso guarda lo que el retroceso reemplazó",
        );
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_del_arranque_devuelve_el_sector_podrido_original() {
        let img = img_corrupta("t12_retro_boot", &[NTFS_BASE as usize * SS + 40]);
        let podrido = std::fs::read(&img).unwrap();
        assert_eq!(
            cli_fix_with(
                &[arg("bootsector"), img.to_string_lossy().into_owned(), arg("--partition"), arg("1"), arg("--yes")],
                &|| None,
            ),
            ExitCode::SUCCESS,
        );
        let man = ruta_manifiesto(&img, "fix-manifiesto");
        let code = cli_fix_with(
            &[
                arg("bootsector"),
                img.to_string_lossy().into_owned(),
                arg("--partition"),
                arg("1"),
                arg("--restore-from"),
                man.to_string_lossy().into_owned(),
                arg("--yes"),
            ],
            &|| None,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(std::fs::read(&img).unwrap(), podrido, "el arranque volvió a lo que había");
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_sin_respaldo_refusa_porque_el_retroceso_no_es_suposición() {
        let img = img_corrupta("t12_retro_sin", &[SS + 24]);
        assert_eq!(
            cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None),
            ExitCode::SUCCESS,
        );
        let reparado = std::fs::read(&img).unwrap();
        let man = ruta_manifiesto(&img, "fix-manifiesto");
        borrar_respaldo(&img);
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--restore-from"), man.to_string_lossy().into_owned(), arg("--yes")],
            &|| None,
        );
        assert_eq!(code, ExitCode::from(1), "sin los bytes guardados no hay retroceso");
        assert_eq!(std::fs::read(&img).unwrap(), reparado, "el refus no toca el destino");
        assert!(ruta_manifiesto(&img, "fix-retroceso-manifiesto").exists() == false, "refus: cero manifiesto de retroceso");
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_vuelve_a_pedir_la_palabra() {
        let img = img_corrupta("t12_retro_palabra", &[SS + 24]);
        assert_eq!(
            cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None),
            ExitCode::SUCCESS,
        );
        let reparado = std::fs::read(&img).unwrap();
        let man = ruta_manifiesto(&img, "fix-manifiesto");
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--restore-from"), man.to_string_lossy().into_owned()],
            &ask_negada,
        );
        assert_eq!(code, ExitCode::from(1), "sin la palabra no se revierte nada");
        assert_eq!(std::fs::read(&img).unwrap(), reparado, "el destino sigue reparado");
        assert!(!ruta_manifiesto(&img, "fix-retroceso-manifiesto").exists(), "cero manifiesto");
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_ensayado_proyecta_sin_escribir() {
        let img = img_corrupta("t12_retro_dry", &[SS + 24]);
        assert_eq!(
            cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None),
            ExitCode::SUCCESS,
        );
        let reparado = std::fs::read(&img).unwrap();
        let man = ruta_manifiesto(&img, "fix-manifiesto");
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--restore-from"), man.to_string_lossy().into_owned(), arg("--dry-run")],
            &ask_reparar,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(std::fs::read(&img).unwrap(), reparado, "el ensayo no revierte nada");
        assert_eq!(std::fs::read_dir(img.parent().unwrap()).unwrap().count(), 3, "imagen + sidecar + manifiesto, nada más");
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_segunda_vez_declara_que_no_hay_nada_que_revertir() {
        let img = img_corrupta("t12_retro_dos", &[SS + 24]);
        assert_eq!(
            cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None),
            ExitCode::SUCCESS,
        );
        let man = ruta_manifiesto(&img, "fix-manifiesto");
        let args = vec![
            arg("gpt"),
            img.to_string_lossy().into_owned(),
            arg("--restore-from"),
            man.to_string_lossy().into_owned(),
            arg("--yes"),
        ];
        assert_eq!(cli_fix_with(&args, &|| None), ExitCode::SUCCESS);
        let revertido = std::fs::read(&img).unwrap();
        let artefactos = std::fs::read_dir(img.parent().unwrap()).unwrap().count();
        // segunda pasada del mismo retroceso: cero escrituras y cero artefactos nuevos
        assert_eq!(cli_fix_with(&args, &|| None), ExitCode::SUCCESS);
        assert_eq!(std::fs::read(&img).unwrap(), revertido, "nada que revertir, nada escrito");
        assert_eq!(
            std::fs::read_dir(img.parent().unwrap()).unwrap().count(),
            artefactos,
            "la pasada que no escribe no crea sidecars ni manifiestos",
        );
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_refusa_un_manifiesto_sin_el_span_declarado() {
        let img = img_corrupta("t12_retro_linea", &[SS + 24]);
        assert_eq!(
            cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None),
            ExitCode::SUCCESS,
        );
        let reparado = std::fs::read(&img).unwrap();
        let man = ruta_manifiesto(&img, "fix-manifiesto");
        // manifiesto mutilado: una escritura sin «sectores»
        let texto = std::fs::read_to_string(&man).unwrap().replace(",\"sectores\":1", "");
        let mutilado = img.parent().unwrap().join("mutilado.manifiesto");
        std::fs::write(&mutilado, texto).unwrap();
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--restore-from"), mutilado.to_string_lossy().into_owned(), arg("--yes")],
            &|| None,
        );
        assert_eq!(code, ExitCode::from(1), "un retroceso parcial no se ejecuta a medias");
        assert_eq!(std::fs::read(&img).unwrap(), reparado, "el refus no toca el destino");
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_declara_un_span_imposible_en_el_manifiesto() {
        // un `sectores` mayor que el dominio (manifiesto ajeno o manipulado) se
        // declara: el retroceso no se pone a reinterpretar el span
        let img = img_corrupta("t12_retro_span", &[SS + 24]);
        assert_eq!(
            cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None),
            ExitCode::SUCCESS,
        );
        let estado = std::fs::read(&img).unwrap();
        let texto = std::fs::read_to_string(ruta_manifiesto(&img, "fix-manifiesto"))
            .unwrap()
            .replace("\"sectores\":1", "\"sectores\":999999");
        let ajeno = img.parent().unwrap().join("ajeno.manifiesto");
        std::fs::write(&ajeno, texto).unwrap();
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--restore-from"), ajeno.to_string_lossy().into_owned(), arg("--yes")],
            &|| None,
        );
        assert_eq!(code, ExitCode::from(1), "un span que no cabe en el dominio no se ejecuta");
        assert_eq!(std::fs::read(&img).unwrap(), estado, "el refus no toca el destino");
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_no_se_retrocede_a_si_mismo() {
        let img = img_corrupta("t12_retro_nido", &[SS + 24]);
        assert_eq!(
            cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None),
            ExitCode::SUCCESS,
        );
        let man = ruta_manifiesto(&img, "fix-manifiesto");
        assert_eq!(
            cli_fix_with(
                &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--restore-from"), man.to_string_lossy().into_owned(), arg("--yes")],
                &|| None,
            ),
            ExitCode::SUCCESS,
        );
        let estado = std::fs::read(&img).unwrap();
        let retro = ruta_manifiesto(&img, "fix-retroceso-manifiesto");
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--restore-from"), retro.to_string_lossy().into_owned(), arg("--yes")],
            &|| None,
        );
        assert_eq!(code, ExitCode::from(1), "el manifiesto de retroceso no es una reparación que retrocer");
        assert_eq!(std::fs::read(&img).unwrap(), estado, "el refus no toca el destino");
        limpiar(&img);
    }

    #[test]
    fn el_retroceso_refusa_el_manifiesto_de_otro_objetivo() {
        let img = img_corrupta("t12_retro_objetivo", &[NTFS_BASE as usize * SS + 40]);
        assert_eq!(
            cli_fix_with(
                &[arg("bootsector"), img.to_string_lossy().into_owned(), arg("--partition"), arg("1"), arg("--yes")],
                &|| None,
            ),
            ExitCode::SUCCESS,
        );
        let estado = std::fs::read(&img).unwrap();
        let man = ruta_manifiesto(&img, "fix-manifiesto");
        // el manifiesto es de arranque; pedirlo bajo `fix gpt` es un cruce de objetivos
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--restore-from"), man.to_string_lossy().into_owned(), arg("--yes")],
            &|| None,
        );
        assert_eq!(code, ExitCode::from(1), "un retroceso revierte su propia reparación");
        assert_eq!(std::fs::read(&img).unwrap(), estado, "el refus no toca el destino");
        limpiar(&img);
    }

    #[test]
    fn la_revalidación_declara_fallida_la_reparación_quedó_incompleta() {
        // podrir header Y array primarios y aplicar solo la escritura del header:
        // el re-dictamen sigue viendo el array podrido ⇒ RF-7 declara la
        // reparación fallida, conserva respaldo y manifiesto y da el retroceso.
        let img = img_corrupta("t12_reval_fail", &[SS + 24, 3 * SS + 7]);
        let podrido = std::fs::read(&img).unwrap();
        let a = args_gpt(&img, &["--yes"]);
        let (dominio, mut dom) = open_fix(&a).unwrap();
        let completo = fix_plan_gpt(&a, &mut dom, false).unwrap();
        let solo_header: Vec<SectorWrite> = completo
            .into_iter()
            .filter(|w| matches!(w.kind, WriteKind::Header))
            .collect();
        assert_eq!(solo_header.len(), 1, "la reparación parcial ensayada es el header");
        let code = execute_plan(
            &a,
            &mut dom,
            &ask_reparar,
            RunPlan {
                dominio: &dominio,
                plan: &solo_header,
                degraded: None,
                disabled: false,
                target_token: "gpt",
                manifest_path: ruta_manifiesto(&img, "fix-manifiesto"),
                revalidate: true,
            },
        );
        assert_eq!(code, ExitCode::from(1), "RF-7: re-dictamen incompleto ⇒ reparación declarada fallida");
        assert!(ruta_manifiesto(&img, "fix-manifiesto").exists(), "el manifiesto se conserva");
        // el sidecar guarda los bytes «anterior» exactos de lo que se escribió
        let sidecar = std::fs::read(ruta_manifiesto(&img, "fix-respaldo")).unwrap();
        assert_eq!(crc32(&sidecar[SS..2 * SS]), crc32(&podrido[SS..2 * SS]), "el header podrido quedó respaldado antes de escribirse");
        // y el comando de retroceso que se imprime es ejecutable tal cual
        let code = cli_fix_with(
            &[
                arg("gpt"),
                img.to_string_lossy().into_owned(),
                arg("--restore-from"),
                ruta_manifiesto(&img, "fix-manifiesto").to_string_lossy().into_owned(),
                arg("--yes"),
            ],
            &|| None,
        );
        assert_eq!(code, ExitCode::SUCCESS, "el retroceso del manifiesto conservado funciona");
        limpiar(&img);
    }

    // ---- end-to-end e idempotencia (T11, RF-2, RF-3, RF-8, RF-11) --------

    /// Sector n-éssimo de un archivo-imagen.
    fn sector_de_bytes(v: &[u8], lba: usize) -> &[u8] {
        &v[lba * SS..(lba + 1) * SS]
    }

    /// El `sector` declarado en una línea de escrituras del manifiesto.
    fn sector_de_la_línea(linea: &str) -> u64 {
        let resto = linea.split("\"sector\":").nth(1).unwrap();
        resto.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap()
    }

    #[test]
    fn fix_gpt_deja_el_destino_idéntico_a_la_copia_sana() {
        let sano = disco_gpt_ntfs_fat();
        // header Y array primarios podridos: la reparación debe dejar el
        // destino byte a byte como el disco sano de nacimiento
        let img = img_corrupta("t11_ident", &[SS + 24, 3 * SS + 7]);
        let code = cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(std::fs::read(&img).unwrap(), sano, "el destino quedó idéntico a la copia sana");
        limpiar(&img);
    }

    #[test]
    fn fix_manifiesto_verifica_posterior_en_el_destino_y_anterior_en_el_respaldo() {
        let img = img_corrupta("t11_man", &[SS + 24]);
        let code = cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None);
        assert_eq!(code, ExitCode::SUCCESS);
        let dir = img.parent().unwrap();
        let destino = std::fs::read(&img).unwrap();
        let respaldo = std::fs::read(dir.join("disco.raw.fix-respaldo")).unwrap();
        let man = std::fs::read_to_string(dir.join("disco.raw.fix-manifiesto")).unwrap();
        let lineas: Vec<&str> = man.lines().filter(|l| l.contains("\"registro\":\"escritura\"")).collect();
        assert!(!lineas.is_empty(), "hay escrituras que verificar");
        for linea in lineas {
            let lba = sector_de_la_línea(linea) as usize;
            let anterior = valor(linea, "anterior");
            let posterior = valor(linea, "posterior");
            assert_eq!(posterior, hash_hex(crc32(sector_de_bytes(&destino, lba))), "posterior = lo que quedó escrito en el sector {lba}");
            assert_eq!(anterior, hash_hex(crc32(sector_de_bytes(&respaldo, lba))), "anterior = lo que guarda el respaldo en el sector {lba}");
        }
        limpiar(&img);
    }

    #[test]
    fn fix_segunda_pasada_tras_reparar_declara_estructura_sana_sin_reescribir() {
        let img = img_corrupta("t11_idem2", &[SS + 24]);
        let code = cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None);
        assert_eq!(code, ExitCode::SUCCESS);
        let dir = img.parent().unwrap();
        let bytes1 = std::fs::read(&img).unwrap();
        let man1 = std::fs::read_to_string(dir.join("disco.raw.fix-manifiesto")).unwrap();
        // segunda pasada sobre el destino ya reparado
        let code = cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")], &|| None);
        assert_eq!(code, ExitCode::SUCCESS, "RF-11: estructura sana");
        assert_eq!(std::fs::read(&img).unwrap(), bytes1, "la segunda pasada no escribe");
        assert_eq!(std::fs::read_to_string(dir.join("disco.raw.fix-manifiesto")).unwrap(), man1, "el manifiesto de la corrida real no se toca");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 3, "imagen + sidecar + manifiesto, nada más");
        limpiar(&img);
    }

    #[test]
    fn fix_bootsector_ntfs_repara_el_respaldo_desde_el_arranque_sano() {
        // dirección contraria: el arranque primario está sano, el respaldo del
        // volumen está podrido ⇒ se repara EL RESPALDO desde el primario
        let sano = disco_gpt_ntfs_fat();
        let img = img_corrupta("t11_ntfs_rev", &[NTFS_LAST as usize * SS + 40]);
        let code = cli_fix_with(
            &[
                arg("bootsector"),
                img.to_string_lossy().into_owned(),
                arg("--partition"),
                arg("1"),
                arg("--yes"),
            ],
            &|| None,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(std::fs::read(&img).unwrap(), sano, "el respaldo quedó idéntico al arranque sano");
        limpiar(&img);
    }

    #[test]
    fn fix_bootsector_fat32_repara_el_respaldo_mas_seis_desde_el_arranque() {
        let sano = disco_gpt_ntfs_fat();
        let img = img_corrupta("t11_fat_rev", &[(FAT_BASE as usize + 6) * SS + 40]);
        let code = cli_fix_with(
            &[
                arg("bootsector"),
                img.to_string_lossy().into_owned(),
                arg("--partition"),
                arg("2"),
                arg("--yes"),
            ],
            &|| None,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(std::fs::read(&img).unwrap(), sano, "el +6 quedó idéntico al sector 0 sano");
        limpiar(&img);
    }

    // ---- dominio sin tabla: la imagen de una partición (ensayo 2026-12-07)

    /// Archivo con la réplica de partición, con los bytes indicados podridos.
    fn img_particion(tag: &str, podrir: &[usize]) -> std::path::PathBuf {
        let img = lab::imagen_temporal(tag);
        let mut v = lab::imagen_particion_ntfs(1024);
        for at in podrir {
            corromper(&mut v, *at);
        }
        std::fs::write(&img, &v).unwrap();
        img
    }

    /// FixArgs de laboratorio para bootsector sobre una imagen.
    fn args_bootsector(img: &std::path::Path, extra: &[&str]) -> FixArgs {
        let mut v = vec![img.to_string_lossy().into_owned()];
        v.extend(extra.iter().map(|s| s.to_string()));
        parse_fix_args(Target::Bootsector, &v).expect("el pedido del banco es válido")
    }

    #[test]
    fn la_imagen_de_particion_sin_tabla_se_dictamina_sana_sin_escribir() {
        // la réplica lleva texto de bootstrap donde una tabla declararía entradas:
        // ninguna geometría debe tomarlo por tabla. El medio se lee como volumen
        // único y sus dos copias de arranque están sanas: dictamen honesto.
        let img = img_particion("t15_imagen_sana", &[]);
        let antes = std::fs::read(&img).unwrap();
        let a = args_bootsector(&img, &["--partition", "1"]);
        let (_d, mut dom) = open_fix(&a).unwrap();
        let (plan, _difiere) = fix_plan_boot(&a, &mut dom, false).unwrap();
        assert!(plan.is_empty(), "par sano: cero escrituras, jamás una geometría de fantasma");
        drop(dom);
        assert_eq!(
            cli_fix(&[
                arg("bootsector"),
                img.to_string_lossy().into_owned(),
                arg("--partition"),
                arg("1"),
                arg("--dry-run"),
            ]),
            ExitCode::SUCCESS,
            "el dictamen sobre la copia de partición es sano",
        );
        assert_eq!(std::fs::read(&img).unwrap(), antes, "el ensayo no toca el dominio");
        assert_eq!(std::fs::read_dir(img.parent().unwrap()).unwrap().count(), 1, "ensayo: cero artefactos");
        limpiar(&img);
    }

    #[test]
    fn la_copia_de_particion_podrida_se_repara_desde_la_copia_del_final() {
        // el arranque primario podrido hasta perder su firma: lo que sobrevive
        // es la copia del último sector del volumen, y desde ella se proyecta
        // — jamás desde una suposición.
        let img = img_particion("t15_imagen_rota", &[5]); // rompe la firma «NTFS» del primario
        let podrido = std::fs::read(&img).unwrap();
        let espejo = podrido[(1024 - 1) * SS..1024 * SS].to_vec();
        let a = args_bootsector(&img, &["--partition", "1"]);
        let (_d, mut dom) = open_fix(&a).unwrap();
        let (plan, diferencia) = fix_plan_boot(&a, &mut dom, false).unwrap();
        assert_eq!(plan.len(), 1, "solo el primario podrido se proyecta a escritura");
        assert_eq!(plan[0].lba, 0);
        assert_eq!(plan[0].kind, WriteKind::BootPrimary);
        assert_eq!(plan[0].origin, OriginRef::BackupCopy, "la fuente es la copia sana del final");
        assert_eq!(plan[0].bytes, espejo, "copia exacta del espejo, no invención");
        assert!(diferencia, "se declara que las dos copias no eran idénticas");
        drop(dom);
        assert_eq!(
            cli_fix(&[
                arg("bootsector"),
                img.to_string_lossy().into_owned(),
                arg("--partition"),
                arg("1"),
                arg("--dry-run"),
            ]),
            ExitCode::SUCCESS,
            "el ensayo termina bien tras proyectar",
        );
        assert_eq!(std::fs::read(&img).unwrap(), podrido, "ensayo: dominio intacto");
        assert_eq!(std::fs::read_dir(img.parent().unwrap()).unwrap().count(), 1, "ensayo: cero artefactos");
        limpiar(&img);
    }

    #[test]
    fn las_entradas_de_tabla_fuera_del_medio_no_son_geometria() {
        // marca 55AA con entradas que declaran sectores más allá del dominio y
        // ninguna copia de arranque que parsee: refus honesto, no lectura a
        // ciegas hacia un sector inexistente (el fallo que el ensayo de campo
        // destapó sobre la imagen real).
        let img = lab::imagen_temporal("t15_entradas_falsas");
        let mut v = vec![0u8; 1024 * SS];
        v[510] = 0x55;
        v[511] = 0xAA;
        v[446 + 8..446 + 12].copy_from_slice(&0x61696369u32.to_le_bytes()); // start fuera del medio
        v[446 + 12..446 + 16].copy_from_slice(&0x0d2e2e72u32.to_le_bytes()); // sectores fuera del medio
        std::fs::write(&img, &v).unwrap();
        assert_eq!(
            cli_fix(&[
                arg("bootsector"),
                img.to_string_lossy().into_owned(),
                arg("--partition"),
                arg("1"),
                arg("--dry-run"),
            ]),
            ExitCode::from(1),
            "una tabla que no cabe en el medio no es tabla: refus",
        );
        assert_eq!(std::fs::read_dir(img.parent().unwrap()).unwrap().count(), 1, "refus: cero artefactos");
        limpiar(&img);
    }

    // ---- ejecución real (T10, RF-2..7, RF-11, D1, D2, D6) ----------------

    /// Imagen del banco en archivo, con los bytes indicados podridos.
    fn img_corrupta(tag: &str, offsets: &[usize]) -> std::path::PathBuf {
        let img = lab::imagen_temporal(tag);
        let mut v = std::fs::read(&img).unwrap();
        for at in offsets {
            corromper(&mut v, *at);
        }
        std::fs::write(&img, &v).unwrap();
        img
    }

    fn limpiar(img: &std::path::Path) {
        if let Some(d) = img.parent() {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    fn ask_reparar() -> Option<String> {
        Some("REPARAR".to_string())
    }

    fn ask_negada() -> Option<String> {
        Some("sí, claro".to_string())
    }

    #[test]
    fn fix_dry_run_ensaya_sin_escribir_ni_respaladar() {
        let img = img_corrupta("t10_dry", &[SS + 24]);
        let antes = std::fs::read(&img).unwrap();
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--dry-run")],
            &ask_reparar,
        );
        assert_eq!(code, ExitCode::SUCCESS, "el ensayo termina bien");
        assert_eq!(std::fs::read(&img).unwrap(), antes, "el ensayo no toca el dominio");
        let dir = img.parent().unwrap();
        let nombres: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(nombres.len(), 1, "ensayo: sin respaldo ni manifiesto: {nombres:?}");
        limpiar(&img);
    }

    #[test]
    fn fix_repara_el_gpt_con_la_palabra_y_deja_respaldo_y_manifiesto() {
        let img = img_corrupta("t10_fix", &[SS + 24]);
        let corruptos = std::fs::read(&img).unwrap();
        let code = cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned()], &ask_reparar);
        assert_eq!(code, ExitCode::SUCCESS);
        let despues = std::fs::read(&img).unwrap();
        assert_ne!(despues, corruptos, "la reparación tocó el dominio");
        // dictamen completo sobre el archivo ya reparado: ambas copias sanas
        let mut src = FileImage::open_ro(&img).unwrap();
        let c = read_gpt_copies(&mut src);
        let v = verdict_gpt(&c.primary_header, &c.primary_entries, &c.backup_header, &c.backup_entries);
        assert!(v.primary.healthy() && v.backup.healthy(), "el GPT quedó sano");
        // el sidecar guarda el contenido anterior exacto del sector tocado
        let dir = img.parent().unwrap();
        let respaldo = std::fs::read(dir.join("disco.raw.fix-respaldo")).unwrap();
        assert_eq!(&respaldo[SS..2 * SS], &corruptos[SS..2 * SS], "el sidecar guarda lo que había");
        // manifiesto verificable: cabecera + una escritura, anterior real
        let man = std::fs::read_to_string(dir.join("disco.raw.fix-manifiesto")).unwrap();
        let lineas: Vec<&str> = man.lines().collect();
        assert_eq!(lineas.len(), 2, "cabecera + la escritura: {man}");
        let anterior = format!("{:08x}", crc32(&corruptos[SS..2 * SS]));
        assert!(lineas[1].contains(&format!("\"anterior\":\"{anterior}\"")), "{}", lineas[1]);
        assert!(lineas[1].contains("\"sector\":1"), "{}", lineas[1]);
        limpiar(&img);
    }

    #[test]
    fn fix_palabra_errónea_aborta_sin_escribir_nada() {
        let img = img_corrupta("t10_palabra", &[SS + 24]);
        let antes = std::fs::read(&img).unwrap();
        let code = cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned()], &ask_negada);
        assert_eq!(code, ExitCode::from(1));
        assert_eq!(std::fs::read(&img).unwrap(), antes, "sin la palabra, el dominio queda intacto");
        assert_eq!(std::fs::read_dir(img.parent().unwrap()).unwrap().count(), 1, "cero artefactos");
        limpiar(&img);
    }

    #[test]
    fn fix_acepta_la_palabra_en_ingles_y_con_espacios() {
        let img = img_corrupta("t10_palabra_en", &[SS + 24]);
        let code = cli_fix_with(&[arg("gpt"), img.to_string_lossy().into_owned()], &|| {
            Some(" repair \n".to_string())
        });
        assert_eq!(code, ExitCode::SUCCESS);
        limpiar(&img);
    }

    #[test]
    fn word_ok_solo_acepta_las_dos_palabras() {
        assert!(word_ok("reparar"));
        assert!(word_ok(" REPARAR\n"));
        assert!(word_ok("repair"));
        assert!(!word_ok("sí"));
        assert!(!word_ok(""));
        assert!(!word_ok("REPARAR TODO"));
        assert!(!word_ok("BORRAR"));
    }

    #[test]
    fn fix_yes_reemplaza_la_palabra_sin_terminal() {
        let img = img_corrupta("t10_yes", &[SS + 24]);
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")],
            &|| None,
        );
        assert_eq!(code, ExitCode::SUCCESS, "--yes: el lector jamás se llama");
        limpiar(&img);
    }

    #[test]
    fn fix_segunda_pasada_estructura_sana_cero_escrituras() {
        let img = lab::imagen_temporal("t10_idem"); // sano de nacimiento
        let antes = std::fs::read(&img).unwrap();
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--yes")],
            &|| None,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(std::fs::read(&img).unwrap(), antes, "RF-11: estructura sana no escribe");
        assert_eq!(std::fs::read_dir(img.parent().unwrap()).unwrap().count(), 1, "ni sidecars ni manifiestos");
        limpiar(&img);
    }

    #[test]
    fn fix_bootsector_ntfs_repara_desde_el_respaldo_del_volumen() {
        // partición 1 del banco = NTFS 2048..=3071; podrir el arranque primario
        let img = img_corrupta("t10_ntfs", &[NTFS_BASE as usize * SS + 40]);
        let code = cli_fix_with(
            &[
                arg("bootsector"),
                img.to_string_lossy().into_owned(),
                arg("--partition"),
                arg("1"),
                arg("--yes"),
            ],
            &|| None,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        let v = std::fs::read(&img).unwrap();
        assert_eq!(
            &v[NTFS_BASE as usize * SS..(NTFS_BASE as usize + 1) * SS],
            &v[NTFS_LAST as usize * SS..(NTFS_LAST as usize + 1) * SS],
            "el arranque quedó idéntico a su respaldo sano",
        );
        assert!(std::path::Path::new(&format!("{}.fix-manifiesto", img.to_string_lossy())).exists());
        limpiar(&img);
    }

    #[test]
    fn fix_bootsector_fat32_repara_desde_el_respaldo_declarado() {
        // partición 2 del banco = FAT32 3072..=3583 con respaldo en +6
        let img = img_corrupta("t10_fat32", &[FAT_BASE as usize * SS + 40]);
        let code = cli_fix_with(
            &[
                arg("bootsector"),
                img.to_string_lossy().into_owned(),
                arg("--partition"),
                arg("2"),
                arg("--yes"),
            ],
            &|| None,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        let v = std::fs::read(&img).unwrap();
        assert_eq!(
            &v[FAT_BASE as usize * SS..(FAT_BASE as usize + 1) * SS],
            &v[(FAT_BASE as usize + 6) * SS..(FAT_BASE as usize + 7) * SS],
            "el sector 0 quedó idéntico a su respaldo +6",
        );
        limpiar(&img);
    }

    #[test]
    fn fix_reusa_la_puerta_de_montaje_con_tabla_inyectada() {
        let img = lab::imagen_temporal("t10_gate");
        let real = std::fs::canonicalize(&img).unwrap();
        let tabla = vec![(real.to_string_lossy().into_owned(), "/mnt/loop".to_string())];
        assert_eq!(
            crate::source::mounted_overlap_with(&real.to_string_lossy(), &tabla).as_deref(),
            Some("/mnt/loop"),
            "una imagen declarada montada queda fuera del alcance de fix",
        );
        // y la puerta real no inventa nada: el banco del test no está montado
        assert!(crate::source::mounted_overlap(&img).is_none());
        limpiar(&img);
    }

    #[test]
    fn fix_sync_bad_refusa_y_off_ensaya() {
        let img = img_corrupta("t10_sync", &[SS + 24]);
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--sync"), arg("nada")],
            &ask_reparar,
        );
        assert_ne!(code, ExitCode::SUCCESS, "un --sync imposible se declara, no se ignora");
        assert_eq!(std::fs::read_dir(img.parent().unwrap()).unwrap().count(), 1, "cero artefactos");
        let code = cli_fix_with(
            &[arg("gpt"), img.to_string_lossy().into_owned(), arg("--sync"), arg("off"), arg("--dry-run")],
            &ask_reparar,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        limpiar(&img);
    }

    #[test]
    fn fix_map_anota_la_vista_previa_y_no_toca_el_mapa() {
        let img = img_corrupta("t10_map", &[SS + 24]);
        let dir = img.parent().unwrap().to_path_buf();
        let mapa = dir.join("fase.map");
        let mut mf = MapFile::new(DISK_SECTORS);
        mf.set(1, 1, crate::mapfile::MapStatus::Failed, 0);
        mf.save(&mapa).unwrap();
        let antes_mapa = std::fs::read(&mapa).unwrap();
        let code = cli_fix_with(
            &[
                arg("gpt"),
                img.to_string_lossy().into_owned(),
                arg("--map"),
                mapa.to_string_lossy().into_owned(),
                arg("--dry-run"),
            ],
            &ask_reparar,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(std::fs::read(&mapa).unwrap(), antes_mapa, "el mapa es solo lectura (D3)");
        let nombres: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(nombres.len(), 2, "solo imagen y mapa: {nombres:?}");
        limpiar(&img);
    }

    #[test]
    fn las_filas_de_la_vista_preview_tienen_golden_bilingue() {
        use crate::catalog::Lang;
        const FILAS: [(&str, &str, &str); 11] = [
            ("fix_preview_header",
             "planned writes: {0} — projection only, nothing has been written yet",
             "escrituras proyectadas: {0} — solo proyección, todavía no se ha escrito nada"),
            ("fix_preview_row",
             "  sector {0}  {1}  from {2}  {3} -> {4}",
             "  sector {0}  {1}  desde {2}  {3} -> {4}"),
            ("fix_preview_map_note",
             "  note: the map marks sectors {0}..{1} as «{2}»: the repair writes rebuilt bytes over originals declared unreadable there",
             "  nota: el mapa marca los sectores {0}..{1} como «{2}»: la reparación escribirá bytes reconstruidos sobre originales declarados ilegibles ahí"),
            ("fix_kind_header", "GPT header", "cabecera GPT"),
            ("fix_kind_array", "GPT entry array", "array de entradas GPT"),
            ("fix_kind_mbr", "protective MBR", "MBR protector"),
            ("fix_kind_boot_primary", "boot sector", "sector de arranque"),
            ("fix_kind_boot_backup", "boot backup sector", "respaldo del sector de arranque"),
            ("fix_origin_primary", "healthy primary copy", "copia primaria sana"),
            ("fix_origin_backup", "healthy backup copy", "copia backup sana"),
            ("fix_origin_geometry", "geometry of a healthy copy", "geometría de una copia sana"),
        ];
        for (k, en, es) in FILAS {
            assert_eq!(catalog::text_for(Lang::En, k).as_ref(), en, "golden inglés de {k}");
            assert_eq!(catalog::text_for(Lang::Es, k).as_ref(), es, "golden español de {k}");
        }
        for (k, en, es) in FILAS {
            assert_eq!(marcadores(en), marcadores(es), "la gramática de {k} es la misma en ambos idiomas");
        }
    }
}
