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
}

/// Clase de la escritura; se corresponde con el `tipo` del manifiesto (T9).
#[allow(dead_code)] // consumido por el manifiesto en C4
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteKind {
    Header,
    Array,
    Mbr,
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
    NoHealthyHeader,
    /// Ninguna copia tiene un array sano que copiar: un array no se inventa.
    NoHealthyArray,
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
            return Err(PlanRefusal::NoHealthyArray);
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
        });
    }

    // ── header: reconstrucción desde el header sano de la contraparte.
    if header_needs {
        let anchor = match counterpart.gpt.as_ref() {
            Some(g) if counterpart.header_crc_ok => g,
            _ => return Err(PlanRefusal::NoHealthyHeader),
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
        out.push(SectorWrite { lba: dest_header_lba, bytes: hdr, kind: WriteKind::Header, origin });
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
                let anchor = healthy_anchor(v).ok_or(PlanRefusal::NoHealthyHeader)?;
                let total = anchor.my_lba.max(anchor.alternate_lba) + 1;
                let mut mbr = vec![0u8; sector_size];
                put_u16(&mut mbr, 510, 0xAA55); // marca al final (little endian: 55 AA)
                mbr[446 + 4] = 0xEE; // entrada 0: protector GPT
                put_u32(&mut mbr, 446 + 8, 1);
                put_u32(&mut mbr, 446 + 12, (total - 1) as u32);
                plan.insert(0, SectorWrite { lba: 0, bytes: mbr, kind: WriteKind::Mbr, origin: OriginRef::HealthyGeometry });
            }
        }
    }
    Ok(plan)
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
        assert!(matches!(r, Err(PlanRefusal::NoHealthyHeader)), "sin contraparte no hay reparación (RF-1)");
    }

    #[test]
    fn plan_gpt_refusa_cuando_ambos_arrays_cayeron() {
        let mut disk = disco_gpt_ntfs_fat();
        let n = DISK_SECTORS as usize;
        corromper(&mut disk, 2 * SS + 32);
        corromper(&mut disk, (n - 33) * SS + 32);
        let r = plan_del(&disk, false);
        assert!(matches!(r, Err(PlanRefusal::NoHealthyArray)), "no se inventa un array: refusal");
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
}
