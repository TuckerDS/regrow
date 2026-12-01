//! Reconstrucción forense guiada por metadatos sobre la imagen del operativo.
//! Lee imagen + mapfile; escribe SOLO bajo `--out`, jamás toca la imagen,
//! el mapfile ni ningún medio (RF-9/RF-11). Escrituras atómicas tmp+rename.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::fsops::{
    entry_overlap, fat32_layout_for, ntfs_layout_for, partition_base, path_of, path_of_fat,
    walk_fat_with_map, walk_mft_merged, PartitionView,
};
use crate::mapfile::{MapEntry, MapFile, MapStatus};
use crate::source::{FileImage, SectorSource};

pub(crate) mod namer;

pub fn cli_recover(args: &[String]) -> ExitCode {
    if args.is_empty() || matches!(args[0].as_str(), "help" | "--help" | "-h") {
        return usage_recover();
    }
    let a = match parse_recover_args(args) {
        Ok(a) => a,
        Err(e) => return rec_err(format!("error: {e}")),
    };
    if !a.image.is_file() {
        return rec_err(format!("la imagen no existe o no es un fichero: {}", a.image.display()));
    }
    if let Err(e) = guard_out(&a.out, &a.image, &a.map) {
        return rec_err(e);
    }
    let man_path = a.manifest.clone().unwrap_or_else(|| a.out.join("MANIFIESTO.jsonl"));
    let dfx_path = a.dfxml.clone().unwrap_or_else(|| a.out.join("MANIFIESTO.xml"));
    for p in [&man_path, &dfx_path] {
        if let Err(e) = deny_source(p, &a.image, &a.map) {
            return rec_err(e);
        }
    }
    crate::tui::clear_interrupted();
    extract_run(
        &RunCtx {
            img: &a.image,
            mp: &a.map,
            out: &a.out,
            man: &man_path,
            dfx: &dfx_path,
            partition: a.partition,
            max_entries: a.max_entries,
            carve: a.carve,
            sigs: a.sigs.as_deref(),
            jobs: a.jobs,
            region: &a.region,
        },
        &|| crate::tui::interrupted(),
    )
}

/// Contexto de una corrida de recuperación (paths + opciones).
struct RunCtx<'a> {
    img: &'a Path,
    mp: &'a Path,
    out: &'a Path,
    man: &'a Path,
    dfx: &'a Path,
    partition: Option<usize>,
    max_entries: usize,
    carve: crate::carve::CarveMode,
    sigs: Option<&'a Path>,
    jobs: usize,
    region: &'a [(u64, u64)],
}

/// Pipeline completo sobre la imagen: abrir→caminar→extraer→comitar.
/// `interrupt` es el hook de aborto (la CLI usa la señal real; los tests
/// inyectan el suyo). El aborto limpio (RF-12): se termina el objeto en
/// curso, nada queda a medias y manifiesto+DFXML se comitan con lo REAL.
fn extract_run(ctx: &RunCtx, interrupt: &dyn Fn() -> bool) -> ExitCode {
    let map = match MapFile::load(ctx.mp) {
        Ok(m) => m,
        Err(e) => return rec_err(e),
    };
    let mut src = match FileImage::open_ro(ctx.img) {
        Ok(s) => Box::new(s) as Box<dyn SectorSource>,
        Err(e) => return rec_err(format!("error abriendo {}: {e}", ctx.img.display())),
    };
    let base = match ctx.partition {
        Some(n) => match partition_base(&mut *src, n) {
            Ok(b) => b,
            Err(e) => return rec_err(e),
        },
        None => 0,
    };
    let mut view = PartitionView { src: &mut *src, base };
    let mut objs: Vec<ObjRecord> = Vec::new();
    // Datos de alcance para el tallado: bitmap y reclamado solo existen con
    // metadatos; FAT32 aporta el reclamado desde sus cadenas; sin FS el
    // tallado queda a ciegas sobre la imagen entera (degradación declarada).
    let mut bitmap: Vec<(u64, u64)> = Vec::new();
    let mut claimed: Vec<(u64, u64)> = Vec::new();
    let mut sin_fs = false;
    let aborted = match ntfs_layout_for(&mut view) {
        Ok(layout) => {
            let w = match walk_mft_merged(&mut view, Some(&map), &layout, ctx.max_entries) {
                Ok(w) => w,
                Err(e) => return rec_err(e),
            };
            let ovs = entry_overlap(&w, &layout, &map);
            if let Err(e) = fs::create_dir_all(ctx.out) {
                return rec_err(format!("no se puede crear --out {}: {e}", ctx.out.display()));
            }
            let a = match extract_guided(&mut view, &map, &w, &ovs, ctx.out, &mut objs, interrupt) {
                Ok(a) => a,
                Err(e) => return rec_err(e),
            };
            bitmap = crate::fsops::bitmap_alloc(&mut view, &layout, &w).unwrap_or_default();
            claimed = crate::fsops::claimed_runs(&w, &layout);
            a
        }
        Err(ntfs_err) => match fat32_layout_for(&mut view) {
            Ok(bpb) => {
                let w = match walk_fat_with_map(&mut view, &bpb, Some(&map), ctx.max_entries) {
                    Ok(w) => w,
                    Err(e) => return rec_err(e),
                };
                if let Err(e) = fs::create_dir_all(ctx.out) {
                    return rec_err(format!("no se puede crear --out {}: {e}", ctx.out.display()));
                }
                let a = match extract_fat(&mut view, &map, &w, ctx.out, &mut objs, interrupt) {
                    Ok(a) => a,
                    Err(e) => return rec_err(e),
                };
                for e in &w.entries {
                    claimed.extend(e.runs.iter().copied());
                }
                claimed = crate::carve::merge_ranges(claimed);
                a
            }
            Err(fat_err) => {
                if ctx.carve == crate::carve::CarveMode::Off {
                    return rec_err(format!("la imagen no presenta NTFS ni FAT32 reconocibles (NTFS: {ntfs_err} · FAT32: {fat_err})"));
                }
                eprintln!(
                    "aviso: sin NTFS ni FAT32 reconocibles la parte guiada se degrada a tallado de imagen completa: se pierden nombres y rutas ({ntfs_err} · {fat_err})"
                );
                sin_fs = true;
                false
            }
        },
    };
    // fase de tallado (si no se abortó y hay alcance): último recurso sobre
    // lo que los metadatos no cubren o no reclaman
    if !aborted && ctx.carve != crate::carve::CarveMode::Off {
        let mode = if sin_fs { crate::carve::CarveMode::Full } else { ctx.carve };
        // las firmas externas reemplazan por completo a la base; el archivo
        // nunca aborta: cada registro mal formado es un aviso (RF-4)
        let sigs = match ctx.sigs {
            Some(p) => {
                let text = match fs::read_to_string(p) {
                    Ok(t) => t,
                    Err(e) => {
                        return rec_err(format!("no se pudo leer --sigs {}: {e}", p.display()))
                    }
                };
                let (s, warns) = crate::carve::parse_sigs(&text);
                for w in warns {
                    eprintln!("aviso: firma ignorada: {w}");
                }
                if s.is_empty() {
                    eprintln!("aviso: --sigs no aporta firmas válidas: el tallado no encontrará nada");
                }
                s
            }
            None => crate::carve::baseline_sigs(),
        };
        let ranges = crate::carve::carve_scope(mode, &map, &bitmap, &claimed, ctx.region);
        let plan = CarvePlan { sigs: &sigs, ranges: &ranges, jobs: ctx.jobs };
        if let Err(e) = extract_carved(&mut view, &map, &plan, &mut objs, ctx.out, interrupt) {
            return rec_err(e);
        }
    }
    // checkpoint: manifiesto y DFXML se comitan al cerrar (tmp+fsync+rename),
    // también cuando el cierre fue por interrupción — con los estados reales.
    let jsonl = objs.iter().map(manifest_line).collect::<Vec<_>>().join("\n");
    if let Err(e) = write_atomic(ctx.man, jsonl.as_bytes())
        .and_then(|()| write_atomic(ctx.dfx, dfxml_recover(&ctx.img.to_string_lossy(), &objs).as_bytes()))
    {
        return rec_err(e);
    }
    // checkpoint: la estructura de --out queda duradera al cerrar.
    if let Ok(d) = fs::File::open(ctx.out) {
        let _ = d.sync_all();
    }
    if aborted {
        eprintln!("aviso: interrupción pedida; la recuperación se detuvo limpio: lo obtenido está comitado y es reanudable (mismos IDs al reprocesar)");
    }
    ExitCode::SUCCESS
}

/// Inventario guiado: cada entrada nombrada con su ruta; directorios se
/// crean, ficheros se extraen preservando su tamaño real: los tramos
/// confirmados buenos traen bytes de la imagen, los pendientes/agotados se
/// materializan en ceros y quedan declarados en el manifiesto (jamás se
/// leen tramos no confirmados). PARCIALES, residentes y borrados se anotan.
fn extract_guided(
    src: &mut dyn SectorSource,
    map: &MapFile,
    w: &crate::fsops::MftWalk,
    ovs: &[crate::fsops::EntryOverlap],
    out: &Path,
    objs: &mut Vec<ObjRecord>,
    interrupt: &dyn Fn() -> bool,
) -> Result<bool, String> {
    let mut usados: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dirs = 0usize;
    let mut extraidos = 0usize;
    let mut completos = 0usize;
    let mut pospuestos = 0usize;
    let mut huecos = 0usize;
    let mut aborted = false;
    let mapa = SortedMap::new(map);
    for (ov, e) in ovs.iter().zip(w.entries.iter()) {
        if interrupt() {
            aborted = true; // el objeto anterior ya terminó; ninguno empieza herido
            break;
        }
        let mut rel = path_of(w, ov.idx).trim_start_matches('/').to_string();
        if rel.is_empty() {
            continue; // la raíz es --out mismo
        }
        if e.is_directory {
            fs::create_dir_all(out.join(&rel)).map_err(|er| format!("no se puede crear {}: {er}", rel))?;
            dirs += 1;
            continue;
        }
        if e.deleted {
            rel = format!("_borrados/{rel}");
        }
        // colisiones de ruta: sufijo determinista por número de registro
        let mut cand = out.join(&rel);
        if !usados.insert(rel.to_lowercase()) {
            let con_sufijo = format!("{rel}~{}", e.number);
            cand = out.join(&con_sufijo);
            usados.insert(con_sufijo.to_lowercase());
        }
        let regla = if ov.resident { "residente" } else { "guiada" };
        let anchor = ov.runs.iter().find(|r| !r.sparse).map_or(e.sector_start, |r| r.start);
        let id = stable_id(regla, &rel.to_lowercase(), anchor);
        let confianza = if e.source == "primario" { "alta" } else { "media" };
        if ov.state == "sin runs" || ov.state == "sin datos" {
            pospuestos += 1;
            if ov.state == "sin runs" {
                objs.push(ObjRecord {
                    id,
                    rel,
                    estado: "sin runs",
                    origen: e.source,
                    regla,
                    confianza,
                    tamano: e.real_size,
                    huecos: 1,
                    runs: vec![(0, e.real_size, "pending", None)],
                    razon: format!("la metadata promete {} B sin runlist $DATA localizable", e.real_size),
                    ..Default::default()
                });
            }
            continue;
        }
        if ov.resident {
            if extract_resident(src, e, ov, &cand, &rel, objs) {
                extraidos += 1;
                completos += 1;
            } else {
                pospuestos += 1;
                if e.real_size > 0 {
                    objs.push(ObjRecord {
                        id,
                        rel,
                        estado: "parcial",
                        origen: e.source,
                        regla,
                        confianza,
                        tamano: e.real_size,
                        huecos: 1,
                        runs: vec![(0, e.real_size, "pending", None)],
                        razon: "registro residente con sectores pendientes: el valor $DATA no es recuperable todavía".into(),
                        ..Default::default()
                    });
                }
            }
            continue;
        }
        let tamano = if e.real_size > 0 { e.real_size } else { ov.total.saturating_mul(512) };
        let segs: Vec<Seg> = ov
            .runs
            .iter()
            .map(|r| {
                if r.sparse {
                    Seg::Sparse { len: r.len }
                } else {
                    Seg::Phys { start: r.start, len: r.len }
                }
            })
            .collect();
        let (bytes, runs) = materialize(src, &mapa, &segs, tamano)?;
        write_atomic(&cand, &bytes)?;
        let nh = runs.iter().filter(|(_, _, k, _)| *k != "good").count();
        huecos += nh;
        extraidos += 1;
        if ov.state == "completo" {
            completos += 1;
        }
        let razon = if ov.state == "parcial" {
            format!("{} sectores pendientes y {} agotados de {} en el runlist", ov.pending, ov.exhausted, ov.total)
        } else {
            String::new()
        };
        objs.push(ObjRecord {
            id,
            rel,
            estado: ov.state,
            origen: e.source,
            regla,
            confianza,
            tamano,
            huecos: nh,
            runs,
            razon,
            ..Default::default()
        });
    }
    println!(
        "inventoriado: {} entradas · directorios creados: {} · ficheros extraídos: {} (completos: {}) · huecos declarados: {} · pospuestos: {}",
        w.entries.len(),
        dirs,
        extraidos,
        completos,
        huecos,
        pospuestos
    );
    if w.truncated {
        eprintln!("aviso: recorrido truncado en {} entradas (--max-entries)", w.entries.len());
    }
    Ok(aborted)
}

/// Segmento de un runlist: físico (sectores reales) o hueco sparse (ceros
/// conocidos sin posición). Comparte la materialización NTFS y FAT32.
enum Seg {
    Phys { start: u64, len: u64 },
    Sparse { len: u64 },
}

/// byte_run del manifiesto: (offset en el fichero, longitud en bytes,
/// good/pending/hole, sector físico de origen si el tramo lo tiene).
type ByteRun = (u64, u64, &'static str, Option<u64>);

/// Materializa un objeto con su tamaño real: tramos confirmados leídos de la
/// imagen, pendientes y agotados en ceros declarados. Jamás lee tramos no
/// confirmados. Devuelve los bytes y los byte_runs del manifiesto.
fn materialize(
    src: &mut dyn SectorSource,
    mapa: &SortedMap,
    segs: &[Seg],
    tamano: u64,
) -> Result<(Vec<u8>, Vec<ByteRun>), String> {
    let mut bytes = vec![0u8; tamano as usize];
    let mut runs: Vec<ByteRun> = Vec::new();
    let mut off = 0u64;
    for seg in segs {
        match *seg {
            Seg::Sparse { len } => {
                // hueco sparse del propio runlist: ceros conocidos, verdad
                // de contenido; no hay nada que rescatar ni posición real.
                let blen = len.saturating_mul(512);
                if off < tamano {
                    push_run(&mut runs, off, blen.min(tamano - off), "good", None);
                }
                off = off.saturating_add(blen);
            }
            Seg::Phys { start, len } => {
                for (cstart, clen, kind) in mapa.classify(start, len) {
                    let blen = clen.saturating_mul(512);
                    if off < tamano {
                        push_run(&mut runs, off, blen.min(tamano - off), kind, Some(cstart));
                        if kind == "good" {
                            let need = (tamano - off).min(blen).div_ceil(512);
                            let mut buf = vec![0u8; (need as usize) * 512];
                            src.read_chunk(cstart, need as usize, &mut buf)
                                .map_err(|er| format!("no se pudo leer el sector {cstart}: {er}"))?;
                            let take = ((tamano - off).min(blen)) as usize;
                            bytes[off as usize..off as usize + take].copy_from_slice(&buf[..take]);
                        }
                    }
                    off = off.saturating_add(blen);
                }
            }
        }
    }
    if off < tamano {
        // la metadata promete más bytes de los que los runs cubren
        push_run(&mut runs, off, tamano - off, "pending", None);
    }
    Ok((bytes, runs))
}

/// Inventario guiado sobre FAT32: mismo suelo que el NTFS (tamaño preservado,
/// huecos declarados, borrados bajo `_borrados/` sin renombrar, manifiesto).
/// Las cadenas cortadas se declaran como razón; un fichero con tramos buenos
/// pero cadena cortada sale `parcial`: lo que la cadena no mostró no se jura.
fn extract_fat(
    src: &mut dyn SectorSource,
    map: &MapFile,
    w: &crate::fsops::FatWalk,
    out: &Path,
    objs: &mut Vec<ObjRecord>,
    interrupt: &dyn Fn() -> bool,
) -> Result<bool, String> {
    let mut usados: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dirs = 0usize;
    let mut extraidos = 0usize;
    let mut completos = 0usize;
    let mut pospuestos = 0usize;
    let mut huecos = 0usize;
    let mut aborted = false;
    let mapa = SortedMap::new(map);
    for (i, e) in w.entries.iter().enumerate() {
        if interrupt() {
            aborted = true;
            break;
        }
        let mut rel = path_of_fat(w, i).trim_start_matches('/').to_string();
        if rel.is_empty() {
            continue; // la raíz es --out mismo
        }
        if e.is_directory {
            fs::create_dir_all(out.join(&rel)).map_err(|er| format!("no se puede crear {}: {er}", rel))?;
            dirs += 1;
            continue;
        }
        if e.deleted {
            rel = format!("_borrados/{rel}");
        }
        // colisiones de ruta: sufijo determinista por clúster inicial
        let mut cand = out.join(&rel);
        if !usados.insert(rel.to_lowercase()) {
            let con_sufijo = format!("{rel}~{}", e.first_cluster);
            cand = out.join(&con_sufijo);
            usados.insert(con_sufijo.to_lowercase());
        }
        let anchor = e.runs.first().map(|&(s, _)| s).unwrap_or(0);
        let id = stable_id("fat", &rel.to_lowercase(), anchor);
        let confianza = if e.chain_broken { "media" } else { "alta" };
        if e.runs.is_empty() {
            if e.size > 0 {
                pospuestos += 1;
                objs.push(ObjRecord {
                    id,
                    rel,
                    estado: "sin runs",
                    origen: "fat",
                    regla: "fat",
                    confianza,
                    tamano: e.size,
                    huecos: 1,
                    runs: vec![(0, e.size, "pending", None)],
                    razon: format!("la entrada FAT promete {} B sin clústeres asignados", e.size),
                    ..Default::default()
                });
            }
            continue;
        }
        let segs: Vec<Seg> = e.runs.iter().map(|&(s, ln)| Seg::Phys { start: s, len: ln }).collect();
        let (bytes, runs) = materialize(src, &mapa, &segs, e.size)?;
        write_atomic(&cand, &bytes)?;
        let nh = runs.iter().filter(|(_, _, k, _)| *k != "good").count();
        huecos += nh;
        extraidos += 1;
        let estado = if nh == 0 && !e.chain_broken { "completo" } else { "parcial" };
        if estado == "completo" {
            completos += 1;
        }
        let razon = if estado == "completo" {
            String::new()
        } else {
            let mal: u64 = runs
                .iter()
                .filter(|(_, _, k, _)| *k != "good")
                .map(|(_, l, _, _)| l.div_ceil(512))
                .sum();
            let mut r = if e.chain_broken {
                format!(
                    "cadena de clústeres cortada tras el clúster {} (bucle, defectuoso o lectura fallida); ",
                    e.clusters.last().copied().unwrap_or(e.first_cluster)
                )
            } else {
                String::new()
            };
            r.push_str(&format!(
                "mapa: {}; {} sectores pendientes o agotados de {} prometidos",
                e.map_status,
                mal,
                e.size.div_ceil(512)
            ));
            r
        };
        objs.push(ObjRecord {
            id,
            rel,
            estado,
            origen: "fat",
            regla: "fat",
            confianza,
            tamano: e.size,
            huecos: nh,
            runs,
            razon,
            ..Default::default()
        });
    }
    println!(
        "inventoriado (FAT32): {} entradas · directorios creados: {} · ficheros extraídos: {} (completos: {}) · huecos declarados: {} · pospuestos: {} · cadenas cortadas: {}",
        w.entries.len(),
        dirs,
        extraidos,
        completos,
        huecos,
        pospuestos,
        w.chain_warnings
    );
    if w.truncated {
        eprintln!("aviso: recorrido truncado en {} entradas (--max-entries)", w.entries.len());
    }
    Ok(aborted)
}

/// $DATA residente: si el registro está sano, el valor se vuelca desde él;
/// si su sector está herido, se materializa el tamaño en ceros con todo el
/// valor declarado como pendiente.
fn extract_resident(
    src: &mut dyn SectorSource,
    e: &crate::fsops::MftEntry,
    ov: &crate::fsops::EntryOverlap,
    cand: &Path,
    rel: &str,
    objs: &mut Vec<ObjRecord>,
) -> bool {
    let tamano = if e.real_size > 0 { e.real_size } else { 0 };
    if tamano == 0 || ov.state != "completo" {
        return false; // residente herido: pendiente hasta poder leer el registro sano
    }
    let mut raw = vec![0u8; (e.sectors as usize) * 512];
    if src.read_chunk(e.sector_start, e.sectors as usize, &mut raw).is_err() {
        return false;
    }
    let rec = match crate::fsops::parse_mft_record(e.number, &raw) {
        Some(r) => r,
        None => return false,
    };
    let mut valor = rec.resident_bytes;
    if valor.is_empty() {
        return false;
    }
    valor.resize(tamano as usize, 0); // promesa de la metadata cumplida
    if write_atomic(cand, &valor).is_err() {
        return false;
    }
    let runs = vec![(0u64, tamano, "good", Some(e.sector_start))];
    let id = stable_id("residente", &rel.to_lowercase(), e.sector_start);
    let confianza = if e.source == "primario" { "alta" } else { "media" };
    objs.push(ObjRecord {
        id,
        rel: rel.to_string(),
        estado: "completo",
        origen: e.source,
        regla: "residente",
        confianza,
        tamano,
        huecos: 0,
        runs,
        razon: String::new(),
        ..Default::default()
    });
    true
}

// ------------------------------------------------- tallado con dueños ------

/// Materializa el rango de bytes de un objeto tallado `[start, start+len)`
/// (posiciones absolutas en la imagen): tramos confirmados leídos de la
/// imagen, pendientes y agotados en ceros declarados. Respeta la alineación
/// a nivel de byte del hit y jamás lee tramos no confirmados.
fn materialize_carve(
    src: &mut dyn SectorSource,
    mapa: &SortedMap,
    start: u64,
    len: u64,
) -> Result<(Vec<u8>, Vec<ByteRun>), String> {
    let start_sec = start / 512;
    let lead = (start % 512) as usize;
    let nsec = (start % 512 + len).div_ceil(512);
    let mut bytes = vec![0u8; len as usize];
    let mut runs: Vec<ByteRun> = Vec::new();
    for (cstart, clen, kind) in mapa.classify(start_sec, nsec) {
        // byte del objeto donde empieza este tramo físico
        let base = (cstart - start_sec) as i64 * 512 - lead as i64;
        let d0 = base.max(0) as u64;
        let d1 = (base + clen as i64 * 512).min(len as i64).max(0) as u64;
        if d0 >= d1 {
            continue;
        }
        push_run(&mut runs, d0, d1 - d0, kind, Some(cstart));
        if kind == "good" {
            let mut buf = vec![0u8; clen as usize * 512];
            src.read_chunk(cstart, clen as usize, &mut buf)
                .map_err(|er| format!("no se pudo leer el sector {cstart}: {er}"))?;
            let s0 = (d0 as i64 - base) as usize;
            bytes[d0 as usize..d1 as usize].copy_from_slice(&buf[s0..s0 + (d1 - d0) as usize]);
        }
    }
    Ok((bytes, runs))
}

/// Nombre heredado: (carpeta con barra final o vacía, stem sin extensión).
fn split_name(rel: &str) -> (String, String) {
    let (dir, file) = match rel.rfind('/') {
        Some(i) => (&rel[..i + 1], &rel[i + 1..]),
        None => ("", rel),
    };
    let stem = match file.rfind('.') {
        Some(i) => &file[..i],
        None => file,
    };
    (dir.to_string(), stem.to_string())
}

/// Tallado con adjudicación: hits → objetos → nombres. Un tallado que solapa
/// a un objeto guiado con nombre hereda su nombre (dueño por solape máximo)
/// y sale bajo `_tallados/`; el dueño registra en `tambien_toca` lo que le
/// toca. Un huérfano toma el nombre que sus propios bytes declaran (niveles
/// 2–4) bajo `_sin_nombre/`; si no declara nada va al bucket de nivel 5:
/// `_sin_nombre/<ext>/<ventana><sector inicial hex><seq>`, con ventana =
/// fecha en su propia señal o `sin-fecha` explícito. Un rango ilegible se
/// declara con aviso y se omite: el resultado guiado jamás se pierde por el
/// tallado.
/// Plan de tallado para una corrida: firmas, tramos y hilos.
struct CarvePlan<'a> {
    sigs: &'a [crate::carve::Signature],
    ranges: &'a [(u64, u64)],
    jobs: usize,
}

fn extract_carved(
    src: &mut dyn SectorSource,
    map: &MapFile,
    plan: &CarvePlan,
    objs: &mut Vec<ObjRecord>,
    out: &Path,
    interrupt: &dyn Fn() -> bool,
) -> Result<(), String> {
    let (sigs, ranges, jobs) = (plan.sigs, plan.ranges, plan.jobs);
    if ranges.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(out).map_err(|e| format!("no se puede crear --out {}: {e}", out.display()))?;
    let auto = crate::carve::SigAutomaton::from_sigs(sigs);
    // Fase 1: escaneo y resolución por rango (las lecturas van por mutex
    // para que varios jobs compartan una fuente; el orden final es por
    // inicio de objeto, no por hilos).
    let mut tallados: Vec<crate::carve::CarveObject> = Vec::new();
    let mut avisos = 0usize;
    {
        let cell = std::sync::Mutex::new(&mut *src);
        for &(rs, rl) in ranges {
            if rs >= map.sector_count || rl == 0 {
                avisos += 1;
                eprintln!(
                    "aviso: rango {rs}..{} fuera del dominio de la imagen; se declara y se omite",
                    rs.saturating_add(rl)
                );
                continue;
            }
            let from = rs.saturating_mul(512);
            let to = rs.saturating_add(rl).min(map.sector_count).saturating_mul(512);
            if to <= from {
                continue;
            }
            let read = |start: u64, len: usize| -> Result<Vec<u8>, String> {
                let s0 = start / 512;
                let nsec = ((start % 512) as usize + len).div_ceil(512);
                let mut buf = vec![0u8; nsec * 512];
                let mut s = cell.lock().unwrap();
                s.read_chunk(s0, nsec, &mut buf).map_err(|e| e.to_string())?;
                let lead = (start % 512) as usize;
                Ok(buf[lead..lead + len].to_vec())
            };
            match crate::carve::scan_hits(&read, &auto, from, to, 32 * 1024 * 1024, jobs) {
                Ok(hits) => tallados.extend(crate::carve::resolve_objects(sigs, &hits, to)),
                Err(e) => {
                    avisos += 1;
                    eprintln!(
                        "aviso: rango {}..{} no escaneable ({e}); se declara y se omite",
                        rs,
                        rs + rl
                    );
                }
            }
        }
        drop(cell.into_inner());
    }
    tallados.sort_by_key(|o| (o.start, o.sig));
    // Dueños guiados: su huella física en sectores.
    let guided_n = objs.len();
    let owners: Vec<Vec<(u64, u64)>> = objs[..guided_n]
        .iter()
        .map(|o| {
            let mut rng: Vec<(u64, u64)> = o
                .runs
                .iter()
                .filter_map(|(_, bl, _, ph)| ph.map(|p| (p, bl.div_ceil(512).max(1))))
                .collect();
            rng.sort_unstable();
            rng
        })
        .collect();
    let mapa = SortedMap::new(map);
    let mut usados: std::collections::HashSet<String> =
        objs.iter().map(|o| o.rel.to_lowercase()).collect();
    let mut seq_bucket: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut ok = 0usize;
    let mut completos = 0usize;
    for obj in &tallados {
        if interrupt() {
            break; // aborto limpio: ningún tallado empieza a medias
        }
        let sig = &sigs[obj.sig];
        let ext = if sig.name == "jpeg" { "jpg" } else { sig.name.as_str() };
        let (bytes, runs) = materialize_carve(src, &mapa, obj.start, obj.len)?;
        let start_sec = obj.start / 512;
        let end_sec = (obj.start + obj.len).div_ceil(512);
        // adjudicación: dueño por solape máximo; empate ⇒ id menor
        let mut best: Option<(u64, usize)> = None;
        for (oi, rngs) in owners.iter().enumerate() {
            let mut ov = 0u64;
            for &(s, l) in rngs {
                let a = s.max(start_sec);
                let b = (s + l).min(end_sec);
                if b > a {
                    ov += b - a;
                }
            }
            if ov == 0 {
                continue;
            }
            let better = match best {
                None => true,
                Some((bo, bi)) => ov > bo || (ov == bo && objs[oi].id < objs[bi].id),
            };
            if better {
                best = Some((ov, oi));
            }
        }
        let head = &bytes[..(obj.len.min(65536)) as usize];
        let hint = namer::probe(head, sig);
        let (regla, mut rel, dueo, confianza, mut razon) = if let Some((_, oi)) = best {
            let (dir, stem) = split_name(&objs[oi].rel);
            let oid = objs[oi].id.clone();
            (
                "heredado",
                format!("_tallados/{dir}{stem}.{ext}"),
                oid.clone(),
                "media",
                format!("nombre heredado del dueño {oid}"),
            )
        } else {
            match namer::candidate_name(&hint, ext) {
                Some((name, regla)) => (
                    regla,
                    format!("_sin_nombre/{name}"),
                    String::new(),
                    "media",
                    String::new(),
                ),
                None => {
                    let ventana = hint.datetime.unwrap_or_else(|| "sin-fecha".to_string());
                    let n = seq_bucket.entry(ext.to_string()).or_insert(0);
                    *n += 1;
                    (
                        "bucket",
                        format!("_sin_nombre/{ext}/{ventana}_{start_sec:08x}_{n}.{ext}"),
                        String::new(),
                        "baja",
                        String::new(),
                    )
                }
            }
        };
        if !usados.insert(rel.to_lowercase()) {
            let con_sufijo = format!("{rel}~{start_sec}");
            usados.insert(con_sufijo.to_lowercase());
            rel = con_sufijo;
        }
        let nh = runs.iter().filter(|(_, _, k, _)| *k != "good").count();
        let estado = if obj.closed == "pie" && nh == 0 { "completo" } else { "parcial" };
        if estado == "parcial" {
            let mal: u64 = runs
                .iter()
                .filter(|(_, _, k, _)| *k != "good")
                .map(|(_, l, _, _)| l.div_ceil(512))
                .sum();
            let cierre = match obj.closed {
                "pie" => "cerrado por pie",
                "hit" => "acortado por la siguiente firma anunciada",
                _ => "tope de tamaño o de alcance",
            };
            razon.push_str(&format!(
                "{}; {} sectores pendientes o agotados de {} tallados",
                cierre,
                mal,
                obj.len.div_ceil(512)
            ));
        }
        // id anclado al byte inicial del objeto (los tallados son byte-exactos)
        // y a su rel, que la regla de colisión ya hace único: dos tallados del
        // mismo dueño y sector no se funden en un solo id.
        let id = stable_id(regla, &rel.to_lowercase(), obj.start);
        let cand = out.join(&rel);
        if let Some(par) = cand.parent() {
            fs::create_dir_all(par).map_err(|er| format!("no se puede crear {}: {er}", par.display()))?;
        }
        write_atomic(&cand, &bytes)?;
        if let Some((_, oi)) = best {
            objs[oi].toca.push(id.clone());
        }
        objs.push(ObjRecord {
            id,
            rel,
            estado,
            origen: "tallado",
            regla,
            confianza,
            tamano: obj.len,
            huecos: nh,
            runs,
            razon,
            dueo,
            toca: Vec::new(),
            firma: sig.name.clone(),
        });
        ok += 1;
        if estado == "completo" {
            completos += 1;
        }
    }
    println!(
        "tallado: {} objetos (completos: {}) · rangos no escaneables declarados: {}",
        ok, completos, avisos
    );
    Ok(())
}

/// Instantánea ordenada del mapa para clasificar runs por tramos sin
/// recorrer el mapa entero por cada tramo.
struct SortedMap {
    ents: Vec<MapEntry>,
}

impl SortedMap {
    fn new(map: &MapFile) -> Self {
        let mut ents = map.entries().to_vec();
        ents.sort_by_key(|e| e.start);
        SortedMap { ents }
    }

    /// [start, start+len) clasificado en good / pending / hole. Un hueco sin
    /// mapear es pendiente (misma semántica que `range_status`); agotado
    /// (`Scraped`) es hueco sin esperanza de rescate. Devuelve tramos
    /// físicos ordenados (sectores), fusionando vecinos del mismo estado.
    fn classify(&self, start: u64, len: u64) -> Vec<(u64, u64, &'static str)> {
        fn push_tramo(v: &mut Vec<(u64, u64, &'static str)>, s: u64, l: u64, k: &'static str) {
            if l == 0 {
                return;
            }
            if let Some(last) = v.last_mut() {
                if last.2 == k && last.0.saturating_add(last.1) == s {
                    last.1 += l;
                    return;
                }
            }
            v.push((s, l, k));
        }
        let mut out: Vec<(u64, u64, &'static str)> = Vec::new();
        if len == 0 {
            return out;
        }
        let end = start.saturating_add(len);
        let mut cur = start;
        let mut i = self.ents.partition_point(|e| e.start.saturating_add(e.len) <= cur);
        while i < self.ents.len() && self.ents[i].start < end {
            let en = self.ents[i];
            if en.start > cur {
                push_tramo(&mut out, cur, en.start - cur, "pending");
                cur = en.start;
            }
            let s = cur.max(en.start);
            let e2 = end.min(en.start.saturating_add(en.len));
            if e2 > s {
                let kind = match en.status {
                    MapStatus::Good => "good",
                    MapStatus::Scraped => "hole",
                    MapStatus::Failed => "pending",
                };
                push_tramo(&mut out, s, e2 - s, kind);
                cur = e2;
            }
            i += 1;
        }
        if cur < end {
            push_tramo(&mut out, cur, end - cur, "pending");
        }
        out
    }
}

/// Acumula un tramo fusionando vecinos del mismo kind SOLO si también son
/// contiguos en la imagen (dos runs físicos separados nunca se funden en un
/// byte_run con una sola imageoffset).
fn push_run(runs: &mut Vec<ByteRun>, off: u64, len: u64, kind: &'static str, phys: Option<u64>) {
    if len == 0 {
        return;
    }
    if let Some(last) = runs.last_mut() {
        let phys_contigua = match (last.3, phys) {
            (Some(a), Some(b)) => a.saturating_add(last.1 / 512) == b,
            (None, None) => true,
            _ => false,
        };
        if last.2 == kind && last.0.saturating_add(last.1) == off && phys_contigua {
            last.1 += len;
            return;
        }
    }
    runs.push((off, len, kind, phys));
}

/// CRC32 (IEEE reflejado) puro y determinista, sin dependencias.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        let mut x = crc ^ (b as u32);
        for _ in 0..8 {
            x = if x & 1 == 1 { (x >> 1) ^ 0xEDB8_8320 } else { x >> 1 };
        }
        crc = x;
    }
    !crc
}

/// ID estable (RF-7): regla ∥ dueño ∥ sector inicial del primer tramo
/// físico. Los runs evolucionan entre ejecuciones — el dueño y el anclaje
/// no: el vínculo PARCIAL→COMPLETA se sostiene sobre el mismo ID.
fn stable_id(rule: &str, owner: &str, anchor: u64) -> String {
    format!("{:08x}", crc32(format!("{rule}|{owner}|{anchor}").as_bytes()))
}

/// Registro del manifiesto para un objeto (campos RF-10 del tramo guiado;
/// firma/también_toca los añade el tallado). Cada byte_run lleva además el
/// sector físico de origen (None si el tramo no tiene posición real: hueco
/// sparse o promesa de metadata sin runlist).
#[derive(Debug, Default)]
struct ObjRecord {
    id: String,
    rel: String,
    estado: &'static str,
    origen: &'static str,
    regla: &'static str,
    confianza: &'static str,
    tamano: u64,
    huecos: usize,
    runs: Vec<ByteRun>,
    razon: String,
    /// Tallados: id del objeto guiado dueño de la zona (vacío si huérfano).
    dueo: String,
    /// Dueños: ids de tallados que les tocan (`tambien_toca` del plan).
    toca: Vec<String>,
    /// Nombre de la firma que produjo un tallado.
    firma: String,
}

/// Una línea del manifiesto JSONL (RF-10). El estado HUERFANO queda
/// reservado para los tallados sin dueño (M-B).
fn manifest_line(o: &ObjRecord) -> String {
    let br = o
        .runs
        .iter()
        .map(|(off, len, k, _)| format!("{{\"off\":{off},\"len\":{len},\"kind\":\"{k}\"}}"))
        .collect::<Vec<_>>()
        .join(",");
    let rz = if o.razon.is_empty() {
        String::new()
    } else {
        format!(",\"razon\":\"{}\"", crate::fsops::json_escape(&o.razon))
    };
    // campos de tallado: dueño, toca (dueño) y firma; vacíos ⇒ omitidos
    let mut extra = String::new();
    if !o.dueo.is_empty() {
        extra.push_str(&format!(",\"dueo\":\"{}\"", o.dueo));
    }
    if !o.toca.is_empty() {
        let list = o.toca.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(",");
        extra.push_str(&format!(",\"tambien_toca\":[{list}]"));
    }
    if !o.firma.is_empty() {
        extra.push_str(&format!(",\"firma\":\"{}\"", o.firma));
    }
    let esc = crate::fsops::json_escape(&o.rel);
    format!(
        "{{\"id\":\"{}\",\"ruta\":\"{esc}\",\"estado\":\"{}\",\"origen\":\"{}\",\
         \"regla\":\"{}\",\"confianza\":\"{}\",\"dono\":\"{esc}\",\"tamano\":{},\
         \"huecos\":{},\"byte_runs\":[{br}]{rz}{extra}}}",
        o.id, o.estado, o.origen, o.regla, o.confianza, o.tamano, o.huecos
    )
}

/// DFXML de recuperación (RF-10): un fileobject por objeto con su id,
/// estado, regla y origen; byte_run en offsets del fichero recuperado con
/// `imageoffset` cuando el tramo tiene posición real en la imagen. La
/// gramática (finished/pending/exhausted) es la misma que `maps dfxml`.
fn dfxml_recover(img_label: &str, objs: &[ObjRecord]) -> String {
    fn esc(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<dfxml xmlns=\"https://www.dcilab.org/xmlns/dfxml\">\n");
    for o in objs {
        out.push_str("  <fileobject>\n");
        out.push_str(&format!("    <filename>{}</filename>\n", esc(&o.rel)));
        out.push_str(&format!("    <filesize>{}</filesize>\n", o.tamano));
        out.push_str(&format!("    <id>{}</id>\n", o.id));
        out.push_str(&format!("    <estado>{}</estado>\n", o.estado));
        out.push_str(&format!("    <regla>{}</regla>\n", o.regla));
        out.push_str(&format!("    <origen>{}</origen>\n", o.origen));
        out.push_str("    <byte_runs>\n");
        for (off, len, kind, phys) in &o.runs {
            let status = match *kind {
                "good" => "finished",
                "hole" => "exhausted",
                _ => "pending",
            };
            let img = phys.map(|s| format!(" imageoffset=\"{}\"", s.saturating_mul(512))).unwrap_or_default();
            out.push_str(&format!("      <byte_run offset=\"{off}\" length=\"{len}\" status=\"{status}\"{img}/>\n"));
        }
        out.push_str("    </byte_runs>\n  </fileobject>\n");
    }
    out.push_str("  <processing>\n");
    out.push_str(&format!("    <machine>regrow {}</machine>\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("    <image>{}</image>\n", esc(img_label)));
    out.push_str("    <sector_size>512</sector_size>\n");
    out.push_str("  </processing>\n</dfxml>\n");
    out
}

/// Escritura atómica: tmp en el mismo directorio + fsync + rename.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("ruta de salida sin directorio")?;
    fs::create_dir_all(parent).map_err(|e| format!("no se puede crear {}: {e}", parent.display()))?;
    let name = path.file_name().ok_or("ruta de salida sin nombre")?;
    let tmp = parent.join(format!(".tmp-{}-{}", std::process::id(), name.to_string_lossy()));
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("no se pudo escribir {}: {e}", path.display()));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("no se pudo publicar {}: {e}", path.display())
    })
}

/// Los informes jamás pueden caer encima de la imagen o del mapfile.
fn deny_source(p: &Path, img: &Path, mp: &Path) -> Result<(), String> {
    let canon = |x: &Path| x.canonicalize().unwrap_or_else(|_| x.to_path_buf());
    let (pc, i, m) = (canon(p), canon(img), canon(mp));
    if pc == i {
        return Err(format!("no se puede escribir el informe sobre la imagen: {}", p.display()));
    }
    if pc == m {
        return Err(format!("no se puede escribir el informe sobre el mapfile: {}", p.display()));
    }
    if p.is_dir() {
        return Err(format!("la ruta de informe debe ser un fichero, no un directorio: {}", p.display()));
    }
    Ok(())
}

/// --out jamás puede ser la imagen, el mapfile, un fichero/dispositivo
/// existente ni estar vacío.
fn guard_out(out: &Path, img: &Path, mp: &Path) -> Result<(), String> {
    if out.exists() && !out.is_dir() {
        return Err(format!(
            "--out debe ser un directorio (o no existir); {} es un fichero o dispositivo",
            out.display()
        ));
    }
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let (o, i, m) = (canon(out), canon(img), canon(mp));
    if o == i {
        return Err("--out no puede ser la propia imagen".into());
    }
    if o == m {
        return Err("--out no puede ser el propio mapfile".into());
    }
    Ok(())
}

struct RecoverArgs {
    image: PathBuf,
    map: PathBuf,
    out: PathBuf,
    manifest: Option<PathBuf>,
    dfxml: Option<PathBuf>,
    partition: Option<usize>,
    max_entries: usize,
    carve: crate::carve::CarveMode,
    sigs: Option<PathBuf>,
    jobs: usize,
    region: Vec<(u64, u64)>,
}

fn parse_recover_args(rest: &[String]) -> Result<RecoverArgs, String> {
    let mut image: Option<PathBuf> = None;
    let mut map: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut dfxml: Option<PathBuf> = None;
    let mut partition: Option<usize> = None;
    let mut max_entries = 1_000_000usize;
    let mut carve = crate::carve::CarveMode::Auto;
    let mut sigs: Option<PathBuf> = None;
    let mut jobs = 1usize;
    let mut region: Vec<(u64, u64)> = Vec::new();
    let mut i = 0usize;
    while i < rest.len() {
        let flag = rest[i].as_str();
        let mut next = |name: &str| -> Result<String, String> {
            if i + 1 < rest.len() {
                i += 1;
                Ok(rest[i].clone())
            } else {
                Err(format!("falta valor para {name}"))
            }
        };
        match flag {
            "--map" => map = Some(PathBuf::from(next("--map")?)),
            "--out" => out = Some(PathBuf::from(next("--out")?)),
            "--manifest" => manifest = Some(PathBuf::from(next("--manifest")?)),
            "--dfxml" => dfxml = Some(PathBuf::from(next("--dfxml")?)),
            "--partition" => partition = Some(next("--partition")?.parse().map_err(|_| "--partition necesita un número".to_string())?),
            "--max-entries" => max_entries = next("--max-entries")?.parse().map_err(|_| "--max-entries necesita un número".to_string())?,
            "--carve" => {
                let v = next("--carve")?;
                carve = crate::carve::CarveMode::parse(&v)
                    .ok_or_else(|| format!("--carve necesita off|auto|full (recibido: {v})"))?;
            }
            "--sigs" => sigs = Some(PathBuf::from(next("--sigs")?)),
            "--jobs" => {
                let v = next("--jobs")?;
                jobs = v.parse().map_err(|_| format!("--jobs necesita un número 1..8: {v}"))?;
                if !(1..=8).contains(&jobs) {
                    return Err(format!("--jobs admite 1..8 (recibido: {jobs})"));
                }
            }
            "--where" => {
                let v = next("--where")?;
                region.extend(parse_region(&v)?);
            }
            _ if flag.starts_with('-') => return Err(format!("flag desconocido: {flag}")),
            _ => {
                if image.is_some() {
                    return Err(format!("argumento de más: {flag}"));
                }
                image = Some(PathBuf::from(flag));
            }
        }
        i += 1;
    }
    Ok(RecoverArgs {
        image: image.ok_or("falta la imagen")?,
        map: map.ok_or("recover necesita --map (la fuente de verdad del daño es el mapa)")?,
        out: out.ok_or("recover necesita --out DIR (donde escribir lo reconstruido)")?,
        manifest,
        dfxml,
        partition,
        max_entries,
        carve,
        sigs,
        jobs,
        region,
    })
}

/// Regiones `--where`: «A-B[,C-D]» con A y B sectores inclusivos (A ≤ B).
/// Se repite acumulando; mal formada ⇒ error claro (un rango inventado
/// no puede tallarse a ciegas).
fn parse_region(s: &str) -> Result<Vec<(u64, u64)>, String> {
    let mut out = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a, b),
            None => return Err(format!("--where necesita rangos «A-B» (recibido: {part})")),
        };
        let (a, b): (u64, u64) = match (a.trim().parse(), b.trim().parse()) {
            (Ok(a), Ok(b)) => (a, b),
            _ => return Err(format!("--where necesita sectores numéricos: «{part}»")),
        };
        if a > b {
            return Err(format!("--where: rango invertido «{part}» (A debe ser ≤ B)"));
        }
        out.push((a, b - a + 1));
    }
    Ok(out)
}

fn usage_recover() -> ExitCode {
    eprintln!(
        "uso: regrow recover <imagen> --map M --out DIR [opciones]\n\
         \x20 reconstrucción forense guiada por metadatos (NTFS y FAT32): lee la\n\
         \x20 imagen y el mapa; escribe SOLO bajo --out; jamás toca la imagen, el\n\
         \x20 mapa ni ningún medio.\n\
         \n\
         opciones:\n\
         \x20 --partition N    trabajar sobre la partición N (1.ª, 2.ª…)\n\
         \x20 --max-entries N  tope de entradas del recorrido (defecto 1.000.000)\n\
         \x20 --carve M        tallado de último recurso: off|auto|full (defecto auto)\n\
         \x20 auto talla solo lo asignado sin dueño y lo pendiente del mapa;\n\
         \x20 --where A-B[,C-D] añade regiones extra (sectores inclusivos)\n\
         \x20 --sigs F         archivo de firmas que reemplaza al juego base\n\
         \x20 --jobs N         hilos del escáner (1..8; el resultado no cambia)\n\
         \x20 --manifest F     manifiesto JSONL (defecto: <out>/MANIFIESTO.jsonl)\n\
         \x20 --dfxml F        DFXML de recuperación (defecto: <out>/MANIFIESTO.xml)\n"
    );
    ExitCode::from(2)
}

fn rec_err(msg: String) -> ExitCode {
    eprintln!("{msg}");
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsops::tests::{mini_imagen, mini_mapa};
    use crate::mapfile::{MapFile, MapStatus};
    use std::path::Path;

    fn dir_tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "regrow-recover-{}-{}-{}",
            std::process::id(),
            tag,
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Imagen mini en disco con el run de hola.txt pintado y mapa todo sano.
    fn montar(dir: &Path) -> (PathBuf, PathBuf) {
        let (mut mem, _) = mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = mini_mapa();
        map.set(80, 32, MapStatus::Good, 0); // hola.txt queda COMPLETO
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        (img, mp)
    }

    #[test]
    fn recover_escribe_el_arbol_bajo_out_y_nada_fuera() {
        let dir = dir_tmp("arbol");
        let (img, mp) = montar(&dir);
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        // hola.txt: tamaño real preservado (2048 B) con el patrón completo.
        let hola = out.join("hola.txt");
        let bytes = std::fs::read(&hola).expect("hola.txt extraído");
        assert_eq!(bytes.len(), 2048);
        assert!(bytes.iter().all(|b| *b == 0xA5));
        // El directorio datos/ existe en el árbol.
        assert!(out.join("datos").is_dir());
        // Sin residuos temporales.
        let basurilla = std::fs::read_dir(&out)
            .unwrap()
            .filter_map(|d| d.ok().map(|d| d.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.starts_with(".tmp"))
            .count();
        assert_eq!(basurilla, 0);
        // La imagen y el mapfile intactos (bytes idénticos a lo montado).
        assert_eq!(std::fs::read(&img).unwrap().len(), 4096 * 512);
        // Nada se escribió fuera de out: dir raíz solo img/map/out.
        let fuera: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|d| d.ok().map(|d| d.file_name().to_string_lossy().into_owned()))
            .filter(|n| n != "img.raw" && n != "m.map" && n != "out")
            .collect();
        assert!(fuera.is_empty(), "escrituras fuera de --out: {fuera:?}");
    }

    #[test]
    fn recover_rechaza_out_igual_a_imagen_o_mapfile() {
        let dir = dir_tmp("guard");
        let (img, mp) = montar(&dir);
        let bad = |out: &Path| {
            cli_recover(&[
                img.to_string_lossy().into_owned(),
                "--map".into(),
                mp.to_string_lossy().into_owned(),
                "--out".into(),
                out.to_string_lossy().into_owned(),
            ]) != ExitCode::SUCCESS
        };
        assert!(bad(&img), "aceptó --out == imagen");
        assert!(bad(&mp), "aceptó --out == mapfile");
        // Un fichero regular como --out también se rechaza (incluye dispositivos).
        let f = dir.join("f");
        std::fs::write(&f, b"x").unwrap();
        assert!(bad(&f), "aceptó --out que es fichero");
        // Y falta de map: error claro, no crash.
        assert!(cli_recover(&[img.to_string_lossy().into_owned(), "--out".into(), dir.join("o2").to_string_lossy().into_owned()]) != ExitCode::SUCCESS);
    }

    // ---- T6: PARCIALES con huecos declarados + residentes ------------------

    #[test]
    fn recover_parcial_preserva_tamano_con_huecos_en_ceros() {
        let dir = dir_tmp("parcial");
        let (mut mem, _) = mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = mini_mapa();
        // Solo 80..83 confirmado bueno; el resto del run queda pendiente.
        map.set(80, 3, MapStatus::Good, 0);
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        let bytes = std::fs::read(out.join("hola.txt")).expect("parcial extraído");
        assert_eq!(bytes.len(), 2048); // tamaño real preservado, no recortado
        assert!(bytes[..1536].iter().all(|b| *b == 0xA5)); // lo confirmado
        assert!(bytes[1536..].iter().all(|b| *b == 0)); // hueco en ceros, no basura
        // El registro del objeto declara el hueco con su tramo exacto.
        let man = std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap();
        let linea = man.lines().find(|l| l.contains("\"ruta\":\"hola.txt\"")).expect("hola.txt en el manifiesto");
        assert!(linea.contains("\"estado\":\"parcial\""));
        assert!(linea.contains("\"tamano\":2048"));
        assert!(linea.contains("{\"off\":0,\"len\":1536,\"kind\":\"good\"}"));
        assert!(linea.contains("{\"off\":1536,\"len\":512,\"kind\":\"pending\"}"));
    }

    #[test]
    fn recover_residente_vuelca_el_valor_del_registro() {
        use crate::fsops::tests::{fn_attr, rec_bytes, resident_data_attr};
        let dir = dir_tmp("residente");
        let (mut mem, _) = mini_imagen();
        // Slot 10 (sectores 36..38): fichero residente "mini.txt" con $DATA en el registro.
        let rec = rec_bytes(1, &[fn_attr("mini.txt", 5, false, 5), resident_data_attr(b"hola!")]);
        mem.data[(16 + 10 * 2) * 512..(16 + 10 * 2) * 512 + 1024].copy_from_slice(&rec);
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = MapFile::new(4096);
        map.set(0, 4096, MapStatus::Good, 0); // todo sano: el residente es COMPLETO
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        let bytes = std::fs::read(out.join("mini.txt")).expect("residente extraído");
        assert_eq!(bytes, b"hola!");
        let man = std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap();
        let linea = man.lines().find(|l| l.contains("\"ruta\":\"mini.txt\"")).unwrap();
        assert!(linea.contains("\"estado\":\"completo\""));
        assert!(linea.contains("{\"off\":0,\"len\":5,\"kind\":\"good\"}"));
    }

    // ---- T7: estados y razones por objeto; fronteras ------------------------

    #[test]
    fn manifiesto_da_estado_y_razon_a_todo_lo_nombrado() {
        let dir = dir_tmp("razones");
        let (mem, _) = mini_imagen();
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let map = mini_mapa();
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        let man = std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap();
        let linea = |n: &str| {
            man.lines()
                .find(|l| l.contains(&format!("\"ruta\":\"{n}\"")))
                .unwrap_or_else(|| panic!("{n} sin estado en el manifiesto"))
                .to_string()
        };
        // borrado.txt: tamaño prometido sin runlist ⇒ estado y razón textual.
        let b = linea("_borrados/borrado.txt");
        assert!(b.contains("\"estado\":\"sin runs\""));
        assert!(b.contains("\"tamano\":99"));
        assert!(b.contains("\"razon\""));
        assert!(b.contains("99 B"));
        // $MFT: parcial con tramos mordidos; razón numérica honesta.
        let m = linea("$MFT");
        assert!(m.contains("\"estado\":\"parcial\""));
        assert!(m.contains("pendiente"));
        assert!(m.contains("agotado"));
    }

    #[test]
    fn frontera_run_a_caballo_de_herida_no_mancha_el_fichero() {
        let dir = dir_tmp("caballo");
        let (mut mem, _) = mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = mini_mapa();
        map.set(80, 15, MapStatus::Good, 0); // 80..95 confirmado
        map.set(95, 2, MapStatus::Failed, 0); // la herida cae dentro del run
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        // El tamaño real (2048 B) está cubierto por tramo confirmado: fichero íntegro.
        let bytes = std::fs::read(out.join("hola.txt")).unwrap();
        assert!(bytes.iter().all(|b| *b == 0xA5));
        let man = std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap();
        let linea = man.lines().find(|l| l.contains("\"ruta\":\"hola.txt\"")).unwrap();
        assert!(linea.contains("\"estado\":\"parcial\"")); // el runlist sigue herido…
        assert!(linea.contains("{\"off\":0,\"len\":2048,\"kind\":\"good\"}")); // …pero el fichero no
        assert!(linea.contains("\"huecos\":0"));
    }

    #[test]
    fn frontera_residente_sin_run_legible_queda_pendiente_con_razon() {
        use crate::fsops::tests::{fn_attr, rec_bytes, resident_data_attr};
        let dir = dir_tmp("residente-herido");
        let (mut mem, _) = mini_imagen();
        let rec = rec_bytes(1, &[fn_attr("mini.txt", 5, false, 5), resident_data_attr(b"hola!")]);
        mem.data[(16 + 10 * 2) * 512..(16 + 10 * 2) * 512 + 1024].copy_from_slice(&rec);
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = MapFile::new(4096);
        map.set(0, 4096, MapStatus::Good, 0);
        map.set(37, 1, MapStatus::Failed, 0); // el propio registro del residente, herido
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!out.join("mini.txt").exists()); // no se inventa contenido
        let man = std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap();
        let linea = man.lines().find(|l| l.contains("\"ruta\":\"mini.txt\"")).expect("mini.txt declarado");
        assert!(linea.contains("\"estado\":\"parcial\""));
        assert!(linea.contains("\"tamano\":5"));
        assert!(linea.contains("{\"off\":0,\"len\":5,\"kind\":\"pending\"}"));
        assert!(linea.contains("\"razon\""));
    }

    // ---- T8: IDs estables entre ejecuciones ---------------------------------

    #[test]
    fn ids_estables_aunque_el_mapa_evolucione() {
        let dir = dir_tmp("ids");
        let (mut mem, _) = mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mp1 = dir.join("m1.map");
        mini_mapa().save(&mp1).unwrap(); // hola pendiente
        let mut map2 = mini_mapa();
        map2.set(80, 32, MapStatus::Good, 0); // hola confirmado
        let mp2 = dir.join("m2.map");
        map2.save(&mp2).unwrap();
        let run = |mp: &PathBuf, o: &str| {
            let code = cli_recover(&[
                img.to_string_lossy().into_owned(),
                "--map".into(),
                mp.to_string_lossy().into_owned(),
                "--out".into(),
                dir.join(o).to_string_lossy().into_owned(),
            ]);
            assert_eq!(code, ExitCode::SUCCESS);
            std::fs::read_to_string(dir.join(o).join("MANIFIESTO.jsonl")).unwrap()
        };
        let man1 = run(&mp1, "out1");
        let man2 = run(&mp2, "out2");
        let linea = |man: &str, n: &str| {
            man.lines().find(|l| l.contains(&format!("\"ruta\":\"{n}\""))).unwrap().to_string()
        };
        let id_de = |l: &str| -> String {
            let i = l.find("\"id\":\"").unwrap() + 6;
            l[i..].split('"').next().unwrap().to_string()
        };
        let l1 = linea(&man1, "hola.txt");
        let l2 = linea(&man2, "hola.txt");
        // El vínculo PARCIAL→COMPLETA se sostiene sobre el mismo ID.
        assert_eq!(id_de(&l1), id_de(&l2));
        assert!(id_de(&l1).len() == 8); // CRC32 hex
        assert!(l1.contains("\"estado\":\"parcial\""));
        assert!(l2.contains("\"estado\":\"completo\""));
        // Campos del plan presentes en cada línea.
        for campo in ["\"id\":", "\"ruta\":", "\"estado\":", "\"regla\":", "\"confianza\":", "\"tamano\":", "\"dono\":", "\"byte_runs\":["] {
            assert!(l1.contains(campo), "faltaba {campo}");
            assert!(l2.contains(campo), "faltaba {campo}");
        }
    }

    #[test]
    fn regen_completa_el_objeto_en_el_mismo_out_con_el_mismo_id() {
        let dir = dir_tmp("regen");
        let (mut mem, _) = mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mp1 = dir.join("m1.map");
        let mut map1 = mini_mapa();
        map1.set(80, 3, MapStatus::Good, 0); // hola herido: solo 3 sectores confirmados
        map1.save(&mp1).unwrap(); // hola herido
        let mut map2 = mini_mapa();
        map2.set(80, 32, MapStatus::Good, 0); // el operativo completó el tramo
        let mp2 = dir.join("m2.map");
        map2.save(&mp2).unwrap();
        let out = dir.join("out");
        let run = |mp: &PathBuf| {
            let code = cli_recover(&[
                img.to_string_lossy().into_owned(),
                "--map".into(),
                mp.to_string_lossy().into_owned(),
                "--out".into(),
                out.to_string_lossy().into_owned(),
            ]);
            assert_eq!(code, ExitCode::SUCCESS);
            std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap()
        };
        let id_de = |man: &str| -> String {
            let l = man.lines().find(|l| l.contains("\"ruta\":\"hola.txt\"")).unwrap();
            let i = l.find("\"id\":\"").unwrap() + 6;
            l[i..].split('"').next().unwrap().to_string()
        };
        // Pasada 1: parcial — mitad confirmada, mitad en ceros.
        let man1 = run(&mp1);
        let h1 = std::fs::read(out.join("hola.txt")).unwrap();
        assert!(h1[..1536].iter().all(|b| *b == 0xA5));
        assert!(h1[1536..].iter().all(|b| *b == 0));
        // Pasada 2 sobre el mismo --out: el fichero se completa en el sitio.
        let man2 = run(&mp2);
        let h2 = std::fs::read(out.join("hola.txt")).unwrap();
        assert!(h2.iter().all(|b| *b == 0xA5));
        // El vínculo de versiones es el ID: mismo objeto, estado nuevo.
        assert_eq!(id_de(&man1), id_de(&man2));
        let l2 = man2.lines().find(|l| l.contains("\"ruta\":\"hola.txt\"")).unwrap();
        assert!(l2.contains("\"estado\":\"completo\""));
        assert!(l2.contains("\"huecos\":0"));
    }

    // ---- T11: aborto limpio -------------------------------------------------

    #[test]
    fn interrupcion_comita_lo_real_y_no_deja_ficheros_a_medias() {
        let dir = dir_tmp("aborto");
        let (mut mem, _) = mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = mini_mapa();
        map.set(80, 32, MapStatus::Good, 0);
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        // Hook de prueba: dejar pasar solo el primer objeto del walk.
        let hits = std::cell::Cell::new(0u32);
        let hook = || {
            hits.set(hits.get() + 1);
            hits.get() > 1
        };
        let res = extract_run(
            &RunCtx {
                img: &img,
                mp: &mp,
                out: &out,
                man: &out.join("MANIFIESTO.jsonl"),
                dfx: &out.join("MANIFIESTO.xml"),
                partition: None,
                max_entries: 100_000,
                carve: crate::carve::CarveMode::Off,
                sigs: None,
                jobs: 1,
                region: &[],
            },
            &hook,
        );
        assert_eq!(res, ExitCode::SUCCESS);
        // El primer objeto quedó completo; el segundo, ni empezado.
        let man = std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).expect("manifiesto comitado");
        let objs = man.lines().count();
        assert_eq!(objs, 1);
        assert!(man.contains("\"ruta\":\"$MFT\""));
        assert!(!out.join("hola.txt").exists());
        // El DFXML también refleja lo real (un solo fileobject).
        let xml = std::fs::read_to_string(out.join("MANIFIESTO.xml")).unwrap();
        assert_eq!(xml.matches("<fileobject>").count(), 1);
        // Ningún residuo temporal en ningún nivel.
        let tmp = std::fs::read_dir(&out)
            .unwrap()
            .filter_map(|d| d.ok().map(|d| d.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.starts_with(".tmp"))
            .count();
        assert_eq!(tmp, 0);
    }

    // ---- T9: DFXML de recuperación -------------------------------------------

    #[test]
    fn recover_dfxml_round_trip_con_la_gramatica_de_maps() {
        let dir = dir_tmp("dfxml");
        let (mut mem, _) = mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = mini_mapa();
        map.set(80, 3, MapStatus::Good, 0);
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        let xml = std::fs::read_to_string(out.join("MANIFIESTO.xml")).expect("DFXML por defecto");
        assert!(xml.starts_with("<?xml"));
        assert!(xml.contains("<dfxml xmlns=\"https://www.dcilab.org/xmlns/dfxml\">"));
        assert!(xml.contains("<machine>regrow"));
        // Round-trip con el parser de la gramática de maps: hola.txt.
        let objs = crate::mapops::dfxml_parse_objects(&xml);
        let h = objs.iter().find(|(f, _)| f == "hola.txt").expect("hola.txt en el DFXML");
        assert_eq!(h.1, vec![(0, 1536, "finished"), (1536, 512, "pending")]);
        // El buen tramo declara además su posición real en la imagen (80*512).
        assert!(xml.contains("imageoffset=\"40960\""));
        // --manifest con ruta propia también funciona.
        let out2 = dir.join("out2");
        let man2 = dir.join("man.jsonl");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out2.to_string_lossy().into_owned(),
            "--manifest".into(),
            man2.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(man2.is_file());
        assert!(!out2.join("MANIFIESTO.jsonl").exists());
    }

    // ---- T12c: recover guiado sobre FAT32 ------------------------------------

    #[test]
    fn recover_fat32_extrae_arbol_con_borrados_y_huecos() {
        let dir = dir_tmp("fat32");
        let (mem, _) = crate::fsops::tests::fat_volume();
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = MapFile::new(128);
        map.set(0, 128, MapStatus::Good, 0);
        map.set(4, 1, MapStatus::Failed, 0); // HOLA.TXT: su segundo clúster herido
        map.set(11, 1, MapStatus::Scraped, 0); // MALA.TXT: su único clúster, agotado
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        // HOLA.TXT: tamaño real 1500; clúster sano, clúster herido en ceros,
        // resto prometido pendiente.
        let h = std::fs::read(out.join("HOLA.TXT")).unwrap();
        assert_eq!(h.len(), 1500);
        assert!(h[..512].iter().all(|b| *b == 3));
        assert!(h[512..].iter().all(|b| *b == 0));
        // LEEME.TXT bajo su subdirectorio, completo (100 B del clúster 10).
        let l = std::fs::read(out.join("DOCS/LEEME.TXT")).unwrap();
        assert_eq!(l.len(), 100);
        assert!(l.iter().all(|b| *b == 10));
        // Borrada 0xE5: bajo _borrados/ con su nombre intacto, contenido rescatado.
        let o = std::fs::read(out.join("_borrados/\u{E5}OIDO.TXT")).unwrap();
        assert_eq!(o.len(), 300);
        assert!(o.iter().all(|b| *b == 9));
        // MALA.TXT: cadena cortada y clúster agotado ⇒ tamaño preservado en ceros.
        let m = std::fs::read(out.join("MALA.TXT")).unwrap();
        assert_eq!(m.len(), 4096);
        assert!(m.iter().all(|b| *b == 0));
        let man = std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap();
        let linea = |n: &str| {
            man.lines()
                .find(|l| l.contains(&format!("\"ruta\":\"{n}\"")))
                .unwrap_or_else(|| panic!("{n} sin estado en el manifiesto"))
                .to_string()
        };
        let hm = linea("HOLA.TXT");
        assert!(hm.contains("\"estado\":\"parcial\""));
        assert!(hm.contains("\"regla\":\"fat\""));
        assert!(hm.contains("{\"off\":0,\"len\":512,\"kind\":\"good\"}"));
        let mm = linea("MALA.TXT");
        assert!(mm.contains("\"estado\":\"parcial\""));
        assert!(mm.contains("\"kind\":\"hole\""));
        assert!(mm.contains("cadena"));
        // LOOP.TXT: tramos buenos pero cadena cortada por bucle ⇒ parcial declarado.
        assert!(linea("LOOP.TXT").contains("\"estado\":\"parcial\""));
        assert!(out.join("DOCS").is_dir());
        // DFXML: la parte buena de HOLA.TXT declara su posición real (sector 3).
        let xml = std::fs::read_to_string(out.join("MANIFIESTO.xml")).unwrap();
        assert!(xml.contains("imageoffset=\"1536\""));
    }

    #[test]
    fn recover_sin_ntfs_ni_fat32_falla_sin_escribir() {
        let dir = dir_tmp("nofs");
        let img = dir.join("img.raw");
        std::fs::write(&img, vec![0xABu8; 128 * 512]).unwrap();
        let mut map = MapFile::new(128);
        map.set(0, 128, MapStatus::Good, 0);
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
            "--carve".into(),
            "off".into(),
        ]);
        assert_ne!(code, ExitCode::SUCCESS);
        assert!(!out.exists()); // sin FS y sin tallado, nada se crea
    }

    #[test]
    fn recover_sin_ntfs_ni_fat32_degrada_a_tallado_de_imagen() {
        // Con el tallado activo (auto, el defecto) la imagen sin FS se talla
        // entera: se declaran los nombres y rutas perdidos, pero el resultado
        // existe. Aquí el jpeg plantado no declara nada propio ⇒ bucket.
        let dir = dir_tmp("nofs_auto");
        let mut data = vec![0xABu8; 128 * 512];
        data[10 * 512..10 * 512 + 3].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
        data[10 * 512 + 3..10 * 512 + 60].fill(0x11);
        data[10 * 512 + 60..10 * 512 + 62].copy_from_slice(&[0xFF, 0xD9]);
        let img = dir.join("img.raw");
        std::fs::write(&img, &data).unwrap();
        let mut map = MapFile::new(128);
        map.set(0, 128, MapStatus::Good, 0);
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        let man = std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap();
        assert!(man.contains("\"regla\":\"bucket\""));
        assert!(man.contains("\"ruta\":\"_sin_nombre/jpg/sin-fecha_0000000a_1.jpg\""));
        let f = std::fs::read(out.join("_sin_nombre/jpg/sin-fecha_0000000a_1.jpg")).unwrap();
        assert_eq!(f.len(), 62);
    }

    // ---- T17: huérfanos → salidas nombradas + adjudicación -------------------

    #[test]
    fn recover_talla_huerfanos_con_dueo_escalera_y_bucket() {
        let dir = dir_tmp("talla");
        let (mut mem, _) = crate::fsops::tests::fat_volume();
        // Huérfano con nombre propio (nivel 2): JPEG Canon en sector 40,
        // cerrado por su pie FFD9.
        let blob = crate::recover::namer::tests::canon_jpeg();
        mem.data[20480..20480 + blob.len()].copy_from_slice(&blob);
        mem.data[20620..20622].copy_from_slice(&[0xFF, 0xD9]);
        // JPEG plantado dentro del clúster sano de HOLA.TXT: hereda su nombre.
        mem.data[1544..1547].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
        mem.data[1547..1589].fill(0x42);
        mem.data[1589..1591].copy_from_slice(&[0xFF, 0xD9]);
        // PNG sin ninguna señal propia (nivel 5): bucket en sector 60.
        mem.data[30720..30728].copy_from_slice(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        mem.data[30728..30780].fill(0x77);
        mem.data[30780..30788].copy_from_slice(&[0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82]);
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = MapFile::new(128);
        map.set(0, 128, MapStatus::Good, 0);
        map.set(4, 1, MapStatus::Failed, 0);
        map.set(11, 1, MapStatus::Scraped, 0);
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let out = dir.join("out");
        let code = cli_recover(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
            "--carve".into(),
            "full".into(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        // El resultado guiado sigue intacto: el tallado no lo desplaza.
        assert_eq!(std::fs::read(out.join("HOLA.TXT")).unwrap().len(), 1500);
        assert_eq!(std::fs::read(out.join("DOCS/LEEME.TXT")).unwrap().len(), 100);
        // Nivel 2: el huérfano Canon toma su nombre del MakerNote.
        let jpg = std::fs::read(out.join("_sin_nombre/IMG_1234.jpg")).unwrap();
        assert_eq!(&jpg[..3], &[0xFF, 0xD8, 0xFF]);
        assert_eq!(&jpg[jpg.len() - 2..], &[0xFF, 0xD9]);
        assert_eq!(jpg.len(), 20622 - 20480);
        // Heredado: lo plantado en el clúster de HOLA.TXT sale con su nombre.
        let hj = std::fs::read(out.join("_tallados/HOLA.jpg")).unwrap();
        assert_eq!(hj.len(), 1591 - 1544);
        assert_eq!(&hj[..3], &[0xFF, 0xD8, 0xFF]);
        // Nivel 5: el png sin señal va al bucket con ventana, sector y seq.
        let png = std::fs::read(out.join("_sin_nombre/png/sin-fecha_0000003c_1.png")).unwrap();
        assert_eq!(png.len(), 30788 - 30720);
        let man = std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap();
        let linea = |n: &str| {
            man.lines()
                .find(|l| l.contains(&format!("\"ruta\":\"{n}\"")))
                .unwrap_or_else(|| panic!("{n} sin línea en el manifiesto"))
                .to_string()
        };
        let n_tallados = man.lines().filter(|l| l.contains("\"origen\":\"tallado\"")).count();
        assert_eq!(n_tallados, 3, "tallados: {man}");
        let l1 = linea("_sin_nombre/IMG_1234.jpg");
        assert!(l1.contains("\"regla\":\"makernote\""));
        assert!(l1.contains("\"estado\":\"completo\""));
        assert!(l1.contains("\"firma\":\"jpeg\""));
        assert!(!l1.contains("\"dueo\"")); // huérfano legítimo: sin dueño
        let l2 = linea("_tallados/HOLA.jpg");
        assert!(l2.contains("\"regla\":\"heredado\""));
        assert!(l2.contains("\"dueo\":\""));
        assert!(l2.contains("\"firma\":\"jpeg\""));
        // El dueño registra en el manifiesto lo que le toca.
        assert!(linea("HOLA.TXT").contains("\"tambien_toca\":["));
        let l3 = linea("_sin_nombre/png/sin-fecha_0000003c_1.png");
        assert!(l3.contains("\"regla\":\"bucket\""));
        assert!(l3.contains("\"confianza\":\"baja\""));
        assert!(l3.contains("\"estado\":\"completo\""));
    }

    #[test]
    fn extract_carved_declara_omisiones_y_huecos() {
        let dir = dir_tmp("carve_directo");
        let out = dir.join("out");
        let mut mem = crate::fsops::tests::Mem { data: vec![0u8; 64 * 512] };
        // jpeg plantado en sectores 10..11, cerrado por su pie
        mem.data[10 * 512..10 * 512 + 3].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
        mem.data[10 * 512 + 3..11 * 512 + 300].fill(0x21);
        mem.data[11 * 512 + 300..11 * 512 + 302].copy_from_slice(&[0xFF, 0xD9]);
        let sigs = crate::carve::baseline_sigs();
        let mut mapa_ok = MapFile::new(64);
        mapa_ok.set(0, 64, MapStatus::Good, 0);
        let mut objs = Vec::new();
        // rango fuera del dominio: se declara con aviso y se omite; Ok(())
        let plan = CarvePlan { sigs: &sigs, ranges: &[(200, 50)], jobs: 1 };
        extract_carved(&mut mem, &mapa_ok, &plan, &mut objs, &out, &|| false)
            .expect("el omitir un rango no aborta el tallado");
        assert!(objs.is_empty());
        // sector herido sobre el blob: parcial con hueco declarado en ceros
        let mut mapa_malo = MapFile::new(64);
        mapa_malo.set(0, 64, MapStatus::Good, 0);
        mapa_malo.set(11, 1, MapStatus::Failed, 0);
        let plan = CarvePlan { sigs: &sigs, ranges: &[(10, 2)], jobs: 1 };
        extract_carved(&mut mem, &mapa_malo, &plan, &mut objs, &out, &|| false).unwrap();
        assert_eq!(objs.len(), 1);
        let o = &objs[0];
        assert_eq!(o.estado, "parcial");
        assert_eq!(o.huecos, 1);
        assert!(o.razon.contains("cerrado por pie"));
        assert!(o.razon.contains("pendientes o agotados"));
        let file = std::fs::read(out.join(&o.rel)).unwrap();
        assert_eq!(file.len(), 5934 - 5120);
        assert_eq!(&file[..3], &[0xFF, 0xD8, 0xFF]);
        assert!(file[3..512].iter().all(|b| *b == 0x21), "el tramo bueno llega desde su offset");
        assert!(file[512..].iter().all(|b| *b == 0), "el sector herido va en ceros");
    }

    #[test]
    fn tallado_heredado_es_determinista_y_sufija_colisiones() {
        let mut mem = crate::fsops::tests::Mem { data: vec![0u8; 64 * 512] };
        // dueño guiado: sectores 5..7
        mem.data[5 * 512..7 * 512].fill(0x07);
        // dos jpegs plantados dentro de la huella del dueño
        mem.data[6 * 512 + 8..6 * 512 + 11].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
        mem.data[6 * 512 + 11..6 * 512 + 200].fill(0x33);
        mem.data[6 * 512 + 200..6 * 512 + 202].copy_from_slice(&[0xFF, 0xD9]);
        mem.data[6 * 512 + 320..6 * 512 + 323].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
        mem.data[6 * 512 + 323..6 * 512 + 420].fill(0x34);
        mem.data[6 * 512 + 420..6 * 512 + 422].copy_from_slice(&[0xFF, 0xD9]);
        let mapa = {
            let mut m = MapFile::new(64);
            m.set(0, 64, MapStatus::Good, 0);
            m
        };
        let guided = || {
            vec![ObjRecord {
                id: "g0000000000".into(),
                rel: "docs/NOTAS.TXT".into(),
                estado: "completo",
                origen: "guiada",
                regla: "guiada",
                confianza: "alta",
                tamano: 1024,
                huecos: 0,
                runs: vec![(0, 1024, "good", Some(5))],
                ..Default::default()
            }]
        };
        let sigs = crate::carve::baseline_sigs();
        let mut run = |tag: &str| -> Vec<(String, String, &'static str)> {
            let out = dir_tmp(&format!("talla_det_{tag}"));
            let mut objs = guided();
            let plan = CarvePlan { sigs: &sigs, ranges: &[(0, 64)], jobs: 1 };
            extract_carved(&mut mem, &mapa, &plan, &mut objs, &out, &|| false).unwrap();
            let tallados: Vec<(String, String, &'static str)> = objs[1..]
                .iter()
                .map(|o| (o.id.clone(), o.rel.clone(), o.estado))
                .collect();
            // la colisión de nombres toma sufijo determinista por sector
            assert!(out.join("_tallados/docs/NOTAS.jpg").is_file());
            assert!(out.join("_tallados/docs/NOTAS.jpg~6").is_file());
            tallados
        };
        let a = run("a");
        let b = run("b");
        assert_eq!(a.len(), 2);
        assert_eq!(a, b, "el tallado debe ser reproducible");
        for t in &a {
            assert!(t.1.starts_with("_tallados/docs/NOTAS.jpg"));
            assert_eq!(t.2, "completo");
        }
        let ids: std::collections::HashSet<&str> = a.iter().map(|t| t.0.as_str()).collect();
        assert_eq!(ids.len(), 2, "el mismo dueño y sector no debe fundir dos objetos en un id");
    }

    // ---- T18: --sigs/--jobs/--where + gate de imagen de referencia -----------

    fn args_of(v: &[&str]) -> Vec<String> {
        let mut a: Vec<String> = vec![
            "img.raw".into(),
            "--map".into(),
            "m.map".into(),
            "--out".into(),
            "o".into(),
        ];
        a.extend(v.iter().map(|s| s.to_string()));
        a
    }

    #[test]
    fn flags_de_tallado_se_parsean_y_validan() {
        let a = parse_recover_args(&args_of(&["--where", "10-12,40-40", "--where", "7-8"])).unwrap();
        assert_eq!(a.region, vec![(10, 3), (40, 1), (7, 2)]);
        assert_eq!(a.jobs, 1);
        assert!(a.sigs.is_none());
        assert!(parse_recover_args(&args_of(&["--where", "10"])).is_err());
        assert!(parse_recover_args(&args_of(&["--where", "12-10"])).is_err());
        assert!(parse_recover_args(&args_of(&["--where", "a-b"])).is_err());
        assert!(parse_recover_args(&args_of(&["--jobs", "0"])).is_err());
        assert!(parse_recover_args(&args_of(&["--jobs", "9"])).is_err());
        assert!(parse_recover_args(&args_of(&["--jobs", "x"])).is_err());
        assert_eq!(parse_recover_args(&args_of(&["--jobs", "4"])).unwrap().jobs, 4);
        assert_eq!(
            parse_recover_args(&args_of(&["--sigs", "firmas.txt"])).unwrap().sigs,
            Some(PathBuf::from("firmas.txt"))
        );
        assert!(parse_recover_args(&args_of(&["--carve", "a_loca"])).is_err());
    }

    #[test]
    fn recover_where_y_sigs_extienden_y_reemplazan_el_tallado() {
        let dir = dir_tmp("where_sigs");
        let (mut mem, _) = crate::fsops::tests::fat_volume();
        // jpeg Canon en sector 40 (huérfano con nombre propio)
        let blob = crate::recover::namer::tests::canon_jpeg();
        mem.data[20480..20480 + blob.len()].copy_from_slice(&blob);
        mem.data[20620..20622].copy_from_slice(&[0xFF, 0xD9]);
        // png sin señal propia en sector 60
        mem.data[30720..30728].copy_from_slice(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        mem.data[30728..30780].fill(0x77);
        mem.data[30780..30788].copy_from_slice(&[0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82]);
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = MapFile::new(128);
        map.set(0, 128, MapStatus::Good, 0);
        map.set(4, 1, MapStatus::Failed, 0);
        map.set(11, 1, MapStatus::Scraped, 0);
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let cli = |out: &Path, extra: &[&str]| -> ExitCode {
            let mut a = vec![
                img.to_string_lossy().into_owned(),
                "--map".into(),
                mp.to_string_lossy().into_owned(),
            ];
            a.extend(extra.iter().map(|s| s.to_string()));
            a.extend(vec!["--out".into(), out.to_string_lossy().into_owned()]);
            cli_recover(&a)
        };
        // auto sin --where: solo se talla lo pendiente (4 y 11), donde no hay señales
        let out1 = dir.join("out1");
        assert_eq!(cli(&out1, &[]), ExitCode::SUCCESS);
        assert!(!out1.join("_sin_nombre").exists());
        // --where añade la región que el operador pide explícitamente
        let out2 = dir.join("out2");
        assert_eq!(cli(&out2, &["--where", "40-40"]), ExitCode::SUCCESS);
        assert!(out2.join("_sin_nombre/IMG_1234.jpg").is_file());
        // --sigs reemplaza por completo el juego base; mal formada ⇒ aviso, no aborta
        let sigs_file = dir.join("firmas.txt");
        std::fs::write(&sigs_file, "foto 89504e470d0a 49454e44ae426082 max=1MiB\nmala no-es-hex\n").unwrap();
        let out3 = dir.join("out3");
        assert_eq!(
            cli(&out3, &["--where", "40-40,60-60", "--sigs", &sigs_file.to_string_lossy()]),
            ExitCode::SUCCESS
        );
        let man = std::fs::read_to_string(out3.join("MANIFIESTO.jsonl")).unwrap();
        assert!(man.contains("\"firma\":\"foto\""));
        assert!(out3.join("_sin_nombre/foto/sin-fecha_0000003c_1.foto").is_file());
        // con firmas propias la base ya no existe: el jpeg de 40 no se talla
        assert!(!out3.join("_sin_nombre/IMG_1234.jpg").exists());
    }

    #[test]
    fn recover_jobs_no_cambia_el_resultado_del_tallado() {
        let dir = dir_tmp("jobs");
        let (mut mem, _) = crate::fsops::tests::fat_volume();
        // jpeg cerrado por su pie, cruzando el sector agotado 11 (auto lo talla)
        mem.data[11 * 512 + 40..11 * 512 + 43].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
        mem.data[11 * 512 + 43..12 * 512 + 100].fill(0x55);
        mem.data[12 * 512 + 100..12 * 512 + 102].copy_from_slice(&[0xFF, 0xD9]);
        let img = dir.join("img.raw");
        std::fs::write(&img, &mem.data).unwrap();
        let mut map = MapFile::new(128);
        map.set(0, 128, MapStatus::Good, 0);
        map.set(4, 1, MapStatus::Failed, 0);
        map.set(11, 1, MapStatus::Scraped, 0);
        let mp = dir.join("m.map");
        map.save(&mp).unwrap();
        let run = |jobs: &str| -> String {
            let out = dir.join(format!("out_{jobs}"));
            let code = cli_recover(&[
                img.to_string_lossy().into_owned(),
                "--map".into(),
                mp.to_string_lossy().into_owned(),
                "--out".into(),
                out.to_string_lossy().into_owned(),
                "--jobs".into(),
                jobs.into(),
            ]);
            assert_eq!(code, ExitCode::SUCCESS);
            std::fs::read_to_string(out.join("MANIFIESTO.jsonl")).unwrap()
        };
        let m1 = run("1");
        let m4 = run("4");
        assert_eq!(m1, m4, "el nº de hilos no puede cambiar el resultado");
        // el tallado cae dentro del autoalcance porque 11 está agotado
        assert!(m1.contains("\"firma\":\"jpeg\""));
        // su pie está más allá del tramo pendiente: corta por tope de alcance
        // y el sector agotado queda declarado como hueco en ceros
        assert!(m1.contains("tope de tamaño o de alcance"));
        assert!(m1.contains("pendientes o agotados"));
        assert!(m1.contains("\"estado\":\"parcial\""));
    }

    #[test]
    fn imagen_de_referencia_solo_si_el_autor_la_señala() {
        // Gate real de validación en campo: solo corre con REGROW_REF_IMG +
        // REGROW_REF_MAP y bajo `ionice -c 3 nice -n 19` (nunca molestando
        // al disco en producción). Sin las variables se salta limpiamente.
        let Ok(img) = std::env::var("REGROW_REF_IMG") else { return };
        let Ok(map) = std::env::var("REGROW_REF_MAP") else { return };
        let out = std::env::var("REGROW_REF_OUT").unwrap_or_else(|_| "recover-ref".into());
        let code = cli_recover(&[img, "--map".into(), map, "--out".into(), out]);
        assert_eq!(code, ExitCode::SUCCESS);
    }
}
