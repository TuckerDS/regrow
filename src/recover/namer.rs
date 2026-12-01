//! Escalera de nombrado para objetos tallados, niveles 2–4 (nivel 1 es la
//! metadata del FS; nivel 5, el bucket `_sin_nombre`, corresponde al cableo):
//!   2. MakerNotes: tabla {fabricante → tag del número de fichero}, nombre
//!      = patrón del fabricante + número.
//!   3. DateTimeOriginal (+SubSec) o mvhd.creation_time (MP4, época 1904)
//!      con el patrón del Make/brand; desconocido → AAAAMMDD_HHMMSS.ext.
//!   4. Título declarado dentro del propio objeto: docProps/core.xml
//!      dc:title (ZIP/OOXML), Info /Title o XMP dc:title (PDF) → slug.
//! Nada aquí adivina: si la señal no está en los bytes, no hay nombre.

// El bucket y la adjudicación de nombres se cablean en la siguiente tarea;
// mientras, el módulo está completo pero sin uso en el build normal.
#![allow(dead_code)]

use crate::carve::Signature;

#[derive(Debug)]
pub struct MakerRule {
    /// Prefijos de Make que activan la regla (comparados en mayúsculas).
    pub names: &'static [&'static str],
    /// Tag TIFF dentro del MakerNote que guarda el número de fichero.
    pub file_tag: u16,
    /// Patrón de nombre del fabricante (p. ej. Canon «IMG_»).
    pub pattern: &'static str,
}

/// Tabla de fabricantes conocida. Solo Canon está jurada tag a tag; los
/// demás fabricantes caen al nivel 3 (fecha) hasta que la tabla se amplíe
/// con señales verificadas. Extensible sin tocar el algoritmo.
pub const MAKERS: [MakerRule; 1] = [MakerRule {
    names: &["CANON"],
    file_tag: 0x0927, // Canon MakerNote: FileNumber («IMG_1234.JPG»)
    pattern: "IMG_",
}];

/// Señales de nombre encontradas en los bytes del objeto.
#[derive(Debug, Default)]
pub struct Hint {
    maker: Option<&'static MakerRule>,
    make: Option<String>,
    model: Option<String>,
    number: Option<u64>,
    /// Fecha ya en forma AAAAMMDD_HHMMSS.
    datetime: Option<String>,
    subsec: Option<String>,
    /// Extensión sugerida por el brand ftyp (qt → mov).
    brand_ext: Option<&'static str>,
    title: Option<String>,
}

/// Busca señales según la firma del objeto. `data` comienza en el inicio del
/// objeto (head_offset ya aplicado).
pub fn probe(data: &[u8], sig: &Signature) -> Hint {
    let mut h = Hint::default();
    match sig.name.as_str() {
        "jpeg" | "jpg" => {
            parse_exif(data, &mut h);
            if h.datetime.is_none() {
                h.title = xml_title(data); // XMP dentro del JPEG
            }
        }
        "mp4" | "mov" | "m4v" | "m4a" => {
            h.brand_ext = brand_ext(data);
            h.datetime = mvhd_datetime(data);
        }
        "zip" => h.title = xml_title(data),
        "pdf" => h.title = pdf_title(data).or_else(|| xml_title(data)),
        _ => {}
    }
    h
}

/// Nombre candidato con su regla de la escalera. `None` = nivel 5 (bucket).
pub fn candidate_name(h: &Hint, ext: &str) -> Option<(String, &'static str)> {
    let ext = h.brand_ext.unwrap_or(ext);
    if let (Some(rule), Some(n)) = (h.maker, h.number) {
        return Some((format!("{}{:04}.{ext}", rule.pattern, n), "makernote"));
    }
    if let Some(dt) = &h.datetime {
        let mut stem = String::new();
        if let Some(rule) = h.maker {
            stem.push_str(rule.pattern);
        }
        stem.push_str(dt);
        if let Some(ss) = &h.subsec {
            if !ss.is_empty() {
                stem.push('_');
                stem.push_str(ss);
            }
        }
        return Some((format!("{stem}.{ext}"), "fecha"));
    }
    if let Some(t) = &h.title {
        let s = slug(t);
        if !s.is_empty() {
            return Some((format!("{s}.{ext}"), "titulo"));
        }
    }
    None
}

// ---------------------------------------------------------------- slug ----

/// Título → slug determinista: minúsculas, acentos habituales descompuestos,
/// todo lo demás es guion; máximo 64 caracteres.
pub fn slug(t: &str) -> String {
    const ACCENTS: &[(char, char)] = &[
        ('á', 'a'), ('à', 'a'), ('â', 'a'), ('ä', 'a'), ('ã', 'a'),
        ('é', 'e'), ('è', 'e'), ('ê', 'e'), ('ë', 'e'),
        ('í', 'i'), ('ì', 'i'), ('î', 'i'), ('ï', 'i'),
        ('ó', 'o'), ('ò', 'o'), ('ô', 'o'), ('ö', 'o'), ('õ', 'o'),
        ('ú', 'u'), ('ù', 'u'), ('û', 'u'), ('ü', 'u'),
        ('ñ', 'n'), ('ç', 'c'),
    ];
    let mut out = String::new();
    let mut pending_dash = false;
    for c in t.chars() {
        let low = c.to_lowercase().next().unwrap_or(c);
        let c = ACCENTS
            .iter()
            .find(|(f, _)| *f == low)
            .map(|(_, t)| *t)
            .unwrap_or(low);
        if c.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(c.to_ascii_lowercase());
            if out.len() >= 64 {
                break;
            }
        } else {
            pending_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------- EXIF ----

fn le16(t: &[u8], at: usize, le: bool) -> Option<u16> {
    let b: &[u8] = t.get(at..at + 2)?;
    let a: [u8; 2] = b.try_into().ok()?;
    Some(if le {
        u16::from_le_bytes(a)
    } else {
        u16::from_be_bytes(a)
    })
}

fn le32(t: &[u8], at: usize, le: bool) -> Option<u32> {
    let b: &[u8] = t.get(at..at + 4)?;
    let a: [u8; 4] = b.try_into().ok()?;
    Some(if le {
        u32::from_le_bytes(a)
    } else {
        u32::from_be_bytes(a)
    })
}

fn type_size(typ: u16) -> usize {
    match typ {
        1 | 2 | 6 | 7 => 1,
        3 | 9 => 2,
        4 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => 1,
    }
}

struct Tiff<'a> {
    t: &'a [u8],
    le: bool,
}

impl<'a> Tiff<'a> {
    /// Una entrada ⇒ (tipo, count, valor). Valores fuera de rango se ignoran.
    fn entries(&self, at: usize, depth: u8) -> Vec<(u16, u16, Vec<u8>)> {
        let mut out: Vec<(u16, u16, Vec<u8>)> = Vec::new();
        if depth > 3 {
            return out;
        }
        let n = match le16(self.t, at, self.le) {
            Some(n) => n as usize,
            None => return out,
        };
        let base = at + 2;
        if base.saturating_add(n * 12) > self.t.len() {
            return out;
        }
        for k in 0..n {
            let e = base + k * 12;
            let (tag, typ) = match (le16(self.t, e, self.le), le16(self.t, e + 2, self.le)) {
                (Some(a), Some(b)) => (a, b),
                _ => continue,
            };
            let count = le32(self.t, e + 4, self.le).unwrap_or(0) as usize;
            let size = type_size(typ).saturating_mul(count);
            let val4 = &self.t[e + 8..e + 12];
            let val: Vec<u8> = if size <= 4 {
                val4[..size.min(4)].to_vec()
            } else {
                match le32(self.t, e + 8, self.le) {
                    Some(off) => {
                        let off = off as usize;
                        if off.saturating_add(size) <= self.t.len() {
                            self.t[off..off + size].to_vec()
                        } else {
                            Vec::new() // fuera de rango: se ignora, no se inventa
                        }
                    }
                    None => Vec::new(),
                }
            };
            out.push((tag, typ, val));
            if tag == 0x8769 && size == 4 {
                // Exif SubIFD: allí viven DateTimeOriginal y SubSecTimeOriginal
                let off = le32(self.t, e + 8, self.le).unwrap_or(0) as usize;
                out.extend(self.entries(off, depth + 1));
            }
        }
        out
    }
}

fn digits_first(s: &str) -> Option<u64> {
    let run: String = s
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if run.is_empty() {
        return None;
    }
    run.parse().ok()
}

fn fmt_dt(s: &str, subsec: Option<&str>) -> Option<String> {
    // «2026:12:01 14:30:05» → «20261201_143005»
    let parts: Vec<&str> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 6 {
        return None;
    }
    let (y, mo, d, hh, mm, ss) = (parts[0], parts[1], parts[2], parts[3], parts[4], parts[5]);
    let out = format!(
        "{:0>4}{:0>2}{:0>2}_{:0>2}{:0>2}{:0>2}",
        y, mo, d, hh, mm, ss
    );
    let _ = subsec; // SubSec se aplica en candidate_name, no en la fecha base
    if out.len() == 15 {
        Some(out)
    } else {
        None
    }
}

pub fn parse_exif(data: &[u8], h: &mut Hint) {
    // Busca el marcador APP1 «Exif\0\0» en los primeros 64 KiB del objeto.
    let win = &data[..data.len().min(65536)];
    let pos = match win.windows(6).position(|w| w == b"Exif\0\0") {
        Some(p) => p + 6,
        None => return,
    };
    let t = &data[pos..];
    if t.len() < 8 {
        return;
    }
    let le = match &t[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return,
    };
    let magic = if le { [0x2A, 0x00] } else { [0x00, 0x2A] };
    if t[2..4] != magic {
        return;
    }
    let ifd0 = le32(t, 4, le).unwrap_or(0) as usize;
    let tf = Tiff { t, le };
    for (tag, _typ, val) in tf.entries(ifd0, 0) {
        let s = |v: &Vec<u8>| {
            String::from_utf8_lossy(v)
                .trim_end_matches('\0')
                .trim()
                .to_string()
        };
        match tag {
            0x010F => {
                let make = s(&val);
                if !make.is_empty() {
                    h.maker = MAKERS.iter().find(|r| {
                        let up = make.to_ascii_uppercase();
                        r.names.iter().any(|n| up.starts_with(n))
                    });
                    h.make = Some(make);
                }
            }
            0x0110 => {
                let m = s(&val);
                if !m.is_empty() {
                    h.model = Some(m);
                }
            }
            0x9003 => h.datetime = fmt_dt(&s(&val), None),
            0x9277 => {
                let ss = s(&val);
                if !ss.is_empty() {
                    h.subsec = Some(ss);
                }
            }
            0x927C => {
                // MakerNote: cuando el fabricante es conocido y su MakerNote es
                // un TIFF anidado (Canon), se busca el tag del número.
                if let Some(rule) = h.maker {
                    if val.len() >= 8 && (val[0..2] == *b"II" || val[0..2] == *b"MM") {
                        let nle = val[0..2] == *b"II";
                        let nt = Tiff { t: &val, le: nle };
                        let off = le32(&val, 4, nle).unwrap_or(0) as usize;
                        for (t2, typ2, v2) in nt.entries(off, 1) {
                            if t2 != rule.file_tag {
                                continue;
                            }
                            if matches!(typ2, 3 | 4 | 9 | 13) && v2.len() >= 4 {
                                let n = if nle {
                                    u32::from_le_bytes(v2[..4].try_into().unwrap())
                                } else {
                                    u32::from_be_bytes(v2[..4].try_into().unwrap())
                                };
                                h.number = Some(n as u64);
                            } else {
                                h.number = digits_first(&String::from_utf8_lossy(&v2));
                            }
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- MP4 -----

const EPOCH_1904: u64 = 2_082_844_800; // segundos entre 1904-01-01 y 1970-01-01

fn brand_ext(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        Some(match &data[8..12] {
            b"qt  " => "mov",
            b"M4V " => "m4v",
            b"M4A " => "m4a",
            b"3gp4" | b"3gp5" | b"3gp6" => "3gp",
            _ => "mp4",
        })
    } else {
        None
    }
}

fn mvhd_datetime(data: &[u8]) -> Option<String> {
    let win = &data[..data.len().min(1 << 20)];
    let i = win.windows(4).position(|w| w == b"mvhd")?;
    // layout del box: [mvhd] versión u8 + flags u24 en +4; creation_time en +8 (v0) o +12 (v1)
    let ver = *data.get(i + 4)?;
    let ct = if ver == 1 {
        let b: &[u8] = data.get(i + 8..i + 16)?;
        u64::from_be_bytes(b.try_into().ok()?)
    } else {
        let b: &[u8] = data.get(i + 8..i + 12)?;
        u32::from_be_bytes(b.try_into().ok()?) as u64
    };
    let unix = ct.checked_sub(EPOCH_1904)?;
    let (y, mo, d, hh, mm, ss) = civil_from_unix(unix);
    Some(format!("{y:04}{mo:02}{d:02}_{hh:02}{mm:02}{ss:02}"))
}

/// Día/calendario gregoriano desde segundos Unix (algoritmo de días civiles).
fn civil_from_unix(sec: u64) -> (u64, u64, u64, u64, u64, u64) {
    let days = (sec / 86400) as i64;
    let tod = sec % 86400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    (
        y as u64,
        m as u64,
        d as u64,
        tod / 3600,
        (tod / 60) % 60,
        tod % 60,
    )
}

// ------------------------------------------------------- títulos internos --

/// `<dc:title>…</dc:title>` en XML legible en claro (core.xml almacenado sin
/// comprimir, o XMP). Si el XML está comprimido no hay título: se declara,
/// nada se descomprime a la fuerza.
fn xml_title(data: &[u8]) -> Option<String> {
    let i = data.windows(9).position(|w| w == b"dc:title>")?;
    let rest = &data[i + 9..];
    let end = rest.iter().position(|&b| b == b'<')?;
    let t = String::from_utf8_lossy(&rest[..end]).trim().to_string();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

/// Info-PDF: `/Title (texto)` con parens simples.
fn pdf_title(data: &[u8]) -> Option<String> {
    let win = &data[..data.len().min(1 << 20)];
    let i = win.windows(6).position(|w| w == b"/Title")?;
    let mut at = i + 6;
    while at < data.len() && (data[at] == b' ' || data[at] == b'\t' || data[at] == b'\n') {
        at += 1;
    }
    if at >= data.len() || data[at] != b'(' {
        return None;
    }
    at += 1;
    let start = at;
    while at < data.len() && data[at] != b')' {
        at += 1;
    }
    let t = String::from_utf8_lossy(&data[start..at]).trim().to_string();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    enum Val {
        Inline(u32),
        Bytes(&'static [u8]),
    }

    fn put16(out: &mut Vec<u8>, v: u16, le: bool) {
        if le {
            out.extend(v.to_le_bytes());
        } else {
            out.extend(v.to_be_bytes());
        }
    }

    fn put32(out: &mut Vec<u8>, v: u32, le: bool) {
        if le {
            out.extend(v.to_le_bytes());
        } else {
            out.extend(v.to_be_bytes());
        }
    }

    /// TIFF completo (cabecera + IFD0 + pool). Solo valores out-of-line >4 B
    /// o inline de 4 B; los desplazamientos se calculan al construir.
    fn build_tiff(le: bool, entries: &[(u16, u16, Val)]) -> Vec<u8> {
        let mut out = vec![0u8; 2];
        out[0..2].copy_from_slice(if le { b"II" } else { b"MM" });
        put16(&mut out, 0x002A, le);
        put32(&mut out, 8, le);
        append_ifd(&mut out, le, 8, entries);
        out
    }

    /// IFD sin cabecera (sub-IFD EXIF), con su base real en el TIFF padre.
    fn append_ifd(out: &mut Vec<u8>, le: bool, base_at: usize, entries: &[(u16, u16, Val)]) {
        put16(out, entries.len() as u16, le);
        let pool_start = base_at + 2 + 12 * entries.len();
        let mut pool: Vec<u8> = Vec::new();
        for (tag, typ, v) in entries {
            put16(out, *tag, le);
            put16(out, *typ, le);
            match v {
                Val::Inline(x) => {
                    put32(out, 1, le);
                    put32(out, *x, le);
                }
                Val::Bytes(b) => {
                    let size = type_size(*typ).saturating_mul(b.len());
                    put32(out, b.len() as u32, le);
                    if size <= 4 {
                        // la especificación TIFF guarda valores ≤4 B en línea
                        let mut v4 = [0u8; 4];
                        v4[..b.len()].copy_from_slice(b);
                        out.extend_from_slice(&v4);
                    } else {
                        let off = (pool_start + pool.len()) as u32;
                        put32(out, off, le);
                        pool.extend_from_slice(b);
                    }
                }
            }
        }
        out.extend_from_slice(&pool);
    }

    fn canon_jpeg() -> Vec<u8> {
        // MakerNote Canon: TIFF anidado con FileNumber «IMG_1234.JPG».
        let note = build_tiff(true, &[(0x0927, 2, Val::Bytes(b"IMG_1234.JPG\0"))]);
        // El pool del MakerNote vive tras IFD0: su offset se conoce aquí.
        // IFD0: Make(6) → offset 8+2+3*12=46; note(35: cabecera+1 entrada+13) → 52.
        let note_bytes: &'static [u8] = note.leak(); // fixture de test
        // sub-IFD EXIF con DateTimeOriginal, tras el pool exterior.
        // Y = 46 + 6 + 35 = 87; dto(20 B) → offset 87 + 2 + 12 = 101.
        let dto: &'static [u8] = b"2026:12:01 14:30:05\0";
        let make: &'static [u8] = b"Canon\0";
        let mut t = build_tiff(
            true,
            &[
                (0x010F, 2, Val::Bytes(make)),
                (0x927C, 7, Val::Bytes(note_bytes)),
                (0x8769, 4, Val::Inline(87)),
            ],
        );
        assert_eq!(t.len(), 87, "offsets del fixture: {}", t.len());
        append_ifd(&mut t, true, 87, &[(0x9003, 2, Val::Bytes(dto))]);
        // Envoltorio JPEG/APP1 realista.
        let mut j = vec![0xFFu8, 0xD8, 0xFF, 0xE1];
        j.extend(((6 + t.len() + 2) as u16).to_be_bytes());
        j.extend_from_slice(b"Exif\0\0");
        j.extend_from_slice(&t);
        j
    }

    #[test]
    fn maker_notes_canon_da_nombre_por_numero() {
        let data = canon_jpeg();
        let sigs = crate::carve::baseline_sigs();
        let jpeg = sigs.iter().find(|s| s.name == "jpeg").unwrap();
        let h = probe(&data, jpeg);
        assert_eq!(h.make.as_deref(), Some("Canon"));
        assert_eq!(h.number, Some(1234));
        assert_eq!(h.datetime.as_deref(), Some("20261201_143005"));
        let (name, regla) = candidate_name(&h, "jpg").unwrap();
        assert_eq!(name, "IMG_1234.jpg");
        assert_eq!(regla, "makernote");
    }

    fn exif_pkt(t: &[u8]) -> Vec<u8> {
        let mut v = b"Exif\0\0".to_vec();
        v.extend_from_slice(t);
        v
    }

    #[test]
    fn fecha_original_sin_fabricante_conocido() {
        // Make desconocido + DateTimeOriginal: nivel 3 puro.
        let dto: &'static [u8] = b"2026:12:01 14:30:05\0";
        let mut t = build_tiff(true, &[(0x8769, 4, Val::Inline(22))]);
        append_ifd(&mut t, true, 22, &[(0x9003, 2, Val::Bytes(dto))]);
        let sigs = crate::carve::baseline_sigs();
        let jpeg = sigs.iter().find(|s| s.name == "jpeg").unwrap();
        let h = probe(&exif_pkt(&t), jpeg);
        assert!(h.maker.is_none());
        assert_eq!(h.datetime.as_deref(), Some("20261201_143005"));
        let (name, regla) = candidate_name(&h, "jpg").unwrap();
        assert_eq!(name, "20261201_143005.jpg");
        assert_eq!(regla, "fecha");
    }

    #[test]
    fn subsec_refuerza_el_nombre_de_fecha() {
        let dto: &'static [u8] = b"2026:12:01 14:30:05\0";
        let ss: &'static [u8] = b"50\0";
        let mut t = build_tiff(true, &[(0x8769, 4, Val::Inline(22))]);
        append_ifd(&mut t, true, 22, &[
            (0x9003, 2, Val::Bytes(dto)),
            (0x9277, 2, Val::Bytes(ss)),
        ]);
        let sigs = crate::carve::baseline_sigs();
        let jpeg = sigs.iter().find(|s| s.name == "jpeg").unwrap();
        let h = probe(&exif_pkt(&t), jpeg);
        assert_eq!(h.subsec.as_deref(), Some("50"));
        let (name, _) = candidate_name(&h, "jpg").unwrap();
        assert_eq!(name, "20261201_143005_50.jpg");
    }

    #[test]
    fn mvhd_mp4_epoch_1904_y_brand() {
        // ftyp «qt  » + mvhd v0 con creation_time para 2026-12-01T14:30:05Z.
        let ct: u32 = 3_878_980_205; // unix 1796135405 + época 1904
        let mut data = Vec::new();
        data.extend(20u32.to_be_bytes());
        data.extend_from_slice(b"ftyp");
        data.extend_from_slice(b"qt  ");
        data.extend_from_slice(b"qt  ");
        data.extend(108u32.to_be_bytes());
        data.extend_from_slice(b"mvhd");
        data.extend([0u8, 0, 0, 0]); // v0 + flags
        data.extend(ct.to_be_bytes());
        data.extend([0u8; 84]);
        let sigs = crate::carve::baseline_sigs();
        let mov = sigs.iter().find(|s| s.name == "mov").unwrap();
        let h = probe(&data, mov);
        assert_eq!(h.brand_ext, Some("mov"));
        assert_eq!(h.datetime.as_deref(), Some("20261201_143005"));
        let (name, regla) = candidate_name(&h, "mp4").unwrap();
        assert_eq!(name, "20261201_143005.mov"); // el brand manda sobre la extensión de la firma
        assert_eq!(regla, "fecha");
    }

    #[test]
    fn titulo_interno_slug_zip_y_pdf() {
        let sigs = crate::carve::baseline_sigs();
        let zip = sigs.iter().find(|s| s.name == "zip").unwrap();
        let data = b"PK\x03\x04restofake<?xml version=\"1.0\"?><cp:coreProperties><dc:title>Mi Informe Final 2026!!</dc:title></cp:coreProperties>";
        let h = probe(data, zip);
        let (name, regla) = candidate_name(&h, "zip").unwrap();
        assert_eq!(name, "mi-informe-final-2026.zip");
        assert_eq!(regla, "titulo");

        let pdf = sigs.iter().find(|s| s.name == "pdf").unwrap();
        let data2 = b"%PDF-1.4\n<< /Title (Cierre de a\xc3\xb1o) >>\ntrailer";
        let h2 = probe(data2, pdf);
        let (name2, _) = candidate_name(&h2, "pdf").unwrap();
        assert_eq!(name2, "cierre-de-ano.pdf");
    }

    #[test]
    fn sin_senal_no_hay_nombre_y_slug_es_acento_a_acento() {
        let sigs = crate::carve::baseline_sigs();
        let png = sigs.iter().find(|s| s.name == "png").unwrap();
        let h = probe(b"\x89PNG\x0d\x0a bogus", png);
        assert!(candidate_name(&h, "png").is_none()); // nivel 5: bucket
        assert_eq!(slug("  Niño Árbol  &amp; Co.  "), "nino-arbol-amp-co");
    }
}
