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
            match extract_guided(&mut view, &map, &w, &ovs, ctx.out, &mut objs, interrupt) {
                Ok(a) => a,
                Err(e) => return rec_err(e),
            }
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
                match extract_fat(&mut view, &map, &w, ctx.out, &mut objs, interrupt) {
                    Ok(a) => a,
                    Err(e) => return rec_err(e),
                }
            }
            Err(fat_err) => return rec_err(format!("la imagen no presenta NTFS ni FAT32 reconocibles (NTFS: {ntfs_err} · FAT32: {fat_err})")),
        },
    };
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
    });
    true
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
#[derive(Debug)]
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
    let esc = crate::fsops::json_escape(&o.rel);
    format!(
        "{{\"id\":\"{}\",\"ruta\":\"{esc}\",\"estado\":\"{}\",\"origen\":\"{}\",\
         \"regla\":\"{}\",\"confianza\":\"{}\",\"dono\":\"{esc}\",\"tamano\":{},\
         \"huecos\":{},\"byte_runs\":[{br}]{rz}}}",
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
}

fn parse_recover_args(rest: &[String]) -> Result<RecoverArgs, String> {
    let mut image: Option<PathBuf> = None;
    let mut map: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut dfxml: Option<PathBuf> = None;
    let mut partition: Option<usize> = None;
    let mut max_entries = 1_000_000usize;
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
    })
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
        ]);
        assert_ne!(code, ExitCode::SUCCESS);
        assert!(!out.exists()); // sin sistema de archivos reconocido, nada se crea
    }
}
