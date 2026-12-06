//! Capa lógica de escritura (spec 008): reparación de estructuras de arranque
//! desde sus contrapartes sanas. El flujo completo es dictamen → plan → vista
//! previa → palabra → respaldo → escritura → manifiesto → revalidación →
//! retroceso. En C0 (T1) el verbo existe, parsea y describe; mientras el
//! dictamen y el plan no llegan (C1–C2) y las escrituras no se habilitan (C4),
//! un pedido válido recibe un refus honesto: cero lecturas, cero escrituras.

use std::process::ExitCode;

use crate::catalog;
use crate::fsops;
use crate::mapfile::crc32;

/// Banco de pruebas sintético (T2): solo existe para los tests.
#[cfg(test)]
pub(crate) mod lab;

/// Qué estructura se va a reparar (D1: verbo propio `fix` con objetivo).
enum Target {
    Gpt,
    Bootsector,
}

/// Pedido de reparación parseado. C0 valida objetivo, dominio y partición;
/// las banderas del flujo completo (--dry-run, --fix-mbr, --restore-from,
/// respaldos, --map, --sync, --yes) llegan con sus consumidores (T7–T12).
struct FixArgs {
    target: Target,
    image: Option<String>,
    raw: Option<usize>,
    dev: Option<String>,
    partition: Option<usize>,
}

pub(crate) fn cli_fix(args: &[String]) -> ExitCode {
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
    run_fix(&a)
}

fn parse_fix_args(target: Target, rest: &[String]) -> Result<FixArgs, String> {
    let mut a = FixArgs { target, image: None, raw: None, dev: None, partition: None };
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
            "--raw" => a.raw = Some(next("--raw")?.parse().map_err(|_| catalog::t("fs_raw_bad"))?),
            "--partition" => {
                let n: usize =
                    next("--partition")?.parse().map_err(|_| catalog::t("rec_need_partition"))?;
                if n == 0 {
                    return Err(catalog::t("fix_partition_one"));
                }
                a.partition = Some(n);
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
#[allow(dead_code)] // consumido por run_fix en C4 (plan 008)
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

#[allow(dead_code)] // consumido por plan_gpt en C1/C4
impl CopyVerdict {
    fn healthy(&self) -> bool {
        self.present && self.header_crc_ok && self.entries_crc_ok
    }
}

/// Veredicto del par de copias GPT (RF-10: son dos estructuras independientes).
#[allow(dead_code)] // consumido por plan_gpt en C1/C4
#[derive(Debug)]
pub(crate) struct GptVerdict {
    primary: CopyVerdict,
    backup: CopyVerdict,
}

#[allow(dead_code)] // consumido por run_fix en C4
impl GptVerdict {
    /// Ninguna copia sirve de contraparte: no hay reparación posible (RF-1).
    fn no_healthy_copy(&self) -> bool {
        !self.primary.healthy() && !self.backup.healthy()
    }
}

#[allow(dead_code)] // consumido por verdict_gpt, que run_fix usará en C4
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
#[allow(dead_code)] // consumido por run_fix en C4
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
#[allow(dead_code)] // consumido por la ejecución (C4) y la vista previa (C3)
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
#[allow(dead_code)] // consumido por el manifiesto en C4
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteKind {
    Header,
    Array,
    Mbr,
    BootPrimary,
    BootBackup,
}

/// De dónde sale el contenido propuesto: una copia sana contraria o la
/// geometría de una copia sana. Ningún otro origen existe (sala limpia:
/// regrow repara desde contrapartes verificadas, no inventa).
#[allow(dead_code)] // consumido por la vista previa (C3) y el manifiesto (C4)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OriginRef {
    PrimaryCopy,
    BackupCopy,
    HealthyGeometry,
}

/// Por qué no hay plan: negativa diagnosticada (RF-1).
#[allow(dead_code)] // consumido por run_fix en C4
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
#[allow(dead_code)] // consumido por plan_gpt, que run_fix usará en C4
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
#[allow(dead_code)] // consumido por run_fix en C4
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
#[allow(dead_code)] // consumido por run_fix en C4
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootFixKind {
    Ntfs,
    Fat32,
}

/// La partición dentro de la imagen: primer y último sector (inclusive).
#[allow(dead_code)] // consumido por run_fix en C4
#[derive(Debug, Clone, Copy)]
pub(crate) struct BootGeom {
    base: u64,
    end: u64,
}

/// Veredicto de una copia del arranque: parsea su BPB y concuerda con la
/// geometría de la partición. `differ` registra que las dos copias no son
/// idénticas: es un hecho observado, jamás una suposición (RF-5 lo muestra).
#[allow(dead_code)] // consumido por la vista previa (C3) y run_fix en C4
#[derive(Debug)]
pub(crate) struct SideVerdict {
    parses: bool,
    consistent: bool,
    bytes: Vec<u8>,
}

#[allow(dead_code)] // consumido por plan_boot_fix
impl SideVerdict {
    fn healthy(&self) -> bool {
        self.parses && self.consistent
    }
}

/// Dictamen del par de arranque. Función pura sobre los bytes ya leídos.
#[allow(dead_code)] // consumido por run_fix en C4
#[derive(Debug)]
pub(crate) struct BootVerdict {
    kind: BootFixKind,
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

#[allow(dead_code)] // consumido por verdict_boot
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

#[allow(dead_code)] // consumido por run_fix en C4
fn verdict_boot(kind: BootFixKind, primary: &[u8], backup: &[u8], geom: BootGeom) -> BootVerdict {
    let primary = side_verdict(kind, &geom, primary);
    let backup = side_verdict(kind, &geom, backup);
    let differ = primary.bytes != backup.bytes;
    BootVerdict { kind, geom, primary, backup, differ }
}

/// Sector donde vive el respaldo FAT32 según una copia sana: si el arranque
/// está podrido lo dice el propio respaldo (donde efectivamente lo encontramos).
#[allow(dead_code)] // consumido por plan_boot_fix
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
#[allow(dead_code)] // consumido por run_fix en C4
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
#[allow(dead_code)] // consumida por render_preview, que run_fix usará en C4
fn kind_label(k: WriteKind) -> String {
    catalog::t(match k {
        WriteKind::Header => "fix_kind_header",
        WriteKind::Array => "fix_kind_array",
        WriteKind::Mbr => "fix_kind_mbr",
        WriteKind::BootPrimary => "fix_kind_boot_primary",
        WriteKind::BootBackup => "fix_kind_boot_backup",
    })
}

/// Etiqueta del origen del contenido propuesto — la prueba de que regrow copia
/// de una contraparte verificada y no inventa.
#[allow(dead_code)] // consumida por render_preview, que run_fix usará en C4
fn origin_label(o: OriginRef) -> String {
    catalog::t(match o {
        OriginRef::PrimaryCopy => "fix_origin_primary",
        OriginRef::BackupCopy => "fix_origin_backup",
        OriginRef::HealthyGeometry => "fix_origin_geometry",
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
#[allow(dead_code)] // consumido por run_fix en C4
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
#[allow(dead_code)] // consumido por run_fix en C4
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
#[allow(dead_code)] // consumido por run_fix en C4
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
#[allow(dead_code)] // consumido por run_fix en C4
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
#[allow(dead_code)] // consumido por el manifiesto en C4
fn kind_token(k: WriteKind) -> &'static str {
    match k {
        WriteKind::Header => "gpt-cabecera",
        WriteKind::Array => "gpt-array",
        WriteKind::Mbr => "mbr-protector",
        WriteKind::BootPrimary => "arranque",
        WriteKind::BootBackup => "arranque-respaldo",
    }
}

/// De dónde salió el contenido, en token estable.
#[allow(dead_code)] // consumido por el manifiesto en C4
fn origin_token(o: OriginRef) -> &'static str {
    match o {
        OriginRef::PrimaryCopy => "copia-primaria",
        OriginRef::BackupCopy => "copia-backup",
        OriginRef::HealthyGeometry => "geometria-sana",
    }
}

/// Una escritura de reparación registrada: sector exacto, hash del contenido
/// que había (el que el respaldo guarda), hash de lo escrito, clase, origen,
/// dominio y hora dicha por el llamador.
#[allow(dead_code)] // consumido por run_fix en C4
#[derive(Debug, Clone)]
pub(crate) struct FixRecord {
    sector: u64,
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
#[allow(dead_code)] // consumido por run_fix en C4
#[derive(Debug, Clone)]
pub(crate) struct FixSession {
    target: &'static str,
    domain: String,
    at: String,
    planned: usize,
    degraded: Option<&'static str>,
}

#[allow(dead_code)] // consumido por run_fix en C4
impl FixRecord {
    /// Registro derivado de una escritura proyectada: `anterior` sale del hash
    /// del span actual (lo que el respaldo debe conservar) y `posterior` del
    /// contenido propuesto.
    fn of(w: &SectorWrite, domain: &str, at: &str, degraded: Option<&'static str>) -> Self {
        FixRecord {
            sector: w.lba,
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
#[allow(dead_code)] // consumido por run_fix en C4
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
#[allow(dead_code)] // consumido por run_fix en C4
fn fix_manifest_line(r: &FixRecord) -> String {
    let mut out = String::from("{");
    out.push_str(&json_kv("registro", "escritura"));
    out.push_str(&format!(",\"sector\":{}", r.sector));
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
#[allow(dead_code)] // consumido por run_fix en C4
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

/// C0 (T1): el pedido válido se acepta y refus honesto — el dictamen, el plan
/// y las escrituras llegan en C1–C4. Cero sectores leídos, cero escritos.
fn run_fix(a: &FixArgs) -> ExitCode {
    let target = match a.target {
        Target::Gpt => "gpt",
        Target::Bootsector => "bootsector",
    };
    eprintln_safe!("{}", catalog::tf("fix_wip", &[&(target.to_string())]));
    ExitCode::from(1)
}

fn usage_fix() -> ExitCode {
    eprintln_safe!("{}", catalog::t("fix_usage"));
    ExitCode::from(2)
}

fn fix_err(msg: String) -> ExitCode {
    eprintln_safe!("{msg}");
    ExitCode::from(2)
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
        // C0: el pedido válido se acepta pero refus (aún sin escrituras
        // habilitadas) y no toca NADA: ni el dominio ni su alrededor.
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
        // los dominios crudos también se parsean y refus igual
        assert_eq!(cli_fix(&[arg("gpt"), arg("--raw"), arg("1")]), ExitCode::from(1));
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
        for k in ["registro", "sector", "anterior", "posterior", "origen", "tipo", "dominio", "hora"] {
            assert!(linea.contains(&format!("\"{k}\":")), "clave {k}: {linea}");
        }
        assert!(linea.contains("\"registro\":\"escritura\""), "{linea}");
        assert!(linea.contains("\"sector\":1"), "el sector exacto: {linea}");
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
                        {\"registro\":\"escritura\",\"sector\":1,\"anterior\":\"a4d754db\",\"posterior\":\"2dd3f3a3\",\"origen\":\"copia-backup\",\"tipo\":\"gpt-cabecera\",\"dominio\":\"disco.raw\",\"hora\":\"2026-12-06T12:00:00Z\"}\n";
        assert_eq!(texto, esperado);
    }

    // ---- puerta de caché de escritura (T8, RF-6, D5) ----------------------

    #[test]
    fn cache_gate_ata_controlable_desactiva_la_caché() {
        assert_eq!(cache_gate(&DevKind::Ata), CacheDecision::Disabled);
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
