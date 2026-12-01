//! Tallado «carving-lite»: gramática y archivo de firmas.
//! Un registro por línea:
//!   nombre cabecera_hex[@offset] [pie_hex[@offset]] [max=SIZE] [align=N]
//! `|` = alternativas de cabecera (o de pie). Registro mal formado ⇒ aviso,
//! se ignora: un archivo de firmas nunca aborta una recuperación (RF-4).
// El escáner y la CLI consumirá esta gramática en las tareas siguientes del
// bloque; mientras, el módulo está completo pero sus entradas no se usan.
#![allow(dead_code)]

/// Firma de tallado: cabecera (con alternativas y offset), pie opcional,
/// tope de tamaño y alineación opcional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    pub name: String,
    pub heads: Vec<Vec<u8>>,
    pub head_offset: u64,
    pub tails: Vec<Vec<u8>>,
    pub tail_offset: Option<u64>,
    pub max_len: Option<u64>,
    pub align: Option<u64>,
}

/// Firmas por defecto: dato embebido con la misma gramática que `--sigs`
/// (que las reemplaza por completo).
pub const BASELINE_SIGS: &str = "\
# nombre  cabecera_hex[@offset]   pie_hex[@offset]      max=SIZE [align=N]
jpeg   ffd8ff                ffd9                max=64MiB
png    89504e470d0a          49454e44ae426082    max=64MiB
mp4    66747970@4            max=2GiB
mov    66747970@4            max=2GiB
pdf    25504446              2525454f46          max=128MiB
zip    504b0304              504b0506            max=256MiB
mp3    494433|fffb|fff3      max=32MiB
";

/// Firma con el mismo nombre repetida: la segunda es casi siempre un
/// despiste; se avisa y se ignora.
pub fn parse_sigs(text: &str) -> (Vec<Signature>, Vec<String>) {
    let mut sigs: Vec<Signature> = Vec::new();
    let mut avisos: Vec<String> = Vec::new();
    let mut usados: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (n, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = t.split_whitespace().collect();
        match parse_sig(&parts) {
            Ok(s) => {
                if !usados.insert(s.name.to_lowercase()) {
                    avisos.push(format!("línea {}: firma duplicada «{}», ignorada", n + 1, s.name));
                } else {
                    sigs.push(s);
                }
            }
            Err(e) => avisos.push(format!("línea {}: {e} — registro ignorado", n + 1)),
        }
    }
    (sigs, avisos)
}

/// Las firmas por defecto parseadas con la misma gramática.
pub fn baseline_sigs() -> Vec<Signature> {
    parse_sigs(BASELINE_SIGS).0
}

fn parse_sig(parts: &[&str]) -> Result<Signature, String> {
    if parts.len() < 2 {
        return Err(format!("faltan campos: «{}» (mínimo: nombre y cabecera)", parts.join(" ")));
    }
    let name = parts[0].to_string();
    let mut heads: Option<(Vec<Vec<u8>>, Option<u64>)> = None;
    let mut tails: Option<(Vec<Vec<u8>>, Option<u64>)> = None;
    let mut max_len: Option<u64> = None;
    let mut align: Option<u64> = None;
    for p in &parts[1..] {
        if let Some(sz) = p.strip_prefix("max=") {
            if max_len.is_some() {
                return Err(format!("max duplicado: {p}"));
            }
            max_len = Some(parse_size(sz)?);
        } else if let Some(al) = p.strip_prefix("align=") {
            if align.is_some() {
                return Err(format!("align duplicado: {p}"));
            }
            let n: u64 = al.parse().map_err(|_| format!("align inválido: {p}"))?;
            if n == 0 || n > 4096 || n.count_ones() != 1 {
                return Err(format!("align debe ser potencia de 2 entre 1 y 4096: {p}"));
            }
            align = Some(n);
        } else {
            let (alts, off) = parse_hex_spec(p)?;
            if heads.is_none() {
                heads = Some((alts, off));
            } else if tails.is_none() {
                tails = Some((alts, off));
            } else {
                return Err(format!("exceso de especificaciones hex: {p}"));
            }
        }
    }
    let (heads, head_offset) = heads.ok_or("falta cabecera")?;
    let (tails, tail_offset) = tails.unwrap_or_default();
    Ok(Signature {
        name,
        heads,
        head_offset: head_offset.unwrap_or(0),
        tails,
        tail_offset,
        max_len,
        align,
    })
}

/// `hex|hex|hex@N` → alternativas de bytes con offset común. El hex es
/// estricto: letras no hexadecimales (p. ej. «ftyp») no valen.
fn parse_hex_spec(spec: &str) -> Result<(Vec<Vec<u8>>, Option<u64>), String> {
    let (body, off) = match spec.rsplit_once('@') {
        Some((b, o)) => (
            b,
            Some(o.parse::<u64>().map_err(|_| format!("offset inválido en {spec}"))?),
        ),
        None => (spec, None),
    };
    let mut alts: Vec<Vec<u8>> = Vec::new();
    for a in body.split('|') {
        if a.is_empty() || a.len() % 2 != 0 || !a.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("hex inválido: {spec}"));
        }
        let mut bytes = Vec::with_capacity(a.len() / 2);
        for i in (0..a.len()).step_by(2) {
            bytes.push(u8::from_str_radix(&a[i..i + 2], 16).unwrap());
        }
        alts.push(bytes);
    }
    Ok((alts, off))
}

/// Tamaño con sufijo binario opcional: 64MiB, 2GiB, 1024, 512KiB…
fn parse_size(s: &str) -> Result<u64, String> {
    let low = s.to_ascii_lowercase();
    let (num, mult): (&str, u64) = if let Some(n) = low.strip_suffix("kib") {
        (n, 1024)
    } else if let Some(n) = low.strip_suffix("mib") {
        (n, 1024 * 1024)
    } else if let Some(n) = low.strip_suffix("gib") {
        (n, 1024 * 1024 * 1024)
    } else {
        (low.as_str(), 1)
    };
    let v: u64 = num.parse().map_err(|_| format!("tamaño inválido: {s}"))?;
    let total = v.checked_mul(mult).ok_or(format!("tamaño desbordado: {s}"))?;
    if total == 0 {
        return Err(format!("max debe ser > 0: {s}"));
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_siete_firmas_correctas() {
        let (sigs, avisos) = parse_sigs(BASELINE_SIGS);
        assert!(avisos.is_empty(), "{avisos:?}");
        assert_eq!(sigs.len(), 7);
        let j = sigs.iter().find(|s| s.name == "jpeg").unwrap();
        assert_eq!(j.heads, vec![vec![0xff, 0xd8, 0xff]]);
        assert_eq!(j.tails, vec![vec![0xff, 0xd9]]);
        assert_eq!(j.max_len, Some(64 * 1024 * 1024));
        assert_eq!(j.head_offset, 0);
        let mp4 = sigs.iter().find(|s| s.name == "mp4").unwrap();
        assert_eq!(mp4.heads, vec![b"ftyp".to_vec()]);
        assert_eq!(mp4.head_offset, 4);
        assert!(mp4.tails.is_empty());
        assert_eq!(mp4.max_len, Some(2 * 1024 * 1024 * 1024));
        let m = sigs.iter().find(|s| s.name == "mp3").unwrap();
        assert_eq!(m.heads.len(), 3);
        assert_eq!(m.max_len, Some(32 * 1024 * 1024));
        assert!(baseline_sigs().len() == 7);
    }

    #[test]
    fn registro_mal_formado_avisa_sin_abortar() {
        let text = "jpeg ffd8ff ffd9 max=64MiB\nmal ffd8 abc\nsinCabecera soloNombre\nraro ffd8ff max=0\nalini ffd8ff align=13\ndos max=1KiB max=2KiB\n";
        let (sigs, avisos) = parse_sigs(text);
        assert_eq!(sigs.len(), 1, "solo la primera es válida: {sigs:?}");
        assert_eq!(sigs[0].name, "jpeg");
        assert_eq!(avisos.len(), 5);
        assert!(avisos.iter().all(|a| a.starts_with("línea ")), "{avisos:?}");
    }

    #[test]
    fn comentarios_y_espacios_no_cuentan() {
        let (sigs, avisos) = parse_sigs("# firma\n\n   jpeg   ffd8ff    max=1KiB  \n\n");
        assert!(avisos.is_empty(), "{avisos:?}");
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].max_len, Some(1024));
        assert!(sigs[0].align.is_none());
    }

    #[test]
    fn offset_alternativas_align_y_duplicada() {
        let (sigs, avisos) = parse_sigs("raw 0000ff|ff0000@512 99@8 max=1GiB align=512\nraw ffd8ff\n");
        assert_eq!(avisos.len(), 1, "{avisos:?}");
        assert!(avisos[0].contains("duplicada"));
        let s = &sigs[0];
        assert_eq!(s.head_offset, 512);
        assert_eq!(s.heads, vec![vec![0x00, 0x00, 0xff], vec![0xff, 0x00, 0x00]]);
        assert_eq!(s.tails, vec![vec![0x99]]);
        assert_eq!(s.tail_offset, Some(8));
        assert_eq!(s.align, Some(512));
        assert_eq!(s.max_len, Some(1024 * 1024 * 1024));
    }
}
