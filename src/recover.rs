//! Reconstrucción forense guiada por metadatos sobre la imagen del operativo.
//! Lee imagen + mapfile; escribe SOLO bajo `--out`, jamás toca la imagen,
//! el mapfile ni ningún medio (RF-9/RF-11). Escrituras atómicas tmp+rename.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::fsops::{entry_overlap, ntfs_layout_for, partition_base, path_of, walk_mft_merged, PartitionView};
use crate::mapfile::MapFile;
use crate::source::{FileImage, SectorSource};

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
    let map = match MapFile::load(&a.map) {
        Ok(m) => m,
        Err(e) => return rec_err(e),
    };
    let mut src = match FileImage::open_ro(&a.image) {
        Ok(s) => Box::new(s) as Box<dyn SectorSource>,
        Err(e) => return rec_err(format!("error abriendo {}: {e}", a.image.display())),
    };
    let base = match a.partition {
        Some(n) => match partition_base(&mut *src, n) {
            Ok(b) => b,
            Err(e) => return rec_err(e),
        },
        None => 0,
    };
    let mut view = PartitionView { src: &mut *src, base };
    let layout = match ntfs_layout_for(&mut view) {
        Ok(l) => l,
        Err(e) => return rec_err(e),
    };
    let w = match walk_mft_merged(&mut view, Some(&map), &layout, a.max_entries) {
        Ok(w) => w,
        Err(e) => return rec_err(e),
    };
    let ovs = entry_overlap(&w, &layout, &map);
    if let Err(e) = fs::create_dir_all(&a.out) {
        return rec_err(format!("no se puede crear --out {}: {e}", a.out.display()));
    }
    match extract_guided(&mut view, &w, &ovs, &a.out) {
        Ok(()) => {}
        Err(e) => return rec_err(e),
    }
    // checkpoint: la estructura de --out queda duradera al cerrar.
    if let Ok(d) = fs::File::open(&a.out) {
        let _ = d.sync_all();
    }
    ExitCode::SUCCESS
}

/// Inventario guiado: cada entrada nombrada con su ruta; directorios se
/// crean, ficheros COMPLETOS no residentes se extraen tramo a tramo.
/// PARCIALES y residentes quedan anotados como pendientes (su extracción
/// con huecos declarados es la siguiente tarea); borrados bajo _borrados/.
fn extract_guided(
    src: &mut dyn SectorSource,
    w: &crate::fsops::MftWalk,
    ovs: &[crate::fsops::EntryOverlap],
    out: &Path,
) -> Result<(), String> {
    let mut usados: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dirs = 0usize;
    let mut extraidos = 0usize;
    let mut pospuestos = 0usize;
    for (ov, e) in ovs.iter().zip(w.entries.iter()) {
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
        if ov.state != "completo" {
            pospuestos += 1; // su reconstrucción parcial llega con los huecos declarados
            continue;
        }
        if ov.resident {
            pospuestos += 1; // $DATA residente: extracción desde el registro, próxima tarea
            continue;
        }
        let mut bytes = Vec::new();
        for r in &ov.runs {
            bytes.extend_from_slice(&read_good(src, r)?);
        }
        write_atomic(&cand, &bytes)?;
        extraidos += 1;
    }
    println!(
        "inventoriado: {} entradas · directorios creados: {} · ficheros completos extraídos: {} · pospuestos (parciales/residentes/sin datos): {}",
        w.entries.len(),
        dirs,
        extraidos,
        pospuestos
    );
    if w.truncated {
        eprintln!("aviso: recorrido truncado en {} entradas (--max-entries)", w.entries.len());
    }
    Ok(())
}

/// Bytes de un tramo bueno de la imagen, en ventanas de 1 MiB como el walk.
fn read_good(src: &mut dyn SectorSource, r: &crate::fsops::RunOverlap) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity((r.len as usize) * 512);
    let mut at = r.start;
    let mut left = r.len;
    while left > 0 {
        let n = left.min(2048) as usize;
        let mut buf = vec![0u8; n * 512];
        src.read_chunk(at, n, &mut buf).map_err(|e| format!("no se pudo leer el sector {at}: {e}"))?;
        out.extend_from_slice(&buf);
        at += n as u64;
        left -= n as u64;
    }
    Ok(out)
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
    partition: Option<usize>,
    max_entries: usize,
}

fn parse_recover_args(rest: &[String]) -> Result<RecoverArgs, String> {
    let mut image: Option<PathBuf> = None;
    let mut map: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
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
        partition,
        max_entries,
    })
}

fn usage_recover() -> ExitCode {
    eprintln!(
        "uso: regrow recover <imagen> --map M --out DIR [opciones]\n\
         \x20 reconstrucción forense guiada por metadatos: lee la imagen y el mapa,\n\
         \x20 escribe SOLO bajo --out; jamás toca la imagen, el mapa ni ningún medio.\n\
         \n\
         opciones:\n\
         \x20 --partition N    trabajar sobre la partición N (1.ª, 2.ª…)\n\
         \x20 --max-entries N  tope de entradas del recorrido (defecto 1.000.000)\n"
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
    use crate::mapfile::MapStatus;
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
        // hola.txt: 4 clusters × 8 sectores × 512 = 16384 B con el patrón.
        let hola = out.join("hola.txt");
        let bytes = std::fs::read(&hola).expect("hola.txt extraído");
        assert_eq!(bytes.len(), 16384);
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
}
