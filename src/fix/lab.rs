//! Banco de pruebas sintético de la capa `fix` (T2, spec 008). Fabrica en
//! memoria un disco GPT completo con dos particiones mínima (NTFS con backup
//! boot y FAT32 con FSInfo y respaldo `+6`) y lo escribe en un archivo
//! temporal cuando el test lo pide. Jamás medios reales: solo bytes computados.
//! Todos los builders se autovalidan con los parsers de `fsops`.

use crate::mapfile::crc32;

pub const SS: usize = 512;
pub const DISK_SECTORS: u64 = 4096;
pub const NTFS_BASE: u64 = 2048; // partición A: 2048..=3071 (1024 sectores)
pub const NTFS_LAST: u64 = 3071;
pub const FAT_BASE: u64 = 3072; // partición B: 3072..=3583 (512 sectores)

/// GUID de partición de datos básica ( endian mixto como exige el estándar).
pub fn guid_basic_data() -> [u8; 16] {
    [0xA2, 0xA0, 0xD0, 0x07, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC1, 0x68, 0xB6, 0xB7, 0x25, 0x11, 0x27]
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

/// Sector de arranque NTFS mínimo pero coherente (BPB válido para
/// `parse_ntfs_bpb`): 512 B/sector, 8 sectores/clúster, volumen de 1024
/// sectores (sectors_nbr = 1023; el backup boot es el último sector).
pub fn ntfs_boot_sector() -> Vec<u8> {
    let mut s = vec![0u8; SS];
    s[0..3].copy_from_slice(&[0xEB, 0x00, 0x00]); // salto de arranque inofensivo
    s[3..11].copy_from_slice(b"NTFS    ");
    put_u16(&mut s, 11, SS as u16);
    s[13] = 8; // sectores por clúster (potencia de 2)
    s[21] = 0xF8; // descriptor de medio (@0x15)
    put_u64(&mut s, 0x28, NTFS_LAST - NTFS_BASE); // sectors_nbr = 1023
    put_u64(&mut s, 0x30, 16); // mft_lcn = clúster 16
    put_u64(&mut s, 0x38, 2); // mftmirr_lcn = clúster 2 (espejo clásico)
    s[0x40] = (-10i8) as u8; // clusters_per_mft_record → 2^10 = 1024 B
    s[0x44] = 1i8 as u8; // clusters_per_index_record
    s[0x48..0x50].copy_from_slice(&[0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF]); // serial
    s[510] = 0x55;
    s[511] = 0xAA;
    s
}

/// Réplica del producto de campo: copia de una partición sin tabla propia.
/// El sector 0 es su propio arranque NTFS con texto de bootstrap en
/// 446..462 — donde un MBR declararía entradas: ruido que ninguna geometría
/// debe tomar por tabla — y su copia exacta en el último sector del dominio.
pub fn imagen_particion_ntfs(sectors: usize) -> Vec<u8> {
    assert!(sectors >= 8, "el laboratorio de particiones necesita al menos 8 sectores");
    let mut boot = ntfs_boot_sector();
    boot[446..462].copy_from_slice(b"ra reiniciar...\r");
    put_u64(&mut boot, 0x28, sectors as u64 - 1); // sectors_nbr = span(0..=end)
    let mut img = vec![0u8; sectors * SS];
    img[..SS].copy_from_slice(&boot);
    img[(sectors - 1) * SS..sectors * SS].copy_from_slice(&boot);
    img
}

/// Sector de arranque FAT32 mínimo pero coherente: 512 B/sector, 4/clúster,
/// reservado 32, 2 FAT de 4 sectores, raíz en clúster 2, FSInfo en +1 y
/// respaldo en +6 (`parse_fat32_bpb` los exige declarados).
pub fn fat32_boot_sector() -> Vec<u8> {
    let mut s = vec![0u8; SS];
    s[0..3].copy_from_slice(&[0xEB, 0x00, 0x00]);
    s[82..90].copy_from_slice(b"FAT32   ");
    put_u16(&mut s, 11, SS as u16);
    s[13] = 4; // sectores por clúster (potencia de 2)
    put_u16(&mut s, 14, 32); // sectores reservados
    s[21] = 0xF8; // descriptor de medio (@0x15)
    s[16] = 2; // nº de FAT (@0x10)
    put_u32(&mut s, 32, 512); // total_sectors32 = 512
    put_u32(&mut s, 36, 4); // sectores por FAT
    put_u32(&mut s, 44, 2); // clúster raíz
    put_u16(&mut s, 48, 1); // sector FSInfo
    put_u16(&mut s, 50, 6); // sector del respaldo del arranque
    s[510] = 0x55;
    s[511] = 0xAA;
    s
}

/// Sector FSInfo mínimo (magic canónico en ambos extremos).
pub fn fat32_fsinfo_sector() -> Vec<u8> {
    let mut s = vec![0u8; SS];
    put_u32(&mut s, 0, 0x4161_5252); // "RRaA"
    put_u32(&mut s, 508, 0xAA55_0000); // firma de cierre
    put_u32(&mut s, 16, 0xFFFF_FFFF); // recuento libre: desconocido
    s
}

fn gpt_entry(start: u64, end: u64, unique: [u8; 16]) -> Vec<u8> {
    let mut e = vec![0u8; 128];
    e[0..16].copy_from_slice(&guid_basic_data());
    e[16..32].copy_from_slice(&unique);
    put_u64(&mut e, 32, start);
    put_u64(&mut e, 40, end); // inclusivo, como el estándar
    e
}

/// Cabecera GPT (posición `my_lba`) con su array de entradas colocado en
/// `entries_lba`, CRC de array puesto y CRC de cabecera calculado.
fn write_gpt_header(disk: &mut [u8], my_lba: u64, alternate: u64, entries_lba: u64, entries: &[u8]) {
    let n_entries = entries.len() / 128;
    put_u64(disk, (my_lba as usize) * SS + 24, my_lba);
    put_u64(disk, (my_lba as usize) * SS + 32, alternate);
    put_u64(disk, (my_lba as usize) * SS + 40, 34); // primer utilizable
    put_u64(disk, (my_lba as usize) * SS + 48, DISK_SECTORS - 34); // último utilizable
    put_u64(disk, (my_lba as usize) * SS + 72, entries_lba);
    put_u32(disk, (my_lba as usize) * SS + 80, n_entries as u32);
    put_u32(disk, (my_lba as usize) * SS + 84, 128);
    let arr_crc = crc32(entries);
    put_u32(disk, (my_lba as usize) * SS + 88, arr_crc);
    // CRC propio: con el campo de CRC a cero durante el cálculo.
    let hdr_at = (my_lba as usize) * SS;
    put_u32(disk, hdr_at + 16, 0);
    let hdr_crc = crc32(&disk[hdr_at..hdr_at + 92]);
    put_u32(disk, hdr_at + 16, hdr_crc);
}

/// Disco sintético completo: protective MBR + GPT primario (1..33) + dos
/// particiones con su estructura (NTFS boot+backup; FAT32 boot, FSInfo y
/// `+6`) + GPT backup (4063..4095). Determinista byte a byte.
pub fn disco_gpt_ntfs_fat() -> Vec<u8> {
    let mut disk = vec![0u8; (DISK_SECTORS as usize) * SS];

    // 1) protective MBR (entradas en 446..462, marca 0x55AA al final)
    let mbr = 446usize;
    disk[mbr + 4] = 0xEE; // entrada 0: protector GPT
    put_u32(&mut disk, mbr + 8, 1);
    put_u32(&mut disk, mbr + 12, (DISK_SECTORS - 1) as u32);
    disk[510] = 0x55;
    disk[511] = 0xAA;

    // 2) array primario de entradas (sectores 2..33), 128 entradas
    let mut entries = vec![0u8; 128 * 128];
    let e_a = gpt_entry(NTFS_BASE, NTFS_LAST, [0x11u8; 16]);
    let e_b = gpt_entry(FAT_BASE, 3583, [0x22u8; 16]);
    entries[..128].copy_from_slice(&e_a);
    entries[128..256].copy_from_slice(&e_b);
    disk[(2 * SS)..(2 * SS + entries.len())].copy_from_slice(&entries);

    // 3) cabecera primaria @1
    let h = SS; // sector 1
    disk[h..h + 8].copy_from_slice(b"EFI PART");
    put_u32(&mut disk, h + 8, 0x0001_0000); // revisión
    put_u32(&mut disk, h + 12, 92); // tamaño de cabecera
    disk[h + 56..h + 72].copy_from_slice(&[0xAAu8; 16]); // GUID de disco
    write_gpt_header(&mut disk, 1, DISK_SECTORS - 1, 2, &entries);

    // 4) GPT backup: array 4063..4094 y cabecera @4095
    let be_at = ((DISK_SECTORS - 33) as usize) * SS; // sector 4063
    disk[be_at..be_at + entries.len()].copy_from_slice(&entries);
    let bh = ((DISK_SECTORS - 1) as usize) * SS; // sector 4095
    disk[bh..bh + 8].copy_from_slice(b"EFI PART");
    put_u32(&mut disk, bh + 8, 0x0001_0000);
    put_u32(&mut disk, bh + 12, 92);
    disk[bh + 56..bh + 72].copy_from_slice(&[0xAAu8; 16]);
    write_gpt_header(&mut disk, DISK_SECTORS - 1, 1, DISK_SECTORS - 33, &entries);

    // 5) NTFS: boot @2048 y backup al último sector de la partición
    let boot = ntfs_boot_sector();
    disk[(NTFS_BASE as usize) * SS..((NTFS_BASE as usize) + 1) * SS].copy_from_slice(&boot);
    disk[(NTFS_LAST as usize) * SS..((NTFS_LAST as usize) + 1) * SS].copy_from_slice(&boot);

    // 6) FAT32: boot @3072, FSInfo @+1, respaldo @+6
    let fboot = fat32_boot_sector();
    disk[(FAT_BASE as usize) * SS..((FAT_BASE as usize) + 1) * SS].copy_from_slice(&fboot);
    let fs = fat32_fsinfo_sector();
    disk[((FAT_BASE + 1) as usize) * SS..((FAT_BASE + 2) as usize) * SS].copy_from_slice(&fs);
    disk[((FAT_BASE + 6) as usize) * SS..((FAT_BASE + 7) as usize) * SS].copy_from_slice(&fboot);

    disk
}

/// Escribe el disco sintético en un archivo temporal exclusivo del test y
/// devuelve su ruta (los tests de ejecución lo abren como imagen).
pub fn imagen_temporal(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("regrow_fix_lab_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("disco.raw");
    std::fs::write(&img, disco_gpt_ntfs_fat()).unwrap();
    img
}

pub fn limpiar(dir: &std::path::Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// Corrompe un byte: lo bastante lejos de cualquier CRC para que el dictamen
/// lo note por CRC propio, no por firma.
pub fn corromper(b: &mut [u8], at: usize) {
    b[at] ^= 0xFF;
}

pub fn cero_vec() -> Vec<u8> {
    vec![0u8; SS]
}

/// Copia GPT suelta (cabecera + array) con un nº de entradas a voluntad y
/// sus CRC32 reales: sirve para layouts no estándar sin cambiar el disco base.
pub fn gpt_copy_with_entries(n: usize) -> (Vec<u8>, Vec<u8>) {
    let mut entries = vec![0u8; n * 128];
    let e0 = gpt_entry(NTFS_BASE, NTFS_LAST, [0x11u8; 16]);
    entries[..128].copy_from_slice(&e0);
    let mut hdr = vec![0u8; SS];
    hdr[..8].copy_from_slice(b"EFI PART");
    put_u32(&mut hdr, 8, 0x0001_0000);
    put_u32(&mut hdr, 12, 92);
    put_u64(&mut hdr, 24, 1);
    put_u64(&mut hdr, 32, DISK_SECTORS - 1);
    put_u64(&mut hdr, 40, 34);
    put_u64(&mut hdr, 48, DISK_SECTORS - 34);
    hdr[56..72].copy_from_slice(&[0xAAu8; 16]);
    put_u64(&mut hdr, 72, 2);
    put_u32(&mut hdr, 80, n as u32);
    put_u32(&mut hdr, 84, 128);
    put_u32(&mut hdr, 88, crc32(&entries));
    let hdr_crc = crc32(&hdr[..92]); // el campo de CRC está a cero durante el cálculo
    put_u32(&mut hdr, 16, hdr_crc);
    (hdr, entries)
}

#[cfg(test)]
mod lab_tests {
    use super::*;
    use crate::fsops::{parse_fat32_bpb, parse_gpt, parse_ntfs_bpb, Mbr};

    #[test]
    fn disco_gpt_parsea_coherente_en_ambas_copias() {
        let disk = disco_gpt_ntfs_fat();
        let entries = &disk[2 * SS..2 * SS + 128 * 128];
        let primary = parse_gpt(&disk[SS..2 * SS], entries).expect("cabecera primaria debe parsear");
        assert!(primary.header_crc_ok && primary.entries_crc_ok, "CRCs primarios propios");
        assert_eq!(primary.my_lba, 1);
        assert_eq!(primary.alternate_lba, DISK_SECTORS - 1);
        assert_eq!(primary.partitions.len(), 2);
        assert_eq!(primary.partitions[0].start_lba, NTFS_BASE);
        assert_eq!(primary.partitions[0].end_lba, NTFS_LAST);

        let be_at = (DISK_SECTORS as usize - 33) * SS;
        let backup =
            parse_gpt(&disk[(DISK_SECTORS as usize - 1) * SS..DISK_SECTORS as usize * SS], &disk[be_at..be_at + 128 * 128])
                .expect("cabecera backup debe parsear");
        assert!(backup.header_crc_ok && backup.entries_crc_ok, "CRCs backup propios");
        assert_eq!(backup.my_lba, DISK_SECTORS - 1);

        let mbr = Mbr::parse(&disk[..SS]).expect("protective MBR debe parsear");
        assert!(mbr.is_gpt_protective());
    }

    #[test]
    fn particion_ntfs_parsea_bpb_y_backup_ultimo_sector() {
        let disk = disco_gpt_ntfs_fat();
        let boot = parse_ntfs_bpb(&disk[NTFS_BASE as usize * SS..(NTFS_BASE as usize + 1) * SS])
            .expect("boot NTFS debe parsear");
        assert_eq!(boot.sectors_nbr, 1023);
        assert_eq!(boot.sector_size, 512);
        assert_eq!(boot.mft_record_size, 1024);
        // el último sector de la partición es idéntico al boot (backup)
        let backup = &disk[NTFS_LAST as usize * SS..(NTFS_LAST as usize + 1) * SS];
        assert_eq!(&disk[NTFS_BASE as usize * SS..(NTFS_BASE as usize + 1) * SS], &backup[..]);
        assert!(parse_ntfs_bpb(backup).is_some(), "el backup parsea igual de bien");
    }

    #[test]
    fn particion_fat32_parsea_bpb_fsinfo_y_respaldo_seis() {
        let disk = disco_gpt_ntfs_fat();
        let boot = parse_fat32_bpb(&disk[FAT_BASE as usize * SS..(FAT_BASE as usize + 1) * SS])
            .expect("boot FAT32 debe parsear");
        assert_eq!(boot.backup_boot_offset, 6);
        assert_eq!(boot.fsinfo_sector, 1);
        assert_eq!(boot.num_fats, 2);
        // el FSInfo lleva sus magic canónicos
        let fsinfo = &disk[(FAT_BASE as usize + 1) * SS..(FAT_BASE as usize + 2) * SS];
        assert_eq!(u32::from_le_bytes(fsinfo[0..4].try_into().unwrap()), 0x4161_5252);
        assert_eq!(u32::from_le_bytes(fsinfo[508..512].try_into().unwrap()), 0xAA55_0000);
        // el respaldo +6 es idéntico al boot y parsea igual
        let resp = &disk[(FAT_BASE as usize + 6) * SS..(FAT_BASE as usize + 7) * SS];
        assert_eq!(resp, &disk[FAT_BASE as usize * SS..(FAT_BASE as usize + 1) * SS]);
        assert!(parse_fat32_bpb(resp).is_some(), "el respaldo +6 parsea igual de bien");
    }

    #[test]
    fn el_disco_es_determinista_y_cabe_en_temporal() {
        let a = disco_gpt_ntfs_fat();
        let b = disco_gpt_ntfs_fat();
        assert_eq!(a, b, "bytes deterministas");
        assert_eq!(a.len(), DISK_SECTORS as usize * SS);
        let img = imagen_temporal("determinismo");
        assert_eq!(std::fs::read(&img).unwrap(), a);
        limpiar(img.parent().unwrap());
    }
}
