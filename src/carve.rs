//! Tallado «carving-lite»: gramática y archivo de firmas.
//! Un registro por línea:
//! ```text
//! nombre cabecera_hex[@offset] [pie_hex[@offset]] [max=SIZE] [align=N]
//! ```
//! `|` = alternativas de cabecera (o de pie). Registro mal formado ⇒ aviso,
//! se ignora: un archivo de firmas nunca aborta una recuperación (RF-4).

/// Firma de tallado: cabecera (con alternativas y offset), pie opcional,
/// tope de tamaño y alineación opcional.
use crate::catalog;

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
                    avisos.push(catalog::tf("carve_dup_sig", &[&(n + 1), &(s.name)]));
                } else {
                    sigs.push(s);
                }
            }
            Err(e) => avisos.push(catalog::tf("carve_line_bad", &[&(n + 1), &(e)])),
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
        return Err(catalog::tf("carve_missing_fields", &[&(parts.join(" "))]));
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
            let n: u64 = al.parse().map_err(|_| catalog::tf("carve_align_bad", &[&(p)]))?;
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
    let (heads, head_offset) = heads.ok_or(catalog::t("carve_no_header"))?;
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
            Some(o.parse::<u64>().map_err(|_| catalog::tf("carve_offset_bad", &[&(spec)]))?),
        ),
        None => (spec, None),
    };
    let mut alts: Vec<Vec<u8>> = Vec::new();
    for a in body.split('|') {
        if a.is_empty() || a.len() % 2 != 0 || !a.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(catalog::tf("carve_hex_bad", &[&(spec)]));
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
    let v: u64 = num.parse().map_err(|_| catalog::tf("carve_size_bad", &[&(s)]))?;
    let total = v.checked_mul(mult).ok_or(catalog::tf("carve_size_overflow", &[&(s)]))?;
    if total == 0 {
        return Err(catalog::tf("carve_max_bad", &[&(s)]));
    }
    Ok(total)
}

// ---- Aho-Corasick de cabeceras/pies + escáner determinista -----------------

/// Patrón insertado en el autómata: a qué firma pertenece y si es cabecera
/// o pie. Solo patrones cortos (las firmas del plan): el presupuesto manda.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PatternRef {
    sig: usize,
    head: bool,
    len: usize,
}

/// Aho-Corasick std sobre todas las alternativas de cabecera y pie.
#[derive(Debug)]
pub struct SigAutomaton {
    goto: Vec<std::collections::HashMap<u8, usize>>,
    fail: Vec<usize>,
    output: Vec<Vec<PatternRef>>,
    pub max_pat: usize,
}

impl SigAutomaton {
    pub fn from_sigs(sigs: &[Signature]) -> SigAutomaton {
        let mut a = SigAutomaton {
            goto: vec![std::collections::HashMap::new()],
            fail: vec![0],
            output: vec![Vec::new()],
            max_pat: 0,
        };
        for (si, s) in sigs.iter().enumerate() {
            for (head, pats) in [(true, &s.heads), (false, &s.tails)] {
                for p in pats {
                    if p.is_empty() {
                        continue;
                    }
                    a.max_pat = a.max_pat.max(p.len());
                    let mut st = 0usize;
                    for &b in p {
                        st = match a.goto[st].get(&b) {
                            Some(&t) => t,
                            None => {
                                let t = a.goto.len();
                                a.goto.push(std::collections::HashMap::new());
                                a.fail.push(0);
                                a.output.push(Vec::new());
                                a.goto[st].insert(b, t);
                                t
                            }
                        };
                    }
                    a.output[st].push(PatternRef {
                        sig: si,
                        head,
                        len: p.len(),
                    });
                }
            }
        }
        // Enlaces de fallo por BFS (el orden de cola no afecta al resultado).
        let mut queue: std::collections::VecDeque<usize> =
            a.goto[0].values().copied().collect();
        while let Some(st) = queue.pop_front() {
            let kids: Vec<(u8, usize)> = a.goto[st].iter().map(|(&b, &t)| (b, t)).collect();
            for (b, t) in kids {
                let mut f = a.fail[st];
                while f != 0 && !a.goto[f].contains_key(&b) {
                    f = a.fail[f];
                }
                a.fail[t] = a.goto[f].get(&b).copied().unwrap_or(0);
                let mut out = a.output[t].clone();
                out.extend(a.output[a.fail[t]].iter().copied());
                a.output[t] = out;
                queue.push_back(t);
            }
        }
        a
    }

    /// Busca en un chunk ya leído; el hit pertenece al chunk solo si el
    /// patrón EMPIEZA dentro del chunk ([bstart, bend)): así cada hit tiene
    /// un único chunk atribuido y el resultado no depende del nº de hilos.
    fn scan_chunk(&self, data: &[u8], bstart: u64, bend: u64) -> Vec<Hit> {
        let mut out: Vec<Hit> = Vec::new();
        let mut st = 0usize;
        for (rel, &b) in data.iter().enumerate() {
            while st != 0 && !self.goto[st].contains_key(&b) {
                st = self.fail[st];
            }
            st = self.goto[st].get(&b).copied().unwrap_or(0);
            if self.output[st].is_empty() {
                continue;
            }
            for p in &self.output[st] {
                let pos = bstart + (rel + 1 - p.len) as u64;
                if pos >= bstart && pos < bend {
                    out.push(Hit {
                        offset: pos,
                        sig: p.sig,
                        head: p.head,
                        pat_len: p.len as u64,
                    });
                }
            }
        }
        out
    }
}

/// Coincidencia de un patrón en la imagen: posición absoluta del inicio del
/// patrón, firma, si es cabecera o pie, y longitud del patrón.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    pub offset: u64,
    pub sig: usize,
    pub head: bool,
    pub pat_len: u64,
}

/// Escaneo determinista del rango [from, to) en bloques de `block` bytes con
/// `jobs` hilos. Cada chunk se lee con un traslape de max_pat−1 para no
/// perder patrones en la frontera, pero el hit se atribuye al chunk donde
/// empieza: el resultado es idéntico para cualquier block/jobs. Si un chunk
/// falla, se propaga el error del chunk de menor índice.
pub fn scan_hits<F>(
    read: &F,
    auto: &SigAutomaton,
    from: u64,
    to: u64,
    block: usize,
    jobs: usize,
) -> Result<Vec<Hit>, String>
where
    F: Fn(u64, usize) -> Result<Vec<u8>, String> + Send + Sync,
{
    if to <= from || auto.max_pat == 0 {
        return Ok(Vec::new());
    }
    let block = block.max(1) as u64;
    let overlap = (auto.max_pat - 1) as u64;
    let nchunks = (to - from).div_ceil(block);
    let workers = jobs.max(1).min(nchunks as usize);
    let scan_range = |i: u64| -> ChunkResult {
        let bstart = from + i * block;
        let bend = (bstart + block).min(to);
        // el traslape nunca sale del rango escaneado: un patrón que asomara
        // más allá de `to` no es verificable y no se reporta
        let want = (bend - bstart) + overlap.min(to - bend);
        match read(bstart, want as usize) {
            Ok(data) => (i, Ok(auto.scan_chunk(&data, bstart, bend))),
            Err(e) => (i, Err(catalog::tf("carve_sector_err", &[&(bstart), &(e)]))),
        }
    };
    let per_worker: std::sync::Mutex<Vec<ChunkResult>> = std::sync::Mutex::new(Vec::new());
    if workers == 1 {
        per_worker.lock().unwrap().extend((0..nchunks).map(scan_range));
    } else {
        let shared = &per_worker;
        std::thread::scope(|s| {
            for w in 0..workers as u64 {
                let lo = w * nchunks / workers as u64;
                let hi = (w + 1) * nchunks / workers as u64;
                s.spawn(move || {
                    let mut res = shared.lock().unwrap();
                    res.extend((lo..hi).map(scan_range));
                });
            }
        });
    }
    let mut parts = per_worker.into_inner().unwrap();
    parts.sort_by_key(|(i, _)| *i);
    let mut all: Vec<Hit> = Vec::new();
    for (_, r) in parts {
        // el primer chunk fallado, en orden de índice, aborta el escaneo
        all.extend(r?);
    }
    // Orden total determinista y un solo hit por (offset, cabecera|pie):
    // dos firmas con la misma cabecera (p. ej. mp4/mov) comparten el hit
    // del nombre que aparece antes en el archivo.
    all.sort_by_key(|h| (h.offset, !h.head, h.sig, std::cmp::Reverse(h.pat_len)));
    let mut out: Vec<Hit> = Vec::new();
    let mut i = 0usize;
    while i < all.len() {
        let off = all[i].offset;
        let (mut head_done, mut tail_done) = (false, false);
        while i < all.len() && all[i].offset == off {
            let h = &all[i];
            if h.head && !head_done {
                out.push(h.clone());
                head_done = true;
            } else if !h.head && !tail_done {
                out.push(h.clone());
                tail_done = true;
            }
            i += 1;
        }
    }
    Ok(out)
}

/// Objeto tallado: posición inicial (ya con head_offset aplicado), longitud
/// y cómo se cerró: "pie" (pie de la propia firma), "hit" (acortado por el
/// siguiente hit) o "max" (tope max/fin de rango).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarveObject {
    pub sig: usize,
    pub start: u64,
    pub len: u64,
    pub closed: &'static str,
}

/// Resultado de escaneo de un chunk: (índice de chunk, hits o error).
type ChunkResult = (u64, Result<Vec<Hit>, String>);

// ------------------------------------------------ alcance del tallado -------

/// Fusiona tramos (ordenados por inicio): solapes y contiguos se unen.
pub fn merge_ranges(mut rs: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    rs.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (s, l) in rs {
        if l == 0 {
            continue;
        }
        if let Some(last) = out.last_mut() {
            if s <= last.0.saturating_add(last.1) {
                last.1 = last.1.max(s + l - last.0);
                continue;
            }
        }
        out.push((s, l));
    }
    out
}

/// Quita `cuts` de `rs` (ambas fusionadas y ordenadas).
fn subtract(rs: &[(u64, u64)], cuts: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for &(s, l) in rs {
        let (mut cur, end) = (s, s.saturating_add(l));
        for &(cs, cl) in cuts {
            let ce = cs.saturating_add(cl);
            if ce <= cur {
                continue;
            }
            if cs >= end {
                break;
            }
            if cs > cur {
                out.push((cur, cs - cur));
            }
            cur = ce;
            if cur >= end {
                break;
            }
        }
        if cur < end {
            out.push((cur, end - cur));
        }
    }
    out
}

/// Sectores pendientes del mapfile: fallidos, agotados y sin mapear,
/// recortados al dominio y fusionados.
pub fn pending_ranges(map: &crate::mapfile::MapFile) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut pos = 0u64;
    for e in map.entries() {
        let end = e.start.saturating_add(e.len).min(map.sector_count);
        if e.start > pos {
            out.push((pos, e.start - pos)); // hueco sin mapear
        }
        if e.status != crate::mapfile::MapStatus::Good && end > pos {
            out.push((pos.max(e.start), end - pos.max(e.start)));
        }
        pos = pos.max(end);
    }
    if pos < map.sector_count {
        out.push((pos, map.sector_count - pos));
    }
    merge_ranges(out)
}

/// Alcance `--carve auto`: asignado-sin-dueño (bitmap menos tramos
/// reclamados) ∪ pendientes del mapfile ∪ `--where`.
pub fn scope_auto(
    map: &crate::mapfile::MapFile,
    bitmap: &[(u64, u64)],
    claimed: &[(u64, u64)],
    where_: &[(u64, u64)],
) -> Vec<(u64, u64)> {
    let mut rs = subtract(&merge_ranges(bitmap.to_vec()), &merge_ranges(claimed.to_vec()));
    rs.extend(pending_ranges(map));
    let total = map.sector_count;
    for &(s, l) in where_ {
        let s = s.min(total);
        if s < total {
            rs.push((s, (s.saturating_add(l)).min(total) - s));
        }
    }
    merge_ranges(rs)
}

/// Modo de tallado (`--carve off|auto|full`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarveMode {
    Off,
    Auto,
    Full,
}

impl CarveMode {
    pub fn parse(s: &str) -> Option<CarveMode> {
        match s {
            "off" => Some(CarveMode::Off),
            "auto" => Some(CarveMode::Auto),
            "full" => Some(CarveMode::Full),
            _ => None,
        }
    }
}

/// Tramos a tallar según el modo: nada, el autoalcance o la imagen entera.
pub fn carve_scope(
    mode: CarveMode,
    map: &crate::mapfile::MapFile,
    bitmap: &[(u64, u64)],
    claimed: &[(u64, u64)],
    where_: &[(u64, u64)],
) -> Vec<(u64, u64)> {
    match mode {
        CarveMode::Off => Vec::new(),
        CarveMode::Full => {
            if map.sector_count > 0 {
                vec![(0, map.sector_count)]
            } else {
                Vec::new()
            }
        }
        CarveMode::Auto => scope_auto(map, bitmap, claimed, where_),
    }
}

/// Convierte hits en objetos sin solaparse entre sí:
/// - pie propio (misma firma) ⇒ cierra en el fin del pie, si cae dentro de max;
/// - si no hay pie, cierra en el siguiente hit (cualquier firma) o en
///   start+max, lo que llegue antes, con tope en `total`;
/// - align ⇒ objetos cuyo inicio no cuadra con la alineación se descartan.
pub fn resolve_objects(sigs: &[Signature], hits: &[Hit], total: u64) -> Vec<CarveObject> {
    // (sig, inicio, fin, cómo cerró) de cada objeto; los abiertos esperan
    // pie o frontera
    let mut recs: Vec<(usize, u64, u64, &'static str)> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    for h in hits {
        let s = match sigs.get(h.sig) {
            Some(s) => s,
            None => continue,
        };
        if h.head {
            let start = h.offset.saturating_sub(s.head_offset);
            if let Some(a) = s.align {
                if start % a != 0 {
                    continue; // inicio desalineado: no es un objeto real
                }
            }
            // la cabecera nueva acota los objetos abiertos anteriores: el
            // tallado no se traga los hits que vienen detrás
            for &i in &open {
                if start > recs[i].1 {
                    recs[i].2 = recs[i].2.min(start);
                    if recs[i].3 != "pie" {
                        recs[i].3 = "hit";
                    }
                }
            }
            let end0 = match s.max_len {
                Some(m) => start.saturating_add(m).min(total),
                None => total,
            };
            recs.push((h.sig, start, end0.max(start), "max"));
            open.push(recs.len() - 1);
        } else {
            // pie: cierra la cabecera abierta más reciente de su firma
            for k in (0..open.len()).rev() {
                let i = open[k];
                if recs[i].0 != h.sig || h.offset < recs[i].1 {
                    continue;
                }
                if let Some(t) = s.tail_offset {
                    if h.offset < recs[i].1.saturating_add(t) {
                        continue;
                    }
                }
                let end = h.offset.saturating_add(h.pat_len);
                if let Some(m) = s.max_len {
                    if end > recs[i].1.saturating_add(m) {
                        continue; // pie fuera del tope: no vale como cierre
                    }
                }
                recs[i].2 = end.min(total).max(recs[i].1);
                recs[i].3 = "pie";
                open.swap_remove(k);
                break;
            }
        }
    }
    recs
        .into_iter()
        .filter(|(_, st, en, _)| *en > *st)
        .map(|(sig, start, end, closed)| CarveObject {
            sig,
            start,
            len: end - start,
            closed,
        })
        .collect()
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
        assert!(avisos.iter().all(|a| a.starts_with("line ")), "{avisos:?}");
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
        assert!(avisos[0].contains("duplicate"));
        let s = &sigs[0];
        assert_eq!(s.head_offset, 512);
        assert_eq!(s.heads, vec![vec![0x00, 0x00, 0xff], vec![0xff, 0x00, 0x00]]);
        assert_eq!(s.tails, vec![vec![0x99]]);
        assert_eq!(s.tail_offset, Some(8));
        assert_eq!(s.align, Some(512));
        assert_eq!(s.max_len, Some(1024 * 1024 * 1024));
    }

    // ---- T14: autómata Aho-Corasick + escáner determinista -------------------

    /// Paja determinista con plantasknown: jpeg completo, png completo, mp4
    /// (ftyp@4 crudo), jpeg sin pie (corta por max), y un hit huérfano que
    /// recorta al anterior.
    fn paja_plantada() -> Vec<u8> {
        let mut data: Vec<u8> = (0..4096u32).map(|i| ((i * 7919 + 13) % 251) as u8).collect();
        let put = |data: &mut Vec<u8>, at: usize, bytes: &[u8]| data[at..at + bytes.len()].copy_from_slice(bytes);
        put(&mut data, 10, &[0xFF, 0xD8, 0xFF]); // jpeg head
        put(&mut data, 300, &[0xFF, 0xD9]); // jpeg tail
        put(&mut data, 500, &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A]); // png head
        put(&mut data, 700, &[0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82]); // png tail
        put(&mut data, 904, b"ftyp"); // mp4 head @4 → objeto en 900
        put(&mut data, 1500, &[0xFF, 0xD8, 0xFF]); // jpeg sin pie
        put(&mut data, 1800, &[0x50, 0x4B, 0x03, 0x04]); // zip head: recorta el jpeg
        data
    }

    fn read_of(data: &'static [u8]) -> impl Fn(u64, usize) -> Result<Vec<u8>, String> + Send + Sync {
        move |start: u64, len: usize| -> Result<Vec<u8>, String> {
            let s = start as usize;
            if s >= data.len() {
                return Ok(Vec::new());
            }
            let e = (s + len).min(data.len());
            Ok(data[s..e].to_vec())
        }
    }

    #[test]
    fn hits_ordenados_y_estables_concuerdan_con_jobs_distintos() {
        let data: &'static [u8] = Box::leak(paja_plantada().into_boxed_slice());
        let sigs = baseline_sigs();
        let auto = SigAutomaton::from_sigs(&sigs);
        let read = read_of(data);
        let h1 = scan_hits(&read, &auto, 0, data.len() as u64, 32 * 1024 * 1024, 1).unwrap();
        let h4 = scan_hits(&read, &auto, 0, data.len() as u64, 64, 4).unwrap();
        let h3 = scan_hits(&read, &auto, 0, data.len() as u64, 100, 3).unwrap();
        assert_eq!(h1, h4, "jobs=4 cambió el resultado");
        assert_eq!(h1, h3, "jobs=3 cambió el resultado");
        assert!(h1.windows(2).all(|w| w[0].offset <= w[1].offset), "{h1:?}");
        let offs: Vec<u64> = h1.iter().map(|h| h.offset).collect();
        assert_eq!(offs, vec![10, 300, 500, 700, 904, 1500, 1800]);
        // cada hit sabe qué firma es
        let jpeg = sigs.iter().position(|s| s.name == "jpeg").unwrap();
        let zip = sigs.iter().position(|s| s.name == "zip").unwrap();
        assert_eq!(h1[0].sig, jpeg);
        assert_eq!(h1[6].sig, zip);
    }

    #[test]
    fn hit_que_cruza_la_frontera_de_bloque_no_se_duplica_ni_se_pierde() {
        // El patrón cruza el límite de bloque de 16 bytes: offset 14 (longitud 3).
        let mut buf = vec![0u8; 64];
        buf[14..17].copy_from_slice(&[0xAA, 0xBB, 0xCC]);
        let data = Box::leak(buf.into_boxed_slice());
        let (sigs, _) = parse_sigs("x aabbcc");
        let auto = SigAutomaton::from_sigs(&sigs);
        let read = read_of(data);
        let h = scan_hits(&read, &auto, 0, 64, 16, 4).unwrap();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].offset, 14);
    }

    #[test]
    fn cierre_por_pie_max_y_siguiente_hit() {
        let sigs = baseline_sigs();
        let auto = SigAutomaton::from_sigs(&sigs);
        let data = paja_plantada();
        let read = read_of(Box::leak(data.clone().into_boxed_slice()));
        let hits = scan_hits(&read, &auto, 0, data.len() as u64, 32 * 1024 * 1024, 1).unwrap();
        let objs = resolve_objects(&sigs, &hits, data.len() as u64);
        // jpeg(10): pie ffd9 en 300 (2 bytes) ⇒ termina en 302.
        let o1 = &objs[0];
        assert_eq!(o1.start, 10);
        assert_eq!(o1.start + o1.len, 302);
        // png(500): pie IEND en 700 ⇒ 708.
        let o2 = &objs[1];
        assert_eq!(o2.start, 500);
        assert_eq!(o2.start + o2.len, 708);
        // jpeg(1500): sin pie ⇒ lo recorta el siguiente hit (zip en 1800).
        let j = objs.iter().find(|o| o.start == 1500).unwrap();
        assert_eq!(j.start + j.len, 1800);
        assert_eq!(j.closed, "hit");
        // mp4(904→objeto en 900): sin pie ⇒ lo cierra el siguiente hit.
        let mp4i = sigs.iter().position(|s| s.name == "mp4").unwrap();
        let mp4 = objs.iter().find(|o| o.sig == mp4i).unwrap();
        assert_eq!(mp4.start, 900); // head_offset 4 desplazado hacia atrás
        assert!(mp4.len > 0);
        assert_eq!(mp4.closed, "hit");
        // el zip abierto sin pie ni siguiente cierra por tope ("max").
        let z = objs.iter().find(|o| o.start == 1800).unwrap();
        assert_eq!(z.closed, "max");
        assert_eq!(objs[0].closed, "pie");
        assert_eq!(objs[1].closed, "pie");
    }

    #[test]
    fn lectura_fallida_propaga_error_sin_panic() {
        let (sigs, _) = parse_sigs("x aabbcc");
        let auto = SigAutomaton::from_sigs(&sigs);
        let read = |_: u64, _: usize| -> Result<Vec<u8>, String> { Err("medio herido".into()) };
        let r = scan_hits(&read, &auto, 0, 1000, 16, 2);
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("medio herido"));
    }

    // ---- T15: alcance --carve auto -------------------------------------------

    #[test]
    fn scope_auto_suma_asignado_sin_dueno_pendientes_y_where() {
        use crate::mapfile::{MapFile, MapStatus};
        let mut map = MapFile::new(100);
        map.set(0, 40, MapStatus::Good, 0);
        map.set(40, 5, MapStatus::Failed, 0);
        map.set(50, 2, MapStatus::Scraped, 0);
        map.set(52, 48, MapStatus::Good, 0); // hueco 45..50: sin mapear
        let bitmap = vec![(10, 10), (60, 10)];
        let claimed = vec![(0, 40)];
        let where_ = vec![(95, 10)];
        // (10,10) está reclamado por la guía; pendientes 40..52 (fallido +
        // hueco + agotado, fusionados); (60,10) asignado sin dueño; --where
        // recortado al dominio.
        let got = scope_auto(&map, &bitmap, &claimed, &where_);
        assert_eq!(got, vec![(40, 12), (60, 10), (95, 5)]);
        // off y full respetados de oficio.
        assert!(carve_scope(CarveMode::Off, &map, &bitmap, &claimed, &where_).is_empty());
        assert_eq!(
            carve_scope(CarveMode::Full, &map, &bitmap, &claimed, &where_),
            vec![(0, 100)]
        );
        // auto con bitmap vacío (p. ej. FAT32): pendientes ∪ --where, sin inventar.
        let got2 = scope_auto(&map, &[], &claimed, &where_);
        assert_eq!(got2, vec![(40, 12), (95, 5)]);
    }
}
