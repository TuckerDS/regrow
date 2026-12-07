// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 TuckerDS
//! Abstracción de origen de sectores crudos (regrow).
//!
//! regrow define su propio trait de acceso a sectores con backends por SO,
//! sin crates externos (std enlaza libc/kernel32 y las funciones necesarias
//! se declaran con `extern`):
//! - `FileImage`: imagen de archivo (validación forense y uso sin hardware).
//! - `RawDisk`: `/dev/rdiskN` (macOS), `/dev/sdX`/`/dev/nvme*` (Linux),
//!   `\\.\PhysicalDriveN` (Windows). Requiere root/administrador.
//!
//! Endurecimiento del acceso crudo:
//! - Linux: escrituras con `O_SYNC` real (cada reescritura llega al medio
//!   antes de devolver) y `O_EXCL` (el kernel responde EBUSY si el disco está
//!   montado o retenido en exclusivo); sondeo `O_DIRECT` con fallback;
//!   `BLKROGET` avisa de bloqueo físico de escritura y `BLKFLSBUF` invalida
//!   la caché de bloques del kernel tras escribir (lección de TestDisk: sin
//!   él, lectores posteriores ven el contenido anterior a la reescritura).
//! - macOS: `fcntl(F_NOCACHE)` tras abrir (bypass de la caché de unify/buffer).
//! - Windows: `FILE_FLAG_WRITE_THROUGH` + `FILE_FLAG_NO_BUFFERING` con búfer
//!   bulk alineado propio ; si el probe del NO_BUFFERING falla, se
//!   reabre en modo búfer.
//! - 4Kn : la gramática de registros es SIEMPRE de 512 B lógicos; un
//!   medio con bloques físicos de 4096 B se accede por bloque completo
//!   alineado, y las escrituras usan lectura-modificación-escritura del
//!   bloque físico para no destruir los sectores vecinos. Si el bloque
//!   físico está ilegible se RECHAZA la escritura (incluso con
//!   `--allow-data-loss`): destruiría vecinos legibles.
//! - Tipo de medio : `RawDisk::open` detecta
//!   HDD/SSD/desconocido (`/sys/block/…/rotational`, `diskutil info -plist`,
//!   `IOCTL_STORAGE_QUERY_PROPERTY`) y lo expone vía `media()`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::catalog;

pub const SECTOR_SIZE: usize = 512;

/// Tipo de medio físico . Conservador: solo `Ssd`/`Hdd` con
/// evidencia; todo lo demás es `Unknown` (informar/confirmar, no bloquear).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaKind {
    Hdd,
    Ssd,
    Unknown,
}

impl MediaKind {
    pub fn label(self) -> String {
        match self {
            MediaKind::Hdd => catalog::t("media_hdd"),
            MediaKind::Ssd => catalog::t("media_ssd"),
            MediaKind::Unknown => catalog::t("media_unknown"),
        }
    }
}

pub trait SectorSource: Send {
    /// Número total de sectores accesibles (gramática lógica de 512 B).
    fn sector_count(&self) -> u64;

    /// Tamaño de bloque físico del medio (512; 4Kn ⇒ 4096).
    fn phys_block(&self) -> usize {
        SECTOR_SIZE
    }

    /// Tipo de medio detectado (Unknown si no se pudo confirmar).
    fn media(&self) -> MediaKind {
        MediaKind::Unknown
    }

    /// Lee un sector LBA completo (512 B). Error ⇒ sector ilegible.
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> io::Result<()>;

    /// Escribe un sector LBA completo (el mecanismo de regeneración:
    /// reescritura que fuerza reasignación/remapeo en discos reales).
    /// Con físico > lógico (4Kn/512e) es lectura-modificación-escritura del
    /// bloque físico.
    fn write_sector(&mut self, lba: u64, buf: &[u8; SECTOR_SIZE]) -> io::Result<()>;

    /// Durabilidad: fuerza a que las escrituras ya hechas en el
    /// destino queden persistentes. Con `full=true` pide la máxima garantía
    /// disponible en ese destino (sonda de laboratorio): en
    /// fichero, fsync + `F_FULLFSYNC` (baja la caché interna del medio); en
    /// nodos crudos `F_FULLFSYNC` responde ENOTTY, así que solo fsync.
    /// Default: no-op — solo los backends que escriben deben implementarlo.
    fn sync_to_media(&mut self, _full: bool) -> io::Result<()> {
        Ok(())
    }

    /// ¿Este backend puede gobernar la caché de escritura del medio con una
    /// orden propia (spec 008, RF-6)? Default: no. `RawDisk` responde true
    /// cuando el nodo le validó el camino SG_IO al abrirse.
    fn governs_write_cache(&self) -> bool {
        false
    }

    /// Apaga la caché de escritura del medio (spec 008, RF-6). Default:
    /// `Unsupported` honesto — ningún otro backend finge control. `RawDisk`
    /// lo implementa con SET FEATURES cuando el nodo expone SG_IO. regrow
    /// jamás re-activa la caché después: el operario decide.
    fn disable_write_cache(&mut self, _timeout: Duration) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            catalog::t("ata_no_sg_runtime"),
        ))
    }

    /// Garantía de durabilidad REALMENTE aplicada en este destino (panel
    /// honesto, RF-6).
    fn durability_note(&self) -> String {
        catalog::t("dur_none")
    }

    /// Lectura bulk de `count` sectores contiguos en `buf` (longitud
    /// count×512). Implementación por defecto: sector a sector; los backends
    /// la sobrescriben con una sola llamada cuando es seguro.
    fn read_chunk(&mut self, lba: u64, count: usize, buf: &mut [u8]) -> io::Result<()> {
        debug_assert_eq!(buf.len(), count * SECTOR_SIZE);
        let mut tmp = [0u8; SECTOR_SIZE];
        for i in 0..count {
            self.read_sector(lba + i as u64, &mut tmp)?;
            buf[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE].copy_from_slice(&tmp);
        }
        Ok(())
    }

    /// Escritura bulk de `count` sectores contiguos (el camino del clonado).
    /// Implementación por defecto: sector a sector. `FileImage` la sobrescribe
    /// con una sola escritura contigua; `RawDisk` la hace por cargas alineadas
    /// (o lectura-modificación-escritura por bloque físico en 4Kn/512e, preservando
    /// los sectores vecinos de los bordes del chunk).
    fn write_chunk(&mut self, lba: u64, count: usize, buf: &[u8]) -> io::Result<()> {
        debug_assert_eq!(buf.len(), count * SECTOR_SIZE);
        let mut tmp = [0u8; SECTOR_SIZE];
        for i in 0..count {
            tmp.copy_from_slice(&buf[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE]);
            self.write_sector(lba + i as u64, &tmp)?;
        }
        Ok(())
    }

    /// Comprueba `count` sectores contiguos sin transferir su contenido a
    /// espacio de usuario (el READ VERIFY del firmware, U5b). La
    /// implementación por defecto —imágenes y medios sin acceso ATA directo—
    /// lee por bloques y descarta: el resultado es equivalente, la diferencia
    /// está solo en el bus. `RawDisk` la sobrescribe con SG_IO cuando el nodo
    /// lo expone. Un fallo aquí es un intento fallido legítimo; un medio que
    /// NO soporta la verificación directa degrada a lecturas normales en el
    /// propio `RawDisk` (jamás se marca eso como sector dañado).
    fn verify_chunk(&mut self, lba: u64, count: usize, _timeout: Duration) -> io::Result<()> {
        let mut tmp = vec![0u8; 64.min(count.max(1)) * SECTOR_SIZE];
        let mut done = 0usize;
        while done < count {
            let n = 64.min(count - done);
            self.read_chunk(lba + done as u64, n, &mut tmp[..n * SECTOR_SIZE])?;
            done += n;
        }
        Ok(())
    }

    /// ¿Puede este backend verificar sin sacar los datos a espacio de
    /// usuario? `false` ⇒ `verify_chunk` degrada a lecturas normales.
    fn supports_direct_verify(&self) -> bool {
        false
    }

    /// Forense ATA de solo lectura (IDENTIFY + READ NATIVE MAX): capacidad
    /// declarada, Host Protected Area, DCO, AAM/APM. None donde no hay paso
    /// directo o el medio no coopera — ausencia de información, jamás error.
    fn ata_forensics(&self) -> Option<crate::ata::AtaForensics> {
        None
    }

    /// Lector clonado para el prefetch del barrido bulk: lee por offset
    /// (`read_at`, sin cursor compartido) desde un hilo que cronometra en el
    /// dispositivo. None ⇒ este backend no expone una lectura por offset
    /// segura (fixtures, medios que no admiten clonado): el prescan queda
    /// exactamente como el bucle secuencial.
    fn reader_clone(&self) -> Option<Box<dyn ChunkReader>> {
        None
    }
}

/// Lector por offset derivado de una `SectorSource` para lecturas anticipadas:
/// jamás escribe, no comparte cursor con la fuente original y puede vivir en
/// otro hilo (`Send`).
pub trait ChunkReader: Send {
    fn read_at(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()>;
}

/// `read_at` hasta llenar el búfer (tolerante a interrupciones del SO).
/// Unix: `pread(2)`. Windows: `seek_read` (ReadFile con OVERLAPPED por
/// offset). Ninguna de las dos mueve el cursor del descriptor.
fn read_exact_at(file: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    let mut buf = buf;
    let mut off = off;
    while !buf.is_empty() {
        #[cfg(unix)]
        let got = file.read_at(buf, off);
        #[cfg(windows)]
        let got = file.seek_read(buf, off);
        match got {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    catalog::t("src_eof_offset"),
                ))
            }
            Ok(n) => {
                buf = &mut buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Backend de imagen de archivo (lectura+escritura sobre un .raw).
#[derive(Debug)]
pub struct FileImage {
    file: File,
    sectors: u64,
    /// true desde la primera escritura: el flush final solo tiene sentido con
    /// datos pendientes (un fsync sobre un handle que no escribió es legal en
    /// Unix pero Windows lo rechaza con Access denied).
    dirty: bool,
}

impl FileImage {
    pub fn open_rw(path: &Path) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            sectors: len / SECTOR_SIZE as u64,
            dirty: false,
        })
    }

    /// Abre en modo solo lectura (modo scan no destructivo).
    pub fn open_ro(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            sectors: len / SECTOR_SIZE as u64,
            dirty: false,
        })
    }

    /// Crea (o ajusta a `sectors`) una imagen sparse lista para el rescate:
    /// los sectores que nunca se lean bien quedan como huecos sin espacio.
    pub fn create(path: &Path, sectors: u64) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).open(path)?;
        file.set_len(sectors * SECTOR_SIZE as u64)?;
        Ok(Self {
            file,
            sectors,
            dirty: false,
        })
    }

    fn check(&self, lba: u64) -> io::Result<()> {
        if lba >= self.sectors {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                catalog::tf("src_lba_out", &[&(lba), &(self.sectors)]),
            ));
        }
        Ok(())
    }
}

impl SectorSource for FileImage {
    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn read_sector(&mut self, lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
        self.check(lba)?;
        self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
        // read_exact maneja lecturas parciales.
        self.file.read_exact(buf)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; SECTOR_SIZE]) -> io::Result<()> {
        self.check(lba)?;
        self.dirty = true;
        self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
        self.file.write_all(buf)
    }

    fn read_chunk(&mut self, lba: u64, count: usize, buf: &mut [u8]) -> io::Result<()> {
        self.check(lba)?;
        let need = count * SECTOR_SIZE;
        if lba as u64 + count as u64 > self.sectors || buf.len() < need {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                catalog::tf("src_chunk_out", &[&(lba), &(count)]),
            ));
        }
        self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
        self.file.read_exact(&mut buf[..need])
    }

    fn write_chunk(&mut self, lba: u64, count: usize, buf: &[u8]) -> io::Result<()> {
        self.check(lba)?;
        let need = count * SECTOR_SIZE;
        if lba + count as u64 > self.sectors || buf.len() < need {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "chunk fuera de la imagen",
            ));
        }
        self.dirty = true;
        self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
        self.file.write_all(&buf[..need])
    }

    /// Lector clonado para el prefetch: `pread` sobre un duplicado del
    /// descriptor. El cursor del original no se mueve (en Unix el duplicado
    /// comparte offset, por eso el lector anticipado jamás usa seek).
    fn reader_clone(&self) -> Option<Box<dyn ChunkReader>> {
        let file = self.file.try_clone().ok()?;
        Some(Box::new(ImageReader {
            file,
            sectors: self.sectors,
        }))
    }

    fn sync_to_media(&mut self, full: bool) -> io::Result<()> {
        // Regresión CI Windows 2026-12-04: sin escrituras no hay nada que
        // descargar, y FlushFileBuffers sobre un handle que no escribió falla
        // con Access denied (en Unix el fsync de lectura es inocuo). El cierre
        // de una pasada limpia ya no puede matar la pasada entera.
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        self.file.sync_all()?;
        // Fuera de macOS no existe equivalente a F_FULLFSYNC: fsync ya es la
        // máxima garantía POSIX disponible y `full` no añade nada que bajar.
        #[cfg(not(target_os = "macos"))]
        let _ = full;
        #[cfg(target_os = "macos")]
        if full {
            use std::os::unix::io::AsRawFd;
            // F_FULLFSYNC (cmd 51): fuerza la caché de escritura del propio
            // disco (~21 ms, sonda de laboratorio). Si el destino no lo soporta, se
            // degrada a fsync sin abortar (caso límite).
            if unsafe { fcntl(self.file.as_raw_fd(), 51 /* F_FULLFSYNC */, 0) } != 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(25) /* ENOTTY */ {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn durability_note(&self) -> String {
        if cfg!(target_os = "macos") {
            catalog::t("dur_file_fullsync")
        } else {
            catalog::t("dur_file")
        }
    }
}

/// Lector por offset de una imagen de archivo: la hebra del prefetch lee
/// bloques anticipados sin mover el cursor de la fuente.
#[derive(Debug)]
struct ImageReader {
    file: File,
    sectors: u64,
}

impl ChunkReader for ImageReader {
    fn read_at(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        let count = buf.len() / SECTOR_SIZE;
        if count * SECTOR_SIZE != buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                catalog::t("src_offset_unaligned"),
            ));
        }
        if lba >= self.sectors || lba + count as u64 > self.sectors {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("chunk LBA {}×{} fuera de la imagen", lba, count),
            ));
        }
        read_exact_at(&self.file, buf, lba * SECTOR_SIZE as u64)
    }
}

/// Búfer bulk alineado a 4096 B: satisface a la vez `O_DIRECT` (Linux),
/// `FILE_FLAG_NO_BUFFERING` (Windows, alineación a tamaño de sector) y la
/// lectura por bloques físicos en medios 4Kn.
const BULK_BYTES: usize = 128 * 1024;

#[repr(align(4096))]
struct AlignedBulk([u8; BULK_BYTES]);

/// Bloques físicos de un rango lógico [lba, lba+count) sobre bloques de `phys`.
/// Devuelve (primer bloque, nº de bloques).
fn phys_range_blocks(lba: u64, count: usize, phys: usize) -> (u64, u64) {
    let byte_lo = lba * SECTOR_SIZE as u64;
    let byte_hi = byte_lo + (count * SECTOR_SIZE) as u64;
    let blk_lo = byte_lo / phys as u64;
    let blk_hi = (byte_hi + phys as u64 - 1) / phys as u64;
    (blk_lo, blk_hi - blk_lo)
}

/// Autoridad única de la lectura bulk de un nodo crudo: siempre por offset
/// (`pread`/`seek_read`), sin cursor compartido — así el lector anticipado del
/// prefetch y la fuente principal, que comparten el mismo descriptor
/// duplicado, no se estorban. Sin `staged` se lee directo al búfer del
/// llamador; con `staged` (O_DIRECT / NO_BUFFERING / 4Kn) se pasa por el búfer
/// alineado, por cargas de bloques físicos completos.
fn read_chunk_at(
    file: &File,
    bulk: &mut AlignedBulk,
    phys: usize,
    staged: bool,
    lba: u64,
    count: usize,
    buf: &mut [u8],
) -> io::Result<()> {
    let need = count * SECTOR_SIZE;
    if buf.len() < need {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            catalog::tf("src_short_buffer", &[&(buf.len()), &(count)]),
        ));
    }
    if !staged {
        return read_exact_at(file, &mut buf[..need], lba * SECTOR_SIZE as u64);
    }
    let per_iter = BULK_BYTES / phys; // bloques físicos por carga
    let (blk_lo, nblocks) = phys_range_blocks(lba, count, phys);
    let byte_lo = lba * SECTOR_SIZE as u64;
    let byte_hi = byte_lo + need as u64;
    let mut blk = blk_lo;
    while blk < blk_lo + nblocks {
        let m = per_iter.min((blk_lo + nblocks - blk) as usize);
        read_exact_at(file, &mut bulk.0[..m * phys], blk * phys as u64)?;
        // Copiar los sectores lógicos cubiertos por esta carga (los
        // bordes del rango pueden compartir bloque con datos vecinos).
        let wbase = blk * phys as u64;
        let i0 = wbase.max(byte_lo);
        let i1 = (wbase + (m * phys) as u64).min(byte_hi);
        let mut b = i0;
        while b < i1 {
            let src = (b - wbase) as usize;
            let dst = (b - byte_lo) as usize;
            buf[dst..dst + SECTOR_SIZE].copy_from_slice(&bulk.0[src..src + SECTOR_SIZE]);
            b += SECTOR_SIZE as u64;
        }
        blk += m as u64;
    }
    Ok(())
}

/// Lector por offset de un nodo crudo para el prefetch del barrido: duplicado
/// del descriptor, búfer alineado propio, lectura siempre por offset.
struct RawReader {
    file: File,
    bulk: Box<AlignedBulk>,
    phys: usize,
    staged: bool,
    sectors: u64,
}

impl ChunkReader for RawReader {
    fn read_at(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        let count = buf.len() / SECTOR_SIZE;
        if count * SECTOR_SIZE != buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                catalog::t("src_offset_unaligned"),
            ));
        }
        if lba >= self.sectors || lba + count as u64 > self.sectors {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                catalog::tf("src_chunk_out_media", &[&(lba), &(count)]),
            ));
        }
        read_chunk_at(
            &self.file,
            &mut self.bulk,
            self.phys,
            self.staged,
            lba,
            count,
            buf,
        )
    }
}

/// Backend de disco físico crudo. Equivale al acceso LBA del BIOS, pero vía el
/// nodo de dispositivo del SO. `write=true` es DESTRUCTIVO.
pub struct RawDisk {    file: File,
    sectors: u64,
    bulk: Box<AlignedBulk>,
    /// Tamaño de bloque físico reportado por el medio (512|1024|2048|4096).
    phys: usize,
    /// true ⇒ toda lectura pasa por `bulk` (O_DIRECT/NO_BUFFERING/4Kn exigen
    /// alineación); false ⇒ lectura directa al búfer del llamador.
    bulk_stage: bool,
    media: MediaKind,
    /// true si el nodo NO es un disco físico entero (p. ej. contenedor APFS
    /// sintetizado en macOS). Tales nodos se excluyen de la enumeración.
    synthesized: bool,
    /// Linux: el nodo responde a los ioctls SCSI generic (consulta pasiva al
    /// abrir). Base para la verificación ATA directa y FLUSH CACHE.
    #[allow(dead_code)] // leído solo en la sonda y el cierre (Linux)
    sg_ok: bool,
    /// El nodo (ya canonicalizado) representa el disco físico completo, no
    /// una partición. Las órdenes ATA sin LBA de entrada (IDENTIFY, READ
    /// NATIVE MAX) describen el disco entero: sus resultados solo se muestran
    /// cuando lo que el usuario abrió también es el disco entero.
    #[allow(dead_code)] // consumida por la ponta forense (Linux)
    whole_node: bool,
    /// Verificación ATA directa permitida y en uso: `sg_ok` además de nodo de
    /// disco ENTERO (las órdenes ATA direccionan el disco físico completo; un
    /// mapfile partición-relativo no se corresponde con sus LBA). Se apaga al
    /// primer «no soportado» y la sesión degrada a lecturas normales.
    verify_direct: bool,
    /// ¿Se escribió algo en esta apertura? Solo entonces el cierre manda
    /// BLKFLSBUF/FLUSH CACHE (una apertura de puro rescate no debe enviar
    /// órdenes de escritura al medio).
    wrote: bool,
}

// -------------------------------------------------- puerta de montaje --------

/// Clave del DISCO FÍSICO a partir del nombre de un dispositivo o partición:
/// `rdisk2`→`disk2`, `disk2s1`→`disk2`, `sda3`→`sda`, `nvme0n1p2`→`nvme0n1`,
/// `mmcblk0p1`→`mmcblk0`. Se usa para comparar montajes: si una partición de
/// un disco está montada, escribir patrones en CUALQUIER sector de ese disco
/// compite con el sistema de archivos.
pub(crate) fn disk_key(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    let mut k: String = match base.strip_prefix("rdisk") {
        Some(rest) => format!("disk{rest}"),
        None => base.to_string(),
    };
    loop {
        // Sufijo de partición con marcador: …sN / …pN (macOS, NVMe, mmc).
        // El marcador solo cuenta si va ENRENCADO de un dígito: en `loop1`
        // la «p» es parte del nombre del nodo, no un separador de partición
        // (recortarla hacía «loo» y confundía loop1 con loop2).
        if let Some(pos) = k.rfind(['s', 'p']) {
            let suffix = &k[pos + 1..];
            if !suffix.is_empty()
                && suffix.bytes().all(|c| c.is_ascii_digit())
                && k[..pos].ends_with(|c: char| c.is_ascii_digit())
            {
                k.truncate(pos);
                continue;
            }
        }
        break;
    }
    // Discos ATA clásicos: sda3 → sda (la letra de unidad se conserva).
    if k.starts_with("sd") || k.starts_with("hd") || k.starts_with("vd") {
        let letters = k.trim_end_matches(|c: char| c.is_ascii_digit());
        if letters != k && !letters.is_empty() {
            k = letters.to_string();
        }
    }
    k
}

/// Tabla de montajes del sistema: (dispositivo, punto de montaje). Linux lee
/// `/proc/mounts`; macOS consulta `mount -p`. Otros SO devuelven vacío (la
/// puerta del montaje simplemente no puede demostrar nada ahí).
fn mount_table() -> Vec<(String, String)> {
    let parse = |text: &str| -> Vec<(String, String)> {
        text.lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                let dev = it.next()?;
                // Linux: `dev punto fstype…`; macOS (`mount -p`): `dev on punto…`.
                let second = it.next()?;
                let mp = if second == "on" { it.next()? } else { second };
                Some((dev.to_string(), mp.to_string()))
            })
            .collect()
    };
    #[cfg(target_os = "linux")]
    {
        return std::fs::read_to_string("/proc/mounts").map(|t| parse(&t)).unwrap_or_default();
    }
    #[cfg(target_os = "macos")]
    {
        match std::process::Command::new("mount").arg("-p").output() {
            Ok(o) if o.status.success() => parse(&String::from_utf8_lossy(&o.stdout)),
            _ => Vec::new(),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = parse;
        Vec::new()
    }
}

/// ¿El dispositivo `dev` (o cualquier partición de su disco físico) está
/// montado? Devuelve el punto de montaje encontrado.
pub(crate) fn mounted_overlap_with(dev_name: &str, table: &[(String, String)]) -> Option<String> {
    let key = disk_key(dev_name);
    for (device, mountpoint) in table {
        if device == dev_name || (!key.is_empty() && disk_key(device) == key) {
            return Some(mountpoint.clone());
        }
    }
    None
}

pub(crate) fn mounted_overlap(dev: &Path) -> Option<String> {
    // Una ruta tipo /dev/disk/by-partuuid/… se resuelve al nodo real del disco.
    let real = std::fs::canonicalize(dev).unwrap_or_else(|_| dev.to_path_buf());
    mounted_overlap_with(&real.to_string_lossy(), &mount_table())
}

/// ¿El nodo (resolviendo enlaces) es una PARTICIÓN (`sda2`, `nvme0n1p2`,
/// `mmcblk0p1`, `disk2s1`)? Las órdenes ATA directas direccionan el disco
/// físico completo: la verificación directa solo se permite en nodos de disco
/// entero — en un nodo de partición el mapfile es partición-relativo y los
/// LBA del ATA no lo son. `loop*` y nombres desconocidos cuentan como disco
/// entero (si la ponta rechaza el comando, la sesión degrada sola).
#[allow(dead_code)] // lo consumen la sonda de apertura y el cierre, ambos Linux
pub(crate) fn looks_like_partition(path: &Path) -> bool {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let base = canon.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let b = match base.strip_prefix("rdisk") {
        Some(rest) => format!("disk{rest}"),
        None => base.to_string(),
    };
    if let Some(rest) = b.strip_prefix("nvme") {
        return rest.contains('p');
    }
    if let Some(rest) = b.strip_prefix("mmcblk") {
        return rest.contains('p');
    }
    if let Some(rest) = b.strip_prefix("disk") {
        // macOS: disk2 es el disco entero; disk2s1 es partición.
        return rest.contains('s');
    }
    for pre in ["xvd", "sd", "hd", "vd"] {
        if let Some(rest) = b.strip_prefix(pre) {
            // sda/vda enteros: solo letras tras el prefijo. sda2/vda1: letras
            // y después dígitos.
            let letters = rest.trim_end_matches(|c: char| c.is_ascii_digit());
            return !letters.is_empty() && letters.len() < rest.len();
        }
    }
    false
}

/// Banderas de apertura de Linux (asm-generic/fcntl.h). El test
/// `linux_numeros_de_apertura_e_ioctls_derivados` los deriva de la
/// codificación oficial: ojo, `O_SYNC` NO es `0o4000` (eso es O_NONBLOCK).
#[cfg(target_os = "linux")]
const LINUX_O_EXCL: i32 = 0o0000200;
#[cfg(target_os = "linux")]
const LINUX_O_DIRECT: i32 = 0o0040000;
#[cfg(target_os = "linux")]
const LINUX_O_SYNC: i32 = 0o4010000; // __O_SYNC (0o4000000) | O_DSYNC (0o10000)

/// Ioctls de bloque de Linux (linux/fs.h), codificación `_IO(major, nr)`.
#[cfg(target_os = "linux")]
const LINUX_BLKFLSBUF: u64 = 0x1261; // _IO(0x12, 97)
#[cfg(target_os = "linux")]
const LINUX_BLKROGET: u64 = 0x127D; // _IO(0x12, 125)
#[cfg(target_os = "linux")]
const LINUX_BLKSSZGET: u64 = 0x1268; // _IO(0x12, 104): tamaño lógico
#[cfg(target_os = "linux")]
const LINUX_BLKPBSZGET: u64 = 0x127B; // _IO(0x12, 123): tamaño físico real

/// Linux: convierte el EBUSY (16) de la apertura exclusiva en un mensaje
/// útil — el disco está montado o retenido en exclusivo por otro usuario.
#[cfg(target_os = "linux")]
fn linux_open_err(path: &Path, write: bool, e: std::io::Error) -> std::io::Error {
    if write && e.raw_os_error() == Some(16) {
        return std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            catalog::tf("src_in_use", &[&(path.display())]),
        );
    }
    e
}

impl RawDisk {
    /// Ruta nativa de la unidad física N según el SO.
    /// En Linux la convención `sdX` es heurística: para `nvme*`/`mmcblk*`
    /// usar `--dev` con la ruta explícita (o el enumerador `list_native_disks`).
    pub fn native_name(n: u32) -> String {
        #[cfg(target_os = "macos")]
        let name = format!("/dev/rdisk{n}");
        #[cfg(target_os = "linux")]
        let name = {
            let letter = (b'a' + n.min(25) as u8) as char;
            format!("/dev/sd{letter}")
        };
        #[cfg(windows)]
        let name = format!("\\\\.\\PhysicalDrive{n}");
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let name = format!("/dev/disk{n}");
        name
    }

    /// Abre el dispositivo crudo. `write=true` para repair/regenerate/testwrite.
    /// Acepta bloques físicos 512/1024/2048/4096 (4Kn con
    /// lectura-modificación-escritura). En Linux intenta `O_DIRECT` (bypass
    /// del page cache) y en Windows `FILE_FLAG_NO_BUFFERING`; si el probe
    /// falla, se reabre sin la bandera estricta.
    ///
    /// Toda apertura de ESCRITURA pasa la puerta de montaje (ningún SO
    /// permite escribir sobre un disco que participa en un montaje vivo); en
    /// Linux el kernel la refuerza con `O_EXCL` (EBUSY si el dispositivo está
    /// montado o retenido en exclusivo) y `BLKROGET` (bloqueo físico).
    pub fn open(path: &Path, write: bool) -> io::Result<Self> {
        if write {
            if let Some(mp) = mounted_overlap(path) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    catalog::tf("src_mounted", &[&(path.display()), &(mp)]),
                ));
            }
        }
        #[cfg(target_os = "linux")]
        {
            match Self::open_with(path, write, true) {
                Ok(mut d) => match d.probe() {
                    Ok(()) => Ok(d),
                    Err(e) if e.raw_os_error() == Some(22) => {
                        // EINVAL por O_DIRECT: reintentar con caché normal.
                        Self::open_with(path, write, false)
                    }
                    // Otro error del probe (p. ej. sector 0 ilegible) no es
                    // motivo de reabrir: el dispositivo es usable.
                    Err(_) => Ok(d),
                },
                Err(e) if e.raw_os_error() == Some(22) => Self::open_with(path, write, false),
                Err(e) => Err(e),
            }
        }
        #[cfg(windows)]
        {
            // NO_BUFFERING exige búfer/offset/longitud alineados al sector:
            // `bulk` los garantiza; si aun así el probe falla, reabrir con
            // búfer normal (el medio o el puente USB lo rechaza).
            match Self::open_with(path, write, true) {
                Ok(mut d) => match d.probe() {
                    Ok(()) => Ok(d),
                    Err(_) => Self::open_with(path, write, false),
                },
                Err(e) => Err(e),
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        Self::open_with(path, write, false)
    }

    /// `strict` = O_DIRECT (Linux) / NO_BUFFERING (Windows).
    fn open_with(path: &Path, write: bool, strict: bool) -> io::Result<Self> {
        #[cfg(unix)]
        let file = {
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true);
            if write {
                opts.write(true);
            }
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let mut flags = 0i32;
                if strict {
                    flags |= LINUX_O_DIRECT; // bypass del page cache
                }
                if write {
                    // O_SYNC real: cada escritura llega al medio antes de
                    // devolver (el 0o4000 que usábamos era O_NONBLOCK).
                    // O_EXCL: apertura exclusiva — el kernel responde EBUSY
                    // si el disco está montado o retenido en exclusivo.
                    flags |= LINUX_O_SYNC | LINUX_O_EXCL;
                }
                if flags != 0 {
                    opts.custom_flags(flags);
                }
            }
            let opened = opts.open(path);
            #[cfg(target_os = "linux")]
            let opened = opened.map_err(|e| linux_open_err(path, write, e));
            opened?
        };
        #[cfg(windows)]
        let file = windows_open(path, write, strict)?;

        let bytes = device_size(&file, path)?;
        if bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                catalog::tf("src_zero_size", &[&(path.display())]),
            ));
        }
        if bytes < SECTOR_SIZE as u64 {
            // Menos de un sector: el tamaño reportado no es fiable (ciertos
            // nodos sintéticos/puentes devuelven capacidades absurdas).
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                catalog::tf("src_small_size", &[&(path.display()), &(bytes)]),
            ));
        }

        // Bloque físico aceptado: múltiplos de potencia de dos de 512 hasta
        // 4096. Formatos extraños (p. ej. 4160 B con protección de integridad)
        // se rechazan con mensaje claro.
        let phys = device_sector_size(&file, path)?;
        if !(phys == 512 || phys == 1024 || phys == 2048 || phys == 4096) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                catalog::tf("src_phys_block", &[&(path.display()), &(phys)]),
            ));
        }

        // Linux: si el medio se declara protegido contra escritura (bloqueo
        // físico de una tarjeta, hook del kernel), mejor decirlo aquí que
        // descubrirlo a media pasada destructiva.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            let mut ro = 0i32;
            if write && unsafe { ioctl(file.as_raw_fd(), LINUX_BLKROGET, &mut ro) } == 0 && ro != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    catalog::tf("src_write_protected", &[&(path.display())]),
                ));
            }
        }

        // macOS: bypass de la caché de búfer (F_NOCACHE) tras abrir.
        // 48 según sys/fcntl.h actual (históricamente 64 en SDKs antiguos).
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                fcntl(file.as_raw_fd(), 48 /* F_NOCACHE */, 1);
            }
        }

        // La gramática de registros es de 512 B lógicos, también en 4Kn.
        let (media, synthesized) = detect_media(&file, path);
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut d = Self {
            file,
            sectors: bytes / SECTOR_SIZE as u64,
            bulk: Box::new(AlignedBulk([0u8; BULK_BYTES])),
            phys,
            bulk_stage: strict || phys != SECTOR_SIZE,
            media,
            synthesized,
            sg_ok: false,
            whole_node: !looks_like_partition(path),
            verify_direct: false,
            wrote: false,
        };
        // Linux: consulta SG pasiva (sin efecto sobre el medio) para habilitar
        // la verificación ATA directa solo en nodos de disco entero.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            d.sg_ok = crate::ata::sg_supported(d.file.as_raw_fd());
            d.verify_direct = d.sg_ok && d.whole_node;
        }
        Ok(d)
    }

    /// Lee el bloque físico 0 con el búfer alineado para validar el modo de
    /// acceso estricto (Linux O_DIRECT / Windows NO_BUFFERING).
    #[cfg(any(target_os = "linux", windows))]
    fn probe(&mut self) -> io::Result<()> {
        self.file.rewind()?;
        let phys = self.phys;
        let mut got = 0usize;
        while got < phys {
            let n = self.file.read(&mut self.bulk.0[got..phys])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    catalog::t("src_probe_short"),
                ));
            }
            got += n;
        }
        Ok(())
    }

    /// Linux BLKFLSBUF: vacía e invalida la caché de bloques del kernel para
    /// este dispositivo. Sin esto, un lector posterior (nuestra propia
    /// verificación, el SO al remontar, otra herramienta) puede seguir
    /// viendo el contenido ANTERIOR a nuestras reescrituras crudas. Es la
    /// lección de seguridad que TestDisk aplica desde hace años. El error se
    /// ignora deliberadamente: los nodos que no lo soportan (ciertos puentes
    /// USB) ya escriben con O_DIRECT/O_SYNC y no dejan caché rancia.
    #[cfg(target_os = "linux")]
    fn flush_bufs(&self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            ioctl(self.file.as_raw_fd(), LINUX_BLKFLSBUF, 0);
        }
    }

    /// Bloque físico confirmado (512|1024|2048|4096).
    #[allow(dead_code)]
    pub fn phys(&self) -> usize {
        self.phys
    }

    /// Tipo de medio detectado al abrir .
    pub fn media(&self) -> MediaKind {
        self.media
    }

    /// true si el nodo es sintetizado (no un medio físico).
    #[allow(dead_code)] // lo consume solo la enumeración de macOS
    pub fn synthesized(&self) -> bool {
        self.synthesized
    }
}

impl SectorSource for RawDisk {
    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn sync_to_media(&mut self, full: bool) -> io::Result<()> {
        // Regresión CI Windows 2026-12-04 (misma que FileImage): sin
        // escrituras no hay flush pendiente, y FlushFileBuffers sobre un
        // handle abierto sin escritura (p. ej. un scan sobre el nodo en solo
        // lectura) responde Access denied en Windows.
        if !self.wrote {
            return Ok(());
        }
        self.file.sync_all()?;
        // Fuera de macOS no hay F_FULLFSYNC que pedir: fsync es la garantía
        // máxima disponible en el nodo crudo y `full` no añade nada que bajar.
        #[cfg(not(target_os = "macos"))]
        let _ = full;
        #[cfg(target_os = "macos")]
        if full {
            use std::os::unix::io::AsRawFd;
            // En nodos crudos F_FULLFSYNC responde ENOTTY (sonda de laboratorio): la
            // máxima garantía POSIX disponible aquí es fsync. Se intenta y se
            // degrada sin abortar; la caché interna del medio solo se bajaría
            // con pass-through ATA (diferido por plan).
            if unsafe { fcntl(self.file.as_raw_fd(), 51 /* F_FULLFSYNC */, 0) } != 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(25) /* ENOTTY */ {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn durability_note(&self) -> String {
        catalog::t("dur_raw")
    }

    fn phys_block(&self) -> usize {
        self.phys
    }

    fn media(&self) -> MediaKind {
        self.media
    }

    /// Lector clonado para el prefetch del barrido: duplicado del descriptor
    /// con su propio búfer alineado, lectura siempre por offset. En Unix el
    /// duplicado comparte el descriptor con la fuente, así que jamas se usa
    /// seek aqui (moviria el cursor del hilo principal).
    fn reader_clone(&self) -> Option<Box<dyn ChunkReader>> {
        let file = self.file.try_clone().ok()?;
        Some(Box::new(RawReader {
            file,
            bulk: Box::new(AlignedBulk([0u8; BULK_BYTES])),
            phys: self.phys,
            staged: self.bulk_stage,
            sectors: self.sectors,
        }))
    }

    fn read_sector(&mut self, lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
        if lba >= self.sectors {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                catalog::tf("src_lba_out", &[&(lba), &(self.sectors)]),
            ));
        }
        if self.phys == SECTOR_SIZE {
            self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
            // read_exact sobre el búfer alineado (strict exige longitud exacta).
            self.file.read_exact(&mut self.bulk.0[..SECTOR_SIZE])?;
            buf.copy_from_slice(&self.bulk.0[..SECTOR_SIZE]);
            Ok(())
        } else {
            // Físico > lógico (4Kn/512e): leer el bloque físico completo y
            // extraer el sector lógico.
            let byte = lba * SECTOR_SIZE as u64;
            let blk = byte / self.phys as u64;
            let off = (byte % self.phys as u64) as usize;
            self.file.seek(SeekFrom::Start(blk * self.phys as u64))?;
            self.file.read_exact(&mut self.bulk.0[..self.phys])?;
            buf.copy_from_slice(&self.bulk.0[off..off + SECTOR_SIZE]);
            Ok(())
        }
    }

    /// La caché del medio es gobernable solo donde el nodo validó SG_IO.
    fn governs_write_cache(&self) -> bool {
        self.sg_ok
    }

    /// SET FEATURES al medio para apagar su caché de escritura (spec 008,
    /// RF-6). Sin camino SG_IO: `Unsupported` honesto — la capa de reparación
    /// degrada y declara, jamás finge que la caché quedó apagada. regrow no
    /// re-activa la caché al cerrar: el operario decide.
    fn disable_write_cache(&mut self, timeout: Duration) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            if !self.sg_ok {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    catalog::t("ata_no_sg_runtime"),
                ));
            }
            crate::ata::set_write_cache(self.file.as_raw_fd(), false, timeout)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = timeout;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                catalog::t("ata_no_sg_runtime"),
            ))
        }
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; SECTOR_SIZE]) -> io::Result<()> {
        if lba >= self.sectors {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                catalog::tf("src_lba_out", &[&(lba), &(self.sectors)]),
            ));
        }
        if self.phys == SECTOR_SIZE {
            self.bulk.0[..SECTOR_SIZE].copy_from_slice(buf);
            self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
            self.file.write_all(&self.bulk.0[..SECTOR_SIZE])?;
        } else {
            // Físico > lógico (4Kn/512e): lectura-modificación-escritura del
            // bloque físico: los
            // sectores lógicos vecinos se preservan. Si el bloque está
            // ilegible se rechaza la escritura (destruiría vecinos legibles).
            let byte = lba * SECTOR_SIZE as u64;
            let blk = byte / self.phys as u64;
            let off = (byte % self.phys as u64) as usize;
            self.file.seek(SeekFrom::Start(blk * self.phys as u64))?;
            self.file.read_exact(&mut self.bulk.0[..self.phys])?;
            self.bulk.0[off..off + SECTOR_SIZE].copy_from_slice(buf);
            self.file.seek(SeekFrom::Start(blk * self.phys as u64))?;
            self.file.write_all(&self.bulk.0[..self.phys])?;
        }
        self.wrote = true;
        // La escritura ya está en el medio (O_SYNC/O_DIRECT); invalida la
        // caché del kernel para que nadie vea el contenido viejo.
        #[cfg(target_os = "linux")]
        self.flush_bufs();
        Ok(())
    }

    /// Bloque bulk. Autoridad única en `read_chunk_at`: en modo estricto
    /// (O_DIRECT / NO_BUFFERING / 4Kn) toda la lectura pasa por `bulk` (búfer,
    /// offset y longitud alineados al bloque físico); en modo búfer se lee
    /// directo al búfer del llamador. Siempre por offset.
    fn read_chunk(&mut self, lba: u64, count: usize, buf: &mut [u8]) -> io::Result<()> {
        let need = count * SECTOR_SIZE;
        if lba >= self.sectors || lba as u64 + count as u64 > self.sectors || buf.len() < need {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                catalog::tf("src_chunk_out", &[&(lba), &(count)]),
            ));
        }
        read_chunk_at(
            &self.file,
            &mut self.bulk,
            self.phys,
            self.bulk_stage,
            lba,
            count,
            buf,
        )
    }

    /// Escritura bulk (el camino del `clone`). En modo búfer: una escritura
    /// contigua (O_SYNC ya garantiza la llegada al medio). En modo estricto
    /// (O_DIRECT / NO_BUFFERING / 4Kn): por cargas a través del búfer alineado.
    /// Con físico > lógico (4Kn/512e) los bloques físicos de los bordes se
    /// someten a
    /// lectura-modificación-escritura para preservar los sectores vecinos.
    fn write_chunk(&mut self, lba: u64, count: usize, buf: &[u8]) -> io::Result<()> {
        let need = count * SECTOR_SIZE;
        if lba >= self.sectors || lba as u64 + count as u64 > self.sectors || buf.len() < need {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                catalog::tf("src_chunk_out_media", &[&(lba), &(count)]),
            ));
        }
        if !self.bulk_stage {
            self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
            self.file.write_all(&buf[..need])?;
        } else if self.phys == SECTOR_SIZE {
            let per_iter = BULK_BYTES / SECTOR_SIZE;
            let mut done = 0usize;
            while done < count {
                let n = per_iter.min(count - done);
                let src = &buf[done * SECTOR_SIZE..(done + n) * SECTOR_SIZE];
                self.bulk.0[..n * SECTOR_SIZE].copy_from_slice(src);
                self.file.seek(SeekFrom::Start((lba + done as u64) * SECTOR_SIZE as u64))?;
                self.file.write_all(&self.bulk.0[..n * SECTOR_SIZE])?;
                done += n;
            }
        } else {
            // Físico > lógico (4Kn/512e): bloque físico a bloque físico; los
            // bordes preservan vecinos.
            let phys = self.phys;
            let byte_lo = lba * SECTOR_SIZE as u64;
            let byte_hi = byte_lo + need as u64;
            let (blk_lo, nblocks) = phys_range_blocks(lba, count, phys);
            for k in 0..nblocks {
                let wbase = (blk_lo + k) * phys as u64;
                let i0 = wbase.max(byte_lo);
                let i1 = (wbase + phys as u64).min(byte_hi);
                self.file.seek(SeekFrom::Start(wbase))?;
                if i0 > wbase || i1 < wbase + phys as u64 {
                    // borde: el bloque se reescribe entero, hay que conservar
                    // lo que no pertenece al chunk (si está ilegible, NO se
                    // escribe: destruiría vecinos legibles)
                    self.file.read_exact(&mut self.bulk.0[..phys])?;
                }
                let off0 = (i0 - wbase) as usize;
                let src0 = (i0 - byte_lo) as usize;
                let len = (i1 - i0) as usize;
                self.bulk.0[off0..off0 + len].copy_from_slice(&buf[src0..src0 + len]);
                self.file.seek(SeekFrom::Start(wbase))?;
                self.file.write_all(&self.bulk.0[..phys])?;
            }
        }
        self.wrote = true;
        // O_SYNC/O_DIRECT ya entregaron los datos; invalida la caché del
        // kernel para que nadie (ni nuestra propia comprobación de contraste)
        // vea el contenido anterior.
        #[cfg(target_os = "linux")]
        self.flush_bufs();
        Ok(())
    }

    /// Verificación ATA directa por SG_IO (Linux, nodo de disco entero): el
    /// firmware comprueba los bloques sin arrastrar contenido por el bus. Si
    /// la ponta rechaza el comando, la sesión entera degrada a lecturas
    /// normales — un «no soportado» jamás debe leerse como sector dañado.
    fn verify_chunk(&mut self, lba: u64, count: usize, timeout: Duration) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            if self.verify_direct {
                let mut done = 0usize;
                while done < count {
                    // Tope holgado por comando (el engine usa bloques ≤ 2048
                    // sectores; 32768 deja margen para verbos futuros).
                    let n = 32768.min(count - done);
                    let cdb = crate::ata::cdb_read_verify48(lba + done as u64, n as u16);
                    match crate::ata::sg_ata_cmd(self.file.as_raw_fd(), &cdb, timeout) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                            self.verify_direct = false;
                            break; // degradar el resto de la sesión
                        }
                        Err(e) => return Err(e),
                    }
                    done += n;
                }
                if self.verify_direct {
                    return Ok(());
                }
            }
        }
        let _ = timeout;
        self.verify_via_reads(lba, count)
    }

    fn supports_direct_verify(&self) -> bool {
        self.verify_direct
    }

    fn ata_forensics(&self) -> Option<crate::ata::AtaForensics> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            if self.sg_ok && self.whole_node {
                return crate::ata::probe_forensics(self.file.as_raw_fd(), Duration::from_secs(10));
            }
        }
        None
    }
}

impl RawDisk {
    /// Degradación de la verificación: lecturas por bloques que se descartan
    /// (equivale a comprobar que cada sector responde).
    fn verify_via_reads(&mut self, lba: u64, count: usize) -> io::Result<()> {
        let mut tmp = vec![0u8; 64.min(count.max(1)) * SECTOR_SIZE];
        let mut done = 0usize;
        while done < count {
            let n = 64.min(count - done);
            self.read_chunk(lba + done as u64, n, &mut tmp[..n * SECTOR_SIZE])?;
            done += n;
        }
        Ok(())
    }
}

impl Drop for RawDisk {
    fn drop(&mut self) {
        // Vaciado de los sectores reescritos antes de cerrar el dispositivo.
        let _ = self.file.sync_all();
        // Solo una apertura que escribió debe mandarle órdenes de vaciado al
        // medio: una pasada de puro rescate (solo lectura) no le envía ninguna.
        if !self.wrote {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            self.flush_bufs();
            if self.sg_ok {
                // FLUSH CACHE al cierre: vacía también la caché de escritura
                // del propio disco (con O_SYNC y BLKFLSBUF, los tres puntos
                // del camino quedan vacíos).
                let _ = crate::ata::sg_ata_cmd(
                    self.file.as_raw_fd(),
                    &crate::ata::cdb_flush_cache(),
                    Duration::from_secs(30),
                );
            }
        }
    }
}

// ------------------------------------------------- enumeración de unidades ---

/// Unidad crudo nativa descubierta por el enumerador del SO.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeDisk {
    pub path: PathBuf,
    pub sectors: u64,
    /// Etiqueta corta para el menú (p. ej. "rdisk1", "sda", "PhysicalDrive0").
    pub label: String,
    pub media: MediaKind,
}

/// Enumera las unidades crudo accesibles (abre cada candidato en solo
/// lectura; los que fallan por permisos o inexistencia se omiten).
pub fn list_native_disks() -> Vec<NativeDisk> {
    let mut out = Vec::new();

    #[cfg(target_os = "macos")]
    {
        for n in 0..16u32 {
            let p = PathBuf::from(format!("/dev/rdisk{n}"));
            if let Ok(d) = RawDisk::open(&p, false) {
                // Descartar discos sintetizados (contenedores APFS): heredan
                // el BusProtocol de su store físico y se disfrazan de unidad.
                if d.synthesized() {
                    continue;
                }
                out.push(NativeDisk {
                    path: p,
                    sectors: d.sector_count(),
                    label: format!("rdisk{n}"),
                    media: d.media(),
                });
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/sys/block") {
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
                .filter(|n| {
                    // Solo medios físicos: fuera loop/zram/ram (dispositivos
                    // de bloque sintéticos del kernel).
                    !(n.starts_with("loop") || n.starts_with("zram") || n.starts_with("ram"))
                })
                .collect();
            names.sort();
            for name in names {
                let p = PathBuf::from(format!("/dev/{name}"));
                if let Ok(d) = RawDisk::open(&p, false) {
                    out.push(NativeDisk {
                        path: p,
                        sectors: d.sector_count(),
                        label: name,
                        media: d.media(),
                    });
                }
            }
        }
    }

    #[cfg(windows)]
    {
        for n in 0..16u32 {
            let p = PathBuf::from(format!("\\\\.\\PhysicalDrive{n}"));
            if let Ok(d) = RawDisk::open(&p, false) {
                out.push(NativeDisk {
                    path: p,
                    sectors: d.sector_count(),
                    label: format!("PhysicalDrive{n}"),
                    media: d.media(),
                });
            }
        }
    }

    out
}

// --------------------------------------------------- detección de medio ------
//
// el tipo de medio SIEMPRE se informa; el gate solo
// bloquea `regenerate` en SSD confirmado. Política conservadora: Ssd/Hdd solo
// con evidencia directa; puentes USB caprichosos quedan Unknown (avisar y
// confirmar, nunca bloquear).

/// `MediaKind` a partir de `/sys/block/<dev>/queue/rotational`.
#[allow(dead_code)] // helper puro: puede no usarse en todos los SO
pub(crate) fn media_from_rotational(content: Option<&str>) -> MediaKind {
    match content.map(|s| s.trim()) {
        Some("0") => MediaKind::Ssd,
        Some("1") => MediaKind::Hdd,
        _ => MediaKind::Unknown,
    }
}

/// `MediaKind` a partir del plist de `diskutil info -plist` (macOS).
/// Claves medidas en campo (macOS 15, 2026-11-19): NVMe interno →
/// `BusProtocol: PCI-Express`; USB → `BusProtocol: USB` + `MediaType:
/// Generic` (informativo). macOS antiguos exponían `Medium Type` con valores
/// "Solid State"/"Rotational". En un Mac, todo almacenamiento visible sobre
/// PCI-Express es flash (no existe HDD mecánico de PCIe).
#[allow(dead_code)] // helper puro: puede no usarse en todos los SO
pub(crate) fn media_from_diskutil_plist(text: &str) -> MediaKind {
    if let Some(v) = plist_string(text, "Medium Type") {
        if v.contains("Solid State") {
            return MediaKind::Ssd;
        }
        if v.contains("Rotational") {
            return MediaKind::Hdd;
        }
    }
    if let Some(v) = plist_string(text, "BusProtocol") {
        if v == "PCI-Express" {
            return MediaKind::Ssd;
        }
    }
    MediaKind::Unknown
}

/// Valor `<string>` del plist de Apple que sigue a `<key>name</key>`.
#[allow(dead_code)] // helper puro: puede no usarse en todos los SO
fn plist_string(text: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{key}</key>");
    let at = text.find(&marker)?;
    let rest = &text[at + marker.len()..];
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest[start..].find("</string>")?;
    Some(rest[start..start + end].trim().to_string())
}

/// Ruta que entiende `diskutil` para un nodo `/dev/rdiskN` (el alias rdisk es
/// solo de E/S; `diskutil` responde por `diskN`).
#[cfg(target_os = "macos")]
fn diskutil_device_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    if let Some(rest) = name.strip_prefix("rdisk") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return Some(format!("/dev/disk{rest}"));
        }
        return None;
    }
    if name.starts_with("disk") {
        return Some(format!("/dev/{name}"));
    }
    None
}

/// Tamaño físico frente a lógico: la ventana segura de escritura usa el
/// tamaño FÍSICO que reporta el medio (4Kn y 512e). Un tamaño es plausible si
/// es un múltiplo de potencia de dos de 512 (512..4096), la misma puerta que
/// acepta la apertura del nodo crudo. Sin físico plausible manda el lógico;
/// sin ninguno, 512 (la gramática lógica del motor). Pura y testeada: cada SO
/// recolecta sus sondas y pasa por aquí.
pub(crate) fn pick_phys_size(physical: Option<usize>, logical: Option<usize>) -> usize {
    const PLAUSIBLE: [usize; 4] = [512, 1024, 2048, 4096];
    let plausible = |v: Option<usize>| v.is_some_and(|v| PLAUSIBLE.contains(&v));
    if plausible(physical) {
        physical.unwrap()
    } else if plausible(logical) {
        logical.unwrap()
    } else {
        SECTOR_SIZE
    }
}

/// Campos del `STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR`, obtenido con
/// `IOCTL_STORAGE_QUERY_PROPERTY` y `PropertyId = StorageAccessAlignmentProperty`
/// (=6): es la fuente directa del tamaño FÍSICO de sector en un nodo crudo
/// Windows (el `IOCTL_DISK_GET_DRIVE_GEOMETRY` clásico solo reporta el lógico
/// — ahí vive el tamaño con el que este motor jamás debe conformarse en 512e).
/// Diseño (MS-FSCC): Version@0 (contiene su propio tamaño), Size@4,
/// BytesPerCacheLine@8, BytesOffsetForCacheAlignment@12,
/// BytesPerLogicalSector@16, BytesPerPhysicalSector@20,
/// BytesOffsetForSectorAlignment@24 (los respondores viejos cortan ahí).
/// Devuelve (físico, lógico), `None` por campo implausible o ausente.
#[allow(dead_code)] // helper puro: lo consume solo la ruta Windows
pub(crate) fn parse_windows_alignment_descriptor(buf: &[u8]) -> (Option<usize>, Option<usize>) {
    if buf.len() < 24 {
        return (None, None);
    }
    let field = |o: usize| u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]) as usize;
    const PLAUSIBLE: [usize; 4] = [512, 1024, 2048, 4096];
    let logical = field(16);
    let physical = field(20);
    (
        PLAUSIBLE.contains(&physical).then_some(physical),
        PLAUSIBLE.contains(&logical).then_some(logical),
    )
}

/// Campos del `STORAGE_DEVICE_DESCRIPTOR` (winioctl.h) que interesan:
/// Version@0 (0x500 clásico; 0x600 = Win8+ añade SeekPenalty tras
/// RawPropertiesLength), BusType@28 (BusTypeNvme = 0x11) y SeekPenalty@36
/// (0 = sin penalación de búsqueda ⇒ sólido; 1 = mecánico; otros = dudoso).
/// La verificación en consola Windows real queda pendiente.
#[allow(dead_code)] // helper puro: puede no usarse en todos los SO
pub(crate) fn media_from_windows_descriptor(buf: &[u8]) -> MediaKind {
    if buf.len() < 32 {
        return MediaKind::Unknown;
    }
    let version = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let bus = u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]);
    const BUS_NVME: u32 = 0x11;
    if bus == BUS_NVME {
        return MediaKind::Ssd;
    }
    if version >= 0x600 && buf.len() >= 37 {
        match buf[36] {
            0 => return MediaKind::Ssd,
            1 => return MediaKind::Hdd,
            _ => {}
        }
    }
    MediaKind::Unknown
}

#[cfg(target_os = "macos")]
fn detect_media(_file: &File, path: &Path) -> (MediaKind, bool) {
    let Some(disk_path) = diskutil_device_path(path) else {
        return (MediaKind::Unknown, false);
    };
    // Un subproceso barato (~50 ms); si diskutil falla o no aclara ⇒ Unknown.
    match std::process::Command::new("diskutil")
        .args(["info", "-plist", &disk_path])
        .output()
    {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            (media_from_diskutil_plist(&text), diskutil_is_synthesized(&text))
        }
        _ => (MediaKind::Unknown, false),
    }
}

/// Claves exclusivas de los discos **sintetizados** (contenedores APFS): un
/// contenedor hereda el `BusProtocol` de su store físico y podría confundirse
/// con una unidad extra; no es un medio al que se pueda escanear/regenerar.
/// Medido en campo (macOS 15): el contenedor APFS expone `APFSPhysicalStores`
/// y `APFSContainerReference`; los discos físicos (incluidos sus orificios de
/// partición completos) no las tienen.
#[allow(dead_code)] // helper puro: lo consume solo la ruta macOS
pub(crate) fn diskutil_is_synthesized(text: &str) -> bool {
    text.contains("<key>APFSPhysicalStores</key>") || text.contains("<key>APFSContainerReference</key>")
}

#[cfg(target_os = "linux")]
fn detect_media(_file: &File, path: &Path) -> (MediaKind, bool) {
    let name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) if !n.is_empty() => n,
        _ => return (MediaKind::Unknown, false),
    };
    let content = std::fs::read_to_string(format!("/sys/block/{name}/queue/rotational")).ok();
    (media_from_rotational(content.as_deref()), false)
}

#[cfg(windows)]
fn detect_media(file: &File, _path: &Path) -> (MediaKind, bool) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;

    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32, // StorageDeviceProperty = 0
        query_id: u32,    // StandardQuery = 0
    }

    extern "system" {
        fn DeviceIoControl(
            h_device: *mut c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *mut c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
    }

    let mut buf = [0u8; 512];
    let mut written: u32 = 0;
    let q = StoragePropertyQuery {
        property_id: 0,
        query_id: 0,
    };
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            &q as *const StoragePropertyQuery as *mut c_void,
            std::mem::size_of::<StoragePropertyQuery>() as u32,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 && written >= 32 {
        (media_from_windows_descriptor(&buf[..written as usize]), false)
    } else {
        (MediaKind::Unknown, false)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn detect_media(_file: &File, _path: &Path) -> (MediaKind, bool) {
    (MediaKind::Unknown, false)
}

// ------------------------------------------------------------ bajo nivel -----

/// Tamaño en bytes del dispositivo crudo.
#[cfg(unix)]
fn device_size(file: &File, path: &Path) -> io::Result<u64> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();

    // macOS: familia DK (IOBlockStorageDriver), la fiable en nodos de disco
    // completo. El legado DIOCGMEDIASIZE responde tamaños sin sentido en
    // nodos completos (0 en disco sintético; 256 B en un USB real medido
    // 2026-11-18).
    #[cfg(target_os = "macos")]
    {
        let mut count: u64 = 0;
        let rc = unsafe { ioctl(fd, 0x4008_6419, &mut count) }; // DKIOCGETBLOCKCOUNT (_IOR('d',25,uint64))
        if rc == 0 && count > 0 {
            let mut bs: u32 = 0;
            if unsafe { ioctl(fd, 0x4004_6418, &mut bs) } == 0 && bs > 0 {
                // DKIOCGETBLOCKSIZE (_IOR('d',24,uint32))
                return Ok(count.saturating_mul(bs as u64));
            }
            return Ok(count.saturating_mul(SECTOR_SIZE as u64));
        }
    }

    // Legado: DIOCGMEDIASIZE (macOS) / BLKGETSIZE64 (Linux).
    let mut size: u64 = 0;
    #[cfg(target_os = "macos")]
    const REQ: u64 = 0x4008_6440; // DIOCGMEDIASIZE (_IOR('d', 64, uint64))
    #[cfg(target_os = "linux")]
    const REQ: u64 = 0x8008_1272; // BLKGETSIZE64 (_IOR(0x12, 114, size_t))
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let r = unsafe { ioctl(fd, REQ, &mut size) };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let ioctl_err = if r != 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let r = -1i32;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let ioctl_err: Option<io::Error> = None;
    if r == 0 && size > 0 {
        return Ok(size);
    }
    // Fallback: stat (los block devices de Linux reportan st_size).
    let len = file.metadata()?.len();
    if len > 0 {
        return Ok(len);
    }
    let causa = match ioctl_err {
        Some(e) => format!("ioctl: {e}"),
        None => catalog::t("src_ioctl_zero"),
    };
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        catalog::tf("src_size_unknown", &[&(path.display()), &(causa)]),
    ))
}

/// Tamaño de bloque del medio: se consulta el FÍSICO primero
/// (DKIOCGETPHYSICALBLOCKSIZE detecta 4Kn/512e en nodos de disco completo; el
/// legado responde ENOTTY ahí) y el lógico como respaldo; `pick_phys_size`
/// decide. ≠512 abre la ventana RMW en las escrituras.
#[cfg(target_os = "macos")]
fn device_sector_size(file: &File, _path: &Path) -> io::Result<usize> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    let mut size: u32 = 0;
    let physical = if unsafe { ioctl(fd, 0x4004_644D, &mut size) } == 0 && size >= 512 {
        Some(size as usize)
    } else {
        None
    };
    size = 0;
    const REQ: u64 = 0x4004_6441; // DIOCGSECTORSIZE (_IOR('d', 65, uint32))
    let logical = if unsafe { ioctl(fd, REQ, &mut size) } == 0 && size >= 512 {
        Some(size as usize)
    } else {
        None
    };
    // ioctl no soportado (p. ej. imágenes de archivo): pick asume 512.
    Ok(pick_phys_size(physical, logical))
}

#[cfg(target_os = "linux")]
fn device_sector_size(file: &File, _path: &Path) -> io::Result<usize> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    // BLKPBSZGET: tamaño físico real (4Kn y 512e). Kernels viejos o medios sin
    // respuesta decente devuelven error/0: el lógico de BLKSSZGET respalda.
    let mut size: i32 = 0;
    let physical = if unsafe { ioctl(fd, LINUX_BLKPBSZGET, &mut size) } == 0 && size >= 512 {
        Some(size as usize)
    } else {
        None
    };
    size = 0;
    let logical = if unsafe { ioctl(fd, LINUX_BLKSSZGET, &mut size) } == 0 && size >= 512 {
        Some(size as usize)
    } else {
        None
    };
    Ok(pick_phys_size(physical, logical))
}

#[cfg(windows)]
fn device_sector_size(file: &File, _path: &Path) -> io::Result<usize> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    const IOCTL_DISK_GET_DRIVE_GEOMETRY: u32 = 0x0007_0010;
    const STORAGE_ACCESS_ALIGNMENT_PROPERTY: u32 = 6; // StorageAccessAlignmentProperty

    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32,
        query_id: u32, // StandardQuery = 0
    }

    // DISK_GEOMETRY (winioctl.h): Cylinders es LARGE_INTEGER, así que
    // BytesPerSector vive en el offset 16 (leerlo más atrás era un bug
    // latente de esta sonda: devolvía SectorsPerTrack).
    #[repr(C)]
    struct DriveGeometry {
        cylinders: i64,
        tracks_per_cylinder: u32,
        sectors_per_track: u32,
        bytes_per_sector: u32,
    }

    extern "system" {
        fn DeviceIoControl(
            h_device: *mut c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *mut c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
    }

    // 1) Tamaño FÍSICO real: STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR.
    let mut buf = [0u8; 64];
    let mut written: u32 = 0;
    let q = StoragePropertyQuery {
        property_id: STORAGE_ACCESS_ALIGNMENT_PROPERTY,
        query_id: 0,
    };
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            &q as *const StoragePropertyQuery as *mut c_void,
            std::mem::size_of::<StoragePropertyQuery>() as u32,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 && written >= 24 {
        let (physical, logical) = parse_windows_alignment_descriptor(&buf[..written as usize]);
        if physical.is_some() || logical.is_some() {
            return Ok(pick_phys_size(physical, logical));
        }
    }

    // 2) Legado: el geometry solo da el tamaño lógico; con él la ventana
    // 512e/4Kn no se abre, pero al menos el ancho lógico queda fiel.
    let mut geo = DriveGeometry {
        cylinders: 0,
        tracks_per_cylinder: 0,
        sectors_per_track: 0,
        bytes_per_sector: 0,
    };
    let mut written: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_DISK_GET_DRIVE_GEOMETRY,
            std::ptr::null_mut(),
            0,
            &mut geo as *mut DriveGeometry as *mut c_void,
            std::mem::size_of::<DriveGeometry>() as u32,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    let logical = if ok != 0 && geo.bytes_per_sector >= 512 {
        Some(geo.bytes_per_sector as usize)
    } else {
        None
    };
    Ok(pick_phys_size(None, logical))
}

/// Fallback fuera de Unix/Linux: asumir 512.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn device_sector_size(_file: &File, _path: &Path) -> io::Result<usize> {
    Ok(SECTOR_SIZE)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

#[cfg(target_os = "macos")]
extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

#[cfg(windows)]
fn windows_open(path: &Path, write: bool, strict: bool) -> io::Result<File> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;

    type HANDLE = *mut c_void;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const OPEN_EXISTING: u32 = 3;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;

    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: HANDLE,
        ) -> HANDLE;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let access = GENERIC_READ | if write { GENERIC_WRITE } else { 0 };
    // NO_BUFFERING : exige búfer/offset/longitud alineados al tamaño de
    // sector; `RawDisk::bulk` (128 KiB, align 4096) los garantiza. `open()`
    // lo desactiva reabriendo si el probe del medio lo rechaza.
    let mut flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_WRITE_THROUGH | FILE_FLAG_SEQUENTIAL_SCAN;
    if strict {
        flags |= FILE_FLAG_NO_BUFFERING;
    }
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    if handle == -1isize as HANDLE {
        return Err(io::Error::last_os_error());
    }
    // El File resultante es dueño del handle (lo cierra al drop).
    Ok(unsafe { File::from_raw_handle(handle) })
}

#[cfg(windows)]
fn device_size(file: &File, path: &Path) -> io::Result<u64> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;

    extern "system" {
        fn DeviceIoControl(
            h_device: *mut c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *mut c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
    }

    let mut length: u64 = 0;
    let mut written: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_DISK_GET_LENGTH_INFO,
            std::ptr::null_mut(),
            0,
            &mut length as *mut u64 as *mut c_void,
            8,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 && written == 8 {
        return Ok(length);
    }
    // Regresión CI Windows 2026-12-07: sobre el handle de un ARCHIVO regular
    // el IOCTL de longitud de disco responde ERROR_INVALID_PARAMETER (87) —
    // un nodo crudo sintetizado como archivo (los loops de test y `--dev` con
    // un archivo) quedó inhabilitado en Windows. La longitud del archivo es
    // un hecho del sistema de archivos, no una suposición: se acepta solo si
    // la ruta es un archivo regular con tamaño; un handle de dispositivo o
    // directorio que no responde al IOCTL sigue refusando honesto.
    if let Ok(md) = std::fs::metadata(path) {
        if md.is_file() && md.len() > 0 {
            return Ok(md.len());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        catalog::tf("src_size_unknown2", &[&(path.display()), &(io::Error::last_os_error())]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_name_por_so() {
        #[cfg(target_os = "macos")]
        assert_eq!(RawDisk::native_name(1), "/dev/rdisk1");
        #[cfg(target_os = "linux")]
        assert_eq!(RawDisk::native_name(1), "/dev/sdb");
        #[cfg(windows)]
        assert_eq!(RawDisk::native_name(1), "\\\\.\\PhysicalDrive1");
    }

    /// Regresión: los números ioctl de disco se derivan de la codificación
    /// BSD (sys/ioccom.h), no se copian a mano. Un minor incorrecto en
    /// DIOCGMEDIASIZE devolvía ENOTTY y vaciaba la enumeración nativa.
    #[cfg(target_os = "macos")]
    #[test]
    fn ioctl_disco_codificacion_bsd() {
        // _IOR(g, n, t) = IOC_OUT (0x40000000) | sizeof(t)<<16 | g<<8 | n
        let ior = |g: u64, n: u64, size: u64| 0x4000_0000u64 | (size << 16) | (g << 8) | n;
        assert_eq!(ior(b'd' as u64, 64, 8), 0x4008_6440); // DIOCGMEDIASIZE
        assert_eq!(ior(b'd' as u64, 65, 4), 0x4004_6441); // DIOCGSECTORSIZE
        // Familia DK (la fiable en nodos de disco completo, sys/disk.h).
        assert_eq!(ior(b'd' as u64, 24, 4), 0x4004_6418); // DKIOCGETBLOCKSIZE
        assert_eq!(ior(b'd' as u64, 25, 8), 0x4008_6419); // DKIOCGETBLOCKCOUNT
        assert_eq!(ior(b'd' as u64, 77, 4), 0x4004_644D); // DKIOCGETPHYSICALBLOCKSIZE
    }

    /// Regresión: las banderas de apertura y los ioctls de bloque de Linux se
    /// derivan de la codificación oficial (asm-generic/fcntl.h, linux/fs.h).
    /// El número que usábamos como O_SYNC era en realidad O_NONBLOCK: este
    /// test fija la familia para siempre. Verificado contra los valores que
    /// entrega el kernel en tiempo de ejecución.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_numeros_de_apertura_e_ioctls_derivados() {
        // _IO(major, nr) = major<<8 | nr ;
        // _IOR = _IOC_READ (2)<<30 | sizeof(t)<<16 | major<<8 | nr
        let io = |major: u64, nr: u64| (major << 8) | nr;
        let ior = |major: u64, nr: u64, size: u64| (2u64 << 30) | (size << 16) | io(major, nr);
        assert_eq!(io(0x12, 104), LINUX_BLKSSZGET); // BLKSSZGET (tamaño lógico)
        assert_eq!(io(0x12, 123), LINUX_BLKPBSZGET); // BLKPBSZGET (tamaño físico real)
        assert_eq!(ior(0x12, 114, 8), 0x8008_1272); // BLKGETSIZE64 (device_size)
        assert_eq!(io(0x12, 97), LINUX_BLKFLSBUF); // BLKFLSBUF
        assert_eq!(io(0x12, 125), LINUX_BLKROGET); // BLKROGET
        assert_eq!(LINUX_O_EXCL, 0o200);
        assert_eq!(LINUX_O_DIRECT, 0o40000);
        assert_eq!(LINUX_O_SYNC, 0o4000000 | 0o10000); // __O_SYNC | O_DSYNC
        assert_ne!(LINUX_O_SYNC, 0o4000); // 0o4000 es O_NONBLOCK: la trampa clásica
    }

    /// La puerta del montaje reconoce el disco completo y cualquier
    /// partición suya (si una partición está montada, NO se escribe en el
    /// disco entero).
    #[test]
    fn mounted_overlap_detecta_disco_o_cualquier_particion() {
        let table = vec![
            ("/dev/disk2s1".to_string(), "/".to_string()),
            ("/dev/disk3s2".to_string(), "/mnt/extra".to_string()),
        ];
        assert_eq!(mounted_overlap_with("/dev/rdisk2", &table).as_deref(), Some("/"));
        assert_eq!(mounted_overlap_with("/dev/disk2", &table).as_deref(), Some("/"));
        assert_eq!(mounted_overlap_with("/dev/disk2s7", &table).as_deref(), Some("/"));
        assert_eq!(mounted_overlap_with("/dev/disk3", &table).as_deref(), Some("/mnt/extra"));
        assert_eq!(mounted_overlap_with("/dev/rdisk4", &table), None);
    }

    #[test]
    fn disk_key_unifica_disco_y_particiones() {
        assert_eq!(disk_key("/dev/rdisk2"), "disk2");
        assert_eq!(disk_key("/dev/disk2"), "disk2");
        assert_eq!(disk_key("/dev/disk2s1"), "disk2");
        assert_eq!(disk_key("/dev/sda3"), "sda");
        assert_eq!(disk_key("/dev/sda"), "sda");
        assert_eq!(disk_key("/dev/nvme0n1"), "nvme0n1");
        assert_eq!(disk_key("/dev/nvme0n1p2"), "nvme0n1");
        assert_eq!(disk_key("/dev/mmcblk0p1"), "mmcblk0");
        // «loop» no es marcador de partición pese a su «p»: loop1 y loop2
        // son discos distintos (fallo de campo detectado en la validación).
        assert_eq!(disk_key("/dev/loop1"), "loop1");
        assert_eq!(disk_key("/dev/loop2"), "loop2");
        assert_ne!(disk_key("/dev/loop1"), disk_key("/dev/loop2"));
        assert_eq!(disk_key("/dev/loop0p1"), "loop0");
    }

    /// La sonda de nodo distinguible disco-entero vs partición: las órdenes
    /// ATA directas solo se permiten en la primera. Nombres de las cuatro
    /// familias de dispositivos (los que no existen en el SO de la máquina
    /// se evalúan por su forma, sin canonicalizar).
    #[test]
    fn looks_like_partition_reconoce_disco_y_particion() {
        // Linux ATA/clásico y virtualizados.
        assert!(!looks_like_partition(Path::new("/dev/sda")));
        assert!(looks_like_partition(Path::new("/dev/sda2")));
        assert!(!looks_like_partition(Path::new("/dev/hdb")));
        assert!(looks_like_partition(Path::new("/dev/hdb3")));
        assert!(!looks_like_partition(Path::new("/dev/vda")));
        assert!(looks_like_partition(Path::new("/dev/vdb1")));
        assert!(!looks_like_partition(Path::new("/dev/xvda")));
        assert!(looks_like_partition(Path::new("/dev/xvda1")));
        // NVMe y MMC usan marcador 'p'.
        assert!(!looks_like_partition(Path::new("/dev/nvme0n1")));
        assert!(looks_like_partition(Path::new("/dev/nvme0n1p2")));
        assert!(!looks_like_partition(Path::new("/dev/mmcblk0")));
        assert!(looks_like_partition(Path::new("/dev/mmcblk0p1")));
        // macOS: diskN entero, diskNsN partición; rdiskN es el entero raw.
        assert!(!looks_like_partition(Path::new("/dev/rdisk2")));
        assert!(!looks_like_partition(Path::new("/dev/disk2")));
        assert!(looks_like_partition(Path::new("/dev/disk2s1")));
        // Sintéticos y desconocidos cuentan como disco entero (si la punta
        // rechaza el comando, la sesión degrada sola).
        assert!(!looks_like_partition(Path::new("/dev/loop1")));
        assert!(!looks_like_partition(Path::new("/dev/foobar")));
    }

    /// `verify_chunk` por defecto (imágenes): comprueba leyendo por bloques.
    /// Equivale a verificar que cada sector responde; más allá del fin de la
    /// imagen es un fallo legítimo.
    #[test]
    fn file_image_verify_chunk_degrada_a_lecturas() {
        let dir = std::env::temp_dir().join(format!("regrow_vfy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("vfy.raw");
        let mut img = FileImage::create(&p, 200).unwrap();
        assert!(!img.supports_direct_verify(), "una imagen no tiene ATA");
        assert!(img.verify_chunk(0, 8, Duration::from_secs(5)).is_ok());
        assert!(img.verify_chunk(190, 10, Duration::from_secs(5)).is_ok());
        let e = img.verify_chunk(195, 10, Duration::from_secs(5));
        assert!(e.is_err(), "verificar más allá del fin debe fallar");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `write_chunk` (el camino del clonado): ida y vuelta por el trait dinámico,
    /// con guardas de rango. El default del trait (sector a sector) se prueba
    /// con un backend que solo implementa read/write_sector.
    /// Regresión (CI Windows 2026-12-04): el cierre de una pasada que no
    /// escribió nada no debe exigir flush — FlushFileBuffers sobre un handle
    /// que no escribió abortaba la pasada entera en Windows.
    #[test]
    fn sync_final_sin_escrituras_es_inocuo() {
        let dir = std::env::temp_dir().join(format!("regrow_sync_ro_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("img.raw");
        std::fs::write(&p, vec![0x5Au8; 2 * SECTOR_SIZE]).unwrap();
        let mut ro = FileImage::open_ro(&p).unwrap();
        ro.read_sector(0, &mut [0u8; SECTOR_SIZE]).unwrap();
        ro.sync_to_media(true).unwrap(); // scan limpio: sin dirty no se exige flush
        let mut rw = FileImage::open_rw(&p).unwrap();
        rw.sync_to_media(true).unwrap(); // abierto para escribir pero sin escribir: inocuo
        let buf = [0x11u8; SECTOR_SIZE];
        rw.write_sector(1, &buf).unwrap();
        rw.sync_to_media(true).unwrap(); // con escritura, el flush sí ocurre y responde bien
        drop(rw);
        assert_eq!(&std::fs::read(&p).unwrap()[SECTOR_SIZE..2 * SECTOR_SIZE], &buf[..]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_chunk_round_trip_y_guardas() {
        let dir = std::env::temp_dir().join(format!("regrow_wch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("w.raw");
        let mut img = FileImage::create(&p, 300).unwrap();
        let s: &mut dyn SectorSource = &mut img;
        let data: Vec<u8> = (0..(16 * SECTOR_SIZE)).map(|i| (i % 251) as u8).collect();
        s.write_chunk(10, 16, &data).unwrap();
        let mut back = vec![0u8; 16 * SECTOR_SIZE];
        s.read_chunk(10, 16, &mut back).unwrap();
        assert_eq!(back, data, "el chunk vuelve idéntico");
        // Vecinos intactos (hueco sparse).
        let mut edge = [0u8; SECTOR_SIZE];
        s.read_sector(9, &mut edge).unwrap();
        assert!(edge.iter().all(|&b| b == 0));
        s.read_sector(26, &mut edge).unwrap();
        assert!(edge.iter().all(|&b| b == 0));
        // Fuera de rango: error, no escritura parcial.
        assert!(s.write_chunk(295, 8, &data).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// El `write_chunk` default del trait (backend sin override) delega en
    /// write_sector sector a sector.
    #[test]
    fn write_chunk_default_del_trait_usa_write_sector() {
        struct SoloSectores {
            writes: std::cell::RefCell<Vec<u64>>,
        }
        impl SectorSource for SoloSectores {
            fn sector_count(&self) -> u64 {
                100
            }
            fn read_sector(&mut self, _lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
                buf.fill(0);
                Ok(())
            }
            fn write_sector(&mut self, lba: u64, _buf: &[u8; SECTOR_SIZE]) -> io::Result<()> {
                self.writes.borrow_mut().push(lba);
                Ok(())
            }
        }
        let mut s = SoloSectores {
            writes: std::cell::RefCell::new(Vec::new()),
        };
        let data = vec![0xA5u8; 4 * SECTOR_SIZE];
        s.write_chunk(50, 4, &data).unwrap();
        assert_eq!(*s.writes.borrow(), vec![50, 51, 52, 53]);
    }

    #[test]
    fn file_image_read_chunk_contiguo() {
        let dir = std::env::temp_dir().join(format!("regrow_src_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("img.raw");
        // 8 sectores, cada uno llenos del número de sector.
        let mut data = Vec::new();
        for s in 0..8u8 {
            data.extend_from_slice(&[s; SECTOR_SIZE]);
        }
        std::fs::write(&p, &data).unwrap();
        let mut img = FileImage::open_ro(&p).unwrap();
        let mut buf = vec![0u8; 4 * SECTOR_SIZE];
        img.read_chunk(2, 4, &mut buf).unwrap();
        for (i, chunk) in buf.chunks(SECTOR_SIZE).enumerate() {
            assert_eq!(chunk[0], 2 + i as u8);
            assert!(chunk.iter().all(|&b| b == 2 + i as u8));
        }
        // Chunk fuera de rango ⇒ error.
        assert!(img.read_chunk(6, 4, &mut buf).is_err());
        // La ruta por defecto (trait) y la optimizada coinciden en FileImage.
        std::fs::remove_dir_all(&dir).ok();
    }

    /// El lector clonado de una imagen lee por offset: puede ir fuera de orden
    /// y NO mueve el cursor de la fuente (en Unix el duplicado comparte el
    /// descriptor, así que el prefetch jamás usa seek).
    #[test]
    fn reader_clone_de_file_image_lee_por_offset_sin_tocar_el_cursor() {
        let dir = std::env::temp_dir().join(format!("regrow_rclone_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img.bin");
        let data: Vec<u8> = (0..(16 * SECTOR_SIZE)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();

        let mut img = FileImage::open_rw(&path).unwrap();
        let mut rd = img.reader_clone().expect("una imagen expone lector clonado");
        let mut b = vec![0u8; 4 * SECTOR_SIZE];
        rd.read_at(8, &mut b).unwrap();
        assert_eq!(b, &data[8 * SECTOR_SIZE..12 * SECTOR_SIZE], "lee el offset pedido");
        // La fuente principal, sin ningún seek previo, sigue leyendo donde debe.
        let mut s = [0u8; SECTOR_SIZE];
        img.read_sector(3, &mut s).unwrap();
        assert_eq!(s, &data[3 * SECTOR_SIZE..4 * SECTOR_SIZE], "el cursor no se movió");
        // Respeta el final del medio y jamás escribe.
        assert!(rd.read_at(12, &mut b).is_ok());
        assert!(rd.read_at(13, &mut b).is_err(), "no lee fuera del medio");
        assert!(rd.read_at(0, &mut [0u8; 300]).is_err(), "fuera del múltiplo de sector");
        assert_eq!(std::fs::read(&path).unwrap(), data, "el lector es de solo lectura");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Un backend sin lectura por offset segura (fixture) no expone lector: el
    /// prescan con prefetch queda exactamente como el bucle secuencial.
    #[test]
    fn lector_clonado_default_es_none_en_backends_sin_pread() {
        struct SoloSectores;
        impl SectorSource for SoloSectores {
            fn sector_count(&self) -> u64 {
                100
            }
            fn read_sector(&mut self, _lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
                buf.fill(0);
                Ok(())
            }
            fn write_sector(&mut self, _lba: u64, _buf: &[u8; SECTOR_SIZE]) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(SoloSectores.reader_clone().is_none());
    }

    /// Solo con permisos de root y un medio descartable:
    /// `cargo test -- --ignored` (no destructivo: abre en solo lectura).
    #[test]
    #[ignore = "requiere root/administrador sobre el disco crudo 0"]
    fn raw_disk_abierto_ro() {
        let name = RawDisk::native_name(0);
        let d = RawDisk::open(Path::new(&name), false).unwrap();
        assert!(d.sector_count() > 0, "{}: 0 sectores", name);
        assert!(matches!(d.phys(), 512 | 1024 | 2048 | 4096));
    }

    /// No destructivo: solo enumerar (puede devolver vacío sin permisos).
    #[test]
    fn list_native_disks_no_panic() {
        let disks = list_native_disks();
        for d in &disks {
            assert!(d.sectors > 0);
            assert!(!d.label.is_empty());
        }
    }

    #[test]
    fn media_from_rotational_valores() {
        assert_eq!(media_from_rotational(Some("0\n")), MediaKind::Ssd);
        assert_eq!(media_from_rotational(Some("1")), MediaKind::Hdd);
        assert_eq!(media_from_rotational(Some("2")), MediaKind::Unknown);
        assert_eq!(media_from_rotational(None), MediaKind::Unknown);
    }

    /// Snippets reales del `diskutil info -plist` medido en campo (macOS 15):
    /// NVMe interno (PCI-Express, DeviceBlockSize 4096) y USB externo.
    #[test]
    fn media_from_diskutil_plist_medido_en_campo() {
        let nvme = "\t<key>BusProtocol</key>\n\t\t<string>PCI-Express</string>\n\
                    \t<key>DeviceBlockSize</key>\n\t\t<integer>4096</integer>\n\
                    \t<key>MediaType</key>\n\t\t<string>Generic</string>";
        assert_eq!(media_from_diskutil_plist(nvme), MediaKind::Ssd);
        let usb = "\t<key>BusProtocol</key>\n\t\t<string>USB</string>\n\
                   \t<key>MediaType</key>\n\t\t<string>Generic</string>";
        assert_eq!(media_from_diskutil_plist(usb), MediaKind::Unknown);
        // macOS antiguos con Medium Type explícito.
        assert_eq!(
            media_from_diskutil_plist("<key>Medium Type</key><string>Rotational</string>"),
            MediaKind::Hdd
        );
        assert_eq!(
            media_from_diskutil_plist("<key>Medium Type</key><string>Solid State</string>"),
            MediaKind::Ssd
        );
        assert_eq!(media_from_diskutil_plist("sin claves"), MediaKind::Unknown);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn diskutil_device_path_mapea_rdisk() {
        assert_eq!(
            diskutil_device_path(Path::new("/dev/rdisk2")).as_deref(),
            Some("/dev/disk2")
        );
        assert_eq!(
            diskutil_device_path(Path::new("/dev/disk0s2")).as_deref(),
            Some("/dev/disk0s2")
        );
        assert_eq!(diskutil_device_path(Path::new("/dev/rdiskX")), None);
        assert_eq!(diskutil_device_path(Path::new("img.raw")), None);
    }

    /// Descriptor Windows sintético: Version@0, BusType@28, SeekPenalty@36.
    #[test]
    fn media_from_windows_descriptor_fixtures() {
        let mk = |version: u32, bus: u32, seek: u8| {
            let mut b = vec![0u8; 64];
            b[0..4].copy_from_slice(&version.to_le_bytes());
            b[28..32].copy_from_slice(&bus.to_le_bytes());
            b[36] = seek;
            b
        };
        // NVMe (BusType 0x11) ⇒ Ssd con cualquier version.
        assert_eq!(media_from_windows_descriptor(&mk(0x500, 0x11, 0xFF)), MediaKind::Ssd);
        // 0x600 + SeekPenalty 0 ⇒ sólido; 1 ⇒ mecánico; 0xFF dudoso ⇒ Unknown.
        assert_eq!(media_from_windows_descriptor(&mk(0x600, 3, 0)), MediaKind::Ssd);
        assert_eq!(media_from_windows_descriptor(&mk(0x600, 3, 1)), MediaKind::Hdd);
        assert_eq!(media_from_windows_descriptor(&mk(0x600, 3, 0xFF)), MediaKind::Unknown);
        // Version clásica 0x500 (sin SeekPenalty válido): bus ATA ⇒ Unknown.
        assert_eq!(media_from_windows_descriptor(&mk(0x500, 3, 0)), MediaKind::Unknown);
        assert_eq!(media_from_windows_descriptor(&[0u8; 16]), MediaKind::Unknown);
    }

    #[test]
    fn pick_phys_size_prefiere_el_fisico_plausible() {
        // 512e: físico 4096 manda sobre lógico 512 (la ventana RMW debe abrirse).
        assert_eq!(pick_phys_size(Some(4096), Some(512)), 4096);
        assert_eq!(pick_phys_size(Some(4096), Some(4096)), 4096); // 4Kn
        assert_eq!(pick_phys_size(Some(512), Some(512)), 512); // convencional
        assert_eq!(pick_phys_size(Some(1024), Some(512)), 1024); // raro pero válido
        // Sin físico plausible manda el lógico; nada plausible ⇒ gramática 512.
        assert_eq!(pick_phys_size(None, Some(512)), 512);
        assert_eq!(pick_phys_size(None, None), 512);
        assert_eq!(pick_phys_size(Some(4160), Some(512)), 512); // 4160: puerta de apertura lo rechaza
        assert_eq!(pick_phys_size(Some(4096), None), 4096);
    }

    #[test]
    fn parse_windows_alignment_descriptor_fixtures() {
        // STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR medido según MS-FSCC:
        // BytesPerLogicalSector@16, BytesPerPhysicalSector@20.
        let mut buf = vec![0u8; 28];
        buf[0..4].copy_from_slice(&28u32.to_le_bytes()); // Version = su propio tamaño
        buf[4..8].copy_from_slice(&28u32.to_le_bytes()); // Size
        buf[8..12].copy_from_slice(&65536u32.to_le_bytes()); // BytesPerCacheLine
        buf[12..16].copy_from_slice(&0u32.to_le_bytes()); // BytesOffsetForCacheAlignment
        buf[16..20].copy_from_slice(&512u32.to_le_bytes()); // BytesPerLogicalSector
        buf[20..24].copy_from_slice(&4096u32.to_le_bytes()); // BytesPerPhysicalSector
        assert_eq!(parse_windows_alignment_descriptor(&buf), (Some(4096), Some(512)));
        // Un respondedor viejo de 24 bytes (sin BytesOffsetForSectorAlignment):
        // los campos útiles siguen alcanzando.
        assert_eq!(parse_windows_alignment_descriptor(&buf[..24]), (Some(4096), Some(512)));
        // Respuesta truncada: no se inventa nada.
        assert_eq!(parse_windows_alignment_descriptor(&buf[..16]), (None, None));
        // Físico 0 (medio que no lo reporta): solo el lógico queda firme.
        buf[20..24].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse_windows_alignment_descriptor(&buf), (None, Some(512)));
        // Basura implausible: None en ambos campos.
        buf[16..20].copy_from_slice(&3000u32.to_le_bytes());
        buf[20..24].copy_from_slice(&4160u32.to_le_bytes());
        assert_eq!(parse_windows_alignment_descriptor(&buf), (None, None));
    }

    /// Snippet medido del contenedor APFS sintetizado (disk1 en el Mac de
    /// campo): hereda BusProtocol y SMART del store físico; las claves
    /// APFSPhysicalStores/APFSContainerReference lo delatan.
    #[test]
    fn diskutil_is_synthesized_contenedor_apfs() {
        let contenedor = "\t<key>BusProtocol</key>\n\t\t<string>PCI-Express</string>\n\
            \t<key>APFSContainerReference</key>\n\t\t<string>disk1</string>\n\
            \t<key>APFSPhysicalStores</key>\n\t\t<array>\n\t\t\t<string>disk0s2</string>\n\t\t</array>";
        assert!(diskutil_is_synthesized(contenedor));
        // Snippet de disco físico (disk2 USB medido): sin esas claves.
        let fisico = "\t<key>BusProtocol</key>\n\t\t<string>USB</string>\n\
            \t<key>ParentWholeDisk</key>\n\t\t<string>disk2</string>";
        assert!(!diskutil_is_synthesized(fisico));
    }

    /// Mapeo lógico 512 B → bloques físicos 4Kn (el corazón del soporte 4Kn).
    #[test]
    fn phys_range_blocks_4kn() {
        // 8 sectores lógicos = 1 bloque exacto.
        assert_eq!(phys_range_blocks(0, 8, 4096), (0, 1));
        // Rango alineado: sectores 8..24 = bloques 1..2.
        assert_eq!(phys_range_blocks(8, 16, 4096), (1, 2));
        // Rango desalineado: sector 3, 10 sectores → bytes 1536..6656 → bloques 0..1.
        assert_eq!(phys_range_blocks(3, 10, 4096), (0, 2));
        // Phys 512: bloque = sector.
        assert_eq!(phys_range_blocks(7, 3, 512), (7, 3));
    }
}
