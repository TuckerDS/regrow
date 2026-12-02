//! Objetivos y fichas de medio para el selector (spec 006, RF-1).
//! Std puro y sin feature: la misma ficha sirve al renderer vivo y al
//! degradado. La gramática máquina (log/mapfile/state/tokens) jamás pasa
//! por aquí.

// La máquina de estados y los renderers (bloques B/C) consumen estas fichas
// en el binario; hasta entonces solo las usan los tests.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use crate::source::{FileImage, MediaKind, NativeDisk, RawDisk, SectorSource};
use crate::state::{load_pending, resume_plan};

/// Destino de sectores crudos: unidad nativa o imagen de archivo
/// (el mismo alfabeto que el selector del menú 0.7.0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Objective {
    Raw(PathBuf),
    Image(PathBuf),
}

impl Objective {
    /// Abre el objetivo: (etiqueta visible, fuente). `write` solo para
    /// operaciones destructivas ya autorizadas.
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

    /// Ruta de dispositivo si el objetivo es crudo (para smartctl).
    pub fn raw_path(&self) -> Option<PathBuf> {
        match self {
            Objective::Raw(p) => Some(p.clone()),
            Objective::Image(_) => None,
        }
    }

    /// Ruta del objetivo (cruda o de imagen).
    pub fn path(&self) -> &PathBuf {
        match self {
            Objective::Raw(p) | Objective::Image(p) => p,
        }
    }
}

/// Número de unidad crudo a partir del nombre del nodo :
/// `rdiskN` y `PhysicalDriveN` usan el número directamente; `/dev/sdX`
/// (Linux, letra = índice como genera `native_name`) por la letra. None si
/// no se reconoce (el menú deja el id por defecto; `--id` lo fija).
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

/// Resuelve la entrada del selector: número solo → disco crudo nativo;
/// /dev/… o \\.\… → crudo explícito; cualquier otra cosa → imagen.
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

/// Resuelve la entrada del selector: índice de la lista mostrada (1..len)
/// sobre las nativas detectadas; si no, `parse_objective`.
pub fn resolve_objective(line: &str, natives: &[NativeDisk]) -> Option<Objective> {
    let s = line.trim();
    if let Ok(k) = s.parse::<usize>() {
        if k >= 1 && k <= natives.len() {
            return Some(Objective::Raw(natives[k - 1].path.clone()));
        }
    }
    parse_objective(s)
}

/// Objetivo fijado por argumentos (igual que el `target_from_opts` 0.7.0).
pub fn from_opts(o: &crate::CommonOpts) -> Option<Objective> {
    if let Some(n) = o.raw {
        Some(Objective::Raw(PathBuf::from(crate::source::RawDisk::native_name(n))))
    } else if let Some(p) = &o.dev {
        Some(Objective::Raw(p.clone()))
    } else {
        o.image.as_ref().map(|p| Objective::Image(p.clone()))
    }
}

/// Todo lo que la interfaz debe saber de un objetivo ANTES de preguntar:
/// tipo detectado, gate G (imagen ⇒ aviso, no bloqueo) y reanudabilidad.
#[derive(Clone, Debug)]
pub struct MediaInfo {
    pub objective: Objective,
    pub path: PathBuf,
    /// Etiqueta corta para la lista (p. ej. "rdisk1", "sda", "fase3.img").
    pub label: String,
    /// Sectores lógicos; None si el objetivo no se pudo abrir.
    pub sectors: Option<u64>,
    /// Tipo de medio; imagen de archivo ⇒ Unknown (igual que hoy).
    pub media: MediaKind,
    /// checkpoint `DISKn.state` que DEJA sectores pendientes (D12).
    pub resumable: bool,
}

impl MediaInfo {
    /// Gate G: imagen de archivo (no medio físico) ⇒ aviso, nunca bloqueo
    /// (semántica actual de spec 003).
    pub fn gate_image(&self) -> bool {
        matches!(self.objective, Objective::Image(_))
    }
}

/// ¿Hay checkpoint reanudable para esta unidad? Sin unidad conocida no hay
/// forma de buscarlo. `total` `u64::MAX` ⇒ se valida solo el rango del
/// checkpoint (objetivo aún no abierto o no abrible).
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

/// Ficha de una unidad nativa ya enumerada (no se reabre:
/// `list_native_disks` ya la abrió en solo lectura).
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

/// Ficha completa de un objetivo explicito (ruta `r` del selector).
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

/// Lista detectada del selector: unidades nativas accesibles + la imagen
/// de la invocación (si `--dev`/`--raw` fijan crudo, la ficha cruda ya está
/// en los nativos o en su `describe` aparte).
pub fn detect_list(natives: &[NativeDisk], o: &crate::CommonOpts) -> Vec<MediaInfo> {
    let mut out: Vec<MediaInfo> = natives.iter().map(|d| native_entry(d, &o.log_dir)).collect();
    if let Some(p) = &o.image {
        out.push(describe(&Objective::Image(p.clone()), Some(o.id), &o.log_dir));
    }
    out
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
}
