// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 TuckerDS
//! regrow’s own binary mapfile for the disk→image rescue.
//!
//! Stores the status by sector ranges (`+` good, `-` failed without retries,
//! `?` failed after retries) plus the retry count of each range. Unlike the
//! linear checkpoint of the scanning passes, this map resumes NON-linearly:
//! the next pass skips everything good and walks only over what is pending.
//!
//! Deliberate properties:
//! - Atomic write (same-directory temp + `fsync` + rename): a cut midway
//!   saving never corrupts the map, and never leaves a misleading `.tmp`.
//! - CRC32 at the end of the file: a truncated or altered map is refused on
//!   load, not half “fixed”.
//! - Two-way compatibility with ddrescue’s text mapfile
//!   (`import_text`/`export_text`): formats are data, and being able to
//!   continue a foreign rescue is the map’s reason to exist. Units and
//!   legend verified against ddrescue 1.29’s manual and code: positions in
//!   **bytes** (`0x…`, aligned to 512) and states `+` finished, `-` bad
//!   sector, `?` not attempted, `*` trimmed failed, `/` scraped failed
//!   (legend current since ddrescue 1.23; regrow’s export respects it:
//!   Good→`+`, Failed→`?`, Scraped→`/`). The own binary uses its own
//!   legend (`+ - ?`) and sector units.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use crate::catalog;

/// Magic bytes that identify regrow’s binary mapfile.
pub const MAP_MAGIC: &[u8; 8] = b"RGROWMP1";
/// Format version of the binary mapfile.
pub const MAP_VERSION: u32 = 1;
const SECTOR_BYTES: u64 = crate::source::SECTOR_SIZE as u64;

/// Status of a range of the domain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MapStatus {
    /// `+` read and copied with verification.
    Good,
    /// `-` failed, not yet retried (includes “not attempted”).
    Failed,
    /// `?` failed after exhausting its retries (in ddrescue: `/`).
    Scraped,
}

impl MapStatus {
    /// Legend of the own binary format (RGROWMP1).
    pub fn char(self) -> char {
        match self {
            MapStatus::Good => '+',
            MapStatus::Failed => '-',
            MapStatus::Scraped => '?',
        }
    }

    /// Parses a legend char of the own binary into a status (None if unknown).
    pub fn from_char(c: char) -> Option<MapStatus> {
        match c {
            '+' => Some(MapStatus::Good),
            '-' => Some(MapStatus::Failed),
            '?' => Some(MapStatus::Scraped),
            _ => None,
        }
    }

    /// ddrescue 1.23+ real legend (verified in its 1.29 manual): `+`
    /// finished, `-` bad sector, `?` not attempted, `*` trimmed failed, `/`
    /// scraped failed. What is pending for us (`? * -`) enters as Failed;
    /// `/` was already scraped: Scraped.
    pub fn from_ddrescue_char(c: char) -> Option<MapStatus> {
        match c {
            '+' => Some(MapStatus::Good),
            '-' | '?' | '*' => Some(MapStatus::Failed),
            '/' => Some(MapStatus::Scraped),
            _ => None,
        }
    }

    /// How each status is exported so ddrescue reads it without surprises.
    fn ddrescue_char(self) -> char {
        match self {
            MapStatus::Good => '+',
            MapStatus::Failed => '?',  // ddrescue lo vuelve a intentar
            MapStatus::Scraped => '/', // ddrescue lo vuelve a rascar
        }
    }

    fn byte(self) -> u8 {
        self.char() as u8
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
/// One run-length entry of the map: a span sharing one status and count.
pub struct MapEntry {
    /// First sector of the span.
    pub start: u64,
    /// Length of the span, in sectors.
    pub len: u64,
    /// Status applied to the whole span.
    pub status: MapStatus,
    /// Failed retries accumulated in this range (0..255).
    pub retries: u8,
}

/// Island: contiguous run of unfinished sectors (pending and scraped,
/// including unmapped gaps, which count as pending). `failed`/`scraped` count
/// sectors of each class inside the island; `retries_max` is the highest
/// retry among its entries (how hard the span has been hammered).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Island {
    /// First sector of the island.
    pub start: u64,
    /// Length of the island, in sectors.
    pub len: u64,
    /// Pending (Failed) sectors inside the island.
    pub failed: u64,
    /// Scraped sectors inside the island.
    pub scraped: u64,
    /// Highest retry count among the island’s entries.
    pub retries_max: u8,
}

/// Extends the island under construction if the segment is adjacent;
/// otherwise closes the current one and opens a new one. This is the
/// `damage_areas`−D-A1 union: here a `?` touching a `-` is part of the same island.
fn island_push(out: &mut Vec<Island>, cur: &mut Option<Island>, s: u64, l: u64, st: MapStatus, retries: u8) {
    if l == 0 {
        return;
    }
    match cur {
        Some(ref mut c) if c.start + c.len == s => {
            c.len += l;
            match st {
                MapStatus::Failed => c.failed += l,
                MapStatus::Scraped => c.scraped += l,
                MapStatus::Good => {}
            }
            c.retries_max = c.retries_max.max(retries);
        }
        _ => {
            if let Some(c) = cur.take() {
                out.push(c);
            }
            *cur = Some(Island {
                start: s,
                len: l,
                failed: if st == MapStatus::Failed { l } else { 0 },
                scraped: if st == MapStatus::Scraped { l } else { 0 },
                retries_max: retries,
            });
        }
    }
}

/// Domain map [0, sector_count). Only ranges with a known status are
/// stored; a gap between ranges equals `Failed` without retries.
#[derive(Debug, Clone)]
pub struct MapFile {
    /// Total sectors the map covers.
    pub sector_count: u64,
    entries: Vec<MapEntry>,
}

const ENTRY_BYTES: usize = 20; // start u64 + len u64 + status u8 + retries u8 + 2 reservado

impl MapFile {
    /// Fresh map over `sector_count` sectors: no entries, so the whole range is pending.
    pub fn new(sector_count: u64) -> Self {
        Self { sector_count, entries: Vec::new() }
    }

    /// The run-length entries, as stored.
    pub fn entries(&self) -> &[MapEntry] {
        &self.entries
    }

    /// Retries accumulated in the range containing `sector` (0 if the sector
    /// is unmapped). The surgical passes use it to note how many times a pending
    /// span has already failed.
    pub fn retries_at(&self, sector: u64) -> u8 {
        self.entries
            .iter()
            .find(|e| e.start <= sector && sector < e.start + e.len)
            .map(|e| e.retries)
            .unwrap_or(0)
    }

    /// Marks [start, start+len) with `status`, splitting existing ranges the
    /// new operation covers only halfway, and merging identical neighbors.
    /// `retries` is fixed for the resulting range.
    pub fn set(&mut self, start: u64, len: u64, status: MapStatus, retries: u8) {
        if len == 0 {
            return;
        }
        let a = start.min(self.sector_count);
        let b = (start + len).min(self.sector_count);
        if a >= b {
            return;
        }
        let mut out: Vec<MapEntry> = Vec::with_capacity(self.entries.len() + 2);
        for e in &self.entries {
            let ea = e.start;
            let eb = e.start + e.len;
            if eb <= a || ea >= b {
                out.push(*e);
                continue;
            }
            // Solapa: conservar los trozos fuera de [a,b).
            if ea < a {
                out.push(MapEntry { start: ea, len: a - ea, status: e.status, retries: e.retries });
            }
            if eb > b {
                out.push(MapEntry { start: b, len: eb - b, status: e.status, retries: e.retries });
            }
        }
        out.push(MapEntry { start: a, len: b - a, status, retries });
        out.sort_by_key(|e| e.start);
        // Fusionar vecinos contiguos con estado y reintentos iguales.
        let mut merged: Vec<MapEntry> = Vec::with_capacity(out.len());
        for e in out {
            match merged.last_mut() {
                Some(prev)
                    if prev.status == e.status
                        && prev.retries == e.retries
                        && prev.start + prev.len == e.start =>
                {
                    prev.len += e.len;
                }
                _ => merged.push(e),
            }
        }
        self.entries = merged;
    }

    /// Pending range (a gap or holding any of `wanted`) that starts at or
    /// after `from`, bounded by `to`. Returns the first find. A gap counts as
    /// pending only when `Failed` is requested; `Good` is never pending.
    pub fn next_pending(&self, from: u64, to: u64, wanted: &[MapStatus]) -> Option<(u64, u64)> {
        let mut pos = from.min(to);
        for e in &self.entries {
            if e.start + e.len <= pos {
                continue;
            }
            if e.start >= to {
                break;
            }
            if e.start > pos {
                // Hueco [pos, e.start): pendiente por defecto.
                if wanted.contains(&MapStatus::Failed) {
                    return Some((pos, e.start - pos));
                }
                pos = e.start;
            }
            if e.status != MapStatus::Good && wanted.contains(&e.status) {
                return Some((pos.max(e.start), e.start + e.len - pos.max(e.start)));
            }
            pos = (e.start + e.len).max(pos);
            if pos >= to {
                break;
            }
        }
        if pos < to && wanted.contains(&MapStatus::Failed) {
            return Some((pos, to - pos));
        }
        None
    }

    /// All pending ranges in [from, to) with the given statuses (the gaps
    /// count as `Failed`).
    pub fn pending_ranges(&self, from: u64, to: u64, wanted: &[MapStatus]) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut pos = from;
        while let Some((a, len)) = self.next_pending(pos, to, wanted) {
            if len == 0 {
                break;
            }
            out.push((a, len));
            pos = a + len;
        }
        out
    }

    /// `--requeue`: the scraped spans (`Scraped`, ddrescue’s `/`) go back to
    /// pending (`Failed`, retries to zero) so the full algorithm gives them
    /// another whole pass — useful when the medium changed since the last run
    /// (e.g. after a remap). Returns how many sectors went back to pending.
    pub fn requeue_scraped(&mut self) -> u64 {
        let mut n = 0u64;
        for e in &mut self.entries {
            if e.status == MapStatus::Scraped {
                e.status = MapStatus::Failed;
                e.retries = 0;
                n += e.len;
            }
        }
        n
    }

    /// Counts per status and total sectors still unmapped.
    pub fn stats(&self) -> (u64, u64, u64, u64) {
        let (mut good, mut failed, mut scraped) = (0u64, 0u64, 0u64);
        for e in &self.entries {
            match e.status {
                MapStatus::Good => good += e.len,
                MapStatus::Failed => failed += e.len,
                MapStatus::Scraped => scraped += e.len,
            }
        }
        let untried = self.sector_count.saturating_sub(good + failed + scraped);
        (good, failed, scraped, untried)
    }

    /// Map islands sorted by descending size (the big one first: it is the
    /// one that most deserves a window-pass). Groups contiguous non-good entries
    /// even when their status differs (neighbors merge, unlike `damage_areas`,
    /// which separates `-` from `?` by decision D-A1) and swallows the unmapped
    /// gaps.
    pub fn islands(&self) -> Vec<Island> {
        let mut out: Vec<Island> = Vec::new();
        let mut cur: Option<Island> = None;
        let mut pos = 0u64;
        for e in &self.entries {
            if e.start > pos {
                // hueco sin mapear: pendiente por definición
                island_push(&mut out, &mut cur, pos, e.start - pos, MapStatus::Failed, 0);
            }
            if e.status == MapStatus::Good {
                if let Some(c) = cur.take() {
                    out.push(c);
                }
            } else {
                island_push(&mut out, &mut cur, e.start, e.len, e.status, e.retries);
            }
            pos = e.start + e.len;
        }
        if pos < self.sector_count {
            island_push(&mut out, &mut cur, pos, self.sector_count - pos, MapStatus::Failed, 0);
        }
        if let Some(c) = cur.take() {
            out.push(c);
        }
        out.sort_by(|a, b| b.len.cmp(&a.len).then(a.start.cmp(&b.start)));
        out
    }

    // ------------------------------------------------ persistente binario ----

    /// Full binary encoding of the map: magic + version + header + entries + trailing CRC32.
    pub fn serialize(&self) -> Vec<u8> {
        let mut b: Vec<u8> = Vec::with_capacity(24 + self.entries.len() * ENTRY_BYTES + 4);
        b.extend_from_slice(MAP_MAGIC);
        b.extend_from_slice(&MAP_VERSION.to_le_bytes());
        b.extend_from_slice(&self.sector_count.to_le_bytes());
        b.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            b.extend_from_slice(&e.start.to_le_bytes());
            b.extend_from_slice(&e.len.to_le_bytes());
            b.push(e.status.byte());
            b.push(e.retries);
            b.extend_from_slice(&[0u8; 2]); // reservado, alineado
        }
        let crc = crc32(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        b
    }

    /// Atomic save: same-directory temp + `fsync` + rename.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)?;
            }
        }
        let tmp = tmp_sibling(path);
        {
            let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
            f.write_all(&self.serialize())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Loads a binary mapfile from disk. `Err` carries a localized message when
    /// the file cannot be read, is truncated, carries a foreign magic, a wrong
    /// version, or a bad CRC.
    pub fn load(path: &Path) -> Result<MapFile, String> {
        let bytes = fs::read(path).map_err(|e| catalog::tf("maps_cant_read", &[&(path.display()), &(e)]))?;
        if bytes.len() < 28 {
            return Err(catalog::t("map_truncated"));
        }
        if &bytes[0..8] != MAP_MAGIC {
            return Err(catalog::t("map_bad_magic"));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != MAP_VERSION {
            return Err(catalog::tf("map_version_bad", &[&(version), &(MAP_VERSION)]));
        }
        let body_crc_end = bytes.len() - 4;
        let stored = u32::from_le_bytes(bytes[body_crc_end..].try_into().unwrap());
        if crc32(&bytes[..body_crc_end]) != stored {
            return Err(catalog::t("map_crc_bad"));
        }
        let sector_count = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
        let n = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
        if 24 + n * ENTRY_BYTES + 4 != bytes.len() {
            return Err(catalog::t("map_entries_size_bad"));
        }
        let mut entries = Vec::with_capacity(n);
        let mut prev_end = 0u64;
        for i in 0..n {
            let o = 24 + i * ENTRY_BYTES;
            let start = u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap());
            let len = u64::from_le_bytes(bytes[o + 8..o + 16].try_into().unwrap());
            let status = MapStatus::from_char(bytes[o + 16] as char)
                .ok_or_else(|| catalog::tf("map_entry_status_bad", &[&(bytes[o + 16] as char)]))?;
            let retries = bytes[o + 17];
            if len == 0 || start >= sector_count || start + len > sector_count {
                return Err(catalog::t("map_range_out_domain"));
            }
            if start < prev_end {
                return Err(catalog::t("map_ranges_overlap"));
            }
            prev_end = start + len;
            entries.push(MapEntry { start, len, status, retries });
        }
        Ok(MapFile { sector_count, entries })
    }

    // ---------------------------------------------------- texto ddrescue ----

    /// Export to ddrescue’s text format: positions in BYTES (`0x…`) and the
    /// 1.23+ legend (`+`, `?`, `/`), so ddrescue and ddrescuelog read the map
    /// without reinterpreting anything. The retries stay only in the own
    /// binary.
    pub fn export_text(&self, path: &Path) -> io::Result<()> {
        let mut s = String::new();
        s.push_str("# Mapfile. Created by regrow\n");
        s.push_str("#      pos        size  status\n");
        for e in &self.entries {
            s.push_str(&format!(
                "0x{:08x}  0x{:08x}  {}\n",
                e.start * SECTOR_BYTES,
                e.len * SECTOR_BYTES,
                e.status.ddrescue_char()
            ));
        }
        fs::write(path, s.as_bytes())
    }

    /// Imports a text mapfile. The real domain is set by the origin
    /// (`sector_count`), not by the imported text. Accepts:
    /// - ddrescue 1.20+: byte positions (hex `0x…`, aligned to 512) and legend
    ///   `+ - ? * /`; ignores comments (even after a space), the status line and
    ///   any malformed row.
    /// - Own old exports (v0.1.0): sectors with a `# domain: … 512 B sectors`
    ///   header, detected by that mark.
    pub fn import_text(path: &Path, sector_count: u64) -> Result<MapFile, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| catalog::tf("maps_cant_read", &[&(path.display()), &(e)]))?;
        let legacy_sectors = text
            .lines()
            .any(|l| l.starts_with("# domain:") && l.contains("sectores de 512 B"));
        let mut mf = MapFile::new(sector_count);
        let mut loaded = 0usize;
        for line in text.lines() {
            // En ddrescue un '#' empieza comentario al inicio o a media línea.
            let line = match line.split_once('#') {
                Some((before, _)) => before,
                None => line,
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() != 3 {
                continue; // p. ej. la línea de estado `0x03730600 / 1`
            }
            let Ok(pos) = parse_hex(cols[0]) else { continue };
            let Ok(size) = parse_hex(cols[1]) else { continue };
            let (start, len) = if legacy_sectors {
                (pos, size)
            } else {
                // ddrescue escribe bytes; en disco siempre múltiplos de 512.
                if pos % SECTOR_BYTES != 0 || size % SECTOR_BYTES != 0 {
                    continue;
                }
                (pos / SECTOR_BYTES, size / SECTOR_BYTES)
            };
            let first = cols[2].chars().next().unwrap_or(' ');
            let parsed = if legacy_sectors {
                MapStatus::from_char(first)
            } else {
                MapStatus::from_ddrescue_char(first)
            };
            let Some(status) = parsed else { continue };
            if len == 0 || start >= sector_count {
                continue;
            }
            let len = len.min(sector_count - start);
            mf.set(start, len, status, 0);
            loaded += 1;
        }
        if loaded == 0 {
            return Err(catalog::t("map_text_no_ranges"));
        }
        Ok(mf)
    }
}

fn parse_hex(s: &str) -> Result<u64, String> {
    let h = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if h.is_empty() || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(catalog::tf("map_hex_bad", &[&(s)]));
    }
    u64::from_str_radix(h, 16).map_err(|_| catalog::tf("map_hex_range", &[&(s)]))
}

fn tmp_sibling(path: &Path) -> std::path::PathBuf {
    let mut name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "map".to_string());
    name.push_str(".tmp");
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join(name)
}

/// Table-free CRC32 (polynomial 0xEDB88320): enough for files of a few MB
/// and no dependencies.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = crc & 1;
            crc >>= 1;
            if mask != 0 {
                crc ^= 0xEDB8_8320;
            }
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("regrow_map_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn set_parte_y_fusiona_rangos() {
        let mut m = MapFile::new(1000);
        m.set(0, 100, MapStatus::Good, 0);
        m.set(50, 10, MapStatus::Failed, 0);
        let e = m.entries();
        assert_eq!(e.len(), 3);
        assert_eq!((e[0].start, e[0].len, e[0].status), (0, 50, MapStatus::Good));
        assert_eq!((e[1].start, e[1].len, e[1].status), (50, 10, MapStatus::Failed));
        assert_eq!((e[2].start, e[2].len, e[2].status), (60, 40, MapStatus::Good));
        // Vecinos idénticos se fusionan.
        m.set(50, 10, MapStatus::Good, 0);
        assert_eq!(m.entries().len(), 1);
        assert_eq!(m.entries()[0].len, 100);
    }

    #[test]
    fn requeue_devuelve_agotados_a_pendientes() {
        let mut m = MapFile::new(1000);
        m.set(0, 100, MapStatus::Good, 0);
        m.set(100, 1, MapStatus::Scraped, 3);
        m.set(500, 4, MapStatus::Scraped, 2);
        assert_eq!(m.requeue_scraped(), 5);
        let (_, failed, scraped, _) = m.stats();
        assert_eq!((failed, scraped), (5, 0));
        for e in m.entries().iter().filter(|e| e.status == MapStatus::Failed) {
            assert_eq!(e.retries, 0, "el reintento se reinicia al reencolar");
        }
        // Lo bueno no se toca.
        assert_eq!(m.stats().0, 100);
    }

    #[test]
    fn huecos_cuentan_como_pendientes() {
        let mut m = MapFile::new(1000);
        m.set(100, 100, MapStatus::Good, 0);
        let r = m.pending_ranges(0, 1000, &[MapStatus::Failed]);
        assert_eq!(r, vec![(0, 100), (200, 800)]);
        // Solo Good pedido: ningún pendiente.
        assert!(m.pending_ranges(0, 1000, &[MapStatus::Good]).is_empty());
    }

    #[test]
    fn next_pending_no_lineal() {
        let mut m = MapFile::new(1000);
        m.set(0, 400, MapStatus::Good, 0);
        m.set(400, 50, MapStatus::Scraped, 3);
        m.set(450, 550, MapStatus::Good, 0);
        let p = m.next_pending(0, 1000, &[MapStatus::Scraped, MapStatus::Failed]).unwrap();
        assert_eq!(p, (400, 50));
    }

    #[test]
    fn stats_separan_estados_y_huecos() {
        let mut m = MapFile::new(1000);
        m.set(0, 100, MapStatus::Good, 0);
        m.set(100, 20, MapStatus::Scraped, 2);
        let (g, f, s, u) = m.stats();
        assert_eq!((g, f, s, u), (100, 0, 20, 880));
    }

    #[test]
    fn roundtrip_binario_y_crc_detecta_corrupcion() {
        let dir = tmpdir("rt");
        let p = dir.join("a.map");
        let mut m = MapFile::new(5000);
        m.set(10, 90, MapStatus::Good, 0);
        m.set(100, 5, MapStatus::Scraped, 3);
        m.save(&p).unwrap();
        assert!(!tmp_sibling(&p).exists(), "no debe quedar residuo .tmp");
        let loaded = MapFile::load(&p).unwrap();
        assert_eq!(loaded.sector_count, 5000);
        assert_eq!(loaded.entries(), m.entries());

        // Corromper un byte del cuerpo ⇒ carga rechazada.
        let mut bytes = fs::read(&p).unwrap();
        bytes[26] ^= 0xFF;
        fs::write(&p, &bytes).unwrap();
        let err = MapFile::load(&p).unwrap_err();
        assert!(err.contains("CRC"), "{err}");

        // Versión futura ⇒ rechazo explícito, no lectura a medias.
        let mut bytes = fs::read(dir.join("x.map")).unwrap_or_default();
        if bytes.is_empty() {
            let mut m2 = MapFile::new(1);
            m2.set(0, 1, MapStatus::Good, 0);
            m2.save(&dir.join("x.map")).unwrap();
            bytes = fs::read(dir.join("x.map")).unwrap();
        }
        bytes[8] = 2; // versión 2
        fs::write(&p, &bytes).unwrap();
        let err = MapFile::load(&p).unwrap_err();
        assert!(err.contains("version"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_import_text_estilo_ddrescue() {
        let dir = tmpdir("txt");
        let mut m = MapFile::new(1 << 20);
        m.set(0, 0x01BE_8C00, MapStatus::Good, 0);
        m.set(0x01BE_8C00, 0x45400, MapStatus::Scraped, 3);
        m.set(0x01C2E000, 0x1000, MapStatus::Good, 0);
        let p = dir.join("map.txt");
        m.export_text(&p).unwrap();
        let imported = MapFile::import_text(&p, 1 << 20).unwrap();
        // El texto no guarda reintentos: mismo estado, retries 0.
        let mut expect = m.entries().to_vec();
        for e in &mut expect {
            e.retries = 0;
        }
        assert_eq!(imported.entries(), &expect[..]);

        // Aceptar el formato real de ddrescue 1.29: bytes alineados, leyenda
        // `+ - ? /`, línea de estado intercalada y comentarios.
        let raw = concat!(
            "# Mapfile. Created by GNU ddrescue version 1.29\n",
            "# Command line: ddrescue -d -a 10485760 /dev/sda5 img map\n",
            "# current_pos  current_status  current_pass\n",
            "0x03730600     /               1\n",
            "#      pos        size  status\n",
            "0x00000000  0x01BE8C00  +\n",
            "0x01BE8C00  0x00045400  -\n",
            "0x01C2F000  0x000C6200  ?\n",
            "0x01CF5200  0x00008000  /  # rascado y sigue malo\n",
        );
        fs::write(&p, raw).unwrap();
        let im = MapFile::import_text(&p, 1 << 30).unwrap();
        assert_eq!(im.entries().len(), 4);
        // Bytes → sectores: 0x01BE8C00 B = 57158 sectores de dominio bueno.
        assert_eq!(im.entries()[0].start, 0);
        assert_eq!(im.entries()[0].len, 0x01BE8C00 / SECTOR_BYTES);
        assert_eq!(im.entries()[1].start, 0x01BE8C00 / SECTOR_BYTES);
        assert_eq!(im.entries()[1].status, MapStatus::Failed);
        // `?` en ddrescue 1.23+ significa SIN INTENTAR: entra como pendiente.
        assert_eq!(im.entries()[2].status, MapStatus::Failed);
        // `/` fue rascado y sigue malo: Scraped.
        assert_eq!(im.entries()[3].status, MapStatus::Scraped);
        assert_eq!(im.entries()[3].len, 0x8000 / SECTOR_BYTES);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_format_propio_antiguo_por_sectores() {
        // Exportaciones de regrow 0.1.0 (sectores + leyenda propia): la marca
        // `# domain: … sectores de 512 B` las sigue leyendo bien.
        let dir = tmpdir("legacy");
        let p = dir.join("old.txt");
        fs::write(
            &p,
            concat!(
                "# Mapfile. Created by regrow\n",
                "# domain: 4096 sectores de 512 B\n",
                "#      start        size   #flags\n",
                "0000000000000000 0000000000000400 +\n",
                "0000000000000400 0000000000000100 ?\n",
                "0000000000000500 0000000000000100 -\n",
            ),
        )
        .unwrap();
        let im = MapFile::import_text(&p, 4096).unwrap();
        assert_eq!(im.entries()[1].status, MapStatus::Scraped);
        assert_eq!(im.entries()[1].start, 0x400);
        assert_eq!(im.entries()[2].status, MapStatus::Failed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crc32_vector_conocido() {
        // Vector canónico: "123456789" -> 0xCBF43926.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    /// `retries_at` lee los reintentos del rango que contiene el sector
    /// (0 si está sin mapear): lo usa la pasada quirúrgica para contabilizar
    /// cuántas veces un tramo pendiente ha fracasado.
    #[test]
    fn retries_at_lee_el_rango_contenedor() {
        let mut m = MapFile::new(100);
        m.set(10, 20, MapStatus::Failed, 3);
        m.set(60, 5, MapStatus::Good, 0);
        assert_eq!(m.retries_at(10), 3);
        assert_eq!(m.retries_at(29), 3);
        assert_eq!(m.retries_at(30), 0); // fuera del rango: sin mapear
        assert_eq!(m.retries_at(60), 0);
        assert_eq!(m.retries_at(999), 0);
    }

    // ---- islotes (pantalla M17) ------------------------------------------------

    #[test]
    fn islas_vacío_sin_daño_y_una_cuando_el_mapa_entero_está_mal() {
        let mut sano = MapFile::new(100);
        sano.set(0, 100, MapStatus::Good, 0);
        assert!(sano.islands().is_empty(), "mapa sano: ningún islote");
        // Sin entradas: los huecos valen por pendientes ⇒ un islote = mapa completo.
        let todo = MapFile::new(100);
        let v = todo.islands();
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!((v[0].start, v[0].len, v[0].failed), (0, 100, 100));
        // Dominio vacío: nada que agrupar.
        assert!(MapFile::new(0).islands().is_empty());
    }

    #[test]
    fn islas_fusionan_adyacentes_de_estado_distinto_y_se_cortan_en_lo_bueno() {
        let mut m = MapFile::new(100);
        m.set(0, 10, MapStatus::Failed, 1);
        m.set(10, 5, MapStatus::Scraped, 3); // limítrofe con estado distinto: mismo islote
        m.set(15, 10, MapStatus::Good, 0); // corte honesto
        m.set(30, 5, MapStatus::Failed, 0);
        m.set(35, 65, MapStatus::Good, 0); // y el mapa termina en terreno sano
        let v = m.islands();
        assert_eq!(v.len(), 2, "{v:?}");
        assert_eq!((v[0].start, v[0].len), (0, 15));
        assert_eq!((v[0].failed, v[0].scraped, v[0].retries_max), (10, 5, 3));
        // El segundo se traga el hueco 25..30 (hueco = pendiente por definición).
        assert_eq!((v[1].start, v[1].len), (25, 10));
        assert_eq!((v[1].failed, v[1].scraped), (10, 0));
    }

    #[test]
    fn islas_ordenados_por_tamaño_decreciente() {
        // Terreno sano separa los tres islotes; el dominio termina sano.
        let mut m = MapFile::new(1000);
        m.set(0, 100, MapStatus::Failed, 0);
        m.set(400, 50, MapStatus::Scraped, 4);
        m.set(900, 10, MapStatus::Scraped, 2);
        m.set(100, 300, MapStatus::Good, 0);
        m.set(450, 450, MapStatus::Good, 0);
        m.set(910, 90, MapStatus::Good, 0);
        let v = m.islands();
        let lens: Vec<u64> = v.iter().map(|i| i.len).collect();
        assert_eq!(lens, vec![100, 50, 10], "el islote grande manda: {v:?}");
        assert_eq!(v[2].retries_max, 2);
    }
}
