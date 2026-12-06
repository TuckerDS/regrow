// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 TuckerDS
//! Capa lógica de SOLO LECTURA de regrow (`regrow fs`): firmas y geometría
//! de los sistemas de archivos, tablas MBR/GPT y el layout NTFS derivable
//! del BPB — todo derivado de las especificaciones públicas (MBR/GPT del
//! estándar UEFI, BPB NTFS/FAT) sin montar nada y sin escribir jamás.
//!
//! El mapa de sectores manda: el estado de una estructura se consulta en el
//! mapfile, no se deduce de que la lectura «funcione».

use crate::mapfile::{crc32, MapFile, MapStatus};
use crate::source::{FileImage, RawDisk, SectorSource, SECTOR_SIZE};
use crate::catalog;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

// ------------------------------------------------------------------ firmas ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootKind {
    Ntfs,
    Fat32,
    Fat16,
    ExFat,
    Unknown,
}

/// Firma del sector de arranque (sector 0 del dominio o de una partición).
pub fn detect_boot(s0: &[u8]) -> BootKind {
    if s0.len() < 512 {
        return BootKind::Unknown;
    }
    if s0[3..11] == *b"NTFS    " {
        return BootKind::Ntfs;
    }
    if s0[3..11] == *b"EXFAT   " {
        return BootKind::ExFat;
    }
    if s0[82..90] == *b"FAT32   " {
        return BootKind::Fat32;
    }
    if s0[54..62] == *b"FAT16   " {
        return BootKind::Fat16;
    }
    BootKind::Unknown
}

pub fn has_boot_marker(s0: &[u8]) -> bool {
    s0.len() >= 512 && s0[510] == 0x55 && s0[511] == 0xAA
}

// ------------------------------------------------------------------- MBR -----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MbrEntry {
    pub bootable: bool,
    /// Tipo de partición (0x00 vacía, 0xEE GPT protector, 0x07 NTFS/FAT…).
    pub kind: u8,
    pub start_lba: u64,
    pub sectors: u64,
}

pub struct Mbr {
    pub entries: [MbrEntry; 4],
}

impl Mbr {
    /// Parsea la tabla de particiones del sector 0. Un MBR es válido si lleva
    /// la marca 0x55AA; las entradas se leen siempre (algunos medios legítimos
    /// carecen de marca pero tienen tabla).
    pub fn parse(s0: &[u8]) -> Option<Mbr> {
        if s0.len() < 512 {
            return None;
        }
        let mut entries = [MbrEntry { bootable: false, kind: 0, start_lba: 0, sectors: 0 }; 4];
        for i in 0..4 {
            let e = &s0[446 + i * 16..462 + i * 16];
            entries[i] = MbrEntry {
                bootable: e[0] == 0x80,
                kind: e[4],
                start_lba: u32::from_le_bytes(e[8..12].try_into().unwrap()) as u64,
                sectors: u32::from_le_bytes(e[12..16].try_into().unwrap()) as u64,
            };
        }
        if !has_boot_marker(s0) {
            // Sin marca: solo se ofrece la tabla si hay entradas con sectores.
            if entries.iter().all(|e| e.sectors == 0) {
                return None;
            }
        }
        Some(Mbr { entries })
    }

    pub fn is_gpt_protective(&self) -> bool {
        self.entries.iter().any(|e| e.kind == 0xEE && e.sectors > 0)
    }
}

// ------------------------------------------------------------------- GPT -----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GptPartition {
    pub type_guid: String,
    pub unique_guid: String,
    pub name: String,
    pub start_lba: u64,
    pub end_lba: u64,
    pub attrs: u64,
}

#[derive(Debug, Clone)]
pub struct Gpt {
    pub my_lba: u64,
    pub alternate_lba: u64,
    pub first_usable: u64,
    pub last_usable: u64,
    pub entries_lba: u64,
    pub partitions: Vec<GptPartition>,
    /// CRC del header verificado (campo de CRC puesto a 0 durante el cálculo).
    pub header_crc_ok: bool,
    /// CRC del array de entradas verificado.
    pub entries_crc_ok: bool,
    /// Nº de entradas declarado vs. usable según `entry_size`.
    pub entries_declared: u32,
    /// Tamaño de entrada declarado (≥128): dice cuántos bytes — y por tanto
    /// cuántos sectores — ocupa el array en este dominio.
    #[allow(dead_code)] // consumido por array_sectors; la localización lo ejercita en C4 (spec 008)
    pub entry_size: u32,
}

fn guid_string(b: &[u8]) -> String {
    // Mezcla canónica: los tres primeros grupos en little endian, el resto en big endian.
    let a = u32::from_le_bytes(b[0..4].try_into().unwrap());
    let c = u16::from_le_bytes(b[4..6].try_into().unwrap());
    let d = u16::from_le_bytes(b[6..8].try_into().unwrap());
    format!(
        "{a:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        c, d, b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn utf16_name(b: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    while i + 1 < b.len() {
        let u = u16::from_le_bytes([b[i], b[i + 1]]);
        if u == 0 {
            break;
        }
        out.push(char::from_u32(u as u32).unwrap_or('?'));
        i += 2;
    }
    out
}

/// Valida una cabecera GPT (leída en su LBA) y su array de entradas.
/// `header` son ≥92 bytes del LBA de la cabecera; `entries` el array completo
/// (`num_entries × entry_size`).
pub fn parse_gpt(header: &[u8], entries: &[u8]) -> Option<Gpt> {
    if header.len() < 92 || &header[0..8] != b"EFI PART" {
        return None;
    }
    // Layout canónico: firma 0..8, revisión 8..12, tamaño 12..16, CRC header
    // 16..20, reservado 20..24, my_lba 24..32, alternate 32..40, primero
    // utilizable 40..48, último 48..56, GUID disco 56..72, entradas LBA
    // 72..80, nº entradas 80..84, tamaño entrada 84..88, CRC array 88..92.
    let hdr_size = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
    if hdr_size < 92 {
        return None;
    }
    let stored_hdr_crc = u32::from_le_bytes(header[16..20].try_into().unwrap());
    let mut copy = header[..hdr_size.min(header.len())].to_vec();
    copy[16..20].copy_from_slice(&[0u8; 4]);
    let header_crc_ok = crc32(&copy) == stored_hdr_crc;

    let my_lba = u64::from_le_bytes(header[24..32].try_into().unwrap());
    let alternate_lba = u64::from_le_bytes(header[32..40].try_into().unwrap());
    let first_usable = u64::from_le_bytes(header[40..48].try_into().unwrap());
    let last_usable = u64::from_le_bytes(header[48..56].try_into().unwrap());
    let entries_lba = u64::from_le_bytes(header[72..80].try_into().unwrap());
    let num_entries = u32::from_le_bytes(header[80..84].try_into().unwrap());
    let entry_size = u32::from_le_bytes(header[84..88].try_into().unwrap());
    let stored_arr_crc = u32::from_le_bytes(header[88..92].try_into().unwrap());
    if entry_size < 128 {
        return None;
    }
    let avail = entries.len() / entry_size as usize;
    let n = num_entries.min(avail as u32);
    let entries_crc_ok = crc32(&entries[..n as usize * entry_size as usize]) == stored_arr_crc;

    let mut partitions = Vec::new();
    for i in 0..n as usize {
        let e = &entries[i * entry_size as usize..(i + 1) * entry_size as usize];
        if e[0..16] == [0u8; 16] {
            continue; // entrada vacía
        }
        // Layout de entrada: type_guid 0..16, unique_guid 16..32,
        // start_lba 32..40, end_lba 40..48, attrs 48..56, nombre UTF-16 56..128.
        partitions.push(GptPartition {
            type_guid: guid_string(&e[0..16]),
            unique_guid: guid_string(&e[16..32]),
            name: utf16_name(&e[56..128]),
            start_lba: u64::from_le_bytes(e[32..40].try_into().unwrap()),
            end_lba: u64::from_le_bytes(e[40..48].try_into().unwrap()),
            attrs: u64::from_le_bytes(e[48..56].try_into().unwrap()),
        });
    }
    Some(Gpt {
        my_lba,
        alternate_lba,
        first_usable,
        last_usable,
        entries_lba,
        partitions,
        header_crc_ok,
        entries_crc_ok,
        entries_declared: num_entries,
        entry_size,
    })
}

// ---- Localización de estructuras (T6, spec 008) ---------------------------
// Saber DÓNDE vive cada estructura reparable antes de leerla o escribirla.
// Todo lo que sale de aquí está dicho por el medio: la cabecera GPT parseada
// (su `my_lba`, su `alternate_lba`, dónde colocó su array y cuántos bytes
// declaró), la entrada de partición y el offset que el propio BPB sano
// declara para su respaldo. Lo que el dominio no alcanza o nadie declaró se
// devuelve `None` y se nombra en `beyond_domain`: sobre eso no se escribe.

/// Cómo se localiza el respaldo del arranque dentro del volumen.
#[allow(dead_code)] // consumido por structure_lbas, que run_fix usará en C4 (spec 008)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootBackupRule {
    /// NTFS: último sector del volumen, o sea el último sector de la partición.
    LastSectorOfVolume,
    /// FAT32: offset declarado por un BPB sano (el habitual `+6`).
    DeclaredOffset(u64),
}

/// Los LBAs de cada estructura, en LBAs absolutos del dominio. Un `None` es
/// un hecho declarado («este dominio no llega» / «nadie lo declaró»), jamás
/// una posición supuesta.
#[allow(dead_code)] // consumido por run_fix en C4 (spec 008); hasta entonces solo lo ejercitan los tests
#[derive(Debug, Clone, Default)]
pub struct StructureLbas {
    pub protective_mbr: Option<u64>,
    pub gpt_primary_header: Option<u64>,
    /// Primer y último sector del array primario (inclusive).
    pub gpt_primary_array: Option<(u64, u64)>,
    pub gpt_backup_header: Option<u64>,
    pub gpt_backup_array: Option<(u64, u64)>,
    /// Arranque de la partición = LBA 0 de su volumen.
    pub boot: Option<u64>,
    pub boot_backup: Option<u64>,
    /// Qué piezas quedaron fuera del dominio computado (o no están declaradas).
    pub beyond_domain: Vec<String>,
}

#[allow(dead_code)] // consumido por structure_lbas, que run_fix usará en C4
impl StructureLbas {
    /// Un LBA solo es localizable si el dominio lo alcanza.
    fn within_domain(&mut self, name: &str, lba: u64, domain_sectors: u64) -> Option<u64> {
        if lba < domain_sectors {
            Some(lba)
        } else {
            self.beyond_domain.push(name.to_string());
            None
        }
    }

    fn within_domain_span(&mut self, name: &str, span: (u64, u64), domain_sectors: u64) -> Option<(u64, u64)> {
        if span.1 < domain_sectors {
            Some(span)
        } else {
            self.beyond_domain.push(name.to_string());
            None
        }
    }
}

/// Sectores que ocupa un array de entradas declarado: `declared × entry_size`
/// bytes, redondeado hacia arriba al tamaño de sector del dominio.
#[allow(dead_code)] // consumido por structure_lbas, que run_fix usará en C4
fn array_sectors(g: &Gpt, sector_size: usize) -> Option<u64> {
    if sector_size == 0 {
        return None;
    }
    let bytes = g.entries_declared as u64 * g.entry_size as u64;
    Some(bytes.div_ceil(sector_size as u64).max(1))
}

/// Localiza las estructuras reparable: protective MBR, las dos cabeceras GPT
/// con sus arrays, y el par arranque↔respaldo de la partición.
///
/// `primary`/`backup` son las cabeceras ya parseadas de cada copia (la que
/// falló se pasa `None`); cuando falta una, su posición la dice la contraparte
/// sana por el `alternate_lba` que ella misma declaró, y la colocación de su
/// array es la canónica respecto a ese header. `part` es la entrada de
/// partición cuya geometría se respeta; `boot_rule` es la regla del sistema de
/// archivos detectado, no una suposición.
#[allow(dead_code)] // consumido por run_fix en C4 (spec 008)
pub fn structure_lbas(
    domain_sectors: u64,
    sector_size: usize,
    primary: Option<&Gpt>,
    backup: Option<&Gpt>,
    part: Option<&GptPartition>,
    boot_rule: BootBackupRule,
) -> StructureLbas {
    let mut out = StructureLbas::default();
    if sector_size == 0 {
        // Sin tamaño de sector declarado no se puede saber cuántos sectores
        // ocupa un array: se declara y se deja de localizar, nada se supone.
        out.beyond_domain.push("sector_size".to_string());
    }
    let mbr = out.within_domain("protective_mbr", 0, domain_sectors);
    out.protective_mbr = mbr;

    // Cabeceras: lo que cada copia declara; la que falta la ubica su
    // contraparte sana (el `alternate_lba` que ella declaró es un hecho).
    let ph_raw = primary.map(|g| g.my_lba).or_else(|| backup.map(|g| g.alternate_lba));
    let bh_raw = backup.map(|g| g.my_lba).or_else(|| primary.map(|g| g.alternate_lba));
    let ph = match ph_raw {
        Some(l) => out.within_domain("gpt_primary_header", l, domain_sectors),
        None => None,
    };
    let bh = match bh_raw {
        Some(l) => out.within_domain("gpt_backup_header", l, domain_sectors),
        None => None,
    };
    out.gpt_primary_header = ph;
    out.gpt_backup_header = bh;

    // Arrays: la longitud en bytes la declaró una copia sana (ambas copias
    // prometen el mismo array). Si la copia está caída, colocación canónica
    // respecto al header: el primario tras su header; el backup termina justo
    // antes del suyo.
    let secs = primary.or(backup).and_then(|g| array_sectors(g, sector_size));
    if let Some(g) = primary {
        let kept = secs.map(|s| (g.entries_lba, g.entries_lba + s - 1));
        match kept {
            Some(span) => {
                let kept = out.within_domain_span("gpt_primary_array", span, domain_sectors);
                out.gpt_primary_array = kept;
            }
            None => out.beyond_domain.push("gpt_primary_array".to_string()),
        }
    } else if let (Some(h), Some(s)) = (ph_raw, secs) {
        let span = (h + 1, h + s);
        let kept = out.within_domain_span("gpt_primary_array", span, domain_sectors);
        out.gpt_primary_array = kept;
    } else if ph_raw.is_some() {
        out.beyond_domain.push("gpt_primary_array".to_string());
    }

    if let Some(g) = backup {
        let declared = secs.map(|s| (g.entries_lba, g.entries_lba + s - 1));
        match declared {
            Some(span) => {
                let kept = out.within_domain_span("gpt_backup_array", span, domain_sectors);
                out.gpt_backup_array = kept;
            }
            None => out.beyond_domain.push("gpt_backup_array".to_string()),
        }
    } else if let (Some(h), Some(s)) = (bh_raw, secs) {
        if h >= s {
            let span = (h - s, h - 1);
            let kept = out.within_domain_span("gpt_backup_array", span, domain_sectors);
            out.gpt_backup_array = kept;
        } else {
            out.beyond_domain.push("gpt_backup_array".to_string());
        }
    } else if bh_raw.is_some() {
        out.beyond_domain.push("gpt_backup_array".to_string());
    }

    // El par de arranque de la partición.
    if let Some(p) = part {
        if p.start_lba <= p.end_lba {
            let base = out.within_domain("boot", p.start_lba, domain_sectors);
            out.boot = base;
            let at = match boot_rule {
                BootBackupRule::LastSectorOfVolume => Some(p.end_lba),
                BootBackupRule::DeclaredOffset(o) => {
                    if o == 0 || p.start_lba.saturating_add(o) > p.end_lba {
                        None // declarado fuera del volumen: no se escribe a ciegas
                    } else {
                        Some(p.start_lba + o)
                    }
                }
            };
            match at {
                Some(l) => {
                    let kept = out.within_domain("boot_backup", l, domain_sectors);
                    out.boot_backup = kept;
                }
                None => out.beyond_domain.push("boot_backup".to_string()),
            }
        } else {
            out.beyond_domain.push("boot".to_string());
            out.beyond_domain.push("boot_backup".to_string());
        }
    }
    out
}

// ------------------------------------------------------------- BPB NTFS ------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NtfsBpb {
    pub sector_size: usize,
    pub sectors_per_cluster: u32,
    /// Nº de sectores declarados en el BPB (`sectors_nbr`). El volumen real
    /// ocupa `sectors_nbr + 1` sectores: el último es el arranque de respaldo.
    pub sectors_nbr: u64,
    pub mft_lcn: u64,
    pub mftmirr_lcn: u64,
    pub clusters_per_mft_record: i8,
    pub clusters_per_index_record: i8,
    /// Tamaño de registro MFT en bytes (regla: >0 n×cluster; <0 2^|n|).
    pub mft_record_size: usize,
    // derivados:
    pub cluster_size: usize,
    pub mft_sector: u64,
    pub mftmirr_sector: u64,
    /// Sector del arranque de respaldo (último sector del volumen).
    pub backup_boot_sector: u64,
    /// Nº de clusters del volumen (topado por `sectors_nbr / spc`).
    pub cluster_count: u64,
}

pub fn parse_ntfs_bpb(s0: &[u8]) -> Option<NtfsBpb> {
    if s0.len() < 512 || s0[3..7] != *b"NTFS" || !has_boot_marker(s0) {
        return None;
    }
    // Coherencia estructural (criterio clásico de validación): campos FAT a
    // cero y `reserved` 0. Los campos propios de NTFS empiezan en 0x28.
    if s0[14] != 0
        || s0[15] != 0
        || s0[16] != 0
        || s0[17] != 0
        || s0[18] != 0
        || s0[19] != 0
        || s0[20] != 0
        || s0[22] != 0
        || s0[23] != 0
        || s0[32] != 0
        || s0[33] != 0
        || s0[34] != 0
        || s0[35] != 0
    {
        return None;
    }
    let sector_size = u16::from_le_bytes(s0[11..13].try_into().unwrap()) as usize;
    let spc = s0[13];
    if spc.count_ones() != 1 || !(1..=128).contains(&spc) {
        return None;
    }
    // sectors_nbr u64 @0x28 (40 decimal): boot real = 954.095.615, backup
    // boot = último sector del volumen.
    let sectors_nbr = u64::from_le_bytes(s0[40..48].try_into().unwrap());
    if sectors_nbr == 0 {
        return None;
    }
    // offsets del BPB NTFS según la ficha canónica, confirmados byte a byte
    // con el boot sector real de la imagen: sectors_nbr u64 @0x28,
    // mft_lcn u64 @0x30 (786432), mftmirr_lcn u64 @0x38 (cluster 2 → sector
    // 16), cpr i8 @0x40 (−10), serial @0x48, checksum @0x50.
    let mft_lcn = u64::from_le_bytes(s0[0x30..0x38].try_into().unwrap());
    let mftmirr_lcn = u64::from_le_bytes(s0[0x38..0x40].try_into().unwrap());
    let cpr = s0[0x40] as i8;
    if cpr == 0 {
        return None;
    }
    let cpi = s0[0x44] as i8;
    let spc = spc as u32;
    let cluster_size = spc as usize * sector_size;
    let mft_record_size = if cpr < 0 {
        1usize << cpr.unsigned_abs()
    } else {
        cpr as usize * cluster_size
    };
    Some(NtfsBpb {
        sector_size,
        sectors_per_cluster: spc,
        sectors_nbr,
        mft_lcn,
        mftmirr_lcn,
        clusters_per_mft_record: cpr,
        clusters_per_index_record: cpi,
        mft_record_size,
        cluster_size,
        mft_sector: mft_lcn * spc as u64,
        mftmirr_sector: mftmirr_lcn * spc as u64,
        backup_boot_sector: sectors_nbr,
        cluster_count: sectors_nbr / spc as u64,
    })
}

/// Fallback sin BPB legible: con dos registros MFT espejo encontrados en
/// sectores `sa` y `sb` con LCN conocidos `la` y `lb` (primer run de cada
/// atributo $DATA residente), la fórmula estándar `spc = Δsector / Δlcn`,
/// aceptando solo potencias de 2.
pub fn derive_spc_from_mft_pair(sa: u64, la: u64, sb: u64, lb: u64) -> Option<u32> {
    let ds = sa.abs_diff(sb);
    let dl = la.abs_diff(lb);
    if dl == 0 || ds == 0 || !ds.is_multiple_of(dl) {
        return None;
    }
    let spc = ds / dl;
    if spc > 128 || spc.count_ones() != 1 {
        return None;
    }
    Some(spc as u32)
}

// ------------------------------------------------------------- BPB FAT32 -----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fat32Bpb {
    pub sector_size: usize,
    pub sectors_per_cluster: u32,
    pub reserved_sectors: u32,
    pub num_fats: u32,
    pub fat_size: u32,
    pub root_cluster: u32,
    pub fsinfo_sector: u32,
    pub backup_boot_offset: u32,
    pub total_sectors: u64,
    /// Primer sector de datos (reservados + tablas FAT).
    pub data_start: u64,
}

pub fn parse_fat32_bpb(s0: &[u8]) -> Option<Fat32Bpb> {
    if s0.len() < 512 || s0[82..90] != *b"FAT32   " || !has_boot_marker(s0) {
        return None;
    }
    let sector_size = u16::from_le_bytes(s0[11..13].try_into().unwrap()) as usize;
    let spc = s0[13];
    if spc.count_ones() != 1 || !(1..=128).contains(&spc) {
        return None;
    }
    // Un BPB FAT32 auténtico tiene vacíos los campos FAT16: raíz (17..19),
    // sectores de 16 bits (19..21 puede usarse, pero 22..24 debe ser 0) y
    // el contador grande de 32 bits en 32..36 suele ser 0 si el tamaño vive
    // en `total_sectors32` (32..36) — se acepta cualquiera de los dos.
    if s0[17] != 0 || s0[18] != 0 || s0[22] != 0 || s0[23] != 0 {
        return None;
    }
    let reserved = u16::from_le_bytes(s0[14..16].try_into().unwrap()) as u32;
    let num_fats = s0[16];
    if num_fats == 0 {
        return None;
    }
    let total_small = u16::from_le_bytes(s0[19..21].try_into().unwrap()) as u64;
    let total_big = u32::from_le_bytes(s0[32..36].try_into().unwrap()) as u64;
    let total_sectors = if total_big != 0 { total_big } else { total_small };
    if total_sectors == 0 {
        return None;
    }
    let fat_size = u32::from_le_bytes(s0[36..40].try_into().unwrap());
    if fat_size == 0 {
        return None;
    }
    let root_cluster = u32::from_le_bytes(s0[44..48].try_into().unwrap());
    let fsinfo = u16::from_le_bytes(s0[48..50].try_into().unwrap()) as u32;
    let backup = u16::from_le_bytes(s0[50..52].try_into().unwrap()) as u32;
    Some(Fat32Bpb {
        sector_size,
        sectors_per_cluster: spc as u32,
        reserved_sectors: reserved,
        num_fats: num_fats as u32,
        fat_size,
        root_cluster,
        fsinfo_sector: fsinfo,
        backup_boot_offset: backup,
        total_sectors,
        data_start: reserved as u64 + num_fats as u64 * fat_size as u64,
    })
}

// ------------------------------------------------------- caminante FAT32 --

/// Entrada de un directorio FAT32 con su cadena de clústeres resuelta.
#[derive(Debug)]
pub struct FatEntry {
    pub name: String,
    pub parent: Option<usize>,
    pub is_directory: bool,
    /// Primer byte 0xE5: se señala como borrada; el nombre jamás se toca
    /// (candado de nombrado).
    pub deleted: bool,
    pub size: u64,
    pub first_cluster: u32,
    pub clusters: Vec<u32>,
    /// La cadena terminó por un motivo distinto de fin-de-cadena (clúster
    /// defectuoso, fuera de rango, bucle o lectura fallida). Se declara,
    /// nada se inventa.
    pub chain_broken: bool,
    /// Tramos físicos de sectores (clústeres ordenados y contiguos fusionados).
    pub runs: Vec<(u64, u64)>,
    pub map_status: String,
}

#[derive(Debug)]
pub struct FatWalk {
    pub entries: Vec<FatEntry>,
    pub dir_clusters_read: u64,
    pub chain_warnings: u32,
    pub read_warnings: u32,
    pub truncated: bool,
}

fn fat_cluster_sector(bpb: &Fat32Bpb, c: u32) -> u64 {
    bpb.data_start.saturating_add((c as u64 - 2).saturating_mul(bpb.sectors_per_cluster as u64))
}

/// Lector diferido de la tabla FAT: solo toca el sector que lee (una FAT de
/// gigas no se carga entera en memoria).
struct FatCache {
    sector: u64,
    buf: Vec<u8>,
}

impl FatCache {
    fn new() -> Self {
        FatCache {
            sector: u64::MAX,
            buf: vec![0u8; 512],
        }
    }
    fn get(
        &mut self,
        src: &mut dyn SectorSource,
        fat_start: u64,
        fat_sectors: u64,
        idx: u32,
    ) -> Option<u32> {
        let byte = (idx as u64) * 4;
        let sec = fat_start.checked_add(byte / 512)?;
        if sec >= fat_start.saturating_add(fat_sectors) {
            return None;
        }
        if sec != self.sector {
            if src.read_chunk(sec, 1, &mut self.buf).is_err() {
                self.sector = u64::MAX;
                return None;
            }
            self.sector = sec;
        }
        let off = (byte % 512) as usize;
        Some(u32::from_le_bytes(self.buf[off..off + 4].try_into().unwrap()))
    }
}

/// Cadena de clústeres: para en fin-de-cadena (0x0FFF_FFF8..=0x0FFF_FFFF);
/// bucles, clústeres defectuosos (0x0FFF_FFF7), fuera de rango o lecturas
/// fallidas cortan la cadena y quedan declarados con la bandera.
fn fat_chain(
    src: &mut dyn SectorSource,
    cache: &mut FatCache,
    bpb: &Fat32Bpb,
    max_excl: u32,
    start: u32,
) -> (Vec<u32>, bool) {
    let mut out: Vec<u32> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cur = start;
    loop {
        if cur < 2 || cur >= max_excl {
            // sin clúster (válido) o fuera de rango tras un inicio válido
            let broken = !out.is_empty();
            return (out, broken);
        }
        if !seen.insert(cur) {
            return (out, true); // bucle: se corta, el duplicado no entra
        }
        out.push(cur);
        let v = match cache.get(src, bpb.reserved_sectors as u64, bpb.fat_size as u64, cur) {
            Some(v) => v,
            None => return (out, true),
        };
        if (0x0FFF_FFF8..=0x0FFF_FFFF).contains(&v) {
            return (out, false); // fin de cadena
        }
        if v == 0x0FFF_FFF7 || v < 2 || v >= max_excl {
            return (out, true); // clúster defectuoso o fuera de rango
        }
        cur = v;
    }
}

fn fat_short_name(raw: &[u8]) -> String {
    let base: String = raw[0..8]
        .iter()
        .take_while(|&&b| b != b' ')
        .map(|&b| b as char)
        .collect();
    let ext: String = raw[8..11]
        .iter()
        .take_while(|&&b| b != b' ')
        .map(|&b| b as char)
        .collect();
    if ext.is_empty() {
        base
    } else if base.is_empty() {
        format!(".{ext}")
    } else {
        format!("{base}.{ext}")
    }
}

/// Acumula una entrada LFN (attr 0x0F): 13 unidades UTF-16 en los huecos
/// canónicos del registro; secuencia rota ⇒ se reinicia, no se reordena.
fn collect_lfn(e: &[u8], lfn: &mut Vec<u16>, expect_seq: &mut u8) {
    let seq = e[0] & 0x3F;
    if seq != *expect_seq {
        lfn.clear();
        if seq != 1 {
            *expect_seq = 1;
            return;
        }
    }
    *expect_seq = expect_seq.saturating_add(1);
    const SLOTS: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    for off in SLOTS {
        let u = u16::from_le_bytes([e[off], e[off + 1]]);
        if u == 0 {
            *expect_seq = 1; // terminador: nombre completo
            return;
        }
        if u == 0xFFFF {
            break; // relleno
        }
        lfn.push(u);
    }
}

fn fat_lfn_name(lfn: &[u16]) -> String {
    String::from_utf16_lossy(lfn)
}

/// Tramos físicos de una cadena: sectores ordenados, contiguos fusionados.
fn fat_runs(bpb: &Fat32Bpb, clusters: &[u32]) -> Vec<(u64, u64)> {
    let spc = bpb.sectors_per_cluster as u64;
    let mut secs: Vec<u64> = clusters.iter().map(|&c| fat_cluster_sector(bpb, c)).collect();
    secs.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for s in secs {
        if let Some(last) = out.last_mut() {
            if last.0.saturating_add(last.1) == s {
                last.1 += spc;
                continue;
            }
        }
        out.push((s, spc));
    }
    out
}

/// Recorrido de directorios FAT32 desde la raíz, en anchura, resolviendo las
/// cadenas en la FAT. Las entradas borradas (0xE5) se listan marcadas con su
/// nombre intacto; "."/".." y la etiqueta de volumen no son ficheros.
pub fn walk_fat_with_map(
    src: &mut dyn SectorSource,
    bpb: &Fat32Bpb,
    map: Option<&MapFile>,
    max_entries: usize,
) -> Result<FatWalk, String> {
    let spc = bpb.sectors_per_cluster as u64;
    let data_sectors = bpb.total_sectors.saturating_sub(bpb.data_start);
    if spc == 0 || data_sectors < spc {
        return Err(catalog::t("fs_fat_no_data"));
    }
    let max_excl = 2 + (data_sectors / spc) as u32;
    if bpb.root_cluster < 2 || bpb.root_cluster >= max_excl {
        return Err(catalog::tf("fs_fat_root_bad", &[&(bpb.root_cluster)]));
    }
    let mut w = FatWalk {
        entries: Vec::new(),
        dir_clusters_read: 0,
        chain_warnings: 0,
        read_warnings: 0,
        truncated: false,
    };
    let mut cache = FatCache::new();
    let mut queue: std::collections::VecDeque<(u32, Option<usize>)> = std::collections::VecDeque::new();
    let mut seen_dirs: std::collections::HashSet<u32> = std::collections::HashSet::new();
    queue.push_back((bpb.root_cluster, None));
    seen_dirs.insert(bpb.root_cluster);
    let cluster_bytes = (spc as usize) * 512;
    let mut buf = vec![0u8; cluster_bytes];
    while let Some((dir_cluster, parent)) = queue.pop_front() {
        let (chain, broken) = fat_chain(src, &mut cache, bpb, max_excl, dir_cluster);
        if broken {
            w.chain_warnings += 1;
        }
        for &c in &chain {
            let sector = fat_cluster_sector(bpb, c);
            if sector.saturating_add(spc) > src.sector_count()
                || src.read_chunk(sector, spc as usize, &mut buf).is_err()
            {
                w.read_warnings += 1;
                continue;
            }
            w.dir_clusters_read += 1;
            let mut lfn: Vec<u16> = Vec::new();
            let mut expect_seq: u8 = 1;
            let mut at = 0usize;
            while at + 32 <= cluster_bytes {
                let e = &buf[at..at + 32];
                let b0 = e[0];
                if b0 == 0 {
                    // entrada libre: puede haber entradas vivas después
                    at += 32;
                    continue;
                }
                let attr = e[11];
                if attr == 0x0F {
                    collect_lfn(e, &mut lfn, &mut expect_seq);
                    at += 32;
                    continue;
                }
                if attr & 0x08 != 0 || b0 == b'.' {
                    // etiqueta de volumen y "."/"..": no son ficheros
                    lfn.clear();
                    expect_seq = 1;
                    at += 32;
                    continue;
                }
                let name83 = fat_short_name(&e[0..11]);
                let long = fat_lfn_name(&lfn);
                lfn.clear();
                expect_seq = 1;
                let name = if long.is_empty() { name83 } else { long };
                if name.is_empty() {
                    at += 32;
                    continue; // entrada sin nombre utilizable
                }
                let deleted = b0 == 0xE5;
                let cluster = (u16::from_le_bytes([e[20], e[21]]) as u32) << 16
                    | u16::from_le_bytes([e[26], e[27]]) as u32;
                let size = u32::from_le_bytes([e[28], e[29], e[30], e[31]]) as u64;
                let is_dir = attr & 0x10 != 0;
                let (clusters, chain_broken) = if cluster >= 2 {
                    fat_chain(src, &mut cache, bpb, max_excl, cluster)
                } else {
                    (Vec::new(), false)
                };
                if chain_broken {
                    w.chain_warnings += 1;
                }
                let runs = fat_runs(bpb, &clusters);
                let map_status = match map {
                    Some(m) => {
                        let (mut g, mut f, mut s) = (0u64, 0u64, 0u64);
                        for (st, ln) in &runs {
                            let (a, b, c2) = range_status(m, *st, *ln);
                            g += a;
                            f += b;
                            s += c2;
                        }
                        status_label(g, f, s)
                    }
                    None => catalog::t("fs_st_sin_dato"),
                };
                let idx = w.entries.len();
                w.entries.push(FatEntry {
                    name,
                    parent,
                    is_directory: is_dir,
                    deleted,
                    size,
                    first_cluster: cluster,
                    clusters,
                    chain_broken,
                    runs,
                    map_status,
                });
                if is_dir && cluster >= 2 && seen_dirs.insert(cluster) {
                    queue.push_back((cluster, Some(idx)));
                }
                if w.entries.len() >= max_entries {
                    w.truncated = true;
                    return Ok(w);
                }
                at += 32;
            }
        }
    }
    Ok(w)
}

/// Ruta de una entrada FAT: cadena de padres con guard anti-ciclo y tope de
/// 32 segmentos (como `path_of` en NTFS).
pub fn path_of_fat(w: &FatWalk, idx: usize) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cur = Some(idx);
    while let Some(i) = cur {
        if !seen.insert(i) || parts.len() > 32 {
            break;
        }
        parts.push(&w.entries[i].name);
        cur = w.entries[i].parent;
    }
    let mut s = String::new();
    for p in parts.iter().rev() {
        s.push('/');
        s.push_str(p);
    }
    if s.is_empty() {
        "/".into()
    } else {
        s
    }
}

// ------------------------------------------------- mapping pairs (runlists) --

/// Un tramo decodificado de una runlist NTFS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// Nº de clusters del tramo.
    pub clusters: u64,
    /// LCN de inicio (acumulativo). Sin significado si `hole` es true.
    pub lcn: i64,
    /// Agujero sparse (`LCN_HOLE`): rango no asignado.
    pub hole: bool,
}

/// Decodificador de mapping pairs con la convención completa: cabecera →
/// nibble BAJO = nº de bytes del campo LONGITUD (sin signo), nibble ALTO =
/// nº de bytes del DELTA de LCN (complemento a 2). En el array va primero
/// la longitud y después el delta. Nibble bajo 0 = fin del runlist; nibble
/// alto 0 con longitud > 0 = agujero sparse. Los deltas son acumulativos.
pub fn decode_runs(bytes: &[u8]) -> Option<Vec<Run>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut lcn: i64 = 0;
    loop {
        if pos >= bytes.len() {
            return None; // runlist sin terminador
        }
        let hdr = bytes[pos];
        pos += 1;
        let len_n = hdr & 0x0F;
        let off_n = (hdr >> 4) & 0x0F;
        if len_n == 0 {
            return Some(out); // fin del runlist
        }
        if len_n > 8 || off_n > 8 || pos + len_n as usize + off_n as usize > bytes.len() {
            return None; // truncado o longitud desmesurada
        }
        let mut clusters = 0u64;
        for i in 0..len_n as usize {
            clusters |= (bytes[pos + i] as u64) << (8 * i);
        }
        pos += len_n as usize;
        let mut delta = 0i64;
        for i in 0..off_n as usize {
            delta |= (bytes[pos + i] as i64) << (8 * i);
        }
        pos += off_n as usize;
        if off_n > 0 && (delta >> (8 * off_n - 1)) & 1 == 1 {
            delta -= 1i64 << (8 * off_n); // complemento a 2
        }
        if off_n == 0 {
            out.push(Run { clusters, lcn: 0, hole: true });
        } else {
            lcn += delta;
            out.push(Run { clusters, lcn, hole: false });
        }
    }
}

// ------------------------------------------------ registro MFT (raw, tolerant) --

/// Registro MFT decodificado de forma tolerante: si algo no cuadra se anota
/// y se continúa (RF-5 de la spec); jamás aborta un recorrido.
#[derive(Debug, Clone)]
pub struct MftRecord {
    pub deleted: bool,
    pub is_directory: bool,
    /// false si la array USA no cuadró: el registro puede estar corrupto.
    pub fixups_ok: bool,
    pub has_attr_list: bool,
    pub name: Option<String>,
    /// Nº de registro padre (bits bajos de la referencia $FILE_NAME).
    pub parent: Option<u64>,
    /// Tamaño real declarado en $FILE_NAME.
    pub real_size: u64,
    /// Runlists $DATA no residentes concatenadas (vacío si residente).
    pub data_runs: Vec<Run>,
    /// El registro tiene atributo $BITMAP residente (caso $MFT).
    pub has_bitmap: bool,
    /// Tiene $DATA residente: los bytes viven dentro del propio registro.
    pub resident_data: bool,
    /// Valor $DATA residente capturado (vacío si la ventana no cuadró).
    pub resident_bytes: Vec<u8>,
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn utf16_string(b: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    while i + 1 < b.len() {
        let u = u16::from_le_bytes([b[i], b[i + 1]]);
        if u == 0 {
            break;
        }
        out.push(char::from_u32(u as u32).unwrap_or('?'));
        i += 2;
    }
    out
}

/// Aplica fixups USA de forma defensiva: acepta tanto la colocación de la
/// array tras USA[0] (offset 8 + 2i) como la declarada por el campo
/// `usa_offset`, y también registros ya fixupeados (coinciden con USA[0]).
/// Si ningún candidato cuadra, marca `fixups_ok = false` y deja los bytes
/// tal cual — nunca aborta el parseo.
/// Aplica la array de secuencia de actualización (USA) de forma defensiva
/// (RF-5): el registro raw en disco trae las colas de bloque == USA[0]
/// (fixups pendientes); se restaura cada cola desde su entrada USA[i].
/// También se aceptan registros ya fixupeados (la cola coincide con su
/// propia entrada USA). Si nada cuadra, marca `fixups_ok = false` y deja
/// los bytes intactos: un registro herido solo pierde ese registro.
fn apply_fixups(buf: &mut [u8]) -> bool {
    let count = le16(buf, 6);
    let usa_off = {
        let o = le16(buf, 4);
        if (16..64).contains(&o) {
            o as usize
        } else {
            0x30
        }
    };
    if usa_off + 2 > buf.len() {
        return false;
    }
    let usa0 = le16(buf, usa_off); // secuencia: valor con que se escribieron las colas
    let mut ok = true;
    // fixups = count-1 entradas, una por cada cola de sector (0x1FE, 0x3FE…
    // en la imagen del operativo count=3 para registros de 1024 B ⇒ dos
    // colas). El guarda de bounds recorta si la array declarada es mayor.
    let n = count.saturating_sub(1) as usize;
    for i in 1..=n {
        let tail = i * 512 - 2;
        let entry = usa_off + 2 * i;
        if tail + 2 > buf.len() || entry + 2 > buf.len() {
            break;
        }
        if le16(buf, tail) == usa0 {
            // raw con fixups pendientes: restaurar la cola original
            let v = le16(buf, entry);
            buf[tail..tail + 2].copy_from_slice(&v.to_le_bytes());
        } else if le16(buf, tail) == le16(buf, entry) {
            // ya fixupeado por otro lector: nada que hacer
        } else {
            ok = false; // USA dudosa: no tocamos nada
        }
    }
    ok
}

const ATTR_ATTR_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_INDEX_ROOT: u32 = 0x90;
const ATTR_INDEX_ALLOC: u32 = 0xA0;
const ATTR_BITMAP: u32 = 0xB0;
const ATTR_END: u32 = 0xFFFF_FFFF;

/// Parsea un registro MFT raw (tamaño `buf.len()`, 1024 o cluster).
/// `None` solo si no es un registro reconocible (sin `FILE`, cabecera fuera
/// de rango); un atributo malformado corta la lista, no el registro.
/// `number` se acepta por claridad de llamada; el registro no lo repite.
pub fn parse_mft_record(_number: u64, raw: &[u8]) -> Option<MftRecord> {
    if raw.len() < 512 || raw[0..4] != *b"FILE" {
        return None;
    }
    let mut buf = raw.to_vec();
    let fixups_ok = apply_fixups(&mut buf);
    // Cabecera base (MS-NTFS, verificada contra los registros 0 y 5 reales
    // de la imagen del operativo): attrs_offset en 0x14, flags en 0x16.
    let attrs_off = le16(&buf, 0x14) as usize;
    let flags = le16(&buf, 0x16);
    // La guarda clásica: attrs_offset % 8 == 0 y ≥ 42 (cabecera + holgura).
    if attrs_off < 42 || !attrs_off.is_multiple_of(8) || attrs_off >= buf.len() {
        return None;
    }
    let in_use = flags & 0x01 != 0;
    let mut rec = MftRecord {
        deleted: !in_use,
        is_directory: flags & 0x02 != 0,
        fixups_ok,
        has_attr_list: false,
        name: None,
        parent: None,
        real_size: 0,
        data_runs: Vec::new(),
        has_bitmap: false,
        resident_data: false,
        resident_bytes: Vec::new(),
    };
    let mut pos = attrs_off;
    while pos + 16 <= buf.len() {
        let atype = le32(&buf, pos);
        let alen = le32(&buf, pos + 4) as usize;
        if atype == ATTR_END || alen < 16 || pos + alen > buf.len() || !alen.is_multiple_of(8) {
            break; // lista terminada o corrupta: preservamos lo parsado
        }
        let non_resident = buf[pos + 8] != 0;
        match atype {
            ATTR_FILE_NAME if !non_resident => {
                // Valor residente: parent u64, 4×time, alloc u64, real u64,
                // flags u32, ea u32, len u8, ns u8, nombre u16[].
                // Ventana del valor: dos variantes de cabecera residente —
                // MS (val_len u32 @+16, val_off u32 @+20) y la del volumen de
                // la imagen real, verificada byte a byte: val_len u32 @+16 y
                // val_off u16 @+20 (reservado u16 detrás). Elegimos la que
                // produce una ventana coherente con `alen` y el registro.
                let vlen = le32(&buf, pos + 16) as usize;
                let ms = (vlen, le32(&buf, pos + 20) as usize);
                let vol = (vlen, le16(&buf, pos + 20) as usize);
                let coherent = |(l, o): (usize, usize)| {
                    l >= 0x42 && o >= 16 && o <= alen && pos + o + l <= buf.len()
                };
                let (vlen, voff) = if coherent(ms) { ms } else if coherent(vol) { vol } else { (0, 0) };
                if vlen == 0 {
                    pos += alen;
                    continue;
                }
                let v = pos + voff;
                if v + 0x42 > buf.len() || v + vlen > buf.len() {
                    pos += alen;
                    continue;
                }
                let parent_ref = le64(&buf, v);
                rec.parent = Some(parent_ref & 0xFFFF_FFFF_FFFF);
                rec.real_size = rec.real_size.max(le64(&buf, v + 48));
                if le32(&buf, v + 56) & 0x02 != 0 {
                    rec.is_directory = true; // marca de directorio en $FILE_NAME
                }
                // Posición del nombre: 64 como en la imagen del operativo
                // (este volumen omite max_compression); probamos 68 (MS) y
                // elegimos la que cierra exactamente con `vlen`.
                let mut found = None;
                for npos in [64usize, 68] {
                    if v + npos + 2 > buf.len() {
                        continue;
                    }
                    let nlen = buf[v + npos] as usize;
                    if nlen == 0 || nlen > 255 {
                        continue;
                    }
                    let end = v + npos + 2 + 2 * nlen;
                    if end <= v + vlen + 7 && end <= buf.len() {
                        found = Some((npos, nlen));
                        if end == v + vlen {
                            break;
                        }
                    }
                }
                if let Some((npos, nlen)) = found {
                    rec.name = Some(utf16_string(&buf[v + npos + 2..v + npos + 2 + 2 * nlen]));
                }
            }
            ATTR_DATA if !non_resident => {
                // $DATA residente: sin runlist; el tamaño real está en el valor.
                let vlen = le32(&buf, pos + 16) as usize;
                if rec.real_size == 0 {
                    rec.real_size = vlen as u64;
                }
                rec.resident_data = true;
                // Cabecera MS residente estándar: val_off u32 @+20. Capturar
                // el valor solo si la ventana cuadra dentro del atributo.
                let voff = le32(&buf, pos + 20) as usize;
                if voff <= alen && vlen <= alen - voff && pos + voff + vlen <= buf.len() {
                    rec.resident_bytes = buf[pos + voff..pos + voff + vlen].to_vec();
                }
            }
            ATTR_DATA => {
                // Runlist: desplazamiento declarado en la cabecera. En la
                // imagen del operativo coincide con u16 @+32 (0x40 en $MFT,
                // 0x48 en $I30); probamos también @+10 como alternativa.
                let vo = le16(&buf, pos + 32) as usize;
                let alt = le16(&buf, pos + 10) as usize;
                let rl_off = match (vo, alt) {
                    (v, _) if v >= 16 && pos + v < buf.len() => pos + v,
                    (_, v) if v >= 16 && pos + v < buf.len() => pos + v,
                    _ => break,
                };
                // Tamaños: MS pone real@+16/alloc@+24, pero el volumen de la
                // imagen (verificado con el registro 49, 01.mp4) guarda aquí
                // VCNs y deja allocated@+40, initialized@+48, real@+56.
                // Adoptamos el trío +40/+48/+56 solo si es internamente
                // coherente (máx ≤ 2×mín y no nulos); si no, MS +16/+24.
                let trio = [40u64, 48, 56].map(|o| {
                    if (pos + o as usize) + 8 <= buf.len() {
                        le64(&buf, pos + o as usize)
                    } else {
                        0
                    }
                });
                let tmax = trio.iter().copied().max().unwrap_or(0);
                let tmin = trio.iter().filter(|v| **v != 0).copied().min().unwrap_or(0);
                let real = if tmin != 0 && tmax <= 1u64 << 48 && tmax <= tmin.saturating_mul(2) {
                    // trío plausible (bytes de archivo, no basura de runlist)
                    tmax
                } else {
                    le64(&buf, pos + 16).max(le64(&buf, pos + 24))
                };
                if let Some(runs) = decode_runs(&buf[rl_off..]) {
                    rec.data_runs.extend(runs);
                }
                if real != 0 {
                    rec.real_size = rec.real_size.max(real);
                }
            }
            ATTR_INDEX_ROOT | ATTR_INDEX_ALLOC => rec.is_directory = true,
            ATTR_ATTR_LIST => rec.has_attr_list = true,
            ATTR_BITMAP => rec.has_bitmap = true,
            _ => {} // $STANDARD_INFO y demás: no hacen falta para el informe
        }
        pos += alen;
    }
    Some(rec)
}

// ------------------------------------------------ estado desde el mapfile ----

/// Estado agregado de un rango de sectores según el mapfile: cuántos son
/// `+`, cuántos `-` (huecos sin mapear incluidos) y cuántos `?`. La capa
/// lógica etiqueta estructuras sin reabrir medio alguno.
pub fn range_status(m: &MapFile, start: u64, len: u64) -> (u64, u64, u64) {
    if len == 0 {
        return (0, 0, 0);
    }
    let end = start.saturating_add(len).min(m.sector_count);
    if start >= end {
        return (0, 0, 0);
    }
    let entries = m.entries();
    // primer rango que termina después de `start`
    let mut i = entries.partition_point(|e| e.start.saturating_add(e.len) <= start);
    let (mut g, mut f, mut s) = (0u64, 0u64, 0u64);
    let mut pos = start;
    while pos < end {
        if i < entries.len() && entries[i].start <= pos {
            let e = &entries[i];
            let upto = e.start.saturating_add(e.len).min(end).max(pos);
            match e.status {
                MapStatus::Good => g += upto - pos,
                MapStatus::Failed => f += upto - pos,
                MapStatus::Scraped => s += upto - pos,
            }
            pos = upto;
            i += 1;
        } else {
            // hueco sin mapear: pendiente.
            let next = if i < entries.len() { entries[i].start.min(end) } else { end };
            f += next - pos;
            pos = next;
        }
    }
    (g, f, s)
}

/// Etiqueta legible para un rango a partir del recuento de estados.
pub fn status_label(g: u64, f: u64, s: u64) -> String {
    let total = g + f + s;
    if total == 0 {
        return catalog::t("fs_st_sin_dato");
    }
    if g == total {
        return catalog::t("ann_lbl_good");
    }
    if f == 0 {
        return catalog::t("ann_lbl_scraped");
    }
    if s == 0 {
        return catalog::t("ann_lbl_pending");
    }
    catalog::t("fs_st_mixto")
}

// ------------------------------------- solape de runs por entrada (spec 004) --

/// Un tramo de datos de una entrada, con su estado según el mapfile.
#[derive(Debug, Clone, PartialEq)]
pub struct RunOverlap {
    pub start: u64,
    pub len: u64,
    pub good: u64,
    pub pending: u64,
    pub exhausted: u64,
    /// Agujero sparse del propio runlist: contenido cero conocido, no hay
    /// nada que rescatar. Su `start` no tiene posición real (sentinela u64::MAX).
    pub sparse: bool,
}

/// Vista por entrada: todos sus tramos de datos con estado agregado.
/// `state`: "completo" | "parcial" | "sin datos" (vacío) | "sin runs" (tamaño
/// declarado sin $DATA localizable) | "directorio".
#[derive(Debug)]
pub struct EntryOverlap {
    pub idx: usize,
    pub number: u64,
    /// Residente: el tramo evaluado es el sector del propio registro.
    pub resident: bool,
    /// Runs ignorados por basura (LCN negativo o fuera del dominio).
    pub skipped_runs: u32,
    pub runs: Vec<RunOverlap>,
    pub total: u64,
    pub good: u64,
    pub pending: u64,
    pub exhausted: u64,
    /// Porcentaje de los datos mordido por pendientes+agotados.
    pub hurt_pct: u64,
    pub state: &'static str,
}

fn push_run(ov: &mut EntryOverlap, start: u64, len: u64, map: &MapFile) {
    let (g, f, s) = range_status(map, start, len);
    ov.runs.push(RunOverlap {
        start,
        len,
        good: g,
        pending: f,
        exhausted: s,
        sparse: false,
    });
    ov.total += len;
    ov.good += g;
    ov.pending += f;
    ov.exhausted += s;
}

/// Solape exacto de los datos de cada entrada con el mapfile (RF-1 de la
/// spec forense): clusters→sectores con el `sectors_per_cluster` del layout,
/// huecos sparse contabilizados como contenido cero, runs con LCN basura
/// anotados sin inventar posición. Los huecos SIN mapear cuentan como
/// pendientes (igual que `range_status`).
pub fn entry_overlap(w: &MftWalk, layout: &NtfsBpb, map: &MapFile) -> Vec<EntryOverlap> {
    let spc = layout.sectors_per_cluster as u64;
    let mut out = Vec::with_capacity(w.entries.len());
    for (i, e) in w.entries.iter().enumerate() {
        let mut ov = EntryOverlap {
            idx: i,
            number: e.number,
            resident: e.resident,
            skipped_runs: 0,
            runs: Vec::new(),
            total: 0,
            good: 0,
            pending: 0,
            exhausted: 0,
            hurt_pct: 0,
            state: "completo",
        };
        if e.is_directory {
            ov.state = "directorio";
            out.push(ov);
            continue;
        }
        if e.resident {
            // Los bytes viven en el registro: su salud es la del registro.
            push_run(&mut ov, e.sector_start, e.sectors, map);
        } else if !e.data_runs.is_empty() {
            for r in &e.data_runs {
                if r.hole {
                    let len = r.clusters.saturating_mul(spc);
                    ov.runs.push(RunOverlap {
                        start: u64::MAX,
                        len,
                        good: len,
                        pending: 0,
                        exhausted: 0,
                        sparse: true,
                    });
                    ov.total += len;
                    ov.good += len;
                    continue;
                }
                if r.lcn < 0 {
                    ov.skipped_runs += 1;
                    continue;
                }
                let start = r.lcn as u64 * spc;
                let len = r.clusters.saturating_mul(spc);
                if start >= map.sector_count {
                    ov.skipped_runs += 1;
                    continue;
                }
                push_run(&mut ov, start, len.min(map.sector_count - start), map);
            }
        } else if e.real_size > 0 {
            ov.state = "sin runs";
        } else {
            ov.state = "sin datos";
        }
        if !ov.runs.is_empty() {
            ov.state = if ov.pending + ov.exhausted == 0 {
                "completo"
            } else {
                "parcial"
            };
        }
        ov.hurt_pct = if ov.total > 0 {
            (ov.pending + ov.exhausted) * 100 / ov.total
        } else {
            0
        };
        out.push(ov);
    }
    out
}

// ------------------------------------------------------------------ tests ----

// ------------------------------------------------------------------- fuente --

/// Vista de partición: los LBA lógicos (512 B) se cuentan desde el inicio de
/// la partición. Las lecturas se desplazan; las escrituras están prohibidas
/// (esta capa es de solo lectura, RF-7).
pub(crate) struct PartitionView<'a> {
    pub(crate) src: &'a mut dyn SectorSource,
    pub(crate) base: u64,
}

impl SectorSource for PartitionView<'_> {
    fn sector_count(&self) -> u64 {
        self.src.sector_count().saturating_sub(self.base)
    }
    fn phys_block(&self) -> usize {
        self.src.phys_block()
    }
    fn media(&self) -> crate::source::MediaKind {
        self.src.media()
    }
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
        match self.base.checked_add(lba) {
            Some(abs) => self.src.read_sector(abs, buf),
            None => Err(io::Error::new(io::ErrorKind::InvalidInput, catalog::t("fs_lba_out"))),
        }
    }
    fn write_sector(&mut self, _lba: u64, _buf: &[u8; SECTOR_SIZE]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            catalog::t("fs_layer_readonly"),
        ))
    }
}

fn fs_err(msg: String) -> ExitCode {
    eprintln_safe!("{msg}");
    ExitCode::from(2)
}

// ------------------------------------------------------- caminante de la $MFT --

/// Entrada de la $MFT con su estado según el mapfile.
#[derive(Debug)]
pub struct MftEntry {
    pub number: u64,
    pub name: String,
    pub parent: Option<u64>,
    pub is_directory: bool,
    pub deleted: bool,
    pub real_size: u64,
    pub sector_start: u64,
    pub sectors: u64,
    pub map_status: String,
    pub fixups_ok: bool,
    pub data_runs: Vec<Run>,
    /// $DATA residente: los datos del fichero son los bytes del propio
    /// registro (su solape con el mapfile es el sector del registro).
    pub resident: bool,
    /// De dónde salió el registro: "primario" ($MFT sana), "espejo"
    /// (rellenado desde $MFTMirr) o "superviviente" (fixups dudosos).
    pub source: &'static str,
}

#[derive(Debug)]
pub struct MftWalk {
    pub entries: Vec<MftEntry>,
    pub mft_start: u64,
    pub mft_sectors: u64,
    pub records_scanned: u64,
    pub records_bad: u64,
    pub window_reads_failed: u64,
    pub truncated: bool,
    /// Nº máximo de registros que $MFTMirr puede cubrir (un clúster ÷
    /// tamaño de registro; 4 en el formato estándar). Se declara aunque el
    /// espejo esté ilegible: el informe no debe simular cobertura mayor.
    pub mirror_limit: usize,
}

fn rec_sectors(layout: &NtfsBpb) -> usize {
    (layout.mft_record_size / SECTOR_SIZE).max(1)
}

/// Marca aditiva: un nombre que arranca con U+00E5 es la señal de borrado
/// que dejan ciertos borradores (convención 0xE5). Se marca, jamás se le
/// toca el nombre al fichero (candado de nombrado).
fn e5_marked(name: &str) -> bool {
    name.starts_with('\u{E5}')
}

/// Extensión física (sectores) descrita por una runlist de clusters.
fn extent_from_runs(runs: &[Run], spc: u64) -> Option<(u64, u64)> {
    let mut lo = u64::MAX;
    let mut hi = 0u64;
    let mut any = false;
    for r in runs {
        if r.hole || r.lcn < 0 {
            continue;
        }
        any = true;
        let s = r.lcn as u64 * spc;
        hi = hi.max(s.saturating_add(r.clusters * spc));
        lo = lo.min(s);
    }
    if !any {
        None
    } else {
        Some((lo, hi - lo))
    }
}

/// Extensión de la $MFT a partir del registro 0 o de su espejo (el registro 0
/// de la MFTMirr es copia exacta del de la $MFT, incluidos sus runs).
fn mft_extent(src: &mut dyn SectorSource, layout: &NtfsBpb) -> Option<(u64, u64)> {
    let rs = rec_sectors(layout);
    for pos in [layout.mft_sector, layout.mftmirr_sector] {
        if pos >= src.sector_count() {
            continue;
        }
        let mut buf = vec![0u8; rs * SECTOR_SIZE];
        if src.read_chunk(pos, rs, &mut buf).is_err() {
            continue;
        }
        if let Some(rec) = parse_mft_record(0, &buf) {
            if let Some(ext) = extent_from_runs(&rec.data_runs, layout.sectors_per_cluster as u64) {
                return Some(ext);
            }
        }
    }
    None
}

/// Recorrido completo (no navegación B+tree) de la $MFT por ventanas de 1 MiB.
/// Un registro herido solo pierde ese registro; la lectura corta de una
/// ventana no aborta el recorrido (RF-5). `max_entries` acota la memoria.
pub fn walk_mft(
    src: &mut dyn SectorSource,
    map: Option<&MapFile>,
    layout: &NtfsBpb,
    max_entries: usize,
) -> Result<MftWalk, String> {
    let (mft_start, mft_sectors) =
        mft_extent(src, layout).ok_or(catalog::t("fs_mft_unreadable"))?;
    let rs = rec_sectors(layout);
    let window = 2048usize; // 1 MiB
    let mut w = MftWalk {
        entries: Vec::new(),
        mft_start,
        mft_sectors,
        records_scanned: 0,
        records_bad: 0,
        window_reads_failed: 0,
        truncated: false,
        mirror_limit: 0,
    };
    let mut n = 0u64;
    let mut sec = 0u64;
    while sec < mft_sectors {
        let wlen = window.min((mft_sectors - sec) as usize).max(1);
        let mut buf = vec![0u8; wlen * SECTOR_SIZE];
        if src.read_chunk(mft_start + sec, wlen, &mut buf).is_err() {
            // sector a sector: preservamos lo legible del ventana herida
            let mut tmp = [0u8; SECTOR_SIZE];
            for i in 0..wlen {
                if let Ok(()) = src.read_sector(mft_start + sec + i as u64, &mut tmp) {
                    buf[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE].copy_from_slice(&tmp);
                } else {
                    w.window_reads_failed += 1;
                }
            }
        }
        let recs = wlen * SECTOR_SIZE / layout.mft_record_size;
        for k in 0..recs {
            let off = k * layout.mft_record_size;
            let rec_no = n + k as u64;
            w.records_scanned += 1;
            let rec_sector = mft_start + (sec as usize + off / SECTOR_SIZE) as u64;
            match parse_mft_record(rec_no, &buf[off..off + layout.mft_record_size]) {
                Some(rec) => {
                    let name = match rec.name.clone() {
                        Some(n) if !n.is_empty() => n,
                        _ => {
                            w.records_bad += 1;
                            continue;
                        }
                    };
                    let st = match map {
                        Some(m) => {
                            let (g, f, s) = range_status(m, rec_sector, rs as u64);
                            status_label(g, f, s)
                        }
                        None => catalog::t("fs_st_sin_dato"),
                    };
                    let deleted = rec.deleted || e5_marked(&name);
                    w.entries.push(MftEntry {
                        number: rec_no,
                        name,
                        parent: rec.parent,
                        is_directory: rec.is_directory,
                        deleted,
                        real_size: rec.real_size,
                        sector_start: rec_sector,
                        sectors: rs as u64,
                        map_status: st,
                        fixups_ok: rec.fixups_ok,
                        data_runs: rec.data_runs,
                        resident: rec.resident_data,
                        source: if rec.fixups_ok { "primario" } else { "superviviente" },
                    });
                    if w.entries.len() >= max_entries {
                        w.truncated = true;
                        return Ok(w);
                    }
                }
                None => w.records_bad += 1,
            }
        }
        n += recs as u64;
        sec += wlen as u64;
    }
    Ok(w)
}

/// Recorrido con jerarquía de fuentes (RF-2): primario + relleno desde
/// $MFTMirr para los registros que la $MFT perdió. El espejo solo cubre su
/// clúster (`mirror_limit` registros, 4 en el formato estándar): se declara,
/// nunca se simula cobertura mayor. Cada registro con fixups dudosos queda
/// marcado como "superviviente", salga del sitio que salga.
pub fn walk_mft_merged(
    src: &mut dyn SectorSource,
    map: Option<&MapFile>,
    layout: &NtfsBpb,
    max_entries: usize,
) -> Result<MftWalk, String> {
    let mut w = walk_mft(src, map, layout, max_entries)?;
    w.mirror_limit = layout.cluster_size / layout.mft_record_size;
    if w.mirror_limit == 0 || w.truncated {
        return Ok(w);
    }
    let rs = rec_sectors(layout);
    let mut buf = vec![0u8; layout.cluster_size];
    if layout.mftmirr_sector >= src.sector_count()
        || src
            .read_chunk(layout.mftmirr_sector, layout.cluster_size / SECTOR_SIZE, &mut buf)
            .is_err()
    {
        return Ok(w); // espejo ilegible: el límite se declara igualmente
    }
    let have: std::collections::HashSet<u64> = w.entries.iter().map(|e| e.number).collect();
    for k in 0..w.mirror_limit {
        let number = k as u64;
        if have.contains(&number) {
            continue; // la $MFT lo conservó
        }
        let off = k * layout.mft_record_size;
        let Some(rec) = parse_mft_record(number, &buf[off..off + layout.mft_record_size]) else {
            continue;
        };
        if rec.name.as_deref().is_none_or(|n| n.is_empty()) {
            continue;
        }
        // La posición física evaluada es la del registro primario perdido:
        // forensemente importa dónde TOCABA, no de dónde salió la copia.
        let rec_sector = w.mft_start + number * rs as u64;
        let st = match map {
            Some(m) => {
                let (g, f, s) = range_status(m, rec_sector, rs as u64);
                status_label(g, f, s)
            }
            None => catalog::t("fs_st_sin_dato"),
        };
        let name = rec.name.unwrap();
        let deleted = rec.deleted || e5_marked(&name);
        w.entries.push(MftEntry {
            number,
            name,
            parent: rec.parent,
            is_directory: rec.is_directory,
            deleted,
            real_size: rec.real_size,
            sector_start: rec_sector,
            sectors: rs as u64,
            map_status: st,
            fixups_ok: rec.fixups_ok,
            data_runs: rec.data_runs,
            resident: rec.resident_data,
            source: if rec.fixups_ok { "espejo" } else { "superviviente" },
        });
    }
    Ok(w)
}

// ------------------------------------------------------------- árbol de rutas --

pub fn children_map(w: &MftWalk) -> HashMap<u64, Vec<usize>> {
    let mut ch: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, e) in w.entries.iter().enumerate() {
        if let Some(p) = e.parent {
            ch.entry(p).or_default().push(i);
        }
    }
    for v in ch.values_mut() {
        v.sort_by(|a, b| {
            let (ea, eb) = (&w.entries[*a], &w.entries[*b]);
            eb.is_directory
                .cmp(&ea.is_directory)
                .then(ea.name.to_lowercase().cmp(&eb.name.to_lowercase()))
        });
    }
    ch
}

/// La raíz es el registro cuyo nombre es `.` y cuyo padre es él mismo;
/// en su defecto el número 5 (posición canónica de la raíz en NTFS).
pub fn root_index(w: &MftWalk) -> Option<usize> {
    w.entries
        .iter()
        .position(|e| e.name == "." && e.parent == Some(e.number))
        .or_else(|| w.entries.iter().position(|e| e.number == 5))
}

pub fn path_of(w: &MftWalk, idx: usize) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut cur = idx;
    loop {
        let e = &w.entries[cur];
        if !seen.insert(e.number) || parts.len() >= 32 {
            break; // ciclo o profundidad excesiva
        }
        if e.name != "." {
            parts.push(&e.name);
        }
        match e.parent {
            Some(p) if p != e.number => match w.entries.iter().position(|x| x.number == p) {
                Some(pi) => cur = pi,
                None => break,
            },
            _ => break,
        }
    }
    parts.reverse();
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    out
}

pub fn resolve_path(w: &MftWalk, ch: &HashMap<u64, Vec<usize>>, root: usize, path: &str) -> Option<usize> {
    let mut cur = root;
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        let seg_lc = seg.to_lowercase();
        let found = ch
            .get(&w.entries[cur].number)
            .and_then(|kids| {
                kids.iter()
                    .find(|&&k| w.entries[k].name.to_lowercase() == seg_lc)
                    .copied()
            });
        cur = found?;
    }
    Some(cur)
}

// ------------------------------------------------- localización sin BPB legible --

/// Con la posición física `sa` de un registro `$MFT` y su primer run no hueco
/// `la`, el tamaño de cluster se deriva directo: spc = sa / la. Se expresa
/// como par contra el origen del dominio (0,0) para reutilizar la fórmula.
fn spc_from_self(sa: u64, la: u64) -> Option<u32> {
    derive_spc_from_mft_pair(sa, la, 0, 0)
}

/// Búsqueda de la `$MFT` cuando el BPB no es legible: escanea las primeras
/// 16 MiB del dominio (donde casi siempre está el espejo MFTMirr) y una
/// ventana central de 2 MiB (donde suele estar la $MFT en volúmenes grandes).
/// Si encuentra un registro `$MFT`, deriva geometría y devuelve un layout.
pub fn locate_mft_by_scan(src: &mut dyn SectorSource) -> Option<(NtfsBpb, &'static str)> {
    let total = src.sector_count();
    let mut windows: Vec<(u64, u64)> = Vec::new();
    windows.push((16, 16 + 32_768));
    if total > 65_536 {
        let mid = total / 2;
        windows.push((mid - 1024, mid + 1024));
    }
    for rec_size in [1024usize, 4096] {
        for (from, to) in &windows {
            let to = (*to).min(total);
            let mut buf = vec![0u8; rec_size];
            let mut pos = *from;
            while pos + (rec_size / SECTOR_SIZE) as u64 <= to {
                if src
                    .read_chunk(pos, rec_size / SECTOR_SIZE, &mut buf)
                    .is_ok()
                {
                    if let Some(rec) = parse_mft_record(0, &buf) {
                        if rec.name.as_deref() == Some("$MFT") {
                            if let Some(first) = rec
                                .data_runs
                                .iter()
                                .find(|r| !r.hole && r.lcn > 0)
                            {
                                let la = first.lcn as u64;
                                if let Some(spc) = spc_from_self(pos, la) {
                                    let mut bpb = NtfsBpb {
                                        sector_size: SECTOR_SIZE,
                                        sectors_per_cluster: spc,
                                        sectors_nbr: total.saturating_sub(1),
                                        mft_lcn: la,
                                        mftmirr_lcn: 0,
                                        clusters_per_mft_record: -10,
                                        clusters_per_index_record: -16,
                                        mft_record_size: rec_size,
                                        cluster_size: spc as usize * SECTOR_SIZE,
                                        mft_sector: pos,
                                        mftmirr_sector: 0,
                                        backup_boot_sector: total.saturating_sub(1),
                                        cluster_count: total.saturating_sub(1) / spc as u64,
                                    };
                                    bpb.mftmirr_sector = bpb.mftmirr_lcn * spc as u64;
                                    return Some((bpb, "derivado por espejo $MFT/$MFTMirr (BPB ilegible)"));
                                }
                            }
                        }
                    }
                }
                pos += (rec_size / SECTOR_SIZE) as u64;
            }
        }
    }
    None
}

// ------------------------------------------------------------------ informe ----

/// Tramos no terminados del mapfile (huecos incluidos), fusionados y con
/// etiqueta legible. Base del `fs report`. Los huecos entre rangos y el
/// final sin mapear cuentan como pendientes.
pub fn pending_ranges(m: &MapFile) -> Vec<(u64, u64, String)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut pos = 0u64;
    let mut cur: Option<(u64, u64)> = None; // corrida pendiente (inicio, longitud)
    for e in m.entries() {
        if e.start > pos {
            // hueco previo: pendiente; abre o prolonga la corrida.
            let s = cur.map(|(s, _)| s).unwrap_or(pos);
            cur = Some((s, e.start - s));
        }
        let end = e.start.saturating_add(e.len);
        if e.status == MapStatus::Good {
            if let Some((s, l)) = cur.take() {
                runs.push((s, l));
            }
            pos = pos.max(end);
        } else {
            let s = cur.map(|(s, _)| s).unwrap_or(e.start);
            cur = Some((s, end - s));
            pos = pos.max(end);
        }
    }
    if let Some((s, _)) = cur {
        // la corrida se prolonga por el final sin mapear del dominio.
        runs.push((s, m.sector_count.saturating_sub(s)));
    } else if pos < m.sector_count {
        runs.push((pos, m.sector_count - pos));
    }
    runs.into_iter()
        .map(|(s, l)| {
            let (g, f, x) = range_status(m, s, l);
            (s, l, status_label(g, f, x))
        })
        .collect()
}

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Informe JSONL tramo→metadatos tocados (artefacto de la Fase 4).
/// Un registro puede aparecer como `registro` (su hueco en la $MFT) y como
/// `datos` (sus runlists fuera de la $MFT).
pub fn write_report(w: &MftWalk, layout: &NtfsBpb, map: &MapFile, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    let spc = layout.sectors_per_cluster as u64;
    let mut spans: Vec<(u64, u64, usize)> = Vec::new(); // (inicio, fin, idx de entrada)
    for (i, e) in w.entries.iter().enumerate() {
        spans.push((e.sector_start, e.sector_start + e.sectors, i));
        for r in &e.data_runs {
            if !r.hole && r.lcn >= 0 {
                let s = r.lcn as u64 * spc;
                spans.push((s, s.saturating_add(r.clusters * spc), i));
            }
        }
    }
    spans.sort();
    let ranges = pending_ranges(map);
    let mut por_tramo: HashMap<usize, (std::collections::HashSet<usize>, usize)> = HashMap::new();
    for (s, e, idx) in &spans {
        // primer tramo cuyo fin es posterior al inicio del span; los tramos
        // son ordenados y no solapados, así que basta avanzar mientras el
        // tramo empiece antes del fin del span.
        let mut j = ranges.partition_point(|r| r.0.saturating_add(r.1) <= *s);
        while j < ranges.len() && ranges[j].0 < *e {
            let entry = por_tramo.entry(j).or_insert_with(|| (HashSet::new(), 0));
            entry.1 += 1;
            entry.0.insert(*idx);
            j += 1;
        }
    }
    let mut con_meta = 0usize;
    for (r, (idxs, total)) in ranges.iter().zip(
        (0..ranges.len()).map(|j| {
            por_tramo
                .get(&j)
                .cloned()
                .unwrap_or((HashSet::new(), 0))
        }),
    ) {
        if !idxs.is_empty() {
            con_meta += 1;
        }
        let mut items: Vec<&usize> = idxs.iter().collect();
        items.sort();
        let items_str = items
            .iter()
            .map(|&&i| {
                let e = &w.entries[i];
                format!(
                    "{{\"ref\":{},\"nombre\":\"{}\",\"path\":\"{}\",\"tipo\":\"{}\"}}",
                    e.number,
                    json_escape(&e.name),
                    json_escape(&path_of(w, i)),
                    if e.is_directory { "directorio" } else { "archivo" }
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        writeln!(
            out,
            "{{\"tramo\":[{},{}],\"estado\":\"{}\",\"entradas_total\":{},\"entradas\":[{}]}}",
            r.0,
            r.1,
            r.2,
            total,
            items_str
        )?;
    }
    writeln!(
        out,
        "{{\"resumen\":{{\"tramos\":{},\"tramos_con_metadatos\":{}, \"registros_escaneados\":{}, \"registros_no_parseables\":{}, \"lecturas_de_ventana_fallidas\":{}}}}}",
        ranges.len(),
        con_meta,
        w.records_scanned,
        w.records_bad,
        w.window_reads_failed
    )?;
    Ok(())
}

/// Informe JSONL por entrada (`fs report --runs`): cada fichero con sus
/// tramos de datos y el estado contra el mapfile (buenos/pendientes/agotados,
/// % herido). Los huecos sparse se serializan solo con su tamaño: no tienen
/// posición real en el medio. Los runs basura se cuentan, nunca se inventan.
pub fn write_report_runs(w: &MftWalk, layout: &NtfsBpb, map: &MapFile, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    let ovs = entry_overlap(w, layout, map);
    let mut completas = 0usize;
    let mut parciales = 0usize;
    let mut sin_runs = 0usize;
    let mut sin_datos = 0usize;
    let mut directorios = 0usize;
    for (ov, e) in ovs.iter().zip(w.entries.iter()) {
        match ov.state {
            "completo" => completas += 1,
            "parcial" => parciales += 1,
            "sin runs" => sin_runs += 1,
            "sin datos" => sin_datos += 1,
            _ => directorios += 1,
        }
        let runs = ov
            .runs
            .iter()
            .map(|r| {
                if r.sparse {
                    format!("{{\"hueco\":{},\"kind\":\"hueco\"}}", r.len)
                } else {
                    format!(
                        "{{\"tramo\":[{},{}],\"kind\":\"datos\",\"buenos\":{},\"pendientes\":{},\"agotados\":{}}}",
                        r.start,
                        r.start.saturating_add(r.len),
                        r.good,
                        r.pending,
                        r.exhausted
                    )
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        writeln!(
            out,
            "{{\"entrada\":{{\"ref\":{},\"nombre\":\"{}\",\"path\":\"{}\",\"tipo\":\"{}\",\"borrado\":{},\
             \"resident\":{},\"estado\":\"{}\",\"mapa\":\"{}\",\"sectores\":{},\"buenos\":{},\
             \"pendientes\":{},\"agotados\":{},\"herido_pct\":{},\"runs_ignorados\":{},\"runs\":[{}]}}}}",
            ov.number,
            json_escape(&e.name),
            json_escape(&path_of(w, ov.idx)),
            if e.is_directory { "directorio" } else { "archivo" },
            e.deleted,
            ov.resident,
            ov.state,
            e.map_status,
            ov.total,
            ov.good,
            ov.pending,
            ov.exhausted,
            ov.hurt_pct,
            ov.skipped_runs,
            runs
        )?;
    }
    writeln!(
        out,
        "{{\"resumen_runs\":{{\"entradas\":{},\"completas\":{},\"parciales\":{},\"sin_runs\":{},\
         \"sin_datos\":{},\"directorios\":{},\"registros_escaneados\":{},\"registros_no_parseables\":{},\
         \"espejo_max\":{}}}}}",
        ovs.len(),
        completas,
        parciales,
        sin_runs,
        sin_datos,
        directorios,
        w.records_scanned,
        w.records_bad,
        w.mirror_limit
    )?;
    Ok(())
}

// --------------------------------------------------------------------- CLI -----

fn fs_usage() -> ExitCode {
    eprintln_safe!("{}", catalog::t("fs_usage"));
    ExitCode::from(2)
}

struct FsArgs {
    image: Option<String>,
    raw: Option<u32>,
    dev: Option<String>,
    map: Option<PathBuf>,
    partition: Option<usize>,
    path: String,
    out: Option<PathBuf>,
    max_entries: usize,
    runs: bool,
}

fn parse_fs_args(rest: &[String]) -> Result<FsArgs, String> {
    let mut a = FsArgs {
        image: None,
        raw: None,
        dev: None,
        map: None,
        partition: None,
        path: "/".into(),
        out: None,
        max_entries: 1_000_000,
        runs: false,
    };
    let mut i = 0usize;
    while i < rest.len() {
        let flag = rest[i].as_str();
        // consume el valor del flag: avanza i sobre él (como los CLI del motor)
        let mut next = |name: &str| -> Result<String, String> {
            if i + 1 < rest.len() {
                i += 1;
                Ok(rest[i].clone())
            } else {
                Err(catalog::tf("rec_missing_value", &[&(name)]))
            }
        };
        match flag {
            "--map" => a.map = Some(PathBuf::from(next("--map")?)),
            "--dev" => a.dev = Some(next("--dev")?),
            "--raw" => {
                a.raw = Some(next("--raw")?.parse().map_err(|_| catalog::t("fs_raw_bad"))?)
            }
            "--partition" => {
                a.partition = Some(next("--partition")?.parse().map_err(|_| catalog::t("rec_need_partition"))?)
            }
            "--path" => a.path = next("--path")?,
            "--out" => a.out = Some(PathBuf::from(next("--out")?)),
            "--max-entries" => {
                a.max_entries = next("--max-entries")?.parse().map_err(|_| catalog::t("rec_need_max_entries"))?
            }
            "--runs" => a.runs = true,
            _ if flag.starts_with('-') => return Err(catalog::tf("rec_bad_flag", &[&(flag)])),
            _ => {
                if a.image.is_some() {
                    return Err(catalog::tf("rec_extra_arg", &[&(flag)]));
                }
                a.image = Some(flag.to_string());
            }
        }
        i += 1;
    }
    Ok(a)
}

/// Abre SIEMPRE en modo lectura (RF-9): imágenes con open_ro, medios crudos
/// con la cascada segura de RawDisk (sin escritura).
fn open_ro(fs: &FsArgs) -> Result<(String, Box<dyn SectorSource>), (String, ExitCode)> {
    if let Some(n) = fs.raw {
        let name = RawDisk::native_name(n);
        return match RawDisk::open(Path::new(&name), false) {
            Ok(s) => Ok((name.clone(), Box::new(s))),
            Err(e) => Err((catalog::tf("rec_open_err", &[&(name), &(e)]), ExitCode::from(1))),
        };
    }
    if let Some(p) = &fs.dev {
        let path = PathBuf::from(p);
        return match RawDisk::open(&path, false) {
            Ok(s) => Ok((p.clone(), Box::new(s))),
            Err(e) => Err((catalog::tf("rec_open_err", &[&(p), &(e)]), ExitCode::from(1))),
        };
    }
    if let Some(p) = &fs.image {
        let path = PathBuf::from(p);
        return match FileImage::open_ro(&path) {
            Ok(s) => Ok((p.clone(), Box::new(s))),
            Err(e) => Err((catalog::tf("rec_open_err", &[&(p), &(e)]), ExitCode::from(2))),
        };
    }
    Err((catalog::t("fs_need_source"), ExitCode::from(2)))
}

fn read_sectors(src: &mut dyn SectorSource, at: u64, count: usize) -> Option<Vec<u8>> {
    if count == 0 || at >= src.sector_count() {
        return None;
    }
    let mut buf = vec![0u8; count * SECTOR_SIZE];
    src.read_chunk(at, count, &mut buf).ok().map(|_| buf)
}

/// Estado de una posición concreta del layout según el mapa.
fn pos_status(map: Option<&MapFile>, sector: u64, len: u64) -> String {
    match map {
        Some(m) => {
            let (g, f, s) = range_status(m, sector, len);
            status_label(g, f, s)
        }
        None => "—".to_string(),
    }
}

/// Productor de filas del estado `fs` (visor vivo y `fs status` de la CLI
/// consumen las MISMAS filas). `Err((filas_ya_dichas, mensaje))` conserva el
/// comportamiento exacto de antes: lo ya impreso se imprime, y luego el error
/// sale por stderr en el mismo orden.
pub fn fs_report_lines(
    label: &str,
    src: &mut dyn SectorSource,
    map: Option<&MapFile>,
    partition: Option<usize>,
) -> Result<Vec<String>, (Vec<String>, String)> {
    let mut out: Vec<String> = Vec::new();
    out.push(catalog::tf("fs_source_line", &[&(label), &(src.sector_count())]));

    // 1) capa de particionado en el sector 0 / LBA 1
    let s0 = match read_sectors(&mut *src, 0, 1) {
        Some(b) => b,
        None => return Err((out, catalog::t("fs_sector0_read_err"))),
    };
    let mbr = if detect_boot(&s0) == BootKind::Unknown {
        Mbr::parse(&s0)
    } else {
        // El sector 0 ya es un BPB (partición suelta, el caso del campo):
        // los bytes 446.. son código de arranque, no tabla de particiones.
        if partition.is_some() {
            return Err((out, catalog::t("fs_loose_part")));
        }
        None
    };
    let mut base = 0u64;
    let mut base_note = catalog::t("fs_base_sector0");
    let mut gpt_shown = false;
    if src.sector_count() > 1 {
        if let Some(h) = read_sectors(&mut *src, 1, 1) {
            if h[0..8] == *b"EFI PART" {
                let num = u32::from_le_bytes(h[80..84].try_into().unwrap()) as usize;
                let esz = u32::from_le_bytes(h[84..88].try_into().unwrap()) as usize;
                let elba = u64::from_le_bytes(h[72..80].try_into().unwrap());
                let entries = read_sectors(&mut *src, elba, (num * esz).div_ceil(SECTOR_SIZE).min(128));
                if let Some(g) = parse_gpt(&h, entries.as_deref().unwrap_or(&[])) {
                    gpt_shown = true;
                    out.push(format!(
                        "GPT: header {} CRC {}, entradas {} CRC {} (declaradas {})",
                        g.my_lba,
                        if g.header_crc_ok { "OK" } else { "ROTO" },
                        elba,
                        if g.entries_crc_ok { "OK" } else { "ROTO" },
                        g.entries_declared
                    ));
                    out.push(catalog::tf("fs_gpt_domain", &[&(g.first_usable), &(g.last_usable), &(g.entries_lba)]));
                    if g.alternate_lba < src.sector_count() {
                        if let Some(bh) = read_sectors(&mut *src, g.alternate_lba, 1) {
                            let bnum = u32::from_le_bytes(bh[80..84].try_into().unwrap()) as usize;
                            let besz = u32::from_le_bytes(bh[84..88].try_into().unwrap()) as usize;
                            let belba = u64::from_le_bytes(bh[72..80].try_into().unwrap());
                            let bentries = read_sectors(&mut *src, belba, bnum * besz / SECTOR_SIZE + 1);
                            match parse_gpt(&bh, bentries.as_deref().unwrap_or(&[])) {
                                Some(bg) => out.push(format!(
                                    "GPT backup ({}): header CRC {}, entradas CRC {}",
                                    g.alternate_lba,
                                    if bg.header_crc_ok { "OK" } else { "ROTO" },
                                    if bg.entries_crc_ok { "OK" } else { "ROTO" }
                                )),
                                None => out.push(catalog::tf("fs_gpt_backup_bad", &[&(g.alternate_lba)])),
                            }
                        }
                    }
                    for (i, p) in g.partitions.iter().enumerate() {
                        out.push(catalog::tf("fs_part_row", &[&(i + 1), &(p.start_lba), &(p.end_lba), &(p.type_guid), &(p.name), &(pos_status(map, p.start_lba, p.end_lba - p.start_lba + 1))]));
                    }
                    if let Some(n) = partition {
                        match g.partitions.get(n.wrapping_sub(1)) {
                            Some(p) => {
                                base = p.start_lba;
                                base_note = catalog::tf("fs_gpt_part_sel", &[&(n), &(p.start_lba)]);
                            }
                            None => return Err((out, catalog::tf("fs_no_gpt", &[&(n)]))),
                        }
                    }
                }
            }
        }
    }
    if !gpt_shown {
        if let Some(m) = &mbr {
            let dominio = src.sector_count();
            let vivos: Vec<&MbrEntry> = m.entries.iter().filter(|e| e.sectors > 0 && e.kind != 0).collect();
            if m.is_gpt_protective() {
                out.push(catalog::t("fs_mbr_protector"));
            }
            // T45: sobre basura el sector 0 lista entradas con LBAs absurdos
            // que se leen como una tabla real. Aritmética en u64 (un LBA +
            // tamaño pueden pasar de u32) y cada entrada fuera del dominio se
            // marca como lo que es: un descarte honesto, no una fila más.
            let mut todas_fuera = !vivos.is_empty();
            for (i, e) in vivos.iter().enumerate() {
                let ini = e.start_lba;
                let fin = ini + e.sectors - 1;
                let fuera = ini >= dominio || fin >= dominio;
                if !fuera {
                    todas_fuera = false;
                }
                let mut marca = if e.bootable { "arrancable".to_string() } else { String::new() };
                if fuera {
                    if !marca.is_empty() {
                        marca.push(' ');
                    }
                    marca.push_str(&catalog::t("fs_mbr_beyond"));
                }
                out.push(catalog::tf("fs_mbr_row", &[&(i + 1), &format!("{:#04X}", e.kind), &ini, &fin, &marca]));
            }
            if todas_fuera {
                out.push(catalog::t("fs_mbr_all_beyond"));
            }
            if let Some(n) = partition {
                match m.entries.get(n.wrapping_sub(1)) {
                    Some(e) if e.sectors > 0 => {
                        base = e.start_lba;
                        base_note = catalog::tf("fs_mbr_sel", &[&(n), &(e.start_lba)]);
                    }
                    _ => return Err((out, catalog::tf("fs_no_mbr", &[&(n)]))),
                }
            }
        }
    }

    // 2) sistema de archivos en la base elegida
    let mut view = PartitionView { src, base };
    out.push(catalog::tf("fs_base_line", &[&(base_note)]));
    let sec0 = match read_sectors(&mut view, 0, 1) {
        Some(b) => b,
        None => return Err((out, catalog::t("fs_base_boot_read_err"))),
    };
    match detect_boot(&sec0) {
        BootKind::Ntfs => {
            out.push(catalog::t("fs_sig_ntfs"));
            let layout = match parse_ntfs_bpb(&sec0) {
                Some(l) => l,
                None => match locate_mft_by_scan(&mut view) {
                    Some((l, note)) => {
                        out.push(catalog::tf("fs_bpb_unreadable", &[&(note)]));
                        l
                    }
                    None => {
                        out.push(catalog::t("fs_layout_nderivable"));
                        return Ok(out);
                    }
                },
            };
            out.push(catalog::tf("fs_geom_ntfs", &[&(layout.sector_size), &(layout.sectors_per_cluster), &(layout.cluster_size), &(layout.cluster_count), &(layout.mft_record_size), &(layout.clusters_per_mft_record)]));
            out.push(catalog::tf("fs_mft_row", &[&format!("{:>12}", layout.mft_sector), &(pos_status(map, layout.mft_sector, 8 * layout.sectors_per_cluster as u64))]));
            out.push(catalog::tf("fs_mftmirr_row", &[&format!("{:>12}", layout.mftmirr_sector), &(pos_status(map, layout.mftmirr_sector, 8 * layout.sectors_per_cluster as u64))]));
            out.push(catalog::tf("fs_backup_row", &[&format!("{:>12}", layout.backup_boot_sector), &(pos_status(map, layout.backup_boot_sector, 1))]));
        }
        BootKind::Fat32 => {
            out.push(catalog::t("fs_sig_fat32"));
            match parse_fat32_bpb(&sec0) {
                Some(l) => {
                    out.push(catalog::tf("fs_geom_fat", &[&(l.sector_size), &(l.sectors_per_cluster), &(l.reserved_sectors), &(l.num_fats), &(l.fat_size), &(l.data_start), &(l.root_cluster), &(l.fsinfo_sector), &(l.backup_boot_offset)]));
                    out.push(catalog::tf("fs_state_fs", &[&(pos_status(map, 0, 1))]));
                    out.push(catalog::tf("fs_state_fat", &[&(pos_status(map, l.reserved_sectors as u64, 8))]));
                }
                None => out.push(catalog::t("fs_fat_layout_nderivable")),
            }
        }
        BootKind::Fat16 => out.push(catalog::t("fs_sig_fat16")),
        BootKind::ExFat => out.push(catalog::t("fs_sig_exfat")),
        BootKind::Unknown => {
            if has_boot_marker(&sec0) {
                out.push(catalog::t("fs_boot_55aa"));
            } else {
                out.push(catalog::t("fs_no_boot"));
            }
        }
    }
    Ok(out)
}

fn cmd_status(a: &FsArgs) -> ExitCode {
    let (label, mut src) = match open_ro(a) {
        Ok(v) => v,
        Err((e, _)) => return fs_err(e),
    };
    let map = match &a.map {
        Some(p) => match MapFile::load(p) {
            Ok(m) => Some(m),
            Err(e) => return fs_err(e),
        },
        None => None,
    };
    match fs_report_lines(&label, &mut *src, map.as_ref(), a.partition) {
        Ok(lines) => {
            for line in lines {
                println_safe!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err((lines, e)) => {
            // Como antes: lo ya dicho sale por stdout y el error por stderr.
            for line in lines {
                println_safe!("{line}");
            }
            fs_err(e)
        }
    }
}

pub(crate) fn ntfs_layout_for(src: &mut dyn SectorSource) -> Result<NtfsBpb, String> {
    let sec0 = read_sectors(src, 0, 1).ok_or(catalog::t("fs_boot_read_err"))?;
    if detect_boot(&sec0) != BootKind::Ntfs {
        return Err(catalog::t("fs_no_ntfs"));
    }
    if let Some(l) = parse_ntfs_bpb(&sec0) {
        return Ok(l);
    }
    locate_mft_by_scan(src)
        .map(|(l, note)| {
            eprintln_safe!("{}", catalog::tf("fs_bpb_warn", &[&(note)]));
            l
        })
        .ok_or_else(|| catalog::t("fs_bpb_no_mft"))
}

/// BPB FAT32 desde el sector de arranque de la base actual (para el `recover`
/// guiado cuando no hay NTFS).
pub(crate) fn fat32_layout_for(src: &mut dyn SectorSource) -> Result<Fat32Bpb, String> {
    let sec0 = read_sectors(src, 0, 1).ok_or(catalog::t("fs_boot_read_err"))?;
    parse_fat32_bpb(&sec0).ok_or(catalog::t("fs_fat_no_bpb"))
}

// --------------------------------------------- $Bitmap y tramos reclamados --

/// Sectores asignados según `$Bitmap` del volumen (bit = clúster en uso),
/// residente o no residente. `None` si el volumen no tiene `$Bitmap` o sus
/// datos no pueden leerse: el alcance de tallado se reduce entonces a
/// pendientes ∪ `--where`, sin inventar un bitmap.
pub fn bitmap_alloc(
    src: &mut dyn SectorSource,
    layout: &NtfsBpb,
    w: &MftWalk,
) -> Option<Vec<(u64, u64)>> {
    let e = w.entries.iter().find(|e| e.name == "$Bitmap")?;
    let spc = layout.sectors_per_cluster.max(1) as u64;
    let mut valor: Vec<u8> = Vec::new();
    if e.resident {
        let n = e.sectors.max(1) as usize;
        let mut raw = vec![0u8; n * 512];
        src.read_chunk(e.sector_start, n, &mut raw).ok()?;
        let rec = parse_mft_record(e.number, &raw)?;
        valor = rec.resident_bytes;
    } else {
        // lectura íntegra de sus runlists (lectura de oportunidad: solo
        // alimenta el alcance del tallado, nunca la extracción guiada)
        for r in &e.data_runs {
            if r.hole || r.lcn < 0 {
                return None; // $Bitmap sparse: no hay bitmap fiable
            }
            let len = (r.clusters * spc) as usize;
            let mut buf = vec![0u8; len];
            src.read_chunk(r.lcn as u64 * spc, len, &mut buf).ok()?;
            valor.extend_from_slice(&buf);
        }
    }
    if valor.is_empty() {
        return None;
    }
    let mut out: Vec<(u64, u64)> = Vec::new();
    for bit in 0..(valor.len() as u64) * 8 {
        if valor[(bit / 8) as usize] & (1u8 << (bit % 8)) == 0 {
            continue;
        }
        let sec = bit.checked_mul(spc)?;
        if let Some(last) = out.last_mut() {
            if last.0.saturating_add(last.1) == sec {
                last.1 += spc;
                continue;
            }
        }
        out.push((sec, spc));
    }
    Some(out)
}

/// Sectores que el recorrido ya reclama (registros y runlists de cada
/// entrada), fusionados y ordenados: lo que la guía «tiene con dueño» y el
/// tallado automático no debe pisar.
pub fn claimed_runs(w: &MftWalk, layout: &NtfsBpb) -> Vec<(u64, u64)> {
    let spc = layout.sectors_per_cluster.max(1) as u64;
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for e in &w.entries {
        if e.sectors > 0 {
            ranges.push((e.sector_start, e.sectors));
        }
        for r in &e.data_runs {
            if r.hole || r.lcn < 0 {
                continue; // un hueco sparse no reclama sectores
            }
            ranges.push((r.lcn as u64 * spc, r.clusters * spc));
        }
    }
    crate::carve::merge_ranges(ranges)
}

fn cmd_ls(a: &FsArgs) -> ExitCode {
    let (label, mut src) = match open_ro(a) {
        Ok(v) => v,
        Err((e, _)) => return fs_err(e),
    };
    let map = match &a.map {
        Some(p) => match MapFile::load(p) {
            Ok(m) => Some(m),
            Err(e) => return fs_err(e),
        },
        None => None,
    };
    let base = match a.partition {
        Some(n) => match partition_base(&mut *src, n) {
            Ok(b) => b,
            Err(e) => return fs_err(e),
        },
        None => 0,
    };
    let mut view = PartitionView { src: &mut *src, base };
    let layout = match ntfs_layout_for(&mut view) {
        Ok(l) => l,
        Err(e) => return fs_err(e),
    };
    let w = match walk_mft_merged(&mut view, map.as_ref(), &layout, a.max_entries) {
        Ok(w) => w,
        Err(e) => return fs_err(e),
    };
    let ch = children_map(&w);
    let Some(root) = root_index(&w) else {
        return fs_err(catalog::t("fs_no_root_dir"));
    };
    println_safe!("{}", catalog::tf("fs_mft_line", &[&(label), &(w.mft_start), &(w.mft_sectors), &(w.records_scanned), &(w.records_bad)]));
    let Some(target) = resolve_path(&w, &ch, root, &a.path) else {
        return fs_err(catalog::tf("fs_path_not_found", &[&(a.path)]));
    };
    fn print_tree(
        w: &MftWalk,
        ch: &HashMap<u64, Vec<usize>>,
        idx: usize,
        depth: usize,
        seen: &mut std::collections::HashSet<usize>,
    ) {
        if depth > 32 || !seen.insert(idx) {
            return;
        }
        let e = &w.entries[idx];
        println_safe!(
            "{}{}{:<44} {:<10}{}{}{}",
            "  ".repeat(depth),
            if e.is_directory { "[d] " } else { "    " },
            e.name,
            e.map_status,
            if e.deleted { catalog::t("ls_deleted_frag") } else { String::new() },
            if e.fixups_ok { String::new() } else { catalog::t("ls_fixups_frag") },
            if e.is_directory { String::new() } else { format!("  {} B", e.real_size) }
        );
        if let Some(kids) = ch.get(&e.number) {
            for &k in kids {
                print_tree(w, ch, k, depth + 1, seen);
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    print_tree(&w, &ch, target, 0, &mut seen);
    if w.truncated {
        eprintln_safe!("{}", catalog::tf("rec_truncated", &[&(w.entries.len())]));
    }
    ExitCode::SUCCESS
}

// ---------- visor fs vivo (pantalla = resultado; solo lectura) --------------

/// Filas de un directorio tal como las pinta `regrow fs ls`, numeradas: el
/// visor vivo selecciona por nº (la fila n corresponde a `kids()[n-1]`).
pub fn dir_listing_lines(w: &MftWalk, ch: &HashMap<u64, Vec<usize>>, idx: usize) -> Vec<String> {
    let mut v = Vec::new();
    let e = &w.entries[idx];
    let kids = ch.get(&e.number).cloned().unwrap_or_default();
    v.push(catalog::tf("fs_ruta_line", &[&(path_of(w, idx)), &(kids.len())]));
    for (i, &k) in kids.iter().enumerate() {
        let c = &w.entries[k];
        v.push(format!(
            "{}. {}{:<44} {:<10}{}{}{}",
            i + 1,
            if c.is_directory { "[d] " } else { "    " },
            c.name,
            c.map_status,
            if c.deleted { catalog::t("ls_deleted_frag") } else { String::new() },
            if c.fixups_ok { String::new() } else { catalog::t("ls_fixups_frag") },
            if c.is_directory {
                String::new()
            } else {
                format!("  {} B", c.real_size)
            }
        ));
    }
    v
}

/// Volcado hex canónico (estilo `hexdump -C`): offset, dos grupos de hasta
/// 8 bytes y ascii; lo no imprimible se pinta con puntos.
pub fn hex_dump_lines(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, chunk) in bytes.chunks(16).enumerate() {
        let off = (i * 16) as u64;
        let hexa: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        let left = hexa[..hexa.len().min(8)].join(" ");
        let right = if hexa.len() > 8 { hexa[8..].join(" ") } else { String::new() };
        let ascii: String = chunk
            .iter()
            .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
            .collect();
        out.push(format!("{off:08x}  {left:<23}  {right:<23}  |{ascii}|"));
    }
    out
}

/// Manija del visor fs vivo: abre la fuente (imagen, crudo o dev; mapa y
/// partición opcionales), recorre la $MFT una vez y deja leer bytes por
/// entrada. Es de SOLO LECTURA: ninguna ruta escribe el medio, igual que
/// el CLI `regrow fs`.
pub struct FsViewer {
    pub label: String,
    pub walk: MftWalk,
    pub root: usize,
    base: u64,
    src: Box<dyn SectorSource>,
    ch: HashMap<u64, Vec<usize>>,
}

impl FsViewer {
    /// Los mismos argumentos que acepta `regrow fs` tras el subcomando. Sin
    /// firma NTFS el error es la palabra honesta de siempre.
    pub fn open(args: &[String]) -> Result<FsViewer, (String, ExitCode)> {
        let a = parse_fs_args(args).map_err(|e| (e, ExitCode::from(2)))?;
        let (label, mut src) = open_ro(&a)?;
        let map = match &a.map {
            Some(p) => match MapFile::load(p) {
                Ok(m) => Some(m),
                Err(e) => return Err((e.to_string(), ExitCode::from(1))),
            },
            None => None,
        };
        let base = match a.partition {
            Some(n) => match partition_base(&mut *src, n) {
                Ok(b) => b,
                Err(e) => return Err((e, ExitCode::from(1))),
            },
            None => 0,
        };
        let mut view = PartitionView {
            src: &mut *src,
            base,
        };
        let layout = match ntfs_layout_for(&mut view) {
            Ok(l) => l,
            Err(e) => return Err((e, ExitCode::from(1))),
        };
        let walk = match walk_mft_merged(&mut view, map.as_ref(), &layout, a.max_entries) {
            Ok(w) => w,
            Err(e) => return Err((e, ExitCode::from(1))),
        };
        let ch = children_map(&walk);
        let Some(root) = root_index(&walk) else {
            return Err((
                catalog::t("fs_no_root_dir"),
                ExitCode::from(1),
            ));
        };
        Ok(FsViewer {
            label,
            walk,
            root,
            base,
            src,
            ch,
        })
    }

    pub fn listing(&self, idx: usize) -> Vec<String> {
        dir_listing_lines(&self.walk, &self.ch, idx)
    }

    /// Hijos en el mismo orden que las filas numeradas de `listing`.
    pub fn kids(&self, idx: usize) -> Vec<usize> {
        self.ch
            .get(&self.walk.entries[idx].number)
            .cloned()
            .unwrap_or_default()
    }

    /// Bytes donde vive una entrada (hasta `max_sectores`, para la vista hex);
    /// la lectura pasa por la misma vista de partición que usó el walk.
    pub fn read_entry(&mut self, idx: usize, max_sectores: usize) -> Vec<u8> {
        let e = &self.walk.entries[idx];
        let n = (e.sectors as usize).max(1).min(max_sectores);
        let mut view = PartitionView {
            src: &mut *self.src,
            base: self.base,
        };
        read_sectors(&mut view, e.sector_start, n).unwrap_or_default()
    }
}

pub(crate) fn partition_base(src: &mut dyn SectorSource, n: usize) -> Result<u64, String> {
    let s0 = read_sectors(src, 0, 1).ok_or(catalog::t("fs_sector0_read_err"))?;
    if src.sector_count() > 1 {
        if let Some(h) = read_sectors(src, 1, 1) {
            if h[0..8] == *b"EFI PART" {
                let num = u32::from_le_bytes(h[80..84].try_into().unwrap()) as usize;
                let esz = u32::from_le_bytes(h[84..88].try_into().unwrap()) as usize;
                let elba = u64::from_le_bytes(h[72..80].try_into().unwrap());
                let entries = read_sectors(src, elba, num * esz / SECTOR_SIZE + 1);
                if let Some(g) = parse_gpt(&h, entries.as_deref().unwrap_or(&[])) {
                    return g
                        .partitions
                        .get(n.wrapping_sub(1))
                        .map(|p| p.start_lba)
                        .ok_or(catalog::tf("fs_no_gpt", &[&(n)]));
                }
            }
        }
    }
    if let Some(m) = Mbr::parse(&s0) {
        return m
            .entries
            .get(n.wrapping_sub(1))
            .filter(|e| e.sectors > 0)
            .map(|e| e.start_lba)
            .ok_or(catalog::tf("fs_no_mbr", &[&(n)]));
    }
    Err(catalog::tf("fs_no_part_table", &[&(n)]))
}

fn cmd_report(a: &FsArgs) -> ExitCode {
    let Some(map_path) = &a.map else {
        return fs_err(catalog::t("fs_report_need_map"));
    };
    let map = match MapFile::load(map_path) {
        Ok(m) => m,
        Err(e) => return fs_err(e),
    };
    let mut src = match open_ro(a) {
        Ok((_, s)) => s,
        Err((e, _)) => return fs_err(e),
    };
    let base = match a.partition {
        Some(n) => match partition_base(&mut *src, n) {
            Ok(b) => b,
            Err(e) => return fs_err(e),
        },
        None => 0,
    };
    let mut view = PartitionView { src: &mut *src, base };
    let layout = match ntfs_layout_for(&mut view) {
        Ok(l) => l,
        Err(e) => return fs_err(e),
    };
    let w = match walk_mft_merged(&mut view, Some(&map), &layout, a.max_entries) {
        Ok(w) => w,
        Err(e) => return fs_err(e),
    };
    match &a.out {
        Some(p) => {
            let file = match std::fs::File::create(p) {
                Ok(f) => f,
                Err(e) => return fs_err(catalog::tf("write_err", &[&(p.display()), &(e)])),
            };
            let mut buf = std::io::BufWriter::new(file);
            let res = if a.runs {
                write_report_runs(&w, &layout, &map, &mut buf)
            } else {
                write_report(&w, &layout, &map, &mut buf)
            };
            match res {
                Ok(()) => {
                    if buf.flush().is_err() {
                        return fs_err(catalog::t("fs_report_close_err"));
                    }
                    eprintln_safe!("{}", catalog::tf("fs_report_done", &[&(p.display()), &(w.records_scanned), &(w.entries.len())]));
                    ExitCode::SUCCESS
                }
                Err(e) => fs_err(catalog::tf("fs_report_write_err", &[&(e)])),
            }
        }
        None => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            let res = if a.runs {
                write_report_runs(&w, &layout, &map, &mut lock)
            } else {
                write_report(&w, &layout, &map, &mut lock)
            };
            match res {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fs_err(catalog::tf("fs_report_write_err", &[&(e)])),
            }
        }
    }
}

pub fn cli_fs(args: &[String]) -> ExitCode {
    let Some(op) = args.first() else { return fs_usage() };
    if matches!(op.as_str(), "help" | "--help" | "-h") {
        return fs_usage();
    }
    let a = match parse_fs_args(&args[1..]) {
        Ok(a) => a,
        Err(e) => return fs_err(format!("error: {e}")),
    };
    match op.as_str() {
        "status" => cmd_status(&a),
        "ls" => cmd_ls(&a),
        "report" => cmd_report(&a),
        _ => fs_usage(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mapfile::MapFile;

    fn sector0_blank() -> Vec<u8> {
        let mut s = vec![0u8; 512];
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    // ---- firmas ----------------------------------------------------------

    #[test]
    fn detecta_ntfs_fat32_fat16() {
        let mut ntfs = sector0_blank();
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        assert_eq!(detect_boot(&ntfs), BootKind::Ntfs);

        let mut fat32 = sector0_blank();
        fat32[82..90].copy_from_slice(b"FAT32   ");
        assert_eq!(detect_boot(&fat32), BootKind::Fat32);

        let mut fat16 = sector0_blank();
        fat16[54..62].copy_from_slice(b"FAT16   ");
        assert_eq!(detect_boot(&fat16), BootKind::Fat16);

        let vacio = sector0_blank();
        assert_eq!(detect_boot(&vacio), BootKind::Unknown);
        assert!(!has_boot_marker(&[0u8; 511]));
        assert!(has_boot_marker(&sector0_blank()));
    }

    // ---- MBR --------------------------------------------------------------

    #[test]
    fn parsea_mbr_con_protector_gpt() {
        let mut s = sector0_blank();
        // entrada 0: protector GPT 0xEE cubriendo el disco
        s[446] = 0x00;
        s[446 + 4] = 0xEE;
        s[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        s[446 + 12..446 + 16].copy_from_slice(&4096u32.to_le_bytes());
        // entrada 1: vacía; entrada 2: arranqueable 0x07
        s[446 + 2 * 16] = 0x80;
        s[446 + 2 * 16 + 4] = 0x07;
        s[446 + 2 * 16 + 8..446 + 2 * 16 + 12].copy_from_slice(&2048u32.to_le_bytes());
        s[446 + 2 * 16 + 12..446 + 2 * 16 + 16].copy_from_slice(&2048u32.to_le_bytes());
        let mbr = Mbr::parse(&s).expect("MBR con marca debe parsear");
        assert!(mbr.is_gpt_protective());
        assert_eq!(mbr.entries[0].kind, 0xEE);
        assert_eq!(mbr.entries[1].kind, 0x00);
        assert!(mbr.entries[2].bootable);
        assert_eq!(mbr.entries[2].start_lba, 2048);
        assert_eq!(mbr.entries[2].sectors, 2048);
        assert!(!mbr.entries[0].bootable);
    }

    #[test]
    fn mbr_sin_marca_y_sin_tabla_no_parsea() {
        let mut s = vec![0u8; 512];
        s[3] = b'x';
        assert!(Mbr::parse(&s).is_none());
    }

    // ---- GPT ---------------------------------------------------------------

    fn gpt_fixture() -> (Vec<u8>, Vec<u8>) {
        // Disco sintético: header en LBA 1, entradas en LBA 2, datos 6..26,
        // backup del header en LBA 33. Una partición de datos + entrada vacía.
        let mut h = vec![0u8; 512];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // revisión
        h[12..16].copy_from_slice(&92u32.to_le_bytes()); // tamaño header
        h[24..32].copy_from_slice(&1u64.to_le_bytes()); // my_lba
        h[32..40].copy_from_slice(&33u64.to_le_bytes()); // alternate_lba
        h[40..48].copy_from_slice(&6u64.to_le_bytes()); // first_usable
        h[48..56].copy_from_slice(&26u64.to_le_bytes()); // last_usable
        h[56..72].copy_from_slice(&[7u8; 16]); // GUID disco
        h[72..80].copy_from_slice(&2u64.to_le_bytes()); // entradas LBA
        h[80..84].copy_from_slice(&2u32.to_le_bytes()); // nº entradas
        h[84..88].copy_from_slice(&128u32.to_le_bytes()); // tamaño entrada

        let mut entries = vec![0u8; 256];
        // GUID tipo «basic data» EBD0A0A2-B9E5-4433-87C0-68B6B72699C7
        entries[0..4].copy_from_slice(&0xEBD0_A0A2u32.to_le_bytes());
        entries[4..6].copy_from_slice(&0xB9E5u16.to_le_bytes());
        entries[6..8].copy_from_slice(&0x4433u16.to_le_bytes());
        entries[8..16].copy_from_slice(&[0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7]);
        entries[16..32].copy_from_slice(&[0xAAu8; 16]); // GUID único de partición
        entries[32..40].copy_from_slice(&6u64.to_le_bytes()); // start_lba
        entries[40..48].copy_from_slice(&25u64.to_le_bytes()); // end_lba
        // nombre UTF-16 «DATOS» en 56..
        for (i, c) in "DATOS".encode_utf16().enumerate() {
            entries[56 + i * 2..58 + i * 2].copy_from_slice(&c.to_le_bytes());
        }

        let arr_crc = crc32(&entries);
        h[88..92].copy_from_slice(&arr_crc.to_le_bytes());
        let hdr_crc = crc32(&h[..92]); // campo CRC a 0 durante el cálculo
        h[16..20].copy_from_slice(&hdr_crc.to_le_bytes());
        (h, entries)
    }

    #[test]
    fn gpt_valido_con_crcs() {
        let (h, e) = gpt_fixture();
        let g = parse_gpt(&h, &e).expect("fixture GPT debe parsear");
        assert!(g.header_crc_ok);
        assert!(g.entries_crc_ok);
        assert_eq!(g.my_lba, 1);
        assert_eq!(g.alternate_lba, 33);
        assert_eq!(g.first_usable, 6);
        assert_eq!(g.last_usable, 26);
        assert_eq!(g.entries_lba, 2);
        assert_eq!(g.partitions.len(), 1);
        let p = &g.partitions[0];
        assert_eq!(p.type_guid, "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7");
        assert_eq!(p.unique_guid, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
        assert_eq!(p.name, "DATOS");
        assert_eq!(p.start_lba, 6);
        assert_eq!(p.end_lba, 25);
    }

    #[test]
    fn gpt_header_corrupto_se_detecta() {
        let (mut h, e) = gpt_fixture();
        h[24] ^= 0xFF; // my_lba alterado tras calcular el CRC
        let g = parse_gpt(&h, &e).expect("parsea pero marca el CRC roto");
        assert!(!g.header_crc_ok);
        assert!(g.entries_crc_ok);
    }

    #[test]
    fn gpt_array_corrupto_se_detecta() {
        let (h, mut e) = gpt_fixture();
        e[0] ^= 0xFF; // type_guid alterado
        let g = parse_gpt(&h, &e).expect("parsea pero marca el CRC roto");
        assert!(g.header_crc_ok);
        assert!(!g.entries_crc_ok);
    }

    #[test]
    fn gpt_sin_firma_no_parsea() {
        let (mut h, e) = gpt_fixture();
        h[0] = b'X';
        assert!(parse_gpt(&h, &e).is_none());
    }

    // ---- BPB NTFS ----------------------------------------------------------

    fn ntfs_bpb_fixture() -> Vec<u8> {
        // Mini-volumen NTFS: 4096 sectores de 512 (sectors_nbr=4095, el último
        // es el arranque de respaldo), 8 sectores/cluster, $MFT en cluster 2
        // → sector 16; MFTMirr en cluster 6 → sector 48.
        // clusters_per_mft_record = -10 (0xF6, valor de formato real) → registro
        // de 2^10 = 1024 bytes por la regla canónica (<0 ⇒ 2^|n| bytes).
        let mut s = sector0_blank();
        s[3..11].copy_from_slice(b"NTFS    ");
        s[11..13].copy_from_slice(&512u16.to_le_bytes());
        s[13] = 8; // sectores por cluster
        // 14..16 reserved = 0; campos FAT a cero ya están.
        s[40..48].copy_from_slice(&4095u64.to_le_bytes()); // sectors_nbr
        s[0x30..0x38].copy_from_slice(&2u64.to_le_bytes()); // mft_lcn
        s[0x38..0x40].copy_from_slice(&6u64.to_le_bytes()); // mftmirr_lcn
        s[0x40] = 0xF6; // clusters_per_mft_record = -10 → 1024 bytes
        s[0x44] = 4; // clusters_per_index_record = 4 clusters
        s
    }

    #[test]
    fn bpb_ntfs_deriva_posiciones() {
        let s = ntfs_bpb_fixture();
        let b = parse_ntfs_bpb(&s).expect("BPB NTFS sintético debe parsear");
        assert_eq!(b.sector_size, 512);
        assert_eq!(b.sectors_per_cluster, 8);
        assert_eq!(b.cluster_size, 4096);
        assert_eq!(b.mft_lcn, 2);
        assert_eq!(b.mft_sector, 16);
        assert_eq!(b.mftmirr_sector, 48);
        assert_eq!(b.backup_boot_sector, 4095);
        assert_eq!(b.cluster_count, 4095 / 8);
        assert_eq!(b.mft_record_size, 1024); // regla canónica: -10 ⇒ 2^10
        assert_eq!(b.clusters_per_index_record, 4);
    }

    #[test]
    fn bpb_ntfs_rechaza_incoherentes() {
        // firma presente pero campos FAT sucios
        let mut s = ntfs_bpb_fixture();
        s[16] = 2; // nº de FATs ≠ 0 → no es NTFS coherente
        assert!(parse_ntfs_bpb(&s).is_none());
        // sectors_nbr = 0
        let mut s2 = ntfs_bpb_fixture();
        s2[40..48].copy_from_slice(&0u64.to_le_bytes());
        assert!(parse_ntfs_bpb(&s2).is_none());
        // spc no potencia de 2
        let mut s3 = ntfs_bpb_fixture();
        s3[13] = 3;
        assert!(parse_ntfs_bpb(&s3).is_none());
        // sin marca de arranque
        let mut s4 = ntfs_bpb_fixture();
        s4[510] = 0;
        assert!(parse_ntfs_bpb(&s4).is_none());
    }

    #[test]
    fn spc_derivado_del_par_espejo() {
        // MFT en sector 16 (LCN 2), MFTMirr en sector 48 (LCN 6):
        // Δsector 32 / Δlcn 4 = 8.
        assert_eq!(derive_spc_from_mft_pair(16, 2, 48, 6), Some(8));
        assert_eq!(derive_spc_from_mft_pair(48, 6, 16, 2), Some(8));
        // Δsector 8 / Δlcn 4 = 2 (potencia de 2) → aceptado
        assert_eq!(derive_spc_from_mft_pair(40, 2, 48, 6), Some(2));
        // Δ no divisible → None
        assert_eq!(derive_spc_from_mft_pair(17, 2, 48, 6), None);
        // 36/4 = 9, no potencia de 2 → None
        assert_eq!(derive_spc_from_mft_pair(12, 2, 48, 6), None);
        // mismo LCN (Δ 0) → None
        assert_eq!(derive_spc_from_mft_pair(16, 2, 48, 2), None);
    }

    // ---- BPB FAT32 ----------------------------------------------------------

    #[test]
    fn bpb_fat32_deriva_data_start() {
        let mut s = sector0_blank();
        s[82..90].copy_from_slice(b"FAT32   ");
        s[11..13].copy_from_slice(&512u16.to_le_bytes());
        s[13] = 4; // spc
        s[14..16].copy_from_slice(&32u16.to_le_bytes()); // reservados
        s[16] = 2; // nº FATs
        s[32..36].copy_from_slice(&1_048_576u32.to_le_bytes()); // sectores totales
        s[36..40].copy_from_slice(&1024u32.to_le_bytes()); // tamaño FAT
        s[44..48].copy_from_slice(&2u32.to_le_bytes()); // cluster raíz
        s[48..50].copy_from_slice(&1u16.to_le_bytes()); // fsinfo
        s[50..52].copy_from_slice(&6u16.to_le_bytes()); // backup boot offset
        let b = parse_fat32_bpb(&s).expect("BPB FAT32 sintético debe parsear");
        assert_eq!(b.sectors_per_cluster, 4);
        assert_eq!(b.num_fats, 2);
        assert_eq!(b.fat_size, 1024);
        assert_eq!(b.data_start, 32 + 2 * 1024);
        assert_eq!(b.total_sectors, 1_048_576);
        assert_eq!(b.backup_boot_offset, 6);
        // firma ausente → None
        s[82] = b'X';
        assert!(parse_fat32_bpb(&s).is_none());
    }

    // ---- productores de filas del visor (el panel vivo los consume) ------

    struct ImgSrc {
        data: Vec<u8>,
    }
    impl SectorSource for ImgSrc {
        fn sector_count(&self) -> u64 {
            self.data.len() as u64 / SECTOR_SIZE as u64
        }
        fn read_sector(&mut self, lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> std::io::Result<()> {
            let i = lba as usize * SECTOR_SIZE;
            if i + SECTOR_SIZE > self.data.len() {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "fuera"));
            }
            buf.copy_from_slice(&self.data[i..i + SECTOR_SIZE]);
            Ok(())
        }
        fn write_sector(&mut self, _lba: u64, _buf: &[u8; SECTOR_SIZE]) -> std::io::Result<()> {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "solo lectura"))
        }
    }

    fn bpb_fat32_sector() -> Vec<u8> {
        let mut s = sector0_blank();
        s[82..90].copy_from_slice(b"FAT32   ");
        s[11..13].copy_from_slice(&512u16.to_le_bytes());
        s[13] = 4;
        s[14..16].copy_from_slice(&32u16.to_le_bytes());
        s[16] = 2;
        s[32..36].copy_from_slice(&1_048_576u32.to_le_bytes());
        s[36..40].copy_from_slice(&1024u32.to_le_bytes());
        s[44..48].copy_from_slice(&2u32.to_le_bytes());
        s[48..50].copy_from_slice(&1u16.to_le_bytes());
        s[50..52].copy_from_slice(&6u16.to_le_bytes());
        s
    }

    #[test]
    fn fs_status_marca_las_entradas_mbr_que_no_caben_en_el_disco() {
        // T45: sobre basura el sector 0 lista entradas con LBAs absurdos que
        // se leen como una tabla real. Fuera del dominio se declaran como lo
        // que son, y la tabla entera se lee honestamente.
        let mut s = sector0_blank();
        s[446 + 4] = 0x07; // tipo NTFS/FAT
        s[446 + 8..446 + 12].copy_from_slice(&2_000_000_000u32.to_le_bytes());
        s[446 + 12..446 + 16].copy_from_slice(&1_500_000_000u32.to_le_bytes());
        let mut src = ImgSrc { data: s };
        let l = match fs_report_lines("basura", &mut src, None, None) {
            Ok(v) => v,
            Err((v, _)) => v, // el arranque puede fallar después de decir lo dicho
        };
        assert!(l.iter().any(|x| x.contains("beyond the disk")), "{l:?}");
        assert!(l.iter().any(|x| x.contains("leftover garbage")), "{l:?}");
        // y el LBA absurdo sale con su aritmética completa, sin envoltorios
        assert!(l.iter().any(|x| x.contains("2000000000..3499999999")), "{l:?}");
    }

    #[test]
    fn fs_report_lines_dice_lo_que_el_status_de_la_cli_dice() {
        // Mismas filas, en el mismo orden, que los println del status actual.
        let data = bpb_fat32_sector();
        let mut src = ImgSrc { data };
        let l = fs_report_lines("img", &mut src, None, None).expect("dominio FAT32 suelto");
        assert_eq!(
            l,
            vec![
                "source: img (1 sectors)".to_string(),
                "base: sector 0 of the domain".to_string(),
                "FAT32 signature present".to_string(),
                "geometry: 512 B/sector, 4 sectors/cluster, reserved 32, 2 FAT × 1024 sectors, data starts at 2080, root clusters 2, fsinfo 1, backup boot +6".to_string(),
                "  FS state per map: [—]".to_string(),
                "  FAT state per map: [—]".to_string(),
            ],
            "{l:?}"
        );

        // Sin sector de arranque reconocible: la frase exacta de siempre.
        let blank = sector0_blank();
        let mut src = ImgSrc { data: blank };
        let l = fs_report_lines("img", &mut src, None, None).unwrap();
        assert_eq!(
            l[2],
            "boot sector with 55AA mark but no known signature",
            "{l:?}"
        );
    }

    #[test]
    fn fs_report_lines_devuelve_lo_ya_dicho_cuando_falla() {
        // Un dominio suelto que pide partición: las filas ya IMPRESAS viajan
        // con el error, para que el cmd conserve el orden exacto (stdout
        // hasta donde había llegado, luego el error por stderr).
        let data = bpb_fat32_sector();
        let mut src = ImgSrc { data };
        let (lines, err) = fs_report_lines("img", &mut src, None, Some(1)).unwrap_err();
        assert_eq!(lines, vec!["source: img (1 sectors)".to_string()]);
        assert_eq!(
            err,
            "the domain is a loose partition (FS signature at sector 0): there is no partition table to select from"
        );
    }

    // ---- estado de rango desde mapfile --------------------------------------

    fn mapa_fixture() -> MapFile {
        // dominio 100: [0,10)+  [20,30)?  [40,50)- ; huecos = pendientes
        let mut m = MapFile::new(100);
        m.set(0, 10, MapStatus::Good, 0);
        m.set(20, 10, MapStatus::Scraped, 3);
        m.set(40, 10, MapStatus::Failed, 0);
        m
    }

    #[test]
    fn range_status_cubre_huecos_y_bordes() {
        let m = mapa_fixture();
        // rango completamente bueno
        assert_eq!(range_status(&m, 2, 5), (5, 0, 0));
        // hueco sin mapear cuenta como pendiente
        assert_eq!(range_status(&m, 10, 10), (0, 10, 0));
        // agotado
        assert_eq!(range_status(&m, 20, 10), (0, 0, 10));
        // mixto: cruza + (0..10), hueco (10..20), ? (20..30)
        assert_eq!(range_status(&m, 5, 25), (5, 10, 10));
        // fuera de dominio: topado
        assert_eq!(range_status(&m, 95, 10), (0, 5, 0));
        // rango más allá del dominio → sin dato
        assert_eq!(range_status(&m, 100, 5), (0, 0, 0));
        // etiqueta
        assert_eq!(status_label(5, 0, 0), "finished");
        assert_eq!(status_label(0, 10, 0), "pending");
        assert_eq!(status_label(0, 0, 10), "exhausted");
        assert_eq!(status_label(5, 10, 10), "mixed");
        assert_eq!(status_label(0, 0, 0), "no data");
    }

    // ---- mapping pairs ------------------------------------------------------

    #[test]
    fn runlists_golden() {
        // un tramo: longitud 1 byte, delta 1 byte.
        let r = decode_runs(&[0x11, 0x20, 0x02, 0x00]).unwrap();
        assert_eq!(r, vec![Run { clusters: 32, lcn: 2, hole: false }]);
        // dos tramos con delta acumulativo desde el LCN anterior.
        let r = decode_runs(&[0x11, 0x10, 0x05, 0x11, 0x08, 0x10, 0x00]).unwrap();
        assert_eq!(
            r,
            vec![Run { clusters: 16, lcn: 5, hole: false }, Run { clusters: 8, lcn: 21, hole: false }]
        );
        // delta negativo (complemento a 2).
        let r = decode_runs(&[0x11, 0x08, 0x05, 0x11, 0x04, 0xFF, 0x00]).unwrap();
        assert_eq!(
            r,
            vec![Run { clusters: 8, lcn: 5, hole: false }, Run { clusters: 4, lcn: 4, hole: false }]
        );
        // agujero sparse: nibble alto 0 con longitud > 0.
        let r = decode_runs(&[0x11, 0x05, 0x03, 0x01, 0x0A, 0x11, 0x02, 0x20, 0x00]).unwrap();
        assert_eq!(
            r,
            vec![
                Run { clusters: 5, lcn: 3, hole: false },
                Run { clusters: 10, lcn: 0, hole: true },
                Run { clusters: 2, lcn: 35, hole: false }, // 3 + 0x20
            ]
        );
        // longitudes multibyte (len 2, delta 3).
        let r = decode_runs(&[0x32, 0x34, 0x12, 0x21, 0x00, 0x01, 0x00]).unwrap();
        assert_eq!(r, vec![Run { clusters: 0x1234, lcn: 0x010021, hole: false }]);
        // truncado o sin terminador → None.
        assert!(decode_runs(&[0x21, 0x34]).is_none());
        assert!(decode_runs(&[0x11, 0x01, 0x01]).is_none());
        assert!(decode_runs(&[0x91, 0x01, 0x01, 0x01, 0x01]).is_none()); // delta de 9 bytes: inválido
        let big = decode_runs(&[0x81, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00]).unwrap();
        assert_eq!(big[0].clusters, 1);
        assert_eq!(big[0].lcn, 0x0101_0101_0101_0101);
    }

    // ---- registros MFT -------------------------------------------------------

    pub(crate) fn fn_attr(name: &str, parent: u64, dir: bool, real: u64) -> Vec<u8> {
        // Cabecera como la escribe el volumen verificado: val_len u32 @+16,
        // val_off u16 @+20; valor en +24 con nombre en +64 (sin
        // max_compression).
        let nb: Vec<u8> = name.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let vlen = 0x42 + nb.len();
        let alen = (24 + vlen + 7) / 8 * 8;
        let mut a = vec![0u8; alen];
        a[0..4].copy_from_slice(&0x30u32.to_le_bytes());
        a[4..8].copy_from_slice(&(alen as u32).to_le_bytes());
        a[16..20].copy_from_slice(&(vlen as u32).to_le_bytes()); // value length
        a[20..22].copy_from_slice(&24u16.to_le_bytes()); // value offset
        let v = 24usize;
        a[v..v + 8].copy_from_slice(&parent.to_le_bytes());
        a[v + 48..v + 56].copy_from_slice(&real.to_le_bytes());
        if dir {
            a[v + 56] = 0x02;
        }
        a[v + 64] = (nb.len() / 2) as u8;
        a[v + 65] = 2; // namespace WIN32
        a[v + 66..v + 66 + nb.len()].copy_from_slice(&nb);
        a
    }

    fn data_attr(runs: &[u8], real: u64) -> Vec<u8> {
        let rl_pad = (runs.len() + 7) / 8 * 8;
        let alen = 64 + rl_pad;
        let mut a = vec![0u8; alen];
        a[0..4].copy_from_slice(&0x80u32.to_le_bytes());
        a[4..8].copy_from_slice(&(alen as u32).to_le_bytes());
        a[8] = 1; // no residente
        a[16..24].copy_from_slice(&real.to_le_bytes()); // inicializado (+16)
        a[24..32].copy_from_slice(&real.to_le_bytes()); // asignado (+24)
        a[32..34].copy_from_slice(&64u16.to_le_bytes()); // runlist offset (+32)
        a[64..64 + runs.len()].copy_from_slice(runs);
        a
    }

    fn index_root_attr() -> Vec<u8> {
        let mut a = vec![0u8; 32];
        a[0..4].copy_from_slice(&0x90u32.to_le_bytes());
        a[4..8].copy_from_slice(&32u32.to_le_bytes());
        a
    }

    fn bitmap_attr() -> Vec<u8> {
        let mut a = vec![0u8; 40];
        a[0..4].copy_from_slice(&0xB0u32.to_le_bytes());
        a[4..8].copy_from_slice(&40u32.to_le_bytes());
        a
    }

    pub(crate) fn rec_bytes(flags: u16, attrs: &[Vec<u8>]) -> Vec<u8> {
        // Cabecera base real (MS-NTFS, verificada contra la imagen):
        // usa_off 0x30, attrs_offset 0x14, flags 0x16, colas raw == USA[0].
        let mut r = vec![0u8; 1024];
        r[0..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&48u16.to_le_bytes()); // usa_offset
        r[6..8].copy_from_slice(&3u16.to_le_bytes()); // usa_count
        r[8..16].copy_from_slice(&0x1234u64.to_le_bytes()); // LSN
        r[0x10..0x12].copy_from_slice(&1u16.to_le_bytes()); // secuencia
        r[0x12..0x14].copy_from_slice(&1u16.to_le_bytes()); // enlaces duros
        r[0x14..0x16].copy_from_slice(&56u16.to_le_bytes()); // attrs_offset
        r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        // USA @0x30: [secuencia, cola original bloque 1, cola bloque 2]
        r[0x30..0x32].copy_from_slice(&0x1234u16.to_le_bytes());
        r[0x32..0x34].copy_from_slice(&0xAAAAu16.to_le_bytes());
        r[0x34..0x36].copy_from_slice(&0xBBBBu16.to_le_bytes());
        let mut pos = 56usize;
        for a in attrs {
            assert!(pos + a.len() <= r.len(), "fixture desborda el registro");
            r[pos..pos + a.len()].copy_from_slice(a);
            pos += a.len();
        }
        // colas de bloque == USA[0]: raw con fixups pendientes (apply los
        // restaurará a 0xAAAA / 0xBBBB).
        r[510..512].copy_from_slice(&0x1234u16.to_le_bytes());
        r[1022..1024].copy_from_slice(&0x1234u16.to_le_bytes());
        r
    }

    #[test]
    fn registros_mft_se_parsean() {
        let rec0 = rec_bytes(1, &[fn_attr("$MFT", 0, false, 0), data_attr(&[0x11, 0x08, 0x02, 0x00], 32_768), bitmap_attr()]);
        let mft = parse_mft_record(0, &rec0).expect("$MFT sintética parseable");
        assert_eq!(mft.name.as_deref(), Some("$MFT"));
        assert_eq!(mft.parent, Some(0));
        assert!(!mft.deleted);
        assert!(mft.fixups_ok);
        assert!(mft.has_bitmap);
        assert_eq!(mft.data_runs, vec![Run { clusters: 8, lcn: 2, hole: false }]);

        assert!(parse_mft_record(1, &[7u8; 1024]).is_none(), "basura sin FILE → None");

        let rec2 = rec_bytes(1, &[fn_attr("hola.txt", 5, false, 1234), data_attr(&[0x11, 0x04, 0x0A, 0x00], 2048)]);
        let f = parse_mft_record(2, &rec2).unwrap();
        assert_eq!(f.name.as_deref(), Some("hola.txt"));
        assert_eq!(f.parent, Some(5));
        assert_eq!(f.real_size, 2048); // el max de $FILE_NAME e $DATA inicializado
        assert_eq!(f.data_runs, vec![Run { clusters: 4, lcn: 10, hole: false }]);
        assert!(!f.is_directory);

        let rec3 = rec_bytes(1, &[fn_attr("datos", 5, true, 0), index_root_attr()]);
        let d = parse_mft_record(3, &rec3).unwrap();
        assert!(d.is_directory);

        let rec4 = rec_bytes(0, &[fn_attr("borrado.txt", 5, false, 99)]);
        let del = parse_mft_record(4, &rec4).unwrap();
        assert!(del.deleted);
        assert_eq!(del.name.as_deref(), Some("borrado.txt"));

        let rec5 = rec_bytes(1, &[fn_attr(".", 5, true, 0), index_root_attr()]);
        let root = parse_mft_record(5, &rec5).unwrap();
        assert!(root.is_directory);
        assert_eq!(root.parent, Some(5));
    }

    #[test]
    fn geometria_verificada_en_imagen_real() {
        // Regresión de la cabecera real (cotejada byte a byte con los
        // registros 0 y 5 de una imagen NTFS del operativo): attrs_offset
        // 0x14, flags 0x16, USA @0x30 con count=3, valor residente con
        // val_off u16 @+16 y val_len u32 @+20, nombre en +64, tipos de
        // atributo 0x40/0x50/0xb0 como los escribe el volumen.
        let std_info = {
            let mut a = vec![0u8; 96];
            a[0..4].copy_from_slice(&0x10u32.to_le_bytes());
            a[4..8].copy_from_slice(&96u32.to_le_bytes());
            a[16..18].copy_from_slice(&24u16.to_le_bytes());
            a[20..24].copy_from_slice(&72u32.to_le_bytes());
            a
        };
        let rec0 = rec_bytes(1, &[
            std_info.clone(),
            fn_attr("$MFT", 0, false, 0),
            data_attr(&[0x32, 0x10, 0x00, 0x1c, 0x0c, 0x00], 32_768),
            bitmap_attr(),
        ]);
        let mft = parse_mft_record(0, &rec0).expect("registro 0 parseable");
        assert_eq!(mft.name.as_deref(), Some("$MFT"));
        assert!(!mft.deleted);
        assert!(mft.has_bitmap);
        assert_eq!(mft.data_runs[0].clusters, 0x10);
        assert_eq!(mft.data_runs[0].lcn, 0x0c1c);
        // Registro raíz: 0x40 INDEX_ROOT + 0x50 INDEX_ALLOC + 0xb0 BITMAP.
        let idx_root = {
            let mut a = vec![0u8; 40];
            a[0..4].copy_from_slice(&0x40u32.to_le_bytes());
            a[4..8].copy_from_slice(&40u32.to_le_bytes());
            a[16..18].copy_from_slice(&24u16.to_le_bytes());
            a[20..24].copy_from_slice(&16u32.to_le_bytes());
            a
        };
        let idx_alloc = {
            let mut a = vec![0u8; 80];
            a[0..4].copy_from_slice(&0x50u32.to_le_bytes());
            a[4..8].copy_from_slice(&80u32.to_le_bytes());
            a[8] = 1; // no residente
            a[9] = 4; // "$I30"
            a[10..12].copy_from_slice(&64u16.to_le_bytes());
            a[16..24].copy_from_slice(&4096u64.to_le_bytes()); // asignado
            a[32..34].copy_from_slice(&72u16.to_le_bytes()); // runlist @+72
            a[64..72].copy_from_slice(&"$I30".encode_utf16().flat_map(|u| u.to_le_bytes()).collect::<Vec<_>>());
            a[72..75].copy_from_slice(&[0x11, 0x01, 0x24]);
            a
        };
        let rec5 = rec_bytes(3, &[
            std_info,
            fn_attr(".", 5, true, 0),
            idx_root,
            idx_alloc,
            bitmap_attr(),
        ]);
        let root = parse_mft_record(5, &rec5).expect("registro raíz parseable");
        assert_eq!(root.name.as_deref(), Some("."));
        assert_eq!(root.parent, Some(5));
        assert!(root.is_directory);
        assert!(root.fixups_ok);
    }

    #[test]
    fn fixups_se_aplican_o_se_marcan() {
        // raw con fixups pendientes: cola == USA[0] → se restaura desde USA[i].
        let mut r = rec_bytes(1, &[fn_attr("x", 5, false, 0)]);
        assert!(apply_fixups(&mut r));
        assert_eq!(u16::from_le_bytes([r[510], r[511]]), 0xAAAA);
        assert_eq!(u16::from_le_bytes([r[1022], r[1023]]), 0xBBBB);
        // registro ya fixupeado: cola == su entrada USA; se acepta sin tocar.
        let mut r1 = rec_bytes(1, &[fn_attr("x", 5, false, 0)]);
        r1[510..512].copy_from_slice(&0xAAAAu16.to_le_bytes());
        assert!(apply_fixups(&mut r1));
        assert_eq!(u16::from_le_bytes([r1[510], r1[511]]), 0xAAAA);
        // caso desalineado (USA dudosa): se marca pero no se toca nada.
        let mut r2 = rec_bytes(1, &[fn_attr("x", 5, false, 0)]);
        r2[510..512].copy_from_slice(&0x2222u16.to_le_bytes());
        assert!(!apply_fixups(&mut r2));
        assert_eq!(u16::from_le_bytes([r2[510], r2[511]]), 0x2222);
    }

    // ---- caminante de $MFT e informes (fuente en memoria) ------------------

    pub(crate) struct Mem {
        pub(crate) data: Vec<u8>,
    }

    impl crate::source::SectorSource for Mem {
        fn sector_count(&self) -> u64 {
            self.data.len() as u64 / 512
        }
        fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> io::Result<()> {
            let at = lba as usize * 512;
            if at + 512 > self.data.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "fuera de rango"));
            }
            buf.copy_from_slice(&self.data[at..at + 512]);
            Ok(())
        }
        fn write_sector(&mut self, _lba: u64, _buf: &[u8; 512]) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "solo lectura"))
        }
    }

    /// Mini-imagen NTFS: BPB del fixture, $MFT en el sector 16 con 6 registros
    /// (1024 B): $MFT, basura, hola.txt, datos/, borrado.txt (borrado) y raíz.
    pub(crate) fn mini_imagen() -> (Mem, NtfsBpb) {
        let mut img = vec![0u8; 4096 * 512];
        img[0..512].copy_from_slice(&ntfs_bpb_fixture());
        let layout = parse_ntfs_bpb(&img[0..512]).unwrap();
        let recs: [Vec<u8>; 6] = [
            rec_bytes(1, &[fn_attr("$MFT", 0, false, 0), data_attr(&[0x11, 0x08, 0x02, 0x00], 32_768), bitmap_attr()]),
            vec![7u8; 1024],
            rec_bytes(1, &[fn_attr("hola.txt", 5, false, 1234), data_attr(&[0x11, 0x04, 0x0A, 0x00], 2048)]),
            rec_bytes(1, &[fn_attr("datos", 5, true, 0), index_root_attr()]),
            rec_bytes(0, &[fn_attr("borrado.txt", 5, false, 99)]),
            rec_bytes(1, &[fn_attr(".", 5, true, 0), index_root_attr()]),
        ];
        for (i, r) in recs.iter().enumerate() {
            let at = (16 + i * 2) * 512;
            img[at..at + 1024].copy_from_slice(r);
        }
        (Mem { data: img }, layout)
    }

    pub(crate) fn mini_mapa() -> MapFile {
        // $MFT terminada hasta el registro herido; hola pendiente; datos agotado.
        let mut m = MapFile::new(4096);
        m.set(16, 4, MapStatus::Good, 0);
        m.set(20, 2, MapStatus::Failed, 0);
        m.set(22, 2, MapStatus::Scraped, 3);
        m
    }

    fn dir_tag(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "regrow-fsview-{}-{}-{}",
            std::process::id(),
            tag,
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn el_listing_del_visor_reproduce_la_gramatica_de_ls() {
        // El visor fs pinta cada directorio con las mismas filas que
        // `regrow fs ls`, numeradas para poder seleccionarlas.
        let (mut mem, layout) = mini_imagen();
        let mapa = mini_mapa();
        let w = walk_mft_merged(&mut mem, Some(&mapa), &layout, 1_000).unwrap();
        let ch = children_map(&w);
        let raiz = root_index(&w).unwrap();
        let lineas = dir_listing_lines(&w, &ch, raiz);
        assert!(lineas[0].contains("entries"), "cabecera con conteo: {lineas:#?}");
        assert!(lineas.iter().any(|l| l.contains("hola.txt")));
        assert!(lineas.iter().any(|l| l.contains("[d]")), "los directorios se marcan");
        let filas: Vec<&String> = lineas[1..].iter().filter(|l| !l.trim().is_empty()).collect();
        assert!(!filas.is_empty());
        assert!(
            filas.iter().all(|l| l.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)),
            "toda fila de entrada empieza con su nº: {filas:#?}"
        );
        let hola = filas.iter().find(|l| l.contains("hola.txt")).unwrap();
        assert!(hola.contains("2048 B"), "los ficheros llevan su tamaño: {hola}");
    }

    #[test]
    fn el_hex_del_visor_es_hexdump_de_manual() {
        // Formato de `hexdump -C`: offset, dos grupos de bytes y ascii.
        let v = hex_dump_lines(&[0x41, 0x42, 0x43]);
        assert_eq!(v.len(), 1);
        assert!(v[0].starts_with("00000000  41 42 43"), "{v:#?}");
        assert!(v[0].ends_with("|ABC|"));
        let mut b = vec![0x61u8; 20];
        b[19] = 0xff;
        let v = hex_dump_lines(&b);
        assert_eq!(v.len(), 2);
        assert!(v[1].starts_with("00000010  "), "{v:#?}");
        assert!(v[1].contains("ff"));
        assert!(v[1].ends_with("|aaa.|"), "lo no imprimible se pinta con puntos");
        let v = hex_dump_lines(&[0x00, 0x25]);
        assert!(v[0].ends_with("|.%|"));
    }

    #[test]
    fn el_visor_abre_una_mini_ntfs_y_lee_los_bytes_de_una_entrada_sin_escribir() {        let dir = dir_tag("abre");
        let (mut mem, _) = mini_imagen();
        let img = dir.join("v.img");
        std::fs::write(&img, &mem.data).unwrap();
        let mapa = mini_mapa();
        let mp = dir.join("v.map");
        mapa.save(&mp).unwrap();
        let mut vis = FsViewer::open(&[
            img.to_string_lossy().into_owned(),
            "--map".into(),
            mp.to_string_lossy().into_owned(),
        ])
        .expect("la mini NTFS abre");
        assert!(!vis.label.is_empty());
        let lineas = vis.listing(vis.root);
        assert!(lineas.iter().any(|l| l.contains("hola.txt")));
        let idx = vis
            .walk
            .entries
            .iter()
            .position(|e| e.name == "hola.txt")
            .unwrap();
        assert!(vis.walk.entries[idx].sectors > 0);
        let bytes = vis.read_entry(idx, 2);
        assert!(!bytes.is_empty() && bytes.len() % 512 == 0, "lectura por sectores");
        // la apertura y la lectura no escriben: los bytes son idénticos
        assert_eq!(std::fs::read(&img).unwrap(), mem.data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "regenera tests/fixtures/t16_mini.img y su mapa para el smoke PTY del visor/recover"]
    fn regenera_la_mini_ntfs_de_smoke_en_fixtures() {
        // La misma monta de los tests de recover: hola.txt completo (run
        // pintado 0xA5) sobre la mini NTFS de 4096 sectores.
        let (mut mem, _) = mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(&base.join("t16_mini.img"), &mem.data).unwrap();
        let mut mapa = mini_mapa();
        mapa.set(80, 32, MapStatus::Good, 0);
        mapa.save(&base.join("t16_mini.map")).unwrap();
    }

    #[test]
    fn caminante_lista_sin_abortar_y_marca_estado() {
        let (mut mem, layout) = mini_imagen();
        let map = mini_mapa();
        let w = walk_mft(&mut mem, Some(&map), &layout, 100_000).expect("recorrido");
        // registros: 6 con nombre; la basura y los ceros cuentan como no parseables.
        assert_eq!(w.entries.len(), 5);
        assert!(w.records_bad >= 27);
        assert_eq!(w.mft_start, 16);
        let find = |n: &str| w.entries.iter().position(|e| e.name == n).unwrap();
        assert_eq!(w.entries[find("hola.txt")].map_status, "pending");
        assert_eq!(w.entries[find("datos")].map_status, "exhausted");
        assert_eq!(w.entries[find("$MFT")].map_status, "finished");
        assert!(w.entries[find("borrado.txt")].deleted);
        // la raíz se reconoce y el árbol queda montado pese al registro herido
        let root = root_index(&w).expect("raíz");
        assert_eq!(w.entries[root].number, 5);
        let ch = children_map(&w);
        let kids = ch.get(&5u64).unwrap();
        assert!(kids.iter().any(|&k| w.entries[k].name == "hola.txt"));
        let d = resolve_path(&w, &ch, root, "/datos").expect("ruta resolvible");
        assert_eq!(w.entries[d].name, "datos");
        assert_eq!(path_of(&w, find("hola.txt")), "/hola.txt");
        // sin mapa: estado «sin dato», recorrido idéntico
        let (mut mem2, _) = mini_imagen();
        let w2 = walk_mft(&mut mem2, None, &layout, 100_000).unwrap();
        assert_eq!(w2.entries.len(), 5);
        assert_eq!(w2.entries[find("hola.txt")].map_status, "no data");
    }

    #[test]
    fn pending_ranges_fusion_huecos() {
        let m = mini_mapa();
        let r = pending_ranges(&m);
        // hueco 0..16 (cerrado por el Good), corrida 20..fin de dominio.
        assert_eq!(r[0], (0, 16, "pending".to_string()));
        assert_eq!(r[1].0, 20);
        assert_eq!(r[1].1, 4096 - 20);
        assert_eq!(r[1].2, "mixed"); // hay pendientes y también agotados en la corrida
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn report_jsonl_golden() {
        let (mut mem, layout) = mini_imagen();
        let map = mini_mapa();
        let w = walk_mft(&mut mem, Some(&map), &layout, 100_000).unwrap();
        let mut out: Vec<u8> = Vec::new();
        write_report(&w, &layout, &map, &mut out).unwrap();
        let txt = String::from_utf8(out).unwrap();
        let lineas: Vec<&str> = txt.lines().collect();
        assert_eq!(lineas.len(), 3, "{txt}"); // dos tramos + resumen
        assert!(lineas[0].contains("\"tramo\":[0,16]"));
        assert!(lineas[0].contains("\"entradas\":[]"));
        assert!(lineas[1].contains("\"entradas_total\":6"), "línea tramo: {}", lineas[1]); // $MFT cuenta su registro y sus clusters; hola, registro y datos
        assert!(lineas[1].contains("\"ref\":0"));
        assert!(lineas[1].contains("\"nombre\":\"hola.txt\""));
        assert!(lineas[1].contains("\"path\":\"/hola.txt\""));
        assert!(lineas[1].contains("\"nombre\":\"borrado.txt\""));
        assert!(lineas[2].contains("\"tramos_con_metadatos\":1"));
        assert!(lineas[2].contains("\"registros_no_parseables\":27"));
    }

    // ---- Spec 004 T1: runs por entrada con solape mapfile ------------------

    pub(crate) fn resident_data_attr(value: &[u8]) -> Vec<u8> {
        // $DATA residente con la cabecera MS observada: val_len u32 @+16,
        // val_off u32 @+20, valor @+24. Relleno hasta múltiplo de 8: el
        // parser exige atributos alineados (guarda de registros corruptos).
        let total = (24 + value.len() + 7) & !7;
        let mut a = vec![0u8; total];
        a[0..4].copy_from_slice(&0x80u32.to_le_bytes());
        let total = total as u32;
        a[4..8].copy_from_slice(&total.to_le_bytes());
        a[8] = 0; // no_resident = 0
        a[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[20..24].copy_from_slice(&24u32.to_le_bytes());
        a[24..24 + value.len()].copy_from_slice(value);
        a
    }

    #[test]
    fn overlap_estado_por_tramos_en_fixture() {
        let (mut mem, layout) = mini_imagen();
        assert_eq!(layout.sectors_per_cluster, 8);
        let map = mini_mapa();
        let w = walk_mft(&mut mem, Some(&map), &layout, 100_000).unwrap();
        let ov = entry_overlap(&w, &layout, &map);
        assert_eq!(ov.len(), w.entries.len());
        let find = |n: &str| w.entries.iter().position(|e| e.name == n).unwrap();
        // hola.txt: 4 clusters @LCN10 ⇒ sectores 80..112, todo sin mapear.
        let h = &ov[find("hola.txt")];
        assert_eq!(h.runs.len(), 1);
        assert_eq!(h.runs[0].start, 80);
        assert_eq!(h.total, 32);
        assert_eq!(h.pending, 32);
        assert_eq!(h.exhausted, 0);
        assert_eq!(h.good, 0);
        assert_eq!(h.state, "parcial");
        assert_eq!(h.hurt_pct, 100);
        // $MFT: 8 clusters @LCN2 con spc=8 ⇒ sectores 16..80: 4 buenos,
        // 2 agotados (rascados), 2 pendientes del Failed y 56 del hueco sin mapear.
        let m = &ov[find("$MFT")];
        assert_eq!(m.total, 64);
        assert_eq!(m.good, 4);
        assert_eq!(m.exhausted, 2);
        assert_eq!(m.pending, 58);
        assert_eq!(m.state, "parcial");
        assert_eq!(m.hurt_pct, 93); // (58+2)·100/64, entero
        // Los informes posteriores consumen idx/number: deben seguir el orden del walk.
        assert!(ov.iter().enumerate().all(|(i, o)| o.idx == i));
        assert_eq!(ov[find("$MFT")].number, 0);
        assert_eq!(ov[find("hola.txt")].number, 2); // el slot 1 es basura
        assert_eq!(ov[find(".")].number, 5);
        // borrado.txt: tamaño declarado sin $DATA encontrada; datos/: directorio.
        assert_eq!(ov[find("borrado.txt")].state, "sin runs");
        assert_eq!(ov[find("datos")].state, "directorio");
        assert_eq!(ov[find("datos")].total, 0);
    }

    #[test]
    fn overlap_residente_use_el_registro_propio() {
        let (_, layout) = mini_imagen();
        let mut map = MapFile::new(64);
        map.set(0, 17, MapStatus::Good, 0);
        map.set(17, 1, MapStatus::Failed, 0);
        map.set(18, 46, MapStatus::Good, 0);
        let w = MftWalk {
            entries: vec![MftEntry {
                number: 9,
                name: "mini.txt".into(),
                parent: Some(5),
                is_directory: false,
                deleted: false,
                real_size: 4,
                sector_start: 16,
                sectors: 2,
                map_status: "mixed".to_string(),
                fixups_ok: true,
                data_runs: vec![],
                resident: true,
                source: "primario",
            }],
            mft_start: 16,
            mft_sectors: 2,
            records_scanned: 1,
            records_bad: 0,
            window_reads_failed: 0,
            truncated: false,
            mirror_limit: 0,
        };
        let ov = entry_overlap(&w, &layout, &map);
        assert!(ov[0].resident);
        assert_eq!(ov[0].runs.len(), 1);
        assert_eq!(ov[0].runs[0].start, 16);
        assert_eq!(ov[0].total, 2);
        assert_eq!(ov[0].good, 1);
        assert_eq!(ov[0].pending, 1);
        assert_eq!(ov[0].state, "parcial");
        assert_eq!(ov[0].hurt_pct, 50);
    }

    #[test]
    fn overlap_residente_detectado_por_parseo() {
        // $DATA residente ⇒ flag resident en el registro y en la entrada.
        let mut img = vec![0u8; 64 * 512];
        img[0..512].copy_from_slice(&ntfs_bpb_fixture());
        assert!(parse_ntfs_bpb(&img[0..512]).is_some());
        let rec = rec_bytes(
            1,
            &[fn_attr("mini.txt", 5, false, 0), resident_data_attr(b"hola")],
        );
        let parsed = parse_mft_record(1, &rec).expect("residente parseable");
        assert!(parsed.resident_data);
        assert_eq!(parsed.real_size, 4);
    }

    #[test]
    fn overlap_sparse_cuenta_y_runs_malformados_se_anotan() {
        let (_, layout) = mini_imagen();
        let mut map = MapFile::new(4096);
        map.set(0, 4096, MapStatus::Good, 0);
        let w = MftWalk {
            entries: vec![MftEntry {
                number: 7,
                name: "frag".into(),
                parent: Some(5),
                is_directory: false,
                deleted: false,
                real_size: 5120,
                sector_start: 0,
                sectors: 2,
                map_status: "finished".to_string(),
                fixups_ok: true,
                data_runs: vec![
                    Run { clusters: 4, lcn: 5, hole: false },
                    Run { clusters: 2, lcn: 0, hole: true },  // sparse: contenido cero conocido
                    Run { clusters: 1, lcn: -3, hole: false }, // LCN negativo: basura
                ],
                resident: false,
                source: "primario",
            }],
            mft_start: 16,
            mft_sectors: 2,
            records_scanned: 1,
            records_bad: 0,
            window_reads_failed: 0,
            truncated: false,
            mirror_limit: 0,
        };
        let ov = entry_overlap(&w, &layout, &map);
        assert_eq!(ov[0].runs.len(), 2); // el malformado no entra como run
        assert_eq!(ov[0].skipped_runs, 1);
        assert!(ov[0].runs[1].sparse);
        assert_eq!(ov[0].total, 32 + 16);
        assert_eq!(ov[0].good, 32 + 16);
        assert_eq!(ov[0].pending, 0);
        assert_eq!(ov[0].state, "completo");
    }

    // ---- Spec 004 T2: fs report --runs --------------------------------------

    #[test]
    fn report_runs_por_entrada_en_fixture() {
        let (mut mem, layout) = mini_imagen();
        let map = mini_mapa();
        let w = walk_mft(&mut mem, Some(&map), &layout, 100_000).unwrap();
        let mut out = Vec::new();
        write_report_runs(&w, &layout, &map, &mut out).unwrap();
        let lineas: Vec<String> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lineas.len(), w.entries.len() + 1); // una por entrada + resumen
        let find = |n: &str| {
            lineas
                .iter()
                .position(|l| l.contains(&format!("\"nombre\":\"{n}\"")))
                .unwrap()
        };
        // hola.txt: su único run (80..112) sin mapear entero.
        let h = &lineas[find("hola.txt")];
        assert!(h.contains("\"estado\":\"parcial\""));
        assert!(h.contains("\"tramo\":[80,112]"));
        assert!(h.contains("\"pendientes\":32"));
        assert!(h.contains("\"herido_pct\":100"));
        // $MFT: 64 sectores 16..80 → 4 buenos, 2 agotados, 58 pendientes.
        let m = &lineas[find("$MFT")];
        assert!(m.contains("\"tramo\":[16,80]"));
        assert!(m.contains("\"buenos\":4"));
        assert!(m.contains("\"agotados\":2"));
        assert!(m.contains("\"herido_pct\":93"));
        // Estados especiales; el borrado se marca, no desaparece del informe.
        assert!(lineas[find("datos")].contains("\"estado\":\"directorio\""));
        assert!(lineas[find("borrado.txt")].contains("\"estado\":\"sin runs\""));
        assert!(lineas[find("borrado.txt")].contains("\"borrado\":true"));
        // Resumen por estado al final.
        let r = &lineas[lineas.len() - 1];
        assert!(r.contains("\"entradas\":5"));
        assert!(r.contains("\"completas\":0"));
        assert!(r.contains("\"parciales\":2"));
        assert!(r.contains("\"sin_runs\":1"));
        assert!(r.contains("\"directorios\":2"));
    }

    #[test]
    fn report_runs_serializa_huecos_sparse_y_runs_basura() {
        let (_, layout) = mini_imagen();
        let mut map = MapFile::new(4096);
        map.set(0, 4096, MapStatus::Good, 0);
        let w = MftWalk {
            entries: vec![MftEntry {
                number: 7,
                name: "frag".into(),
                parent: Some(5),
                is_directory: false,
                deleted: false,
                real_size: 5120,
                sector_start: 0,
                sectors: 2,
                map_status: "finished".to_string(),
                fixups_ok: true,
                data_runs: vec![
                    Run { clusters: 4, lcn: 5, hole: false },
                    Run { clusters: 2, lcn: 0, hole: true },
                    Run { clusters: 1, lcn: -3, hole: false },
                ],
                resident: false,
                source: "primario",
            }],
            mft_start: 16,
            mft_sectors: 2,
            records_scanned: 1,
            records_bad: 0,
            window_reads_failed: 0,
            truncated: false,
            mirror_limit: 0,
        };
        let mut out = Vec::new();
        write_report_runs(&w, &layout, &map, &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("\"tramo\":[40,72]")); // LCN5 × 8 sectores
        assert!(s.contains("\"hueco\":16")); // sparse: solo tamaño, sin posición
        assert!(s.contains("\"runs_ignorados\":1"));
        assert!(s.contains("\"estado\":\"completo\""));
    }

    #[test]
    fn parse_fs_acepta_runs_y_rechaza_lo_desconocido() {
        let a = parse_fs_args(&["img.raw".into(), "--map".into(), "m.map".into(), "--runs".into()]).unwrap();
        assert!(a.runs);
        let b = parse_fs_args(&["img.raw".into()]).unwrap();
        assert!(!b.runs);
        assert!(parse_fs_args(&["img.raw".into(), "--run".into()]).is_err());
    }

    // ---- Spec 004 T3: jerarquía con espejo ----------------------------------

    #[test]
    fn merged_recupera_registro_herido_desde_el_espejo() {
        let (mut mem, layout) = mini_imagen();
        assert_eq!(layout.mftmirr_sector, 48);
        // Destruimos el registro primario 0 ($MFT) y colocamos su copia en el espejo.
        // El espejo queda fuera del span con un run de 4 clusters (16..47): así el
        // walk plano no lo reescanea como slot primario.
        mem.data[16 * 512..18 * 512].fill(0xEE);
        let rec0 = rec_bytes(
            1,
            &[fn_attr("$MFT", 0, false, 0), data_attr(&[0x11, 0x04, 0x02, 0x00], 16_384), bitmap_attr()],
        );
        mem.data[48 * 512..48 * 512 + 1024].copy_from_slice(&rec0);
        let map = mini_mapa();
        let w = walk_mft_merged(&mut mem, Some(&map), &layout, 100_000).unwrap();
        // El espejo cubre un clúster: 4 registros de 1024 (límite declarado).
        assert_eq!(w.mirror_limit, 4);
        let e = w.entries.iter().find(|e| e.name == "$MFT").expect("$MFT recuperada del espejo");
        assert_eq!(e.number, 0);
        assert_eq!(e.source, "espejo");
        // El resto sigue siendo primario.
        assert_eq!(w.entries.iter().filter(|e| e.source == "espejo").count(), 1);
        assert_eq!(w.entries.iter().filter(|e| e.source == "primario").count(), 4);
    }

    #[test]
    fn merged_marca_supervivientes_con_fixups_dudosos() {
        let (mut mem, layout) = mini_imagen();
        // Registro 2 (hola.txt) con cola de arreglo USA dudosa: parseable pero marcado.
        let at = (16 + 2 * 2) * 512;
        mem.data[at + 510..at + 512].copy_from_slice(&0x2222u16.to_le_bytes());
        let map = mini_mapa();
        let w = walk_mft_merged(&mut mem, Some(&map), &layout, 100_000).unwrap();
        let e = w.entries.iter().find(|e| e.name == "hola.txt").unwrap();
        assert!(!e.fixups_ok);
        assert_eq!(e.source, "superviviente");
        assert_eq!(w.entries.iter().filter(|e| e.source == "superviviente").count(), 1);
    }

    #[test]
    fn merged_sin_espejo_legible_no_inventa_nada() {
        let (mut mem, layout) = mini_imagen(); // espejo lleno de ceros
        let map = mini_mapa();
        let w = walk_mft_merged(&mut mem, Some(&map), &layout, 100_000).unwrap();
        assert_eq!(w.mirror_limit, 4); // límite estructural declarado aunque esté vacío
        assert_eq!(w.entries.iter().filter(|e| e.source == "espejo").count(), 0);
        assert_eq!(w.entries.len(), 5); // el walk primario queda intacto
    }

    // ---- Spec 004 T4: rutas reconstruidas robustas --------------------------

    #[test]
    fn merged_rutas_funcionan_con_padres_del_espejo() {
        let (mut mem, layout) = mini_imagen();
        mem.data[16 * 512..18 * 512].fill(0xEE);
        let rec0 = rec_bytes(
            1,
            &[fn_attr("$MFT", 0, false, 0), data_attr(&[0x11, 0x04, 0x02, 0x00], 16_384), bitmap_attr()],
        );
        mem.data[48 * 512..48 * 512 + 1024].copy_from_slice(&rec0);
        let map = mini_mapa();
        let w = walk_mft_merged(&mut mem, Some(&map), &layout, 100_000).unwrap();
        let idx = |n: &str| w.entries.iter().position(|e| e.name == n).unwrap();
        // La entrada rescatada del espejo conserva su ruta canónica.
        assert_eq!(path_of(&w, idx("$MFT")), "/$MFT");
        assert_eq!(path_of(&w, idx("hola.txt")), "/hola.txt");
        assert_eq!(path_of(&w, idx("datos")), "/datos");
        let ch = children_map(&w);
        let root = root_index(&w).expect("raíz presente");
        assert_eq!(resolve_path(&w, &ch, root, "/datos"), Some(idx("datos")));
        // El borrado se resuelve pero queda marcado, no desaparece.
        assert!(w.entries[idx("borrado.txt")].deleted);
        assert_eq!(path_of(&w, idx("borrado.txt")), "/borrado.txt");
    }

    #[test]
    fn ruta_orfa_es_parcial_y_no_inventa_padres() {
        let w = MftWalk {
            entries: vec![
                MftEntry {
                    number: 5,
                    name: ".".into(),
                    parent: Some(5),
                    is_directory: true,
                    deleted: false,
                    real_size: 0,
                    sector_start: 26,
                    sectors: 2,
                    map_status: "pending".to_string(),
                    fixups_ok: true,
                    data_runs: vec![],
                    resident: false,
                    source: "primario",
                },
                MftEntry {
                    number: 9,
                    name: "frag".into(),
                    parent: Some(999), // padre que jamás apareció en el walk
                    is_directory: false,
                    deleted: false,
                    real_size: 10,
                    sector_start: 40,
                    sectors: 2,
                    map_status: "pending".to_string(),
                    fixups_ok: true,
                    data_runs: vec![],
                    resident: false,
                    source: "superviviente",
                },
            ],
            mft_start: 16,
            mft_sectors: 32,
            records_scanned: 16,
            records_bad: 14,
            window_reads_failed: 0,
            truncated: false,
            mirror_limit: 0,
        };
        let idx = w.entries.iter().position(|e| e.name == "frag").unwrap();
        assert_eq!(path_of(&w, idx), "/frag"); // mejor esfuerzo, sin inventar el 999
        let ch = children_map(&w);
        let root = root_index(&w).unwrap();
        assert_eq!(resolve_path(&w, &ch, root, "/frag"), None); // inalcanzable desde la raíz
    }

    #[test]
    fn ruta_anti_ciclo_termina_siempre() {
        // Cadena A↔B con ciclo: el guard de vistos debe cortarla.
        let mut entries = Vec::new();
        for n in 0..40u64 {
            entries.push(MftEntry {
                number: n,
                name: format!("n{n}"),
                parent: Some((n + 1) % 40), // ciclo de 40 nodos
                is_directory: false,
                deleted: false,
                real_size: 1,
                sector_start: 16 + n * 2,
                sectors: 2,
                map_status: "finished".to_string(),
                fixups_ok: true,
                data_runs: vec![],
                resident: false,
                source: "primario",
            });
        }
        let w = MftWalk {
            entries,
            mft_start: 16,
            mft_sectors: 80,
            records_scanned: 40,
            records_bad: 0,
            window_reads_failed: 0,
            truncated: false,
            mirror_limit: 0,
        };
        let p = path_of(&w, 0); // no debe colgar ni desbordar
        assert!(p.split('/').filter(|s| !s.is_empty()).count() <= 32);
    }

    #[test]
    fn nombre_marcado_e5_se_registra_como_borrado_sin_renombrar() {
        let (mut mem, layout) = mini_imagen();
        // Slot 10: nombre con marca de borrado estilo 0xE5 (nombre intacto).
        let rec = rec_bytes(1, &[fn_attr("\u{E5}caida.txt", 5, false, 7)]);
        mem.data[(16 + 10 * 2) * 512..(16 + 10 * 2) * 512 + 1024].copy_from_slice(&rec);
        let map = mini_mapa();
        let w = walk_mft_merged(&mut mem, Some(&map), &layout, 100_000).unwrap();
        let e = w.entries.iter().find(|e| e.name == "\u{E5}caida.txt").expect("entrada presente");
        assert!(e.deleted); // marcada como borrada…
        assert_eq!(e.name, "\u{E5}caida.txt"); // …sin tocarle el nombre
    }

    #[test]
    fn parse_args_flags_consumen_valores() {
        let s = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<String>>();
        let a = parse_fs_args(&s(&[
            "img.raw", "--map", "m.map", "--partition", "2", "--path", "/datos", "--max-entries", "500",
        ]))
        .expect("flags con valores deben consumir su valor");
        assert_eq!(a.image.as_deref(), Some("img.raw"));
        assert_eq!(a.map, Some(PathBuf::from("m.map")));
        assert_eq!(a.partition, Some(2));
        assert_eq!(a.path, "/datos");
        assert_eq!(a.max_entries, 500);
        assert!(parse_fs_args(&s(&["x", "--map"])).is_err());
        assert!(parse_fs_args(&s(&["x", "--nope"])).is_err());
        assert!(parse_fs_args(&s(&["x", "y"])).is_err());
    }

    #[test]
    fn spc_derivable_del_propio_record() {        // $MFT física en el sector 16, su run dice lcn 2 → spc 8.
        assert_eq!(spc_from_self(16, 2), Some(8));
        // en un volumen real del mismo patrón: 6.291.456 / 786.432 = 8.
        assert_eq!(spc_from_self(6_291_456, 786_432), Some(8));
    }

    // ---- Spec 004 T12b: caminante FAT32 --------------------------------------

    /// Volumen FAT32 sintético: 128 sectores de 512, 1 sector/clúster,
    /// BPB en 0, FAT1 en 1 (1 sector, 128 entradas), datos desde 2,
    /// raíz en clúster 2 (sector 2).
    pub(crate) fn fat_volume() -> (Mem, Fat32Bpb) {
        let mut img = vec![0u8; 128 * 512];
        img[0..512].copy_from_slice(&sector0_blank());
        img[11..13].copy_from_slice(&512u16.to_le_bytes());
        img[13] = 1; // sectores por clúster
        img[14..16].copy_from_slice(&1u16.to_le_bytes()); // reservados
        img[16] = 1; // nº de FAT
        img[32..36].copy_from_slice(&128u32.to_le_bytes()); // total sectores
        img[36..40].copy_from_slice(&1u32.to_le_bytes()); // fat_size
        img[44..48].copy_from_slice(&2u32.to_le_bytes()); // root_cluster
        img[82..90].copy_from_slice(b"FAT32   ");
        let bpb = parse_fat32_bpb(&img[0..512]).expect("BPB FAT32 del fixture");
        // FAT1 (sector 1): cabecera + cadenas.
        let fat_at = |i: usize| 512 + i * 4;
        let put = |i: usize, v: u32, img: &mut Vec<u8>| img[fat_at(i)..fat_at(i) + 4].copy_from_slice(&v.to_le_bytes());
        put(0, 0x0F8, &mut img);
        put(1, 0xFFFFFF, &mut img);
        put(2, 0x0FFF_FFFF, &mut img); // raíz (fin de cadena)
        put(3, 4, &mut img); // HOLA.TXT: 3→4
        put(4, 0x0FFF_FFFF, &mut img);
        put(5, 0x0FFF_FFFF, &mut img); // LFN: un clúster
        put(6, 0x0FFF_FFFF, &mut img); // DOCS
        put(7, 8, &mut img); // LOOP.TXT: bucle 7→8→7
        put(8, 7, &mut img);
        put(9, 0x0FFF_FFFF, &mut img); // borrada OIDO.TXT
        put(10, 0x0FFF_FFFF, &mut img); // LEEME.TXT
        put(11, 0x0FFF_FFF7, &mut img); // MALA.TXT: clúster defectuoso
        // Directorio raíz (clúster 2 = sector 2).
        let dir = |off: usize, e: Vec<u8>, img: &mut Vec<u8>| img[off..off + 32].copy_from_slice(&e);
        let root = 2 * 512;
        dir(root, fat_dir_entry(b"VOL        ", 0x08, 0, 0), &mut img);
        dir(root + 32, fat_dir_entry(b"HOLA.TXT   ", 0x20, 3, 1500), &mut img);
        dir(root + 64, fat_lfn_entry(1, "Informe final"), &mut img);
        dir(root + 96, fat_lfn_entry(2, ".txt"), &mut img);
        dir(root + 128, fat_dir_entry(b"INFORM~1TXT", 0x20, 5, 700), &mut img);
        dir(
            root + 160,
            fat_dir_entry(&[0xE5, b'O', b'I', b'D', b'O', b' ', b' ', b' ', b'T', b'X', b'T'], 0x20, 9, 300),
            &mut img,
        );
        dir(root + 192, fat_dir_entry(b"DOCS       ", 0x10, 6, 0), &mut img);
        dir(root + 224, fat_dir_entry(b"LOOP.TXT   ", 0x20, 7, 1024), &mut img);
        dir(root + 256, fat_dir_entry(b"MALA.TXT   ", 0x20, 11, 4096), &mut img);
        // DOCS (clúster 6 = sector 6): . .. LEEME.TXT
        let docs = 6 * 512;
        dir(docs, fat_dir_entry(b".          ", 0x10, 6, 0), &mut img);
        dir(docs + 32, fat_dir_entry(b"..         ", 0x10, 2, 0), &mut img);
        dir(docs + 64, fat_dir_entry(b"LEEME   TXT", 0x20, 10, 100), &mut img);
        // Contenido de datos: cada clúster con su número como patrón.
        for c in [3u8, 4, 5, 9, 10, 11] {
            img[(c as usize) * 512..(c as usize + 1) * 512].fill(c);
        }
        (Mem { data: img }, bpb)
    }

    fn fat_dir_entry(name: &[u8; 11], attr: u8, cluster: u32, size: u32) -> Vec<u8> {
        let mut e = vec![0u8; 32];
        e[0..11].copy_from_slice(name);
        e[11] = attr;
        e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        e[26..28].copy_from_slice(&((cluster & 0xFFFF) as u16).to_le_bytes());
        e[28..32].copy_from_slice(&size.to_le_bytes());
        e
    }

    fn fat_lfn_entry(seq: u8, text: &str) -> Vec<u8> {
        // Entrada LFN (attr 0x0F): 13 unidades UTF-16 en 1..11, 14..26, 28..39.
        let mut e = vec![0u8; 32];
        e[0] = seq; // la última llevaría 0x40|seq; el lector no depende de ello
        e[11] = 0x0F;
        let units: Vec<u16> = text.encode_utf16().collect();
        let slots: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (i, off) in slots.iter().enumerate() {
            if let Some(u) = units.get(i) {
                e[*off..*off + 2].copy_from_slice(&u.to_le_bytes());
            } else if i == units.len() {
                e[*off..*off + 2].copy_from_slice(&0u16.to_le_bytes()); // fin
            } else {
                e[*off..*off + 2].copy_from_slice(&0xFFFFu16.to_le_bytes());
            }
        }
        e
    }

    #[test]
    fn fat_walk_lista_directorios_cadenas_y_borradas() {
        let (mut mem, bpb) = fat_volume();
        let w = walk_fat_with_map(&mut mem, &bpb, None, 100_000).unwrap();
        let names: Vec<String> = w.entries.iter().map(|e| e.name.clone()).collect();
        // La etiqueta de volumen no es un fichero; "." y ".." no aparecen.
        assert!(!names.iter().any(|n| n.starts_with("VOL") || n == "." || n == ".."));
        let idx = |n: &str| w.entries.iter().position(|e| e.name == n).unwrap();
        let h = &w.entries[idx("HOLA.TXT")];
        assert_eq!(h.first_cluster, 3);
        assert_eq!(h.clusters, vec![3, 4]);
        assert_eq!(h.runs, vec![(3, 2)]); // 1 sector/clúster, contiguos fusionados
        assert_eq!(h.size, 1500);
        assert!(w.entries[idx("DOCS")].is_directory);
        // Ruta reconstruida desde el padre.
        assert_eq!(path_of_fat(&w, idx("LEEME.TXT")), "/DOCS/LEEME.TXT");
        assert_eq!(path_of_fat(&w, idx("HOLA.TXT")), "/HOLA.TXT");
        // Borrada 0xE5: marcada como borrada, nombre intacto (candado).
        let o = w.entries.iter().find(|e| e.deleted).expect("entrada borrada presente");
        assert_eq!(o.name, "\u{E5}OIDO.TXT");
        assert_eq!(o.clusters, vec![9]);
    }

    #[test]
    fn fat_lfn_reconstruido_y_cadenas_rotas_avisadas() {
        let (mut mem, bpb) = fat_volume();
        let w = walk_fat_with_map(&mut mem, &bpb, None, 100_000).unwrap();
        let idx = |n: &str| w.entries.iter().position(|e| e.name == n).unwrap();
        // Nombre largo reconstruido desde las dos entradas LFN.
        assert_eq!(w.entries[idx("Informe final.txt")].clusters, vec![5]);
        // Clúster defectuoso en la cadena: se corta, no se inventa.
        let m = &w.entries[idx("MALA.TXT")];
        assert_eq!(m.clusters, vec![11]);
        assert!(m.chain_broken);
        // Bucle 7→8→7: se corta al repetir el primero.
        let l = &w.entries[idx("LOOP.TXT")];
        assert_eq!(l.clusters, vec![7, 8]);
        assert!(l.chain_broken);
        assert_eq!(w.chain_warnings, 2);
    }

    #[test]
    fn fat_solape_con_mapfile_coherente() {
        let (mut mem, bpb) = fat_volume();
        let mut map = MapFile::new(128);
        map.set(0, 128, MapStatus::Good, 0);
        map.set(4, 1, MapStatus::Failed, 0); // HOLA.TXT tiene un sector herido
        let w = walk_fat_with_map(&mut mem, &bpb, Some(&map), 100_000).unwrap();
        let idx = |n: &str| w.entries.iter().position(|e| e.name == n).unwrap();
        assert_eq!(w.entries[idx("HOLA.TXT")].map_status, "pending");
        assert_eq!(w.entries[idx("LEEME.TXT")].map_status, "finished");
    }

    // ---- Spec 004 T15: $Bitmap y tramos reclamados ----------------------------

    fn walk_de(entries: Vec<MftEntry>) -> MftWalk {
        MftWalk {
            entries,
            mft_start: 16,
            mft_sectors: 12,
            records_scanned: 6,
            records_bad: 0,
            window_reads_failed: 0,
            truncated: false,
            mirror_limit: 4,
        }
    }

    #[test]
    fn bitmap_alloc_decode_asigna_tramos_sin_inventar() {
        let (mem, layout) = mini_imagen(); // spc = 8 en el fixture
        let mut data = mem.data;
        let rec = rec_bytes(1, &[resident_data_attr(&[0x9C, 0x04])]);
        data[100 * 512..100 * 512 + 1024].copy_from_slice(&rec);
        let mut src = Mem { data };
        let w = walk_de(vec![MftEntry {
            number: 64,
            name: "$Bitmap".into(),
            parent: None,
            is_directory: false,
            deleted: false,
            real_size: 2,
            sector_start: 100,
            sectors: 2,
            map_status: "finished".to_string(),
            fixups_ok: true,
            data_runs: Vec::new(),
            resident: true,
            source: "primario",
        }]);
        // bits 2,3,4,7,10 con spc 8 ⇒ tramos de sectores fusionados.
        let got = bitmap_alloc(&mut src, &layout, &w).expect("$Bitmap residente legible");
        assert_eq!(got, vec![(16, 24), (56, 8), (80, 8)]);
        // sin $Bitmap no hay bitmap: None, nada se inventa.
        let w2 = walk_de(Vec::new());
        assert!(bitmap_alloc(&mut src, &layout, &w2).is_none());
    }

    #[test]
    fn claimed_runs_cubre_registros_y_runlists() {
        let (_, layout) = mini_imagen(); // spc = 8
        let w = walk_de(vec![
            MftEntry {
                number: 64,
                name: "a".into(),
                parent: None,
                is_directory: false,
                deleted: false,
                real_size: 0,
                sector_start: 100,
                sectors: 2,
                map_status: "finished".to_string(),
                fixups_ok: true,
                data_runs: vec![
                    Run { clusters: 3, lcn: 20, hole: false },
                    Run { clusters: 1, lcn: 8, hole: false },
                    Run { clusters: 1, lcn: -1, hole: true },
                ],
                resident: false,
                source: "primario",
            },
            MftEntry {
                number: 65,
                name: "b".into(),
                parent: None,
                is_directory: false,
                deleted: false,
                real_size: 0,
                sector_start: 101,
                sectors: 2,
                map_status: "finished".to_string(),
                fixups_ok: true,
                data_runs: vec![Run { clusters: 1, lcn: 30, hole: false }],
                resident: false,
                source: "primario",
            },
        ]);
        // registros 100..103 fusionados; runs lcn*8; el hueco sparse no reclama.
        assert_eq!(claimed_runs(&w, &layout), vec![(64, 8), (100, 3), (160, 24), (240, 8)]);
    }

    // ---- localización de LBAs de estructura (T6, spec 008) ----------------

    /// Cabecera GPT declarada a voluntad, con sus CRC reales, y su array de
    /// entradas (todo vacío = sin particiones: la localización no las necesita).
    fn gpt_declarada(my_lba: u64, alternate_lba: u64, entries_lba: u64, n: u32, entry_size: u32) -> (Vec<u8>, Vec<u8>) {
        let mut h = vec![0u8; 512];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my_lba.to_le_bytes());
        h[32..40].copy_from_slice(&alternate_lba.to_le_bytes());
        h[40..48].copy_from_slice(&(entries_lba + 1).to_le_bytes());
        h[48..56].copy_from_slice(&(alternate_lba.saturating_sub(1)).to_le_bytes());
        h[56..72].copy_from_slice(&[0xAAu8; 16]);
        h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        h[80..84].copy_from_slice(&n.to_le_bytes());
        h[84..88].copy_from_slice(&entry_size.to_le_bytes());
        let e = vec![0u8; (n * entry_size) as usize];
        let arr_crc = crc32(&e);
        h[88..92].copy_from_slice(&arr_crc.to_le_bytes());
        let hdr_crc = crc32(&h[..92]);
        h[16..20].copy_from_slice(&hdr_crc.to_le_bytes());
        (h, e)
    }

    fn particion(start_lba: u64, end_lba: u64) -> GptPartition {
        GptPartition {
            type_guid: "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7".to_string(),
            unique_guid: "11111111-1111-1111-1111-111111111111".to_string(),
            name: String::new(),
            start_lba,
            end_lba,
            attrs: 0,
        }
    }

    #[test]
    fn structure_lbas_localizan_el_layout_canonico_de_512() {
        let (hp, ep) = gpt_declarada(1, 4095, 2, 128, 128);
        let (hb, eb) = gpt_declarada(4095, 1, 4063, 128, 128);
        let p = parse_gpt(&hp, &ep).expect("cabecera primaria debe parsear");
        let b = parse_gpt(&hb, &eb).expect("cabecera backup debe parsear");
        let part = particion(2048, 3071);
        let s = structure_lbas(4096, 512, Some(&p), Some(&b), Some(&part), BootBackupRule::LastSectorOfVolume);
        assert_eq!(s.protective_mbr, Some(0));
        assert_eq!(s.gpt_primary_header, Some(1));
        assert_eq!(s.gpt_primary_array, Some((2, 33)), "128×128 = 32 sectores de 512");
        assert_eq!(s.gpt_backup_header, Some(4095));
        assert_eq!(s.gpt_backup_array, Some((4063, 4094)), "el array backup termina justo antes de su header");
        assert_eq!(s.boot, Some(2048), "el arranque es el LBA 0 del volumen");
        assert_eq!(s.boot_backup, Some(3071), "NTFS: último sector del volumen");
        assert!(s.beyond_domain.is_empty(), "nada declarado fuera del dominio");
    }

    #[test]
    fn structure_lbas_localizan_el_layout_canonico_de_4kn() {
        // Mismo disco declarado con sectores de 4096: los 16 KiB del array son
        // 4 sectores, no 32. La localización respeta el tamaño del dominio.
        let (hp, ep) = gpt_declarada(1, 4095, 2, 128, 128);
        let (hb, eb) = gpt_declarada(4095, 1, 4091, 128, 128);
        let p = parse_gpt(&hp, &ep).unwrap();
        let b = parse_gpt(&hb, &eb).unwrap();
        let part = particion(2048, 3071);
        let s = structure_lbas(4096, 4096, Some(&p), Some(&b), Some(&part), BootBackupRule::LastSectorOfVolume);
        assert_eq!(s.gpt_primary_array, Some((2, 5)));
        assert_eq!(s.gpt_backup_array, Some((4091, 4094)));
        assert_eq!(s.boot, Some(2048));
        assert_eq!(s.boot_backup, Some(3071));
        assert!(s.beyond_domain.is_empty());
    }

    #[test]
    fn structure_lbas_lee_el_offset_de_respaldo_que_declara_el_bpb() {
        // FAT32: el respaldo no está al final del volumen sino donde el propio
        // BPB sano lo declara (`+6`).
        let (hp, ep) = gpt_declarada(1, 4095, 2, 128, 128);
        let g = parse_gpt(&hp, &ep).unwrap();
        let part = particion(3072, 3583);
        let s = structure_lbas(4096, 512, Some(&g), None, Some(&part), BootBackupRule::DeclaredOffset(6));
        assert_eq!(s.boot, Some(3072));
        assert_eq!(s.boot_backup, Some(3078), "base + 6, dicho por el BPB");
    }

    #[test]
    fn structure_lbas_espejan_la_copia_sana_cuando_falta_la_otra() {
        // Solo la copia primaria declara: el par backup se localiza donde la
        // primaria dice que vive su contraparte (alternate_lba) y con la
        // colocación canónica respecto a ese header.
        let (hp, ep) = gpt_declarada(1, 4095, 2, 128, 128);
        let p = parse_gpt(&hp, &ep).unwrap();
        let s = structure_lbas(4096, 512, Some(&p), None, None, BootBackupRule::LastSectorOfVolume);
        assert_eq!(s.gpt_backup_header, Some(4095));
        assert_eq!(s.gpt_backup_array, Some((4063, 4094)));
        assert_eq!(s.boot, None, "sin partición declarada no se localiza arranque alguno");
        assert_eq!(s.boot_backup, None);

        // Y al revés: solo la copia backup declara.
        let (hb, eb) = gpt_declarada(4095, 1, 4063, 128, 128);
        let b = parse_gpt(&hb, &eb).unwrap();
        let s = structure_lbas(4096, 512, None, Some(&b), None, BootBackupRule::LastSectorOfVolume);
        assert_eq!(s.gpt_primary_header, Some(1));
        assert_eq!(s.gpt_primary_array, Some((2, 33)));
    }

    #[test]
    fn structure_lbas_declaran_lo_que_el_dominio_no_alcanza() {
        // Dominio de 1000 sectores con una tabla que habla de un disco de 4096
        // y una partición que empieza más allá: lo inalcanzable se declara,
        // jamás se inventa ni se recorta a un valor plausible.
        let (hp, ep) = gpt_declarada(1, 4095, 2, 128, 128);
        let p = parse_gpt(&hp, &ep).unwrap();
        let part = particion(2048, 3071);
        let s = structure_lbas(1000, 512, Some(&p), None, Some(&part), BootBackupRule::LastSectorOfVolume);
        assert_eq!(s.protective_mbr, Some(0));
        assert_eq!(s.gpt_primary_header, Some(1));
        assert_eq!(s.gpt_primary_array, Some((2, 33)), "dentro del dominio: alcanzable");
        assert_eq!(s.gpt_backup_header, None);
        assert_eq!(s.gpt_backup_array, None);
        assert_eq!(s.boot, None);
        assert_eq!(s.boot_backup, None);
        assert!(s.beyond_domain.contains(&"gpt_backup_header".to_string()));
        assert!(s.beyond_domain.contains(&"boot".to_string()));
        assert!(s.beyond_domain.contains(&"boot_backup".to_string()));
    }

    #[test]
    fn structure_lbas_sin_tamaño_de_sector_no_inventan_posiciones() {
        let (hp, ep) = gpt_declarada(1, 4095, 2, 128, 128);
        let p = parse_gpt(&hp, &ep).unwrap();
        let s = structure_lbas(4096, 0, Some(&p), None, None, BootBackupRule::LastSectorOfVolume);
        assert_eq!(s.gpt_primary_header, Some(1), "el header lo declara la propia cabecera");
        assert_eq!(s.gpt_primary_array, None, "sin tamaño de sector no se sabe cuántos sectores ocupa el array");
        assert!(s.beyond_domain.contains(&"sector_size".to_string()));
    }
}

#[cfg(test)]
mod tests_real {
    use super::*;

    #[test]
    fn registro_real_0_se_parsea() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/rec0_mft.bin");
        let Ok(raw) = std::fs::read(path) else {
            return; // fixture opcional: solo presente cuando se copia
        };
        let rec = parse_mft_record(0, &raw).expect("registro 0 real parseable");
        assert_eq!(rec.name.as_deref(), Some("$MFT"));
        assert!(rec.fixups_ok);
        let ext = extent_from_runs(&rec.data_runs, 8).expect("extensión desde runs reales");
        assert_eq!(ext.0, 786432 * 8);
    }

    #[test]
    fn registro_real_archivo_grande_se_parsea() {
        // Archivo usuario real (01.mp4): cabecera $DATA no residente con los
        // tamaños en +40/+48/+56 (trío coherente) y runlist en +64.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/rec49_mft.bin");
        let Ok(raw) = std::fs::read(path) else {
            return;
        };
        let rec = parse_mft_record(49, &raw).expect("registro 49 real parseable");
        assert_eq!(rec.name.as_deref(), Some("01.mp4"));
        assert!(!rec.deleted);
        assert_eq!(rec.real_size, 0x47B4_000);
        assert_eq!(rec.data_runs.iter().map(|r| r.clusters).sum::<u64>(), 0x47B4);
    }

    #[test]
    fn trio_de_tamanos_no_coherente_cede_a_ms() {
        // Un $DATA al estilo MS (real@16, alloc@24) con basura en +40..+56
        // debe quedar en los campos MS.
        let mut a = vec![0u8; 72];
        a[0..4].copy_from_slice(&0x80u32.to_le_bytes());
        a[4..8].copy_from_slice(&72u32.to_le_bytes());
        a[8] = 1;
        a[16..24].copy_from_slice(&1234u64.to_le_bytes());
        a[24..32].copy_from_slice(&2048u64.to_le_bytes());
        a[32..34].copy_from_slice(&64u16.to_le_bytes());
        a[40..56].copy_from_slice(&[0xFFu8; 16]);
        a[64] = 0x00; // runlist vacío
        let rec_bytes = {
            let mut r = vec![0u8; 1024];
            r[0..4].copy_from_slice(b"FILE");
            r[4..6].copy_from_slice(&48u16.to_le_bytes());
            r[6..8].copy_from_slice(&3u16.to_le_bytes());
            r[0x14..0x16].copy_from_slice(&56u16.to_le_bytes());
            r[0x16..0x18].copy_from_slice(&1u16.to_le_bytes());
            r[56..128].copy_from_slice(&a);
            r[510..512].copy_from_slice(&[0u8; 2]);
            r[1022..1024].copy_from_slice(&[0u8; 2]);
            r
        };
        let rec = parse_mft_record(9, &rec_bytes).expect("parseable");
        assert_eq!(rec.real_size, 2048);
    }
}
